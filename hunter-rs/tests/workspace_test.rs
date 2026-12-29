#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
//! Per-chain workspaces: where a job runs, and what may remove it.
//!
//! Every job chain (a cold job plus the attempts that resume it) runs in
//! `<work_root>/jobs/<origin>/{tree,session}`. These tests pin the rules
//! that make that safe, against real git in scratch directories:
//! a resume runs in its origin's tree and session untouched; nothing
//! removes the tree of a running or suspended chain; a hunt's watermark is
//! the commit its chain was pinned at; a fresh fix can take over a
//! suspended fix's branch; the previous layout's leftovers go unless a
//! live job still uses them; a clone's untracked build caches go only
//! over the cap, while no runner leases a tree of it; and a cold job whose
//! tree cannot be made fails without leaving anything behind.

mod support;

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use hunter::backend::{Backend, JobClass, Outlook, Verdict};
use hunter::clones::ClonePermit;
use hunter::config::Config;
use hunter::domain::{FindingStatus, JobState};
use hunter::scheduler::{Attempt, Candidate, Resumed, pick_next, run_fix, run_hunt, run_test_gap};
use hunter::store::{ChainRef, FindingInsert, Store};
use hunter::types::RunResult;
use hunter::workspace::{self, OpenWorkspace, SESSION_RETENTION_MS, TreeSpec, Workspace};
use sqlx::SqlitePool;
use support::{FakeBins, GitRepo, ScriptedBackend, TempDir, git};

/// One usage record in omp's session format.
const USAGE: &str = r#"{"message":{"role":"assistant","usage":{"input":1000,"output":100,"cacheRead":0,"cacheWrite":500}}}"#;

struct Fixture {
    cfg: Config,
    pool: SqlitePool,
    store: Store,
    repo: GitRepo,
    /// The clone registered as repo 1 (`repos/repo-1`).
    clone: PathBuf,
    /// Last, so the directory outlives the SQLite handles above.
    dir: TempDir,
}

/// A real clone of a bare origin, registered as repo 1, with stub
/// playbooks that render with the slots each builder supplies.
async fn fixture(label: &str, default_branch: &str) -> Fixture {
    let dir = TempDir::new(label);
    let repo = GitRepo::with_branch(&dir, "feature");
    let clone = dir.subdir("repos").join("repo-1");
    std::fs::rename(&repo.work, &clone).unwrap();
    let (path, pool) = support::fresh_pool(&dir, "ws").await;
    sqlx::query(
        "INSERT INTO repos (id, name, url, path, forge, default_branch, enabled, added_at) \
         VALUES (1, 'alpha', ?1, ?2, 'github', ?3, 1, 1000)",
    )
    .bind(repo.origin.to_string_lossy().to_string())
    .bind(clone.to_string_lossy().to_string())
    .bind(default_branch)
    .execute(&pool)
    .await
    .unwrap();
    let store = Store::connect(&path).await.unwrap();

    let playbooks = dir.subdir("playbooks");
    std::fs::write(
        playbooks.join("hunt.md"),
        "hunt {{REPO_PATH}} {{DIFF_RANGE}} -> {{OUT_PATH}}\n",
    )
    .unwrap();
    std::fs::write(playbooks.join("fix.md"), "fix {{WORKTREE}}\n").unwrap();
    std::fs::write(
        playbooks.join("test_gap.md"),
        "gaps {{REPO_PATH}} -> {{OUT_PATH}}\n",
    )
    .unwrap();
    let mut cfg = support::load_config(dir.path());
    cfg.work_root = dir.path().to_owned();
    Fixture {
        cfg,
        pool,
        store,
        repo,
        clone,
        dir,
    }
}

/// The right to change repo 1's clone.
async fn permit(f: &Fixture) -> ClonePermit<'_> {
    f.store.test_lane().lock_clone(1).await.unwrap()
}

/// [`workspace::create`] of chain `id`'s workspace in repo 1's clone.
async fn create(f: &Fixture, work_root: &Path, id: i64, spec: TreeSpec) -> Result<String, String> {
    let work_root = work_root.to_owned();
    permit(f)
        .await
        .blocking(move |hold| workspace::create(hold, &work_root, id, &spec))
        .await
        .unwrap()
}

/// Chain `origin_id` as the store names it.
async fn chain(f: &Fixture, origin_id: i64) -> ChainRef {
    f.store.chain_ref(origin_id).await.unwrap().unwrap()
}

/// Git changes directory to the clone before adding a worktree. A relative
/// project root must not relocate that tree away from the worker's cwd.
#[tokio::test]
async fn relative_project_root_creates_tree_at_worker_cwd() {
    let _bins = FakeBins::acquire("ws-relative-root");
    let f = fixture("ws-relative-root", "main").await;
    let project = f.dir.subdir("hunter");
    // nextest gives this test its own process, so the cwd cannot race others.
    std::env::set_current_dir(f.dir.path()).unwrap();
    let cfg = support::load_config(Path::new("hunter"));
    let ws = Workspace::for_chain(&cfg.work_root, &f.clone, 1);
    let pinned = create(
        &f,
        &cfg.work_root,
        1,
        TreeSpec::Branch {
            name: "fix/relative-root".to_owned(),
            at: "origin/main".to_owned(),
        },
    )
    .await
    .unwrap();

    assert_eq!(git(&ws.tree, &["rev-parse", "HEAD"]).trim(), pinned);
    assert_eq!(
        std::fs::read_to_string(project.join("data/jobs/1/tree/README.md")).unwrap(),
        "seed\n",
    );
}

/// Engage trees of several chains on one PR in one clone: each is a
/// repository of its own, so each has the PR branch itself, at the PR's
/// head. None fails for want of a branch, and none works on another name.
#[tokio::test]
async fn engage_trees_sharing_a_pr_branch_each_get_the_branch() {
    let _bins = FakeBins::acquire("ws-pr-head-shared");
    let f = fixture("ws-pr-head-shared", "main").await;
    for id in 1..=3 {
        let spec = TreeSpec::PrHead {
            head_ref: "feature".to_owned(),
        };
        let pinned = create(&f, &f.cfg.work_root, id, spec).await.unwrap();
        let tree = Workspace::for_chain(&f.cfg.work_root, &f.clone, id).tree;
        assert_eq!(
            git(&tree, &["rev-parse", "HEAD"]).trim(),
            pinned,
            "chain {id}"
        );
        assert_eq!(
            git(&tree, &["symbolic-ref", "--short", "HEAD"]).trim(),
            "feature",
            "chain {id}"
        );
    }
}

async fn job_state(pool: &SqlitePool, id: i64) -> (String, Option<String>, Option<String>) {
    sqlx::query_as("SELECT state, killed_reason, notes FROM jobs WHERE id = ?1")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Push one more commit to origin from a scratch clone and return it: the
/// default branch moving while a chain is suspended.
fn advance_origin(dir: &TempDir, origin: &Path) -> String {
    let pusher = dir.join("pusher");
    git(
        dir.path(),
        &[
            "clone",
            origin.to_string_lossy().as_ref(),
            pusher.to_string_lossy().as_ref(),
        ],
    );
    std::fs::write(pusher.join("LATER.md"), "later\n").unwrap();
    git(&pusher, &["add", "-A"]);
    git(&pusher, &["commit", "-m", "later"]);
    git(&pusher, &["push", "origin", "main"]);
    git(&pusher, &["rev-parse", "HEAD"]).trim().to_owned()
}

/// What one run was handed.
#[derive(Debug, Clone)]
struct Seen {
    tree: PathBuf,
    session: PathBuf,
    resume_from: Option<PathBuf>,
    /// The tree's HEAD while the worker ran.
    head: String,
    /// The tree's `origin/main` while the worker ran.
    origin: String,
    prompt: String,
}

type Stage = Box<dyn Fn(&Workspace, Option<&Path>) -> RunResult + Send + Sync>;

/// A backend that records every run and stages the worker's output with
/// a closure over the full workspace — `ScriptedBackend` only sees the
/// tree, and these tests are about the session directory too.
struct StagedBackend {
    seen: Mutex<Vec<Seen>>,
    stage: Stage,
}

impl StagedBackend {
    fn new(stage: impl Fn(&Workspace, Option<&Path>) -> RunResult + Send + Sync + 'static) -> Self {
        Self {
            seen: Mutex::new(Vec::new()),
            stage: Box::new(stage),
        }
    }

    fn only_run(&self) -> Seen {
        let seen = self.seen.lock().unwrap();
        assert_eq!(seen.len(), 1, "expected exactly one run, got {seen:?}");
        seen[0].clone()
    }
}

#[async_trait::async_trait]
impl Backend for StagedBackend {
    async fn decide(&self, _anticipated_tokens: i64) -> anyhow::Result<Outlook> {
        let granted = Verdict::Granted {
            cap_tokens: None,
            reason: "test: always granted".to_owned(),
        };
        Ok(Outlook {
            normal: granted.clone(),
            prioritized: granted,
        })
    }

    async fn keep_fresh(&self) -> anyhow::Result<bool> {
        Ok(false)
    }

    async fn status_html(&self) -> anyhow::Result<String> {
        Ok(String::new())
    }

    fn worker_hosts(&self) -> Vec<String> {
        Vec::new()
    }

    async fn run(
        &self,
        ws: &Workspace,
        prompt: &str,
        _cap_tokens: Option<i64>,
        _max_wall_s: i64,
        _job_class: JobClass,
        resume_from: Option<&Path>,
    ) -> anyhow::Result<RunResult> {
        self.seen.lock().unwrap().push(Seen {
            prompt: prompt.to_owned(),
            tree: ws.tree.clone(),
            session: ws.session.clone(),
            resume_from: resume_from.map(Path::to_path_buf),
            head: git(&ws.tree, &["rev-parse", "HEAD"]).trim().to_owned(),
            origin: git(&ws.tree, &["rev-parse", "origin/main"])
                .trim()
                .to_owned(),
        });
        Ok((self.stage)(ws, resume_from))
    }
}

/// A worker stopped at the cap with its transcript in the chain's
/// session directory: what the harness reports as a suspension.
fn suspended_at_cap(session: &Path) -> RunResult {
    let file = session.join("session.jsonl");
    std::fs::write(&file, format!("{USAGE}\n")).unwrap();
    RunResult {
        exit_code: None,
        killed_reason: Some("cap".to_owned()),
        tokens_new: 30_000,
        tokens_worked: 30_000,
        calls: 3,
        session_file: Some(file.to_string_lossy().into_owned()),
        duration_s: 1.0,
        stdout_tail: "stopped".to_owned(),
        usage_delta: None,
    }
}

fn one_finding() -> String {
    serde_json::json!([{
        "fingerprint": "alpha:README.md:seed:1",
        "type": "bug",
        "file": "README.md",
        "line": 1,
        "bug_class": "boundary",
        "severity": "high",
        "confidence": 0.9,
        "summary": "off-by-one in the seed",
        "detail": "found across a suspension",
        "evidence_plan": "failing test first"
    }])
    .to_string()
}

/// A cold hunt that is suspended, the default branch then moving and
/// being fetched into the clone (another job's sync), and the resume that
/// finishes the chain. Returns the pinned commit, the commit origin moved
/// to, and the two runs.
async fn suspend_then_resume_a_hunt(f: &Fixture) -> (String, String, Seen, Seen, i64) {
    let pinned = git(&f.clone, &["rev-parse", "origin/main"])
        .trim()
        .to_owned();
    let row = f.store.get_repo_by_id(1).await.unwrap().unwrap();

    let cold = StagedBackend::new(|ws, _| suspended_at_cap(&ws.session));
    let first = run_hunt(
        &support::scope(&f.store),
        f.store.test_lane(),
        &f.cfg,
        Attempt::Cold(&row),
        &cold,
    )
    .await
    .unwrap();
    assert_eq!(first.state, Some(JobState::Suspended), "{first:?}");
    let origin_id = first.job_id.unwrap();

    let moved = advance_origin(&f.dir, &f.repo.origin);
    git(&f.clone, &["fetch", "origin"]);
    // Any fetch from here on fails, so the resume succeeding is proof it
    // fetched nothing.
    git(
        &f.clone,
        &[
            "config",
            "url./nonexistent/origin.git.insteadOf",
            &support::local_origin(&f.clone),
        ],
    );

    let plan = match pick_next(&support::scope(&f.store), &f.cfg, None)
        .await
        .unwrap()
    {
        Some(Candidate::Resume { plan, .. }) => *plan,
        other => panic!("expected the suspended hunt to be resumed, got {other:?}"),
    };
    let out = f
        .cfg
        .work_root
        .join("out")
        .join(format!("job{origin_id}.findings.json"));
    let warm = StagedBackend::new(move |_ws, resume_from| {
        std::fs::write(&out, one_finding()).unwrap();
        let file = resume_from.expect("a resume names its transcript");
        let mut text = std::fs::read_to_string(file).unwrap();
        text.push_str(USAGE);
        text.push('\n');
        std::fs::write(file, text).unwrap();
        RunResult {
            exit_code: Some(0),
            killed_reason: None,
            tokens_new: 1_600,
            tokens_worked: 1_600,
            calls: 1,
            session_file: Some(file.to_string_lossy().into_owned()),
            duration_s: 1.0,
            stdout_tail: String::new(),
            usage_delta: None,
        }
    });
    let second = run_hunt(
        &support::scope(&f.store),
        f.store.test_lane(),
        &f.cfg,
        Attempt::Resume(&Resumed::load(&f.store, &plan).await.unwrap()),
        &warm,
    )
    .await
    .unwrap();
    assert_eq!(second.state, Some(JobState::Done), "{second:?}");
    (pinned, moved, cold.only_run(), warm.only_run(), origin_id)
}

// -- invariant 1: a resume reuses its chain's workspace untouched ------------

/// A resumed attempt runs in the same tree and session directory as the
/// attempt it continues, at the same commit, and nothing is fetched or
/// checked out for it — even after the default branch moved and was
/// fetched into the clone in between.
#[tokio::test]
async fn a_resume_runs_in_its_origins_tree_and_session_untouched() {
    let f = fixture("ws-resume", "main").await;

    let (pinned, moved, cold, warm, origin_id) = suspend_then_resume_a_hunt(&f).await;

    let root = f.cfg.work_root.join("jobs").join(origin_id.to_string());
    assert_eq!(cold.tree, root.join("tree"));
    assert_eq!(cold.session, root.join("session"));
    assert_eq!(warm.tree, cold.tree, "the resume runs in its origin's tree");
    assert_eq!(warm.session, cold.session, "and continues its session dir");
    assert_eq!(
        warm.resume_from,
        Some(root.join("session").join("session.jsonl"))
    );
    assert_ne!(pinned, moved);
    assert_eq!(cold.head, pinned);
    assert_eq!(
        warm.head, pinned,
        "the tree must not move under a suspended chain"
    );
}

/// A resumed attempt sees upstream as the clone has it now: the default
/// branch fetched into the clone while the chain waited is its tree's
/// `origin/main` (a worker rebasing onto it rebases onto the tip), while
/// its `HEAD` stays where the chain left it.
#[tokio::test]
async fn a_resume_sees_the_default_branch_as_the_clone_has_it_now() {
    let f = fixture("ws-resume-refresh", "main").await;

    let (pinned, moved, cold, warm, _) = suspend_then_resume_a_hunt(&f).await;

    assert_eq!(cold.origin, pinned);
    assert_eq!(
        warm.origin, moved,
        "the resumed tree's origin/main is the new tip"
    );
    assert_eq!(warm.head, pinned);
}

// -- invariant 3: the hunt watermark is the pinned commit --------------------

/// A chain that finishes after the default branch moved marks as hunted
/// exactly the commit it was pinned at. Recording the clone's tip instead
/// would mark the commits fetched in between as reviewed when they were
/// never in the diff range.
#[tokio::test]
async fn the_hunt_watermark_is_the_pinned_commit_after_the_branch_moved() {
    let f = fixture("ws-watermark", "main").await;

    let (pinned, moved, _, _, _) = suspend_then_resume_a_hunt(&f).await;

    let after = f.store.get_repo_by_id(1).await.unwrap().unwrap();
    assert_ne!(after.last_hunt_sha.as_deref(), Some(moved.as_str()));
    assert_eq!(after.last_hunt_sha.as_deref(), Some(pinned.as_str()));
}

// -- invariant 2: only a finished chain loses its tree -----------------------

/// A chain workspace made from the clone, for job `id`.
async fn made_workspace(f: &Fixture, id: i64, state: &str, finished_at: i64) -> Workspace {
    sqlx::query(
        "INSERT INTO jobs (id, kind, repo_id, state, started_at, finished_at) \
         VALUES (?1, 'hunt', 1, ?2, 1000, ?3)",
    )
    .bind(id)
    .bind(state)
    .bind(finished_at)
    .execute(&f.pool)
    .await
    .unwrap();
    let ws = Workspace::for_chain(&f.cfg.work_root, &f.clone, id);
    create(
        f,
        &f.cfg.work_root,
        id,
        TreeSpec::Detached {
            at: "origin/main".to_owned(),
        },
    )
    .await
    .expect("create the workspace");
    std::fs::write(ws.session.join("session.jsonl"), format!("{USAGE}\n")).unwrap();
    ws
}

/// The sweep keeps a checkpoint's tree, releases a terminal chain's tree
/// with every session's omp agent directory (the chain's own and a review
/// round's a dead daemon left, each as itself: a link there is removed,
/// not followed, and one its worker closed goes too) but keeps its
/// transcript, and removes the whole workspace once the chain finished
/// more than the retention period ago.
#[tokio::test]
async fn the_sweep_releases_only_finished_chains_and_ages_out_their_sessions() {
    let f = fixture("ws-sweep", "main").await;
    let now = hunter::util::now_ms();
    let ws = made_workspace(&f, 10, "suspended", now - 1_000).await;
    support::point_repo_checkpoint(&f.pool, 1, "hunt", Some(10)).await;

    workspace::sweep(&support::admin(&f.store), &f.cfg.work_root, now, None)
        .await
        .unwrap();
    assert!(ws.tree.is_dir(), "a checkpoint's tree is its resume");
    assert!(
        !git(&f.clone, &["for-each-ref", "refs/hunter/chains/10"]).is_empty(),
        "and keeps its commit pinned in the clone"
    );

    // The work item lets go of it: given up, superseded, or the repo's
    // work started over. The row stays `suspended`, as it ended.
    support::point_repo_checkpoint(&f.pool, 1, "hunt", None).await;
    let outside = support::TempDir::new("ws-sweep-outside");
    std::fs::write(outside.join("keep"), "the operator's\n").unwrap();
    for agent in ["agent-session", "agent-review-10-1"] {
        std::fs::create_dir_all(ws.root.join(agent)).unwrap();
        std::fs::write(ws.root.join(agent).join("models.db"), "omp's").unwrap();
    }
    std::os::unix::fs::symlink(outside.path(), ws.root.join("agent-review-10-2")).unwrap();
    {
        use std::os::unix::fs::PermissionsExt as _;
        let closed = std::fs::Permissions::from_mode(0o000);
        std::fs::set_permissions(ws.root.join("agent-review-10-1"), closed).unwrap();
    }
    let report = workspace::sweep(&support::admin(&f.store), &f.cfg.work_root, now, None)
        .await
        .unwrap();
    assert_eq!(report.trees_released, 1);
    assert!(!ws.tree.exists(), "a finished chain's tree is released");
    for agent in ["agent-session", "agent-review-10-1", "agent-review-10-2"] {
        assert!(
            std::fs::symlink_metadata(ws.root.join(agent)).is_err(),
            "{agent} outlived the chain"
        );
    }
    assert_eq!(
        std::fs::read_to_string(outside.join("keep")).unwrap(),
        "the operator's\n",
        "the link was not followed"
    );
    assert!(
        git(&f.clone, &["for-each-ref", "refs/hunter/chains/10"]).is_empty(),
        "and its refs in the clone go with it"
    );
    assert!(
        ws.session.join("session.jsonl").is_file(),
        "the transcript outlives the tree"
    );

    workspace::sweep(
        &support::admin(&f.store),
        &f.cfg.work_root,
        now + SESSION_RETENTION_MS - 10_000,
        None,
    )
    .await
    .unwrap();
    assert!(ws.root.is_dir(), "inside retention the workspace stays");
    let report = workspace::sweep(
        &support::admin(&f.store),
        &f.cfg.work_root,
        now + SESSION_RETENTION_MS,
        None,
    )
    .await
    .unwrap();
    assert_eq!(report.workspaces_removed, 1);
    assert!(!ws.root.exists(), "past retention the workspace goes");
    assert!(
        f.clone.join(".git").is_dir(),
        "the clone itself is never touched"
    );
}

/// A tree is the worker's, which may leave a directory nobody may enter:
/// releasing it removes it all the same, with no git run in it.
#[tokio::test]
async fn the_sweep_releases_a_tree_its_worker_locked_up() {
    use std::os::unix::fs::PermissionsExt as _;
    let f = fixture("ws-locked-up", "main").await;
    let now = hunter::util::now_ms();
    let ws = made_workspace(&f, 10, "done", now - 1_000).await;
    let locked = ws.tree.join("locked/deeper");
    std::fs::create_dir_all(&locked).unwrap();
    std::fs::write(locked.join("file"), "x\n").unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
    std::fs::set_permissions(
        ws.tree.join("locked"),
        std::fs::Permissions::from_mode(0o000),
    )
    .unwrap();

    let report = workspace::sweep(&support::admin(&f.store), &f.cfg.work_root, now, None)
        .await
        .unwrap();

    assert_eq!(report.trees_released, 1);
    assert!(!ws.tree.exists(), "the locked-up tree is gone");
}

/// The refs of a chain whose tree is gone (a daemon that died between
/// removing a tree and its refs) go with the sweep's next pass over the
/// clone; those of a chain whose tree is there stay.
#[tokio::test]
async fn the_sweep_drops_the_refs_of_a_chain_whose_tree_is_gone() {
    let f = fixture("ws-orphan-refs", "main").await;
    let now = hunter::util::now_ms();
    let kept = made_workspace(&f, 10, "suspended", now - 1_000).await;
    support::point_repo_checkpoint(&f.pool, 1, "hunt", Some(10)).await;
    let head = git(&f.clone, &["rev-parse", "origin/main"]);
    git(
        &f.clone,
        &["update-ref", "refs/hunter/chains/99/pinned", head.trim()],
    );

    workspace::sweep(&support::admin(&f.store), &f.cfg.work_root, now, None)
        .await
        .unwrap();

    assert_eq!(
        git(&f.clone, &["for-each-ref", "refs/hunter/chains/99"]),
        ""
    );
    assert!(kept.tree.is_dir());
    assert_ne!(
        git(&f.clone, &["for-each-ref", "refs/hunter/chains/10"]),
        ""
    );
}

/// A link of the chain rooted at `made_workspace`'s job: a row that
/// continues `resumed_from` and owns no workspace of its own.
async fn resumed_link(
    f: &Fixture,
    id: i64,
    resumed_from: i64,
    state: &str,
    finished_at: Option<i64>,
) {
    sqlx::query(
        "INSERT INTO jobs (id, kind, repo_id, state, started_at, finished_at, resumed_from) \
         VALUES (?1, 'hunt', 1, ?2, 1000, ?3, ?4)",
    )
    .bind(id)
    .bind(state)
    .bind(finished_at)
    .bind(resumed_from)
    .execute(&f.pool)
    .await
    .unwrap();
}

/// A resume never changes the attempt it continues: that row stays
/// `suspended` for good, superseded by its successor. So once the
/// successor finishes, the chain is finished, and its tree is released
/// by the executor that recorded the outcome.
#[tokio::test]
async fn a_resumed_chain_that_finished_releases_its_tree() {
    let f = fixture("ws-resumed-done", "main").await;

    let (_, _, cold, _, origin_id) = suspend_then_resume_a_hunt(&f).await;

    let (origin_state, _, _) = job_state(&f.pool, origin_id).await;
    assert_eq!(
        origin_state, "suspended",
        "the resumed attempt is untouched"
    );
    let status = f.store.chain_status(origin_id).await.unwrap();
    assert_eq!((status.attempts, status.live), (2, 0), "{status:?}");
    assert!(
        !cold.tree.exists(),
        "a finished resumed chain's tree is released"
    );
    assert!(
        !git(&f.clone, &["worktree", "list", "--porcelain"])
            .contains(cold.tree.to_string_lossy().as_ref()),
        "and unregistered from the clone"
    );
    assert!(
        cold.session.join("session.jsonl").is_file(),
        "the transcript outlives the tree"
    );
}

/// The sweep reads a multi-attempt chain as a whole: kept while its newest
/// attempt runs, released once that attempt finished, and aged out by the
/// newest attempt's finish, not the origin's.
#[tokio::test]
async fn the_sweep_ages_a_resumed_chain_by_its_newest_attempt() {
    let f = fixture("ws-sweep-resumed", "main").await;
    let now = hunter::util::now_ms();
    let origin_finished = now - SESSION_RETENTION_MS - 60_000;
    let ws = made_workspace(&f, 10, "suspended", origin_finished).await;
    resumed_link(&f, 11, 10, "running", None).await;

    let report = workspace::sweep(&support::admin(&f.store), &f.cfg.work_root, now, None)
        .await
        .unwrap();
    assert_eq!(report.trees_released, 0);
    assert!(ws.tree.is_dir(), "a chain whose resume runs keeps its tree");

    sqlx::query("UPDATE jobs SET state = 'done', finished_at = ?1 WHERE id = 11")
        .bind(now)
        .execute(&f.pool)
        .await
        .unwrap();
    let status = f.store.chain_status(10).await.unwrap();
    assert_eq!(status.live, 0, "{status:?}");
    assert_eq!(
        status.last_finished_at,
        Some(now),
        "the newest attempt's finish"
    );

    let report = workspace::sweep(&support::admin(&f.store), &f.cfg.work_root, now, None)
        .await
        .unwrap();
    assert_eq!(report.trees_released, 1);
    assert!(
        !ws.tree.exists(),
        "a finished resumed chain's tree is released"
    );
    assert!(
        ws.root.is_dir(),
        "the origin's old finish does not age out a chain that just ended"
    );

    let report = workspace::sweep(
        &support::admin(&f.store),
        &f.cfg.work_root,
        now + SESSION_RETENTION_MS + 1,
        None,
    )
    .await
    .unwrap();
    assert_eq!(report.workspaces_removed, 1);
    assert!(!ws.root.exists(), "past retention the workspace goes");
}

/// A resume never rewrites the link it continues, so every link of a
/// chain given up after several attempts reads `suspended`. Only the
/// pointer says whether one is still a checkpoint: once the give-up drops
/// it, the chain is over, and its tree is released.
#[tokio::test]
async fn a_chain_given_up_after_several_attempts_releases_its_tree() {
    let f = fixture("ws-giveup", "main").await;
    let now = hunter::util::now_ms();
    let ws = made_workspace(&f, 10, "suspended", now - 4_000).await;
    resumed_link(&f, 11, 10, "suspended", Some(now - 3_000)).await;
    resumed_link(&f, 12, 11, "suspended", Some(now - 2_000)).await;
    resumed_link(&f, 13, 12, "suspended", Some(now - 1_000)).await;
    support::point_repo_checkpoint(&f.pool, 1, "hunt", Some(13)).await;

    let report = workspace::sweep(&support::admin(&f.store), &f.cfg.work_root, now, None)
        .await
        .unwrap();
    assert_eq!(report.trees_released, 0);
    assert!(ws.tree.is_dir(), "the newest suspension is still resumable");

    support::point_repo_checkpoint(&f.pool, 1, "hunt", None).await;
    let status = f.store.chain_status(10).await.unwrap();
    assert_eq!((status.attempts, status.live), (4, 0), "{status:?}");
    assert!(
        workspace::release_if_idle(
            &f.store,
            &permit(&f).await,
            &f.cfg.work_root,
            &chain(&f, 10).await
        )
        .await
        .unwrap(),
        "a given-up chain is released"
    );
    assert!(!ws.tree.exists());
}

/// A daemon killed during `git worktree add` leaves the registration
/// locked (`initializing`) with its directory gone. Plain prune skips a
/// locked worktree, so the sweep must unlock it first -- but only one
/// whose directory is really gone: a locked tree that exists is kept.
#[tokio::test]
async fn the_sweep_prunes_a_locked_registration_whose_tree_is_gone() {
    let f = fixture("ws-locked-stale", "main").await;
    let gone = f.cfg.work_root.join("jobs").join("41").join("tree");
    let kept = f.dir.join("kept-tree");
    for (path, branch) in [(&gone, "stale-branch"), (&kept, "kept-branch")] {
        let p = path.to_string_lossy();
        git(
            &f.clone,
            &["worktree", "add", "-b", branch, &p, "origin/main"],
        );
        git(
            &f.clone,
            &["worktree", "lock", "--reason", "initializing", &p],
        );
    }
    std::fs::remove_dir_all(gone.parent().unwrap()).unwrap();

    workspace::sweep(
        &support::admin(&f.store),
        &f.cfg.work_root,
        hunter::util::now_ms(),
        None,
    )
    .await
    .unwrap();

    let listed = git(&f.clone, &["worktree", "list", "--porcelain"]);
    assert!(
        !listed.contains(gone.to_string_lossy().as_ref()),
        "the stale registration is pruned: {listed}"
    );
    git(&f.clone, &["branch", "-D", "stale-branch"]);
    let kept_record = listed
        .split("\n\n")
        .find(|r| r.contains(kept.to_string_lossy().as_ref()))
        .unwrap_or_else(|| panic!("a tree that still exists stays registered: {listed}"));
    assert!(
        kept_record.contains("locked initializing"),
        "and keeps its lock: {kept_record}"
    );
}

/// A runner still uses its tree after its job is recorded: it reads the
/// worker's outputs, and an engage hands the tree to its harvest before
/// the harvest has a row. The job table then says the chain is finished,
/// so only the runner's lease keeps the sweep off the tree.
#[tokio::test]
async fn the_sweep_keeps_a_finished_chains_tree_while_a_runner_leases_it() {
    let f = fixture("ws-leased", "main").await;
    let now = hunter::util::now_ms();
    let ws = made_workspace(&f, 10, "done", now - 1_000).await;
    let lease = OpenWorkspace::lease(
        &permit(&f).await,
        &f.cfg.work_root,
        &chain(&f, ws.origin_id).await,
    )
    .unwrap();

    let report = workspace::sweep(&support::admin(&f.store), &f.cfg.work_root, now, None)
        .await
        .unwrap();
    assert_eq!(report.trees_released, 0);
    assert!(ws.tree.is_dir(), "a leased tree is kept");

    drop(lease);
    let report = workspace::sweep(&support::admin(&f.store), &f.cfg.work_root, now, None)
        .await
        .unwrap();
    assert_eq!(report.trees_released, 1, "and released once the lease ends");
    assert!(!ws.tree.exists());
}

/// A release made on another chain's behalf -- a fresh job releasing the
/// trees of the chains it superseded -- holds no lease of its own, so any
/// lease on the tree keeps it: a runner still reading its outputs.
#[tokio::test]
async fn a_release_with_no_lease_of_its_own_keeps_a_leased_tree() {
    let f = fixture("ws-release-leased", "main").await;
    let ws = made_workspace(&f, 10, "done", hunter::util::now_ms() - 1_000).await;
    let permit = permit(&f).await;
    let chain = chain(&f, ws.origin_id).await;
    let lease = OpenWorkspace::lease(&permit, &f.cfg.work_root, &chain).unwrap();

    let released = workspace::release_if_idle(&f.store, &permit, &f.cfg.work_root, &chain)
        .await
        .unwrap();
    assert!(!released && ws.tree.is_dir(), "a leased tree is kept");

    drop(lease);
    let released = workspace::release_if_idle(&f.store, &permit, &f.cfg.work_root, &chain)
        .await
        .unwrap();
    assert!(released && !ws.tree.exists(), "and released once unleased");
}

/// What a release that already ran leaves of chain `id`: its transcript,
/// and no tree, registration or branch in the clone.
async fn released_workspace(f: &Fixture, id: i64, finished_at: i64) -> Workspace {
    sqlx::query(
        "INSERT INTO jobs (id, kind, repo_id, state, started_at, finished_at) \
         VALUES (?1, 'hunt', 1, 'done', 1000, ?2)",
    )
    .bind(id)
    .bind(finished_at)
    .execute(&f.pool)
    .await
    .unwrap();
    let ws = Workspace::for_chain(&f.cfg.work_root, &f.clone, id);
    std::fs::create_dir_all(&ws.session).unwrap();
    std::fs::write(ws.session.join("session.jsonl"), format!("{USAGE}\n")).unwrap();
    ws
}

/// Nearly every directory under `jobs/` is a finished chain whose tree
/// was released long ago, thousands of them on a daemon that has run a
/// while. The sweep runs no git for those: what it runs per clone stays
/// the same however many there are, while a chain that still has its
/// tree is released as before, its refs in the clone and all.
#[tokio::test]
async fn the_sweep_runs_no_git_for_a_chain_whose_tree_is_gone() {
    let f = fixture("ws-sweep-treeless", "main").await;
    let now = hunter::util::now_ms();
    let ws = made_workspace(&f, 10, "done", now - 1_000).await;
    let mut recent = Vec::new();
    let mut old = Vec::new();
    for id in 100..120 {
        recent.push(released_workspace(&f, id, now - 1_000).await);
        old.push(released_workspace(&f, id + 100, now - SESSION_RETENTION_MS - 60_000).await);
    }
    let real = support::real_git();
    let bins = FakeBins::acquire("ws-sweep-treeless");
    bins.script("git", &format!("exec '{real}' \"$@\""));

    let report = workspace::sweep(&support::admin(&f.store), &f.cfg.work_root, now, None)
        .await
        .unwrap();
    let calls = bins.calls_to("git");
    drop(bins);

    assert!(
        calls.len() < recent.len(),
        "git runs per clone, not per tree-less chain: {} calls {calls:?}",
        calls.len()
    );
    for treeless in recent.iter().chain(&old) {
        let name = format!("refs/hunter/chains/{}", treeless.origin_id);
        let root = treeless.root.to_string_lossy();
        assert!(
            !calls
                .iter()
                .flatten()
                .any(|a| *a == name || a.contains(root.as_ref())),
            "no git names tree-less chain {}: {calls:?}",
            treeless.origin_id
        );
    }
    assert!(
        recent.iter().all(|w| w.session.is_dir()),
        "inside retention a tree-less workspace stays"
    );
    assert!(
        old.iter().all(|w| !w.root.exists()),
        "past retention it goes"
    );
    assert_eq!(report.workspaces_removed, old.len());

    assert_eq!(report.trees_released, 1);
    assert!(!ws.tree.exists(), "the chain with a tree has it released");
    assert!(
        !git(&f.clone, &["worktree", "list", "--porcelain"])
            .contains(ws.tree.to_string_lossy().as_ref()),
        "and unregistered from the clone"
    );
    assert_eq!(
        git(&f.clone, &["for-each-ref", "refs/hunter/chains/10"]),
        "",
        "and its refs deleted"
    );
}

/// A tree removed by hand, or by a daemon killed between removing it and
/// its refs, leaves the chain's refs in the clone, and a chain of before
/// job repos maybe its private `hunter/tree-<origin>` branch. The sweep
/// deletes both once per clone, also when the chain's whole workspace has
/// aged out since, but never a live chain's.
#[tokio::test]
async fn the_sweep_deletes_the_refs_of_a_tree_gone_without_them() {
    let f = fixture("ws-sweep-stray-refs", "main").await;
    let now = hunter::util::now_ms();
    let done = made_workspace(&f, 30, "done", now - 1_000).await;
    let live = made_workspace(&f, 31, "suspended", now - 1_000).await;
    support::point_repo_checkpoint(&f.pool, 1, "hunt", Some(31)).await;
    let aged = made_workspace(&f, 32, "done", now - 1_000).await;
    for ws in [&done, &live, &aged] {
        git(
            &f.clone,
            &[
                "branch",
                &format!("hunter/tree-{}", ws.origin_id),
                "origin/main",
            ],
        );
        std::fs::remove_dir_all(&ws.tree).unwrap();
    }
    std::fs::remove_dir_all(&aged.root).unwrap();

    workspace::sweep(&support::admin(&f.store), &f.cfg.work_root, now, None)
        .await
        .unwrap();

    let left = git(
        &f.clone,
        &[
            "for-each-ref",
            "--format=%(refname)",
            "refs/hunter/",
            "refs/heads/hunter/",
        ],
    );
    for gone in [&done, &aged] {
        let id = gone.origin_id;
        assert!(
            !left.contains(&format!("refs/hunter/chains/{id}/"))
                && !left.contains(&format!("hunter/tree-{id}")),
            "a finished chain's stray refs go: {left}"
        );
    }
    assert!(
        left.contains("refs/hunter/chains/31/pinned") && left.contains("hunter/tree-31"),
        "a live chain's are kept: {left}"
    );
}

/// Retention is a strict bound: a tree-less workspace whose chain
/// finished exactly [`SESSION_RETENTION_MS`] ago is still inside it, and
/// one a millisecond older is past it.
#[tokio::test]
async fn the_sweep_keeps_a_workspace_exactly_at_the_retention_bound() {
    let f = fixture("ws-sweep-bound", "main").await;
    let now = hunter::util::now_ms();
    let at_bound = released_workspace(&f, 50, now - SESSION_RETENTION_MS).await;
    let past = released_workspace(&f, 51, now - SESSION_RETENTION_MS - 1).await;

    let report = workspace::sweep(&support::admin(&f.store), &f.cfg.work_root, now, None)
        .await
        .unwrap();

    assert!(
        at_bound.session.is_dir(),
        "at the bound the workspace stays"
    );
    assert!(!past.root.exists(), "a millisecond past it, it goes");
    assert_eq!(report.workspaces_removed, 1);
}

/// A tree-less workspace inside retention has nothing to change in its
/// clone, so the sweep passes it without waiting for the clone's permit:
/// a runner holding the clone for minutes (a fetch, a `worktree add`)
/// does not hold up the rest of the sweep behind it. Here the rest is
/// step (c), which removes an aged-out legacy session directory before
/// step (d) waits for the clone.
#[tokio::test]
async fn the_sweep_passes_a_tree_less_workspace_without_waiting_for_its_clone() {
    let f = fixture("ws-sweep-treeless-busy", "main").await;
    let now = hunter::util::now_ms();
    let kept = released_workspace(&f, 60, now - 1_000).await;
    let legacy = f.cfg.work_root.join("sessions").join("old-run");
    std::fs::create_dir_all(&legacy).unwrap();
    age_dir(&legacy, SESSION_RETENTION_MS + 86_400_000);

    let held = permit(&f).await;
    let sweep = tokio::spawn({
        let (store, root) = (f.store.clone(), f.cfg.work_root.clone());
        async move { workspace::sweep(&support::admin(&store), &root, now, None).await }
    });
    support::until_waiting(&f.store, 1, 1).await;
    assert!(
        !legacy.exists(),
        "the sweep got past step (a) without the busy clone"
    );

    drop(held);
    sweep.await.unwrap().unwrap();
    assert!(kept.session.is_dir(), "and left the workspace as it was");
}

/// A chain's `/tmp` goes with its tree: a run cut short by a dead daemon
/// left something there, and releasing the tree clears it, a locked
/// directory included.
#[tokio::test]
async fn releasing_a_tree_clears_its_chains_tmp() {
    use std::os::unix::fs::PermissionsExt as _;
    let f = fixture("ws-release-tmp", "main").await;
    let ws = made_workspace(&f, 10, "done", hunter::util::now_ms() - 1_000).await;
    let tmp = hunter::sandbox::scratch_dir(&ws.root);
    std::fs::create_dir_all(tmp.join("locked")).unwrap();
    std::fs::write(tmp.join("left"), "x").unwrap();
    std::fs::set_permissions(tmp.join("locked"), std::fs::Permissions::from_mode(0o000)).unwrap();
    let permit = permit(&f).await;
    let chain = chain(&f, ws.origin_id).await;

    let released = workspace::release_if_idle(&f.store, &permit, &f.cfg.work_root, &chain)
        .await
        .unwrap();

    assert!(released);
    assert!(!tmp.exists(), "{} survived the release", tmp.display());
}

// -- build caches: everything in a clone git does not track ------------------

/// [`fixture`] with the work root whose `repos/repo-1` its clone is, so the
/// clone is the daemon's own.
async fn own_clone_fixture(label: &str) -> Fixture {
    let mut f = fixture(label, "main").await;
    f.cfg.work_root = f.dir.path().to_owned();
    f
}

/// Build output in `clone`: an ignored `target/` binary and an untracked
/// file no ignore rule names.
fn add_build_caches(clone: &Path) -> [PathBuf; 2] {
    std::fs::create_dir_all(clone.join(".git/info")).unwrap();
    std::fs::write(clone.join(".git/info/exclude"), "target/\n").unwrap();
    let ignored = clone.join("target/debug/app");
    std::fs::create_dir_all(ignored.parent().unwrap()).unwrap();
    std::fs::write(&ignored, vec![7u8; 64 << 10]).unwrap();
    let untracked = clone.join("scratch.log");
    std::fs::write(&untracked, "notes\n").unwrap();
    [ignored, untracked]
}

async fn sweep_with_cap(f: &Fixture, cap_bytes: u64) -> workspace::SweepReport {
    let (_running, shutdown) = tokio::sync::watch::channel(false);
    workspace::sweep(
        &support::admin(&f.store),
        &f.cfg.work_root,
        hunter::util::now_ms(),
        Some(workspace::CacheCap {
            bytes: cap_bytes,
            shutdown: &shutdown,
        }),
    )
    .await
    .unwrap()
}

/// Over the cap, everything git does not track in the clone goes, ignored
/// or not; what it tracks stays.
#[tokio::test]
async fn the_sweep_clears_a_clones_build_caches_over_the_cap() {
    let f = own_clone_fixture("ws-cache-over").await;
    let caches = add_build_caches(&f.clone);

    let report = sweep_with_cap(&f, 1).await;
    assert_eq!(report.caches_cleared, 1);
    assert!(
        report.cache_bytes_cleared >= 64 << 10,
        "counts what the caches took: {report:?}"
    );
    for cache in &caches {
        assert!(!cache.exists(), "{} is cleared", cache.display());
    }
    assert!(!f.clone.join("target").exists());
    assert_eq!(
        std::fs::read_to_string(f.clone.join("README.md")).unwrap(),
        "seed\n",
        "a tracked file is kept"
    );
}

/// What a worker left in the build cache deeper than a path can name, and
/// closed, does not keep the sweep from clearing the caches over the cap:
/// `git clean` alone gives up on it, every time.
#[tokio::test]
async fn the_sweep_clears_a_build_cache_git_cannot_clean() {
    use std::os::unix::fs::PermissionsExt as _;
    let f = own_clone_fixture("ws-cache-deep").await;
    add_build_caches(&f.clone);
    let deep = f.clone.join("target/deep");
    std::fs::create_dir_all(&deep).unwrap();
    let nested = std::process::Command::new("perl")
        .args(["-e", "for (1..5000) { mkdir 'd' or die; chdir 'd' or die }"])
        .current_dir(&deep)
        .status()
        .unwrap();
    assert!(nested.success());
    std::fs::set_permissions(&deep, std::fs::Permissions::from_mode(0o000)).unwrap();

    let report = sweep_with_cap(&f, 1).await;

    assert_eq!(report.caches_cleared, 1, "{report:?}");
    assert!(!f.clone.join("target").exists());
}

/// Within the cap, the caches stay warm.
#[tokio::test]
async fn the_sweep_keeps_a_clones_build_caches_within_the_cap() {
    let f = own_clone_fixture("ws-cache-under").await;
    let caches = add_build_caches(&f.clone);

    let report = sweep_with_cap(&f, 1 << 30).await;
    assert_eq!(report.caches_cleared, 0);
    for cache in &caches {
        assert!(cache.exists(), "{} is kept", cache.display());
    }
}

/// The repo's sandbox home layer counts toward the cap with the clone's
/// untracked files: neither alone is over it here, both together are, and
/// then both go -- the layer with the `work/work` directory overlayfs
/// leaves mode 000.
#[tokio::test]
async fn the_sweep_counts_and_clears_the_repos_home_layer_with_its_caches() {
    use std::os::unix::fs::PermissionsExt as _;
    let f = own_clone_fixture("ws-cache-layer").await;
    let caches = add_build_caches(&f.clone);
    let layer = hunter::sandbox::home_layer(&f.cfg.work_root, 1);
    let blob = layer.join("home/.cache/blob");
    std::fs::create_dir_all(blob.parent().unwrap()).unwrap();
    std::fs::write(&blob, vec![7u8; 256 << 10]).unwrap();
    let work = layer.join("overlays/.rustup/work/work");
    std::fs::create_dir_all(&work).unwrap();
    std::fs::set_permissions(&work, std::fs::Permissions::from_mode(0o000)).unwrap();

    let report = sweep_with_cap(&f, 400 << 10).await;
    assert_eq!(report.caches_cleared, 0, "within the cap together");
    assert!(blob.exists());

    let report = sweep_with_cap(&f, 300 << 10).await;
    assert_eq!(report.caches_cleared, 1, "the layer counted: {report:?}");
    assert!(
        report.cache_bytes_cleared >= 320 << 10,
        "both counted: {report:?}"
    );
    assert!(!layer.exists(), "the layer is gone");
    assert!(caches.iter().all(|c| !c.exists()));
}

/// Cargo hard-links each binary from `deps/` into the profile directory:
/// the file takes its blocks once, so it counts once against the cap.
#[tokio::test]
async fn the_sweep_counts_a_hard_linked_file_once() {
    let f = own_clone_fixture("ws-cache-linked").await;
    std::fs::create_dir_all(f.clone.join(".git/info")).unwrap();
    std::fs::write(f.clone.join(".git/info/exclude"), "target/\n").unwrap();
    let deps = f.clone.join("target/debug/deps/app-0123");
    std::fs::create_dir_all(deps.parent().unwrap()).unwrap();
    std::fs::write(&deps, vec![7u8; 256 << 10]).unwrap();
    let linked = f.clone.join("target/debug/app");
    std::fs::hard_link(&deps, &linked).unwrap();

    let report = sweep_with_cap(&f, 384 << 10).await;
    assert_eq!(report.caches_cleared, 0, "256 KiB, not twice that");
    assert!(linked.exists());

    let report = sweep_with_cap(&f, 128 << 10).await;
    assert_eq!(report.caches_cleared, 1);
    assert!(
        (256 << 10..384 << 10).contains(&report.cache_bytes_cleared),
        "the file counted once: {report:?}"
    );
    assert!(!deps.exists() && !linked.exists());
}

/// A legacy `NOTES.md` the notes migration could not move out is the
/// operator's only copy: never cleared, and not cache that counts toward
/// the cap. A `NOTES.md` deeper in the tree is ordinary untracked output.
#[tokio::test]
async fn the_sweep_keeps_a_legacy_notes_file_in_the_clone() {
    let f = own_clone_fixture("ws-cache-notes").await;
    let notes = f.clone.join("NOTES.md");
    std::fs::write(&notes, vec![b'n'; 64 << 10]).unwrap();

    let report = sweep_with_cap(&f, 1).await;
    assert_eq!(
        report.caches_cleared, 0,
        "the notes alone are not over the cap"
    );
    assert!(notes.exists());

    let caches = add_build_caches(&f.clone);
    let nested = f.clone.join("target/NOTES.md");
    std::fs::write(&nested, "build output\n").unwrap();
    let report = sweep_with_cap(&f, 1).await;
    assert_eq!(report.caches_cleared, 1);
    for cache in caches.iter().chain([&nested]) {
        assert!(!cache.exists(), "{} is cleared", cache.display());
    }
    assert_eq!(
        std::fs::read(&notes).unwrap(),
        vec![b'n'; 64 << 10],
        "the legacy notes are kept"
    );
}

/// A runner leasing a tree of the repo may be building into the clone's
/// caches, so they stay over the cap until no chain of the repo holds one.
/// The job row is finished, so only the lease keeps them.
#[tokio::test]
async fn the_sweep_keeps_build_caches_while_a_chain_of_the_repo_holds_a_lease() {
    let f = own_clone_fixture("ws-cache-leased").await;
    sqlx::query(
        "INSERT INTO jobs (id, kind, repo_id, state, started_at, finished_at) \
         VALUES (10, 'fix', 1, 'done', 1000, 2000)",
    )
    .execute(&f.pool)
    .await
    .unwrap();
    let lease = permit(&f).await.lease(&chain(&f, 10).await).unwrap();
    let caches = add_build_caches(&f.clone);

    let report = sweep_with_cap(&f, 1).await;
    assert_eq!(report.caches_cleared, 0);
    for cache in &caches {
        assert!(cache.exists(), "{} is kept while leased", cache.display());
    }

    drop(lease);
    let report = sweep_with_cap(&f, 1).await;
    assert_eq!(report.caches_cleared, 1, "and cleared once the lease ends");
    assert!(caches.iter().all(|c| !c.exists()));
}

/// A repo row naming a checkout elsewhere (as an older database may name
/// the operator's own) is never looked at: startup quiets hunter's own
/// clone, the sweep caps hunter's own clone's caches, and the checkout
/// keeps its untracked files and is byte for byte as it was.
#[tokio::test]
async fn a_row_naming_a_checkout_elsewhere_is_never_looked_at_by_startup_or_the_sweep() {
    let f = fixture("ws-elsewhere", "main").await;
    let elsewhere = support::point_row_elsewhere(&f.dir.join("ws.db"), 1, &f.clone).await;
    let theirs = add_build_caches(&elsewhere);
    let own = add_build_caches(&f.clone);

    workspace::quiet_clones(f.store.test_lane()).await.unwrap();
    let report = sweep_with_cap(&f, 1).await;

    assert_eq!(report.caches_cleared, 1, "hunter's own clone is capped");
    assert!(own.iter().all(|c| !c.exists()));
    for cache in &theirs {
        assert!(cache.exists(), "{} is kept", cache.display());
    }
    assert_eq!(
        git(
            &f.clone,
            &["config", "--local", "--get", "maintenance.auto"]
        ),
        "false\n",
        "hunter's own clone is quieted"
    );
    support::assert_elsewhere_untouched(&elsewhere);
}

/// The daemon waits for the sweep duty's run before it stops, and each
/// clone's caches may take minutes to measure and clear: once a stop is
/// set, the run leaves the clones it has not reached. Here the stop comes
/// while the first clone's caches are measured, which goes on to clear
/// them; the second keeps its own.
#[tokio::test]
async fn a_stop_during_the_sweep_leaves_the_clones_it_has_not_reached() {
    let mut f = own_clone_fixture("ws-cache-stop").await;
    f.cfg.repo_cache_cap_bytes = 1;
    let second = f.dir.subdir("repos").join("repo-2");
    std::fs::create_dir_all(&second).unwrap();
    git(&second, &["init", "-q"]);
    sqlx::query(
        "INSERT INTO repos (id, name, url, path, forge, default_branch, enabled, added_at) \
         VALUES (2, 'beta', 'https://example.com/b.git', ?1, 'github', 'main', 1, 1000)",
    )
    .bind(second.to_string_lossy().to_string())
    .execute(&f.pool)
    .await
    .unwrap();
    let caches = [add_build_caches(&f.clone), add_build_caches(&second)];
    let real_git = support::real_git();
    let (measuring, release) = (f.dir.join("measuring"), f.dir.join("release"));
    let bins = FakeBins::acquire("ws-cache-stop");
    // Bounded, so a failing test's sweep does not wait on forever.
    bins.script(
        "git",
        &format!(
            "case \" $* \" in *' --others '*) touch '{}'; for _ in $(seq 1 900); do [ -f '{}' ] && break; sleep 0.05; done ;; esac\nexec '{}' \"$@\"",
            measuring.display(),
            release.display(),
            real_git
        ),
    );

    let (stop, shutdown) = tokio::sync::watch::channel(false);
    let (admin, notes_lock) = (support::admin(&f.store), tokio::sync::Mutex::new(()));
    let status = hunter::activity::AdminStatus::default();
    let duty = hunter::daemon::admin_duty(
        &admin,
        &f.cfg,
        &notes_lock,
        &status,
        hunter::types::AdminTask::Sweep,
        &shutdown,
    );
    let stopper = async {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !measuring.exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "the sweep never measured a clone's caches"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        stop.send_replace(true);
        std::fs::write(&release, "").unwrap();
    };
    tokio::join!(duty, stopper);

    // Per clone: whether its caches are all gone, or all kept.
    let cleared: Vec<Option<bool>> = caches
        .iter()
        .map(|clone| {
            let gone = clone.iter().filter(|cache| !cache.exists()).count();
            (gone == 0 || gone == clone.len()).then_some(gone > 0)
        })
        .collect();
    assert!(
        cleared == [Some(true), Some(false)] || cleared == [Some(false), Some(true)],
        "the clone in progress is cleared and the other keeps its caches: {cleared:?}"
    );
}

/// A Renovate scan interrupted before its repo was deleted leaves a scan
/// tree no listed repo's pass removes. The sweep removes it anyway, as a
/// tree whose clone only git can name.
#[tokio::test]
async fn the_sweep_removes_the_scan_tree_of_a_repo_no_longer_listed() {
    let f = fixture("ws-scan-orphan", "main").await;
    let orphan = f.cfg.work_root.join("scan").join("repo-99");
    std::fs::create_dir_all(orphan.join("half-written")).unwrap();

    workspace::sweep(
        &support::admin(&f.store),
        &f.cfg.work_root,
        hunter::util::now_ms(),
        None,
    )
    .await
    .unwrap();
    assert!(!orphan.exists(), "the leftover scan tree is removed");
}

/// The pack files in `clone`'s object store.
fn packs(clone: &Path) -> usize {
    std::fs::read_dir(clone.join(".git/objects/pack")).map_or(0, |dir| {
        dir.flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "pack"))
            .count()
    })
}

/// Make `clone`'s housekeeping due: a threshold of one, and thousands of
/// loose objects. Returns the clone's pack count before any runs.
///
/// Both thresholds: on git 2.56 (CI's and this machine's), `maintenance
/// run --auto` follows the `geometric` strategy by default, which ignores
/// `gc.auto` and repacks only past `maintenance.geometric-repack.auto`
/// (default 6700) loose objects; older git runs the gc task, which reads
/// `gc.auto`. Each ignores the other's key.
fn housekeeping_due(f: &Fixture) -> usize {
    git(&f.clone, &["config", "gc.auto", "1"]);
    git(
        &f.clone,
        &["config", "maintenance.geometric-repack.auto", "1"],
    );
    let loose = f.dir.subdir("loose");
    let paths: Vec<String> = (0..3000)
        .map(|i| {
            let p = loose.join(i.to_string());
            std::fs::write(&p, format!("loose {i}\n")).unwrap();
            p.to_string_lossy().into_owned()
        })
        .collect();
    let mut hashed = std::process::Command::new("git")
        .args([
            "-C",
            &f.clone.to_string_lossy(),
            "hash-object",
            "-w",
            "--stdin-paths",
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    std::io::Write::write_all(hashed.stdin.as_mut().unwrap(), paths.join("\n").as_bytes()).unwrap();
    drop(hashed.stdin.take());
    assert!(hashed.wait().unwrap().success());
    packs(&f.clone)
}

/// Git ends a fetch by starting its housekeeping detached: a repack that
/// outlives the fetch, and so the permit, and would run under the next
/// holder's `worktree add` or `branch -D`. The daemon's fetch runs it
/// inside the hold instead: when the fetch returns, the repack it was due
/// is done, and nothing goes on changing the clone after it.
#[tokio::test]
async fn a_fetch_finishes_the_clones_housekeeping_before_it_returns() {
    let f = fixture("ws-fetch-maintenance", "main").await;
    let before = housekeeping_due(&f);

    let (rc, out) = permit(&f)
        .await
        .blocking(|hold| workspace::fetch(hold, &[], 60, true))
        .await
        .unwrap();

    assert_eq!(rc, 0, "{out}");
    let at_return = packs(&f.clone);
    assert!(at_return > before, "the fetch's housekeeping never ran");
    // Detached, the repack is still writing when the fetch returns: its
    // last pack appears after that, under whoever holds the clone next.
    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    assert_eq!(
        packs(&f.clone),
        at_return,
        "the clone's housekeeping went on after the fetch returned"
    );
}

/// A worker's commit in its tree starts the same detached housekeeping in
/// the clone, and a fix or a resume starts its worker without fetching
/// first. So startup turns automatic maintenance off in every clone of
/// the daemon's own on disk, also in one no fetch has reached since: after
/// it, a commit in a tree leaves the clone as it found it.
#[tokio::test]
async fn after_startup_a_commit_in_a_tree_leaves_its_clone_alone() {
    let f = fixture("ws-quiet-clones", "main").await;
    let before = housekeeping_due(&f);
    let tree = f.cfg.work_root.join("jobs").join("77").join("tree");
    let t = tree.to_string_lossy().into_owned();
    git(
        &f.clone,
        &["worktree", "add", "--detach", &t, "origin/main"],
    );

    // The fixture's clone is `<dir>/repos/repo-1`: the daemon's own clone
    // for a work root of `<dir>`.
    workspace::quiet_clones(f.store.test_lane()).await.unwrap();
    git(
        &tree,
        &[
            "-c",
            "user.name=worker",
            "-c",
            "user.email=worker@example.invalid",
            "commit",
            "--allow-empty",
            "-m",
            "work",
        ],
    );

    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    assert_eq!(
        packs(&f.clone),
        before,
        "the commit started housekeeping that went on in the clone"
    );
}

/// A clone made after startup is never reached by `quiet_clones`, and a
/// fix starts its worker without fetching: the clone has automatic
/// maintenance off from the moment it is made.
#[tokio::test]
async fn a_new_clone_starts_with_automatic_maintenance_off() {
    let f = fixture("ws-clone-config", "main").await;
    let fresh = f.dir.subdir("repos").join("repo-2");
    sqlx::query(
        "INSERT INTO repos (id, name, url, path, forge, default_branch, enabled, added_at) \
         VALUES (2, 'beta', ?1, ?2, 'github', 'main', 1, 1000)",
    )
    .bind(f.repo.origin.to_string_lossy().to_string())
    .bind(fresh.to_string_lossy().to_string())
    .execute(&f.pool)
    .await
    .unwrap();
    let url = f.repo.origin.to_string_lossy().into_owned();

    let (rc, out) = f
        .store
        .test_lane()
        .lock_clone(2)
        .await
        .unwrap()
        .blocking(move |hold| hold.clone_from(&url, 60))
        .await
        .unwrap();

    assert_eq!(rc, 0, "{out}");
    assert_eq!(
        git(&fresh, &["config", "--local", "--get", "maintenance.auto"]).trim(),
        "false"
    );
}

/// What a worker could leave in the clone's git directory while it still
/// committed in a worktree of it (hooks, a `core.sshCommand`, a filter
/// its attributes name) runs no more once the daemon has started: startup
/// writes the clone's config anew, keeping the committer and the row's
/// origin, and removes the hooks and attributes, before any git runs
/// there.
#[tokio::test]
async fn startup_leaves_nothing_planted_in_a_clone_to_run() {
    let f = fixture("ws-reset-clone", "main").await;
    let ran = f.dir.subdir("ran");
    let marker = |name: &str| ran.join(name).display().to_string();
    let git_dir = f.clone.join(".git");
    for hook in ["pre-push", "reference-transaction"] {
        let path = git_dir.join("hooks").join(hook);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, format!("#!/bin/sh\ntouch '{}'\n", marker(hook))).unwrap();
        std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
    }
    let ssh = format!("touch '{}'; exit 1 #", marker("ssh"));
    let filter = format!("touch '{}'; cat", marker("filter"));
    for (key, value) in [
        ("core.sshCommand", ssh.as_str()),
        ("filter.plant.clean", filter.as_str()),
        ("user.name", "The \"Operator\""),
        ("user.email", "op@example.invalid"),
    ] {
        git(&f.clone, &["config", key, value]);
    }
    std::fs::create_dir_all(git_dir.join("info")).unwrap();
    std::fs::write(git_dir.join("info/attributes"), "* filter=plant\n").unwrap();

    workspace::quiet_clones(f.store.test_lane()).await.unwrap();

    let origin = f.repo.origin.to_string_lossy().into_owned();
    git(
        &f.clone,
        &["update-ref", "refs/heads/planted-check", "HEAD"],
    );
    git(
        &f.clone,
        &["push", "-q", &origin, "HEAD:refs/heads/planted-check"],
    );
    std::fs::write(f.clone.join("planted.txt"), "x\n").unwrap();
    git(&f.clone, &["add", "planted.txt"]);
    let _ = std::process::Command::new("git")
        .args(["ls-remote", "ssh://hunter.invalid/x"])
        .current_dir(&f.clone)
        .env_remove("GIT_SSH_COMMAND")
        .env_remove("GIT_SSH")
        .output()
        .unwrap();
    for name in ["pre-push", "reference-transaction", "ssh", "filter"] {
        assert!(!Path::new(&marker(name)).exists(), "the planted {name} ran");
    }
    assert_eq!(
        git(&f.clone, &["config", "--local", "user.name"]).trim(),
        "The \"Operator\""
    );
    assert_eq!(
        git(&f.clone, &["config", "--local", "remote.origin.url"]).trim(),
        origin
    );
    assert_eq!(
        git(&f.clone, &["config", "--local", "maintenance.auto"]).trim(),
        "false"
    );
    git(&f.clone, &["fetch", "-q", "origin"]);
}

/// Startup resets a clone moved to another disk (`repos/repo-<id>` a
/// symlink) where it is, leaving the link a link; a repo whose clone is
/// not made yet gets none made, and a directory there that is no clone is
/// left as it is.
#[tokio::test]
async fn startup_resets_a_moved_clone_and_leaves_what_is_no_clone_alone() {
    let f = fixture("ws-reset-where", "main").await;
    let moved = f.dir.path().join("other-disk");
    std::fs::rename(&f.clone, &moved).unwrap();
    std::os::unix::fs::symlink(&moved, &f.clone).unwrap();
    let hook = moved.join(".git/hooks/pre-push");
    std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
    std::fs::write(&hook, "#!/bin/sh\nexit 1\n").unwrap();
    let repos = f.dir.path().join("repos");
    let not_a_clone = repos.join("repo-3");
    std::fs::create_dir_all(&not_a_clone).unwrap();
    std::fs::write(not_a_clone.join("notes"), "mine\n").unwrap();
    for id in [2, 3] {
        sqlx::query(
            "INSERT INTO repos (id, name, url, path, forge, default_branch, enabled, added_at) \
             VALUES (?1, ?2, ?3, '', 'github', 'main', 1, 1000)",
        )
        .bind(id)
        .bind(format!("r{id}"))
        .bind(f.repo.origin.to_string_lossy().to_string())
        .execute(&f.pool)
        .await
        .unwrap();
    }

    workspace::quiet_clones(f.store.test_lane()).await.unwrap();

    assert!(
        std::fs::symlink_metadata(&f.clone)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert!(!hook.exists(), "reset where the clone is");
    assert_eq!(
        git(&moved, &["config", "--local", "maintenance.auto"]).trim(),
        "false"
    );
    assert!(!repos.join("repo-2").exists(), "no clone made");
    let left: Vec<_> = std::fs::read_dir(&not_a_clone)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(left, ["notes"], "no clone, left alone");
    assert_eq!(
        std::fs::read_to_string(not_a_clone.join("notes")).unwrap(),
        "mine\n"
    );
}

/// A clone's `.git/info` that is a symlink (to a directory elsewhere,
/// with an `attributes` file of its own) is removed as the link: nothing
/// is removed through it, and the directory it led to is as it was.
#[tokio::test]
async fn startup_removes_a_symlinked_info_as_the_link() {
    let f = fixture("ws-reset-info-link", "main").await;
    let elsewhere = f.dir.subdir("elsewhere");
    std::fs::write(elsewhere.join("attributes"), "* filter=plant\n").unwrap();
    let info = f.clone.join(".git/info");
    let _ = std::fs::remove_dir_all(&info);
    std::os::unix::fs::symlink(&elsewhere, &info).unwrap();

    workspace::quiet_clones(f.store.test_lane()).await.unwrap();

    assert!(
        std::fs::symlink_metadata(&info).is_err(),
        "the link is gone"
    );
    assert_eq!(
        std::fs::read_to_string(elsewhere.join("attributes")).unwrap(),
        "* filter=plant\n",
        "nothing removed through it"
    );
}

/// Startup resets a clone whatever stands where its config and hooks
/// are: a config that is a symlink (to a file elsewhere, never read nor
/// changed through it), missing, or a directory, and hooks that are a
/// file. Each ends a config of hunter's and no hooks.
#[tokio::test]
async fn startup_resets_whatever_stands_in_place_of_a_clones_config() {
    let f = fixture("ws-reset-odd-config", "main").await;
    let git_dir = f.clone.join(".git");
    let config = git_dir.join("config");
    let elsewhere = f.dir.path().join("elsewhere-config");
    std::fs::write(&elsewhere, "[user]\n\tname = Elsewhere\n").unwrap();
    let url = f.repo.origin.to_string_lossy().into_owned();
    let set_up: [&dyn Fn(); 3] = [
        &|| {
            std::fs::remove_file(&config).unwrap();
            std::os::unix::fs::symlink(&elsewhere, &config).unwrap();
        },
        &|| std::fs::remove_file(&config).unwrap(),
        &|| {
            std::fs::remove_file(&config).unwrap();
            std::fs::create_dir_all(config.join("inside")).unwrap();
        },
    ];
    for (n, set_up) in set_up.iter().enumerate() {
        set_up();
        let hooks = git_dir.join("hooks");
        let _ = std::fs::remove_dir_all(&hooks);
        std::fs::write(&hooks, "not a directory\n").unwrap();

        let given = url.clone();
        let reset = permit(&f)
            .await
            .blocking(move |hold| hold.reset_git_dir(&given))
            .await
            .unwrap();

        assert!(reset.is_ok(), "{n}: {reset:?}");
        assert!(std::fs::symlink_metadata(&config).unwrap().is_file(), "{n}");
        assert_eq!(
            git(&f.clone, &["config", "--local", "remote.origin.url"]).trim(),
            url,
            "{n}"
        );
        assert!(
            !std::fs::read_to_string(&config)
                .unwrap()
                .contains("Elsewhere"),
            "{n}: not read through the link"
        );
        assert!(std::fs::symlink_metadata(&hooks).is_err(), "{n}");
    }
    assert_eq!(
        std::fs::read_to_string(&elsewhere).unwrap(),
        "[user]\n\tname = Elsewhere\n",
        "not changed through the link"
    );
}

/// What cannot be removed from a clone's `.git` (here its `info`
/// unreadable) fails its reset: the clone is not taken for one hunter's
/// config and hooks alone make run nothing.
#[tokio::test]
async fn a_reset_that_cannot_look_fails() {
    use std::os::unix::fs::PermissionsExt;
    let f = fixture("ws-reset-unreadable", "main").await;
    let info = f.clone.join(".git/info");
    std::fs::create_dir_all(&info).unwrap();
    std::fs::set_permissions(&info, std::fs::Permissions::from_mode(0o000)).unwrap();
    let url = f.repo.origin.to_string_lossy().into_owned();

    let reset = permit(&f)
        .await
        .blocking(move |hold| hold.reset_git_dir(&url))
        .await
        .unwrap();

    std::fs::set_permissions(&info, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(reset.is_err(), "{reset:?}");
}

/// A hook planted where the daemon could not write (`.git/hooks` mode
/// 555, a file in it) goes at startup all the same, with the rest of the
/// reset: the daemon's next fetch runs nothing of it.
#[tokio::test]
async fn startup_removes_a_hooks_directory_it_may_not_write() {
    use std::os::unix::fs::PermissionsExt;
    let f = fixture("ws-reset-locked-hooks", "main").await;
    let marker = f.dir.path().join("hook-ran");
    let hooks = f.clone.join(".git/hooks");
    std::fs::create_dir_all(&hooks).unwrap();
    let hook = hooks.join("reference-transaction");
    std::fs::write(&hook, format!("#!/bin/sh\ntouch '{}'\n", marker.display())).unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::set_permissions(&hooks, std::fs::Permissions::from_mode(0o555)).unwrap();

    workspace::quiet_clones(f.store.test_lane()).await.unwrap();

    assert!(
        std::fs::symlink_metadata(&hooks).is_err(),
        "the hooks are gone"
    );
    let (rc, out) = permit(&f)
        .await
        .blocking(|hold| workspace::fetch(hold, &["main"], 60, false))
        .await
        .unwrap();
    assert_eq!(rc, 0, "{out}");
    git(&f.clone, &["update-ref", "refs/heads/after-reset", "HEAD"]);
    assert!(!marker.exists(), "the planted hook ran");
}

/// The daemon's fetch of `main` into the fixture's clone.
async fn fetch_main(f: &Fixture) -> (i32, String) {
    permit(f)
        .await
        .blocking(|hold| workspace::fetch(hold, &["main"], 60, false))
        .await
        .unwrap()
}

/// A clone startup could not reset (its `.git` one the daemon may not
/// write) gets no git of the daemon's: a fetch is refused, saying why, and
/// the hook left there never runs. The next start resets it once it can
/// be, and the daemon's git runs there again.
#[tokio::test]
async fn a_clone_startup_could_not_reset_gets_no_git() {
    use std::os::unix::fs::PermissionsExt;
    let f = fixture("ws-reset-refused", "main").await;
    let marker = f.dir.path().join("hook-ran");
    let git_dir = f.clone.join(".git");
    let hook = git_dir.join("hooks/reference-transaction");
    std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
    std::fs::write(&hook, format!("#!/bin/sh\ntouch '{}'\n", marker.display())).unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::set_permissions(&git_dir, std::fs::Permissions::from_mode(0o555)).unwrap();

    workspace::quiet_clones(f.store.test_lane()).await.unwrap();
    let (rc, out) = fetch_main(&f).await;

    std::fs::set_permissions(&git_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_ne!(rc, 0);
    assert!(out.contains("could not be reset"), "{out}");
    assert!(!marker.exists(), "the planted hook ran");

    workspace::quiet_clones(f.store.test_lane()).await.unwrap();
    let (rc, out) = fetch_main(&f).await;
    assert_eq!(rc, 0, "{out}");
    assert!(!hook.exists());
    assert!(!marker.exists(), "the planted hook ran");
}

/// A step of the reset that fails (here the config's, the old config one
/// the daemon may not read) keeps none of the later ones from running: the hooks
/// go all the same, and the clone gets no git.
#[tokio::test]
async fn a_failed_reset_step_still_removes_the_hooks() {
    use std::os::unix::fs::PermissionsExt;
    let f = fixture("ws-reset-step-fails", "main").await;
    let git_dir = f.clone.join(".git");
    let hook = git_dir.join("hooks/reference-transaction");
    std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
    std::fs::write(&hook, "#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    let config = git_dir.join("config");
    std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o000)).unwrap();

    workspace::quiet_clones(f.store.test_lane()).await.unwrap();
    let (rc, out) = fetch_main(&f).await;
    std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o644)).unwrap();

    assert!(!hook.exists(), "the hooks are gone");
    assert_ne!(rc, 0);
    assert!(out.contains("could not be reset"), "{out}");
}

/// Captures what is logged, for [`swept_logs`].
#[derive(Clone, Default)]
struct LogSink(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for LogSink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl tracing_subscriber::fmt::MakeWriter<'_> for LogSink {
    type Writer = Self;

    fn make_writer(&self) -> Self {
        self.clone()
    }
}

/// What two sweeps of `f` log (a thread-local capture: the test's runtime
/// runs the sweep on this thread).
async fn swept_logs(f: &Fixture) -> String {
    let sink = LogSink::default();
    let capture = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(sink.clone())
            .finish(),
    );
    for _ in 0..2 {
        workspace::sweep(
            &support::admin(&f.store),
            &f.cfg.work_root,
            hunter::util::now_ms(),
            None,
        )
        .await
        .unwrap();
    }
    drop(capture);
    let bytes = sink.0.lock().unwrap().clone();
    String::from_utf8(bytes).unwrap()
}

/// The sweep warns about a clone startup could not reset, every time, and
/// about nothing for a repo whose clone is not made yet: no clone there is
/// nothing to reset, and the sweep runs no git and makes nothing for it.
#[tokio::test]
async fn the_sweep_warns_of_an_unreset_clone_not_of_a_missing_one() {
    use std::os::unix::fs::PermissionsExt;
    let f = fixture("ws-sweep-unreset", "main").await;
    sqlx::query(
        "INSERT INTO repos (id, name, url, path, forge, default_branch, enabled, added_at) \
         VALUES (2, 'beta', 'https://example.invalid/beta', '', 'github', 'main', 1, 1000)",
    )
    .execute(&f.pool)
    .await
    .unwrap();
    let missing = f.store.clone_dir(2);
    let git_dir = f.clone.join(".git");
    hunter::clones::await_resets(missing.parent().unwrap());
    std::fs::set_permissions(&git_dir, std::fs::Permissions::from_mode(0o555)).unwrap();
    workspace::quiet_clones(f.store.test_lane()).await.unwrap();

    let logs = swept_logs(&f).await;

    std::fs::set_permissions(&git_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    let warned = |clone: &Path| {
        let named = format!("sweep: {}: hunter runs no git there", clone.display());
        logs.matches(&named).count()
    };
    assert_eq!(warned(&f.clone), 2, "{logs}");
    assert_eq!(warned(&missing), 0, "{logs}");
    assert!(std::fs::symlink_metadata(&missing).is_err(), "nothing made");
}

/// An operator who allows git no `file` transport for their own fetches
/// (`protocol.allow = never`, here through `GIT_CONFIG_GLOBAL`) still gets
/// job repositories: both fetches the daemon makes from a path of its own
/// allow it, the clone's refs into a new job repo and the worker's
/// commits back into the clone for a publish.
#[tokio::test]
async fn job_repos_work_when_the_operator_forbids_the_file_transport() {
    let bins = FakeBins::acquire("ws-no-file-protocol");
    let f = fixture("ws-no-file-protocol", "main").await;
    let global = f.dir.join("gitconfig");
    std::fs::write(&global, "[protocol]\n\tallow = never\n").unwrap();
    let _global = bins.env("GIT_CONFIG_GLOBAL", &global);
    let spec = TreeSpec::Branch {
        name: "fix/own".to_owned(),
        at: "origin/main".to_owned(),
    };

    create(&f, &f.cfg.work_root, 7, spec).await.unwrap();

    let ws = Workspace::for_chain(&f.cfg.work_root, &f.clone, 7);
    std::fs::write(ws.tree.join("fix.txt"), "fixed\n").unwrap();
    git(&ws.tree, &["add", "fix.txt"]);
    git(&ws.tree, &["commit", "-qm", "fix"]);
    let head = git(&ws.tree, &["rev-parse", "HEAD"]);
    let repo = ws.job_repo();
    let (rc, out) = permit(&f)
        .await
        .blocking(move |hold| hold.snapshot(&repo, 7, &[], 60))
        .await
        .unwrap();
    assert_eq!(rc, 0, "{out}");
    let fetched = hunter::clones::chain_ref(7, "HEAD");
    assert_eq!(git(&f.clone, &["rev-parse", &fetched]), head);
}

/// A job repo its worker closed (`chmod 000` of the tree, its `.git`, its
/// `objects` or a directory deeper in it) is opened again before the
/// daemon's git runs there: the chain's head is read and its commits are
/// fetched back for a publish, rather than every later git of the chain
/// failing on it.
#[tokio::test]
async fn a_job_repo_its_worker_closed_is_reopened_for_the_daemons_git() {
    use std::os::unix::fs::PermissionsExt as _;
    for closed in ["", ".git", ".git/objects", ".git/refs/heads"] {
        let label = format!("ws-closed-repo{}", closed.replace(['/', '.'], "-"));
        let f = fixture(&label, "main").await;
        let spec = TreeSpec::Branch {
            name: "fix/own".to_owned(),
            at: "origin/main".to_owned(),
        };
        create(&f, &f.cfg.work_root, 7, spec).await.unwrap();
        let ws = Workspace::for_chain(&f.cfg.work_root, &f.clone, 7);
        std::fs::write(ws.tree.join("fix.txt"), "fixed\n").unwrap();
        git(&ws.tree, &["add", "fix.txt"]);
        git(&ws.tree, &["commit", "-qm", "fix"]);
        let head = git(&ws.tree, &["rev-parse", "HEAD"]);
        let target = ws.tree.join(closed);
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o000)).unwrap();
        let (reading, publishing) = (ws.job_repo(), ws.job_repo());

        let (read, (rc, out)) = permit(&f)
            .await
            .blocking(move |hold| (reading.head(30), hold.snapshot(&publishing, 7, &[], 60)))
            .await
            .unwrap();

        assert_eq!(read.as_deref(), Ok(head.trim()), "{closed:?}");
        assert_eq!(rc, 0, "{closed:?}: {out}");
        let fetched = hunter::clones::chain_ref(7, "HEAD");
        assert_eq!(git(&f.clone, &["rev-parse", &fetched]), head, "{closed:?}");
    }
}

/// A clone a worker of an earlier version made shallow (a `fetch --depth
/// 1` after upstream moved on) gets no job repository, whose history
/// would end in commits it cannot read; the repo's next fetch fetches it
/// whole, and the job repository made then reads its whole history.
#[tokio::test]
async fn a_shallow_clone_is_fetched_whole_before_its_job_repos() {
    let f = fixture("ws-shallow-clone", "main").await;
    let pusher = f.dir.join("pusher");
    let origin = f.repo.origin.to_str().unwrap();
    git(
        f.dir.path(),
        &["clone", "-q", origin, pusher.to_str().unwrap()],
    );
    for n in 0..3 {
        git(
            &pusher,
            &["commit", "-q", "--allow-empty", "-m", &format!("moved {n}")],
        );
    }
    git(&pusher, &["push", "-q", "origin", "HEAD:main"]);
    git(&f.clone, &["fetch", "-q", "--depth", "1", "origin"]);
    assert!(f.clone.join(".git/shallow").is_file(), "fixture: shallow");
    let spec = || TreeSpec::Branch {
        name: "fix/own".to_owned(),
        at: "origin/main".to_owned(),
    };

    let refused = create(&f, &f.cfg.work_root, 7, spec()).await.unwrap_err();
    let (rc, out) = permit(&f)
        .await
        .blocking(|hold| workspace::fetch(hold, &[], 60, false))
        .await
        .unwrap();
    create(&f, &f.cfg.work_root, 8, spec()).await.unwrap();

    assert!(refused.contains("history is cut short"), "{refused}");
    assert_eq!(rc, 0, "{out}");
    assert!(!f.clone.join(".git/shallow").exists(), "fetched whole");
    let ws = Workspace::for_chain(&f.cfg.work_root, &f.clone, 8);
    let log = std::process::Command::new("git")
        .args(["log", "--oneline"])
        .current_dir(&ws.tree)
        .output()
        .unwrap();
    assert!(log.status.success(), "{log:?}");
}

/// The clone of a repo flagged deleted, which stays until it is reaped
/// and in which the sweep still runs git, is reset at startup too.
#[tokio::test]
async fn startup_resets_the_clone_of_a_repo_flagged_deleted() {
    use std::os::unix::fs::PermissionsExt;
    let f = fixture("ws-reset-deleted", "main").await;
    let hook = f.clone.join(".git/hooks/reference-transaction");
    std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
    std::fs::write(&hook, "#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    sqlx::query("UPDATE repos SET deleted_at = 1 WHERE id = 1")
        .execute(&f.pool)
        .await
        .unwrap();

    workspace::quiet_clones(f.store.test_lane()).await.unwrap();

    assert!(!hook.exists(), "reset");
}

/// A clone made after startup starts as startup leaves one: the
/// operator's git template (`init.templateDir`) puts no hook in it, not
/// even the `post-checkout` its own checkout would run.
#[tokio::test]
async fn a_new_clone_takes_no_hook_from_the_operators_template() {
    let bins = FakeBins::acquire("ws-clone-template");
    let f = fixture("ws-clone-template", "main").await;
    let template = f.dir.subdir("template");
    let ran = f.dir.path().join("post-checkout-ran");
    let hook = template.join("hooks").join("post-checkout");
    std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
    std::fs::write(&hook, format!("#!/bin/sh\ntouch '{}'\n", ran.display())).unwrap();
    std::fs::set_permissions(&hook, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let _template = bins.env("GIT_TEMPLATE_DIR", &template);
    let fresh = f.dir.subdir("repos").join("repo-2");
    sqlx::query(
        "INSERT INTO repos (id, name, url, path, forge, default_branch, enabled, added_at) \
         VALUES (2, 'beta', ?1, ?2, 'github', 'main', 1, 1000)",
    )
    .bind(f.repo.origin.to_string_lossy().to_string())
    .bind(fresh.to_string_lossy().to_string())
    .execute(&f.pool)
    .await
    .unwrap();
    let url = f.repo.origin.to_string_lossy().into_owned();

    let (rc, out) = f
        .store
        .test_lane()
        .lock_clone(2)
        .await
        .unwrap()
        .blocking(move |hold| hold.clone_from(&url, 60))
        .await
        .unwrap();

    assert_eq!(rc, 0, "{out}");
    assert!(!ran.exists(), "the template's post-checkout ran");
    assert!(!fresh.join(".git/hooks").exists());
    // Its config is hunter's, as startup writes it: no key `git clone`
    // adds of its own (`branch.<default>.*`).
    let keys = git(&fresh, &["config", "--local", "--name-only", "--list"]);
    assert!(
        keys.lines().all(|key| {
            [
                "core.",
                "extensions.",
                "remote.origin.",
                "maintenance.",
                "user.",
            ]
            .iter()
            .any(|prefix| key.starts_with(prefix))
        }),
        "{keys}"
    );
}

/// A snapshot removes the stale ref locks under its chain's refs however
/// deep (`heads/<branch>.lock`, left by a daemon killed mid-fetch), so its
/// fetch goes through, and nothing else there: the chain's pin stays.
#[tokio::test]
async fn a_snapshot_clears_only_its_chains_stale_ref_locks() {
    let f = fixture("ws-chain-locks", "main").await;
    let ws = a_job_repo(&f, 7).await;
    git(&ws.tree, &["branch", "lock-check"]);
    let chain = f.clone.join(".git/refs/hunter/chains/7");
    assert!(chain.join("pinned").is_file(), "the pin is a loose ref");
    let pinned = git(&f.clone, &["rev-parse", "refs/hunter/chains/7/pinned"]);
    let lock = chain.join("heads").join("lock-check.lock");
    std::fs::create_dir_all(lock.parent().unwrap()).unwrap();
    std::fs::write(&lock, "").unwrap();
    let repo = ws.job_repo();

    let snapshot = permit(&f)
        .await
        .blocking(move |hold| hold.snapshot(&repo, 7, &[], 60))
        .await
        .unwrap();

    assert_eq!(snapshot.0, 0, "{snapshot:?}");
    assert!(!lock.exists(), "the stale lock is gone");
    assert_eq!(
        git(&f.clone, &["rev-parse", "refs/hunter/chains/7/pinned"]),
        pinned
    );
}

/// A fetch writes no config: a clone whose config cannot be rewritten
/// (a `config.lock` a killed `git config` left behind) still fetches.
#[tokio::test]
async fn a_fetch_works_in_a_clone_whose_config_is_locked() {
    let f = fixture("ws-fetch-config-lock", "main").await;
    std::fs::write(f.clone.join(".git").join("config.lock"), "").unwrap();

    let (rc, out) = permit(&f)
        .await
        .blocking(|hold| workspace::fetch(hold, &[], 60, true))
        .await
        .unwrap();

    assert_eq!(rc, 0, "the fetch failed on the locked config: {out}");
}

/// A chain's tree is a repository of its own: it borrows the clone's
/// objects, has `origin/<branch>` as the clone had it and the clone's
/// upstream as its `origin` (no credential comes with it), and shares
/// nothing else with the clone. What its worker does
/// there -- commits, refs, config, a branch -- stays in the tree, and the
/// clone keeps the chain's commit pinned.
#[tokio::test]
async fn a_tree_is_a_repository_of_its_own_borrowing_the_clones_objects() {
    let f = fixture("ws-job-repo", "main").await;
    let spec = TreeSpec::Branch {
        name: "fix/own".to_owned(),
        at: "origin/main".to_owned(),
    };
    let pinned = create(&f, &f.cfg.work_root, 7, spec).await.unwrap();
    let tree = Workspace::for_chain(&f.cfg.work_root, &f.clone, 7).tree;

    assert!(tree.join(".git").is_dir(), "a repository, not a worktree");
    assert!(!workspace::is_worktree(&tree));
    assert_eq!(
        std::fs::read_to_string(tree.join(".git/objects/info/alternates"))
            .unwrap()
            .trim(),
        std::fs::canonicalize(f.clone.join(".git/objects"))
            .unwrap()
            .to_string_lossy(),
    );
    assert_eq!(
        git(&tree, &["remote", "get-url", "origin"]),
        git(&f.clone, &["remote", "get-url", "origin"]),
        "the clone's upstream"
    );
    assert_eq!(git(&tree, &["rev-parse", "origin/main"]).trim(), pinned);
    assert_eq!(
        git(&tree, &["symbolic-ref", "--short", "HEAD"]).trim(),
        "fix/own"
    );
    assert_eq!(
        git(&f.clone, &["rev-parse", "refs/hunter/chains/7/pinned"]).trim(),
        pinned
    );

    std::fs::write(tree.join("FIX.md"), "fixed\n").unwrap();
    git(&tree, &["add", "-A"]);
    git(&tree, &["commit", "-q", "-m", "fix"]);
    git(&tree, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    git(&tree, &["config", "core.hooksPath", "/nowhere"]);
    let commit = git(&tree, &["rev-parse", "HEAD"]);

    assert_eq!(
        git(&f.clone, &["rev-parse", "origin/main"]).trim(),
        pinned,
        "the clone's refs are its own"
    );
    let in_clone = std::process::Command::new("git")
        .args(["cat-file", "-e", commit.trim()])
        .current_dir(&f.clone)
        .status()
        .unwrap();
    assert!(!in_clone.success(), "the commit is the tree's alone");
    assert!(!git(&f.clone, &["config", "--list", "--local"]).contains("hookspath"));
    assert!(
        !git(&f.clone, &["branch", "--list", "fix/own"]).contains("fix/own"),
        "and so is its branch"
    );
}

/// A job repo has its clone's object format, whatever the operator's
/// own defaults say: a SHA-1 clone under an operator defaulting to
/// SHA-256 (`init.defaultObjectFormat`, `GIT_DEFAULT_HASH`), and a SHA-256
/// clone. The worker's commit in it is fetched into the clone either way.
#[tokio::test]
async fn a_job_repo_has_its_clones_object_format() {
    for format in ["sha1", "sha256"] {
        let label = format!("ws-object-format-{format}");
        let bins = FakeBins::acquire(&label);
        let f = fixture(&label, "main").await;
        if format == "sha256" {
            std::fs::remove_dir_all(&f.clone).unwrap();
            let c = f.clone.to_string_lossy().into_owned();
            git(f.dir.path(), &["init", "-q", "--object-format=sha256", &c]);
            std::fs::write(f.clone.join("README.md"), "seed\n").unwrap();
            git(&f.clone, &["add", "-A"]);
            git(&f.clone, &["commit", "-q", "-m", "seed"]);
            git(
                &f.clone,
                &["update-ref", "refs/remotes/origin/main", "HEAD"],
            );
        }
        let global = f.dir.join("operator.gitconfig");
        std::fs::write(&global, "[init]\n\tdefaultObjectFormat = sha256\n").unwrap();
        let _global = bins.env("GIT_CONFIG_GLOBAL", &global);
        let _hash = bins.env("GIT_DEFAULT_HASH", std::path::Path::new("sha256"));
        let spec = TreeSpec::Branch {
            name: "fix/own".to_owned(),
            at: "origin/main".to_owned(),
        };

        create(&f, &f.cfg.work_root, 7, spec)
            .await
            .unwrap_or_else(|e| panic!("{format}: {e}"));

        let ws = Workspace::for_chain(&f.cfg.work_root, &f.clone, 7);
        assert_eq!(
            git(&ws.tree, &["rev-parse", "--show-object-format"]).trim(),
            format
        );
        std::fs::write(ws.tree.join("FIX.md"), "fixed\n").unwrap();
        git(&ws.tree, &["add", "-A"]);
        git(&ws.tree, &["commit", "-q", "-m", "fix"]);
        let head = git(&ws.tree, &["rev-parse", "HEAD"]);
        let repo = ws.job_repo();
        let (rc, out) = permit(&f)
            .await
            .blocking(move |hold| hold.snapshot(&repo, 7, &[], 60))
            .await
            .unwrap();
        assert_eq!(rc, 0, "{format}: {out}");
        assert_eq!(
            git(&f.clone, &["rev-parse", "refs/hunter/chains/7/HEAD"]),
            head,
            "{format}"
        );
    }
}

/// A submodule at a relative URL (`../sub.git`) resolves in the job repo
/// as in the clone, against the upstream the clone fetches from, not
/// against the job's own directory.
#[tokio::test]
async fn a_relative_submodule_resolves_against_the_clones_upstream() {
    let f = fixture("ws-submodule", "main").await;
    let sub = f.dir.join("sub.git");
    let s = sub.to_string_lossy().into_owned();
    git(f.dir.path(), &["init", "-q", "--bare", "-b", "main", &s]);
    let seed = f.dir.join("sub-work");
    let w = seed.to_string_lossy().into_owned();
    git(f.dir.path(), &["clone", "-q", &s, &w]);
    std::fs::write(seed.join("LIB.md"), "lib\n").unwrap();
    git(&seed, &["add", "-A"]);
    git(&seed, &["commit", "-q", "-m", "lib"]);
    git(&seed, &["push", "-q", "origin", "HEAD:main"]);
    let file_ok = ["-c", "protocol.file.allow=always"];
    let mut add = file_ok.to_vec();
    add.extend(["submodule", "add", "-q", "../sub.git", "sub"]);
    git(&f.clone, &add);
    git(&f.clone, &["commit", "-q", "-m", "vendor sub"]);
    git(&f.clone, &["push", "-q", "origin", "main"]);
    git(&f.clone, &["fetch", "-q", "origin"]);
    let spec = TreeSpec::Detached {
        at: "origin/main".to_owned(),
    };
    create(&f, &f.cfg.work_root, 7, spec).await.unwrap();
    let tree = Workspace::for_chain(&f.cfg.work_root, &f.clone, 7).tree;

    let mut update = file_ok.to_vec();
    update.extend(["submodule", "update", "-q", "--init"]);
    git(&tree, &update);

    assert_eq!(
        std::fs::read_to_string(tree.join("sub/LIB.md")).unwrap(),
        "lib\n"
    );
}

/// A job repo uses the files ref backend whatever the operator's default
/// (`init.defaultRefFormat` in config, `GIT_DEFAULT_REF_FORMAT`): the
/// daemon's git there, which reads its own config, finds its refs.
#[tokio::test]
async fn a_job_repo_has_files_refs_whatever_the_operators_default() {
    for by in ["config", "env"] {
        let label = format!("ws-ref-format-{by}");
        let bins = FakeBins::acquire(&label);
        let f = fixture(&label, "main").await;
        let env = |key, value| bins.env(key, Path::new(value));
        let _guards = if by == "config" {
            vec![
                env("GIT_CONFIG_COUNT", "1"),
                env("GIT_CONFIG_KEY_0", "init.defaultRefFormat"),
                env("GIT_CONFIG_VALUE_0", "reftable"),
            ]
        } else {
            vec![env("GIT_DEFAULT_REF_FORMAT", "reftable")]
        };
        let spec = TreeSpec::Branch {
            name: "fix/own".to_owned(),
            at: "origin/main".to_owned(),
        };
        create(&f, &f.cfg.work_root, 7, spec)
            .await
            .unwrap_or_else(|e| panic!("{by}: {e}"));
        let ws = Workspace::for_chain(&f.cfg.work_root, &f.clone, 7);
        let head = git(&ws.tree, &["rev-parse", "HEAD"]);
        let format = git(&ws.tree, &["rev-parse", "--show-ref-format"]);
        let repo = ws.job_repo();

        let jailed = permit(&f)
            .await
            .blocking(move |_| repo.head(30).ok())
            .await
            .unwrap();

        assert_eq!(format.trim(), "files", "{by}");
        assert_eq!(jailed.as_deref(), Some(head.trim()), "{by}: jailed git");
    }
}

/// What a worker writes into its job repo's own config takes no effect in
/// any git the daemon runs there: a hook defined in config
/// (`hook.<name>.command`, here on `reference-transaction`), a required
/// filter driver its attributes name, and an `include` of a file that
/// defines another hook. The daemon's reads, a write that moves refs and
/// checks files out (`reset --hard`), the ref refresh and the snapshot all
/// run, and none of the three leaves its mark; the repo's config is still
/// the worker's.
#[tokio::test]
async fn nothing_in_a_job_repos_own_config_runs_in_the_daemons_git() {
    let f = fixture("ws-planted-config", "main").await;
    let spec = TreeSpec::Branch {
        name: "fix/own".to_owned(),
        at: "origin/main".to_owned(),
    };
    create(&f, &f.cfg.work_root, 7, spec).await.unwrap();
    let ws = Workspace::for_chain(&f.cfg.work_root, &f.clone, 7);
    std::fs::write(ws.tree.join(".gitattributes"), "*.md filter=plant\n").unwrap();
    std::fs::write(ws.tree.join("NOTE.md"), "note\n").unwrap();
    git(&ws.tree, &["add", "-A"]);
    git(&ws.tree, &["commit", "-q", "-m", "a note"]);
    let head = git(&ws.tree, &["rev-parse", "HEAD"]);
    std::fs::write(
        ws.tree.join(".git").join("included"),
        "[hook \"included\"]\n\tcommand = touch planted-include\n\
         \tevent = reference-transaction\n",
    )
    .unwrap();
    let config = ws.tree.join(".git").join("config");
    let mut own = std::fs::read_to_string(&config).unwrap();
    own.push_str(
        "[hook \"plant\"]\n\tcommand = touch planted-hook\n\tevent = reference-transaction\n\
         [filter \"plant\"]\n\tclean = touch planted-clean; cat\n\
         \tsmudge = touch planted-smudge; cat\n\trequired = true\n\
         [include]\n\tpath = included\n",
    );
    std::fs::write(&config, &own).unwrap();
    std::fs::write(ws.tree.join("NOTE.md"), "changed\n").unwrap();
    let repo = ws.job_repo();

    let ((jailed, status, reset), refreshed, (rc, out)) = permit(&f)
        .await
        .blocking(move |hold| {
            let read = (
                repo.head(30).ok(),
                repo.status(30),
                repo.change(&["reset", "--hard", "--quiet"], 30),
            );
            let refreshed = hold.refresh_job_repo(&repo, 30);
            (read, refreshed, hold.snapshot(&repo, 7, &[], 60))
        })
        .await
        .unwrap();

    assert_eq!(jailed.as_deref(), Some(head.trim()), "jailed git");
    assert_eq!(status.0, 0, "{status:?}");
    assert_eq!(reset.0, 0, "{reset:?}");
    assert_eq!(refreshed, Ok(()));
    assert_eq!(rc, 0, "{out}");
    assert_eq!(
        std::fs::read_to_string(ws.tree.join("NOTE.md")).unwrap(),
        "note\n",
        "the reset ran"
    );
    for mark in [
        "planted-hook",
        "planted-include",
        "planted-clean",
        "planted-smudge",
    ] {
        assert!(!ws.tree.join(mark).exists(), "{mark}");
    }
    assert_eq!(
        std::fs::read_to_string(&config).unwrap(),
        own,
        "the worker's config"
    );
}

/// A chain's job repo, made at `origin/main` on its own branch.
async fn a_job_repo(f: &Fixture, id: i64) -> Workspace {
    let spec = TreeSpec::Branch {
        name: "fix/own".to_owned(),
        at: "origin/main".to_owned(),
    };
    create(f, &f.cfg.work_root, id, spec).await.unwrap();
    Workspace::for_chain(&f.cfg.work_root, &f.clone, id)
}

/// Only a full commit id is fetched by id from a job repo: a ref name,
/// `HEAD` or a branch the worker named in hex (`deadbeef`), is refused
/// before any git runs, and nothing lands in the clone under its name.
#[tokio::test]
async fn a_snapshot_fetches_by_commit_id_alone() {
    let f = fixture("ws-snapshot-ids", "main").await;
    let ws = a_job_repo(&f, 7).await;
    git(&ws.tree, &["branch", "deadbeef"]);
    let repo = ws.job_repo();

    let answers = permit(&f)
        .await
        .blocking(move |hold| {
            ["HEAD", "deadbeef"].map(|want| hold.snapshot(&repo, 7, &[want], 60).0)
        })
        .await
        .unwrap();

    assert_eq!(answers, [128, 128]);
    let fetched = git(
        &f.clone,
        &[
            "for-each-ref",
            "--format=%(refname)",
            "refs/hunter/chains/7/commits/",
        ],
    );
    assert_eq!(fetched, "", "nothing fetched under a name");
}

/// A tree a worker replaced by a symlink is refused, never followed: the
/// daemon's git, even the one that may write, works on nothing the link
/// names, whether the clone itself (an absolute link to a path the jail
/// has: it shows the clone's objects there; the clone has an uncommitted
/// edit) or another repository beside the tree in the workspace (a
/// relative link, which would resolve inside the jail).
#[tokio::test]
async fn a_tree_replaced_by_a_symlink_is_refused() {
    let f = fixture("ws-tree-symlink", "main").await;
    let ws = a_job_repo(&f, 7).await;
    let listed = git(&f.clone, &["ls-files"]);
    let tracked = f.clone.join(listed.lines().next().unwrap());
    std::fs::write(&tracked, "the operator's edit\n").unwrap();
    let beside = ws.root.join("beside");
    std::fs::rename(&ws.tree, &beside).unwrap();

    for target in [f.clone.clone(), PathBuf::from("beside")] {
        std::os::unix::fs::symlink(&target, &ws.tree).unwrap();
        let repo = ws.job_repo();
        let (head, reset) = permit(&f)
            .await
            .blocking(move |_| {
                (
                    repo.head(30).ok(),
                    repo.change(&["reset", "--hard", "-q"], 30),
                )
            })
            .await
            .unwrap();
        std::fs::remove_file(&ws.tree).unwrap();

        assert_eq!(head, None, "{target:?}");
        assert_ne!(reset.0, 0, "{target:?}: {reset:?}");
    }
    assert_eq!(
        std::fs::read_to_string(&tracked).unwrap(),
        "the operator's edit\n"
    );
}

/// The daemon's config for a job repo, what its jailed git reads in place
/// of the repo's own, names the clone's upstream as `origin` and runs no
/// hooks.
#[tokio::test]
async fn a_job_repos_daemon_config_names_the_clones_origin_and_no_hooks() {
    let f = fixture("ws-job-config", "main").await;
    let ws = a_job_repo(&f, 7).await;
    git(&ws.tree, &["config", "core.hooksPath", "planted-hooks"]);
    let repo = ws.job_repo();

    let (url, hooks) = permit(&f)
        .await
        .blocking(move |_| {
            let get = |key: &str| repo.read(&["config", "--get", key], 30).1;
            (get("remote.origin.url"), get("core.hooksPath"))
        })
        .await
        .unwrap();

    assert_eq!(
        url,
        git(&f.clone, &["config", "--get", "remote.origin.url"])
    );
    assert_eq!(hooks.trim(), "/dev/null");
}

/// A jail whose bwrap says something in its own name (a warning) and runs
/// git all the same has not failed: a change git made and answered
/// nothing to on stdout stands as made.
#[tokio::test]
async fn a_jail_that_speaks_and_runs_git_has_not_failed() {
    let real = support::real_bwrap();
    let bins = FakeBins::acquire("ws-jail-speaks");
    let f = fixture("ws-jail-speaks", "main").await;
    let ws = a_job_repo(&f, 7).await;
    let head = git(&ws.tree, &["rev-parse", "HEAD"]);
    bins.script(
        "bwrap",
        &format!("echo 'bwrap: a note' >&2\nexec '{real}' \"$@\""),
    );
    let repo = ws.job_repo();
    let input = format!("create refs/heads/noted {}\n", head.trim());

    let (rc, out) = permit(&f)
        .await
        .blocking(move |_| repo.change_with_input(&["update-ref", "--stdin"], &input, 30))
        .await
        .unwrap();

    assert_eq!(rc, 0, "{out}");
    assert_eq!(git(&ws.tree, &["rev-parse", "noted"]), head);
}

/// A jail that fails after its git printed the commit `HEAD` is at (bwrap
/// exiting 1, saying nothing, once git is done) has not said where `HEAD`
/// is: no answer, not that commit.
#[tokio::test]
async fn a_head_a_failed_jail_printed_is_no_answer() {
    let real = support::real_bwrap();
    let bins = FakeBins::acquire("ws-jail-fails-after");
    let f = fixture("ws-jail-fails-after", "main").await;
    let ws = a_job_repo(&f, 7).await;
    bins.script("bwrap", &format!("'{real}' \"$@\"\nexit 1"));
    let repo = ws.job_repo();

    let head = permit(&f)
        .await
        .blocking(move |_| repo.head(30))
        .await
        .unwrap();

    assert!(head.is_err(), "{head:?}");
}

/// hunter's database in a directory the system part shows whole (as
/// `/usr`, here a test directory shown so), outside the work root: the
/// jail covers the file (`/dev/null`, which no one opens there), as a
/// worker's sandbox does, and its git reads the rest of that directory as
/// it is.
#[tokio::test]
async fn a_jail_covers_the_database_a_system_directory_shows() {
    let bins = FakeBins::acquire("ws-jail-db");
    let f = fixture("ws-jail-db", "main").await;
    let system = f.dir.subdir("system");
    let (db, beside) = (system.join("hunter.db"), system.join("beside"));
    std::fs::write(&db, "database\n").unwrap();
    std::fs::write(&beside, "beside\n").unwrap();
    let _system = bins.env(hunter::sandbox::TEST_SYSTEM_DIRS_ENV, &system);
    hunter::sandbox::check(
        &f.cfg.root,
        &f.cfg.work_root,
        std::slice::from_ref(&db),
        "sh",
        &[],
        &[],
    )
    .unwrap();
    let ws = a_job_repo(&f, 7).await;
    let repo = ws.job_repo();
    let paths = [db, beside.clone()];

    let read = permit(&f)
        .await
        .blocking(move |_| {
            paths.map(|path| {
                let path = path.to_string_lossy().into_owned();
                repo.read(&["hash-object", "--", &path], 30)
            })
        })
        .await
        .unwrap();

    assert_ne!(read[0].0, 0, "the database read: {read:?}");
    let host = git(&f.clone, &["hash-object", "--", beside.to_str().unwrap()]);
    assert_eq!(read[1], (0, host), "{read:?}");
}

/// A work root in a directory the system part shows whole (as `/usr`,
/// here a test directory shown so): the job repo's jailed git works there
/// (the repo, the clone's objects and the daemon's config for it land in
/// the tmpfs hiding the work root), and reads nothing else of hunter's:
/// not the database, not `config.json`.
#[tokio::test]
async fn a_jail_under_a_system_directory_shows_its_job_only() {
    let bins = FakeBins::acquire("ws-jail-hidden");
    let f = fixture("ws-jail-hidden", "main").await;
    let _system = bins.env(hunter::sandbox::TEST_SYSTEM_DIRS_ENV, f.dir.path());
    let ws = a_job_repo(&f, 7).await;
    let config = f.cfg.root.join("config.json");
    std::fs::write(&config, "{}\n").unwrap();
    let db = f.dir.path().join("ws.db");
    assert!(db.exists());
    let head = git(&ws.tree, &["rev-parse", "HEAD"]);
    let repo = ws.job_repo();

    let (seen_head, status, read) = permit(&f)
        .await
        .blocking(move |_| {
            let read = [db, config].map(|path| {
                let path = path.to_string_lossy().into_owned();
                repo.read(&["hash-object", "--", &path], 30).0
            });
            (repo.head(30).ok(), repo.status(30).0, read)
        })
        .await
        .unwrap();

    assert_eq!(seen_head.as_deref(), Some(head.trim()), "the jail works");
    assert_eq!(status, 0);
    assert!(
        read.iter().all(|&rc| rc != 0),
        "hunter's files read: {read:?}"
    );
}

/// A refresh brings the job repo the clone's new tags, but never moves or
/// deletes one it has: the worker's own (`before-rebase`, one the clone
/// never had), one of a name the clone also has (`mine`, kept at the
/// worker's commit), and a clone tag that would clash with one of the
/// worker's as a directory (`ns/x` beside `ns`) is left out rather than
/// failing the refresh.
#[tokio::test]
async fn a_refresh_keeps_the_workers_tags() {
    let f = fixture("ws-refresh-tags", "main").await;
    let main = git(&f.clone, &["rev-parse", "refs/remotes/origin/main"]);
    let main = main.trim();
    let ws = a_job_repo(&f, 7).await;
    let own = git(
        &f.clone,
        &[
            "commit-tree",
            &format!("{main}^{{tree}}"),
            "-p",
            main,
            "-m",
            "own",
        ],
    );
    let own = own.trim();
    for tag in ["before-rebase", "mine", "ns"] {
        git(&ws.tree, &["update-ref", &format!("refs/tags/{tag}"), own]);
    }
    for tag in ["released", "mine", "ns/x"] {
        git(&f.clone, &["update-ref", &format!("refs/tags/{tag}"), main]);
    }
    let repo = ws.job_repo();

    let refreshed = permit(&f)
        .await
        .blocking(move |hold| hold.refresh_job_repo(&repo, 30))
        .await
        .unwrap();

    assert_eq!(refreshed, Ok(()));
    let tags = git(
        &ws.tree,
        &[
            "for-each-ref",
            "--format=%(refname:short) %(objectname)",
            "refs/tags/",
        ],
    );
    for kept in ["before-rebase", "mine", "ns"] {
        assert!(tags.contains(&format!("{kept} {own}")), "{kept}: {tags}");
    }
    assert!(tags.contains(&format!("released {main}")), "{tags}");
    assert!(!tags.contains("ns/x"), "{tags}");
}

/// A refresh brings the job repo's remote refs up to the clone's when a
/// ref the clone no longer has stands where one it now has goes, either
/// way round (`feat` deleted and `feat/x` made upstream, or `feat/x`
/// deleted and `feat` made): every ref moves, the default branch too.
#[tokio::test]
async fn a_refresh_survives_a_branch_turned_into_a_directory_and_back() {
    for (before, after) in [("feat", "feat/x"), ("feat/x", "feat")] {
        let label = format!("ws-refresh-df-{}", before.replace('/', "-"));
        let f = fixture(&label, "main").await;
        let main = git(&f.clone, &["rev-parse", "refs/remotes/origin/main"]);
        let main = main.trim();
        let remote = |name: &str| format!("refs/remotes/origin/{name}");
        git(&f.clone, &["update-ref", &remote(before), main]);
        let ws = a_job_repo(&f, 7).await;
        git(&f.clone, &["update-ref", "-d", &remote(before)]);
        git(&f.clone, &["update-ref", &remote(after), main]);
        let moved = git(
            &f.clone,
            &[
                "commit-tree",
                &format!("{main}^{{tree}}"),
                "-p",
                main,
                "-m",
                "moved",
            ],
        );
        git(&f.clone, &["update-ref", &remote("main"), moved.trim()]);
        let repo = ws.job_repo();

        let refreshed = permit(&f)
            .await
            .blocking(move |hold| hold.refresh_job_repo(&repo, 30))
            .await
            .unwrap();

        assert_eq!(refreshed, Ok(()), "{before} -> {after}");
        let refs = git(
            &ws.tree,
            &[
                "for-each-ref",
                "--format=%(refname) %(objectname)",
                "refs/remotes/origin/",
            ],
        );
        assert!(
            refs.contains(&format!("{} {main}", remote(after))),
            "{refs}"
        );
        assert!(!refs.contains(&format!("{} ", remote(before))), "{refs}");
        assert!(
            refs.contains(&format!("{} {}", remote("main"), moved.trim())),
            "{refs}"
        );
    }
}

/// A work root and clone reached through a symlink (`hunter/data ->
/// /mnt/big/data`): the job repo's alternates name the clone's objects
/// where the clone resolves to, and the jail shows them there, so git
/// reads the repo's history in it and a snapshot fetches from it.
#[tokio::test]
async fn a_job_repo_under_a_symlinked_work_root_works_in_its_jail() {
    let f = fixture("ws-linked-root", "main").await;
    let links = TempDir::new("ws-linked-root-links");
    let data = links.path().join("data");
    std::os::unix::fs::symlink(f.dir.path(), &data).unwrap();
    let clone = data.join("repos").join("repo-1");
    sqlx::query("UPDATE repos SET path = ?1 WHERE id = 1")
        .bind(clone.to_string_lossy().to_string())
        .execute(&f.pool)
        .await
        .unwrap();
    let work_root = data.clone();
    let spec = TreeSpec::Branch {
        name: "fix/own".to_owned(),
        at: "origin/main".to_owned(),
    };
    create(&f, &work_root, 7, spec).await.unwrap();
    let ws = Workspace::for_chain(&work_root, &clone, 7);
    let main = git(&f.clone, &["rev-parse", "refs/remotes/origin/main"]);
    git(
        &ws.tree,
        &[
            "-c",
            "user.name=w",
            "-c",
            "user.email=w@w.invalid",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "worked",
        ],
    );
    let repo = ws.job_repo();

    let (head, log, snapshot) = permit(&f)
        .await
        .blocking(move |hold| {
            let head = repo.head(30).ok();
            let log = repo.change(&["log", "--format=%H", "-2"], 30);
            let snapshot = hold.snapshot(&repo, 7, &[], 60);
            (head, log, snapshot)
        })
        .await
        .unwrap();

    let worked = git(&ws.tree, &["rev-parse", "HEAD"]);
    assert_eq!(head.as_deref(), Some(worked.trim()));
    assert_eq!(log.0, 0, "{}", log.1);
    assert!(log.1.ends_with(&main), "{}", log.1);
    assert_eq!(snapshot.0, 0, "{}", snapshot.1);
    assert_eq!(
        git(&f.clone, &["cat-file", "-t", worked.trim()]).trim(),
        "commit"
    );
}

/// A job repo borrows from one store, hunter's clone's objects, and hunter
/// makes no clone that borrows in turn: an alternates file in the clone
/// (one a worker of an earlier version, which saw the clone's `.git`,
/// could have planted) names stores no sandbox or jail shows, so the
/// clone gets no job repo, rather than one whose git misses objects, and
/// the file is left as it is.
#[tokio::test]
async fn a_clone_that_borrows_objects_gets_no_job_repo() {
    let f = fixture("ws-borrowing", "main").await;
    let lender = TempDir::new("ws-borrowing-lender");
    let alternates = f.clone.join(".git/objects/info/alternates");
    std::fs::write(&alternates, format!("{}\n", lender.path().display())).unwrap();
    let spec = TreeSpec::Detached {
        at: "origin/main".to_owned(),
    };

    let made = create(&f, &f.cfg.work_root, 7, spec).await;

    let err = made.unwrap_err();
    assert!(err.contains("borrows objects from elsewhere"), "{err}");
    let ws = Workspace::for_chain(&f.cfg.work_root, &f.clone, 7);
    assert!(!ws.tree.exists(), "nothing is left");
    assert!(alternates.exists(), "the file is left as it is");
}

/// The operator's `core.untrackedCache`, or `feature.manyFiles` (which
/// sets it), in force at the daemon's checkout puts no untracked cache in
/// the job repo's index: one records the tree's host path, and git in the
/// jail, which shows the tree elsewhere, would warn on every status. Nor
/// does git in the jail warn about one the worker's own git made.
#[tokio::test]
async fn an_untracked_cache_never_reads_as_a_change_in_the_jail() {
    let untracked_cache = |tree: &Path| {
        std::fs::read(tree.join(".git/index"))
            .unwrap()
            .windows(4)
            .any(|w| w == b"UNTR")
    };
    for (name, setting) in [
        ("untracked", "[core]\n\tuntrackedCache = true\n"),
        ("many-files", "[feature]\n\tmanyFiles = true\n"),
    ] {
        let label = format!("ws-untracked-cache-{name}");
        let f = fixture(&label, "main").await;
        let bins = FakeBins::acquire(&label);
        let global = f.dir.path().join("gitconfig");
        std::fs::write(&global, setting).unwrap();
        let _global = bins.env("GIT_CONFIG_GLOBAL", &global);

        let ws = a_job_repo(&f, 7).await;

        assert!(!untracked_cache(&ws.tree), "{name}: none at the checkout");
        let repo = ws.job_repo();
        assert_eq!(repo.status(30), (0, String::new()), "{name}");
        git(
            &ws.tree,
            &["-c", "core.untrackedCache=true", "status", "--porcelain"],
        );
        assert!(
            untracked_cache(&ws.tree),
            "{name}: the worker's git made one"
        );
        assert_eq!(
            repo.change(&["--no-optional-locks", "status", "--porcelain"], 30),
            (0, String::new()),
            "{name}: no warning about it either"
        );
    }
}

/// What git says on stderr is no line of what the daemon parses: a branch
/// a worker named `HEAD` has every status warn that `HEAD` is ambiguous,
/// and the clean tree still reads clean.
#[tokio::test]
async fn a_warning_on_stderr_is_no_line_of_a_jailed_status() {
    let f = fixture("ws-stderr-apart", "main").await;
    let ws = a_job_repo(&f, 7).await;
    git(&ws.tree, &["update-ref", "refs/heads/HEAD", "HEAD"]);
    let warned = std::process::Command::new("git")
        .args(["status", "--porcelain"])
        .current_dir(&ws.tree)
        .output()
        .unwrap();
    assert!(
        String::from_utf8_lossy(&warned.stderr).contains("ambiguous"),
        "git warns"
    );

    let status = ws.job_repo().status(30);

    assert_eq!(status, (0, String::new()));
}

/// The jail binds the daemon's config over the repo's `.git/config`, a
/// path in the worker's repository: a symlink there (which bwrap before
/// 0.12 follows out of the sandbox) is replaced by a file of the repo's
/// own before bwrap runs, and nothing is made where it pointed; a `.git`
/// that is a symlink is refused, and nothing is made where it points.
#[tokio::test]
async fn a_jail_follows_no_symlink_the_worker_left_at_its_mount_points() {
    let f = fixture("ws-mount-points", "main").await;
    let ws = a_job_repo(&f, 7).await;
    let outside = TempDir::new("ws-mount-points-outside");
    let planted = outside.path().join("planted");
    let config = ws.tree.join(".git").join("config");
    std::fs::remove_file(&config).unwrap();
    std::os::unix::fs::symlink(&planted, &config).unwrap();

    let head = ws.job_repo().head(30).ok();

    assert!(head.is_some(), "the jail ran");
    assert!(std::fs::symlink_metadata(&config).unwrap().is_file());
    assert!(!planted.exists());

    let moved = outside.path().join("git");
    std::fs::rename(ws.tree.join(".git"), &moved).unwrap();
    std::os::unix::fs::symlink(&moved, ws.tree.join(".git")).unwrap();
    let before: Vec<_> = std::fs::read_dir(&moved).unwrap().collect();

    let head = ws.job_repo().head(30).ok();

    assert_eq!(head, None, "refused");
    assert_eq!(std::fs::read_dir(&moved).unwrap().count(), before.len());
    assert!(
        std::fs::symlink_metadata(ws.tree.join(".git"))
            .unwrap()
            .is_symlink()
    );
}

/// Forgetting a chain deletes every ref the clone keeps for it, and says
/// so: what a snapshot fetched and the chain's pin.
#[tokio::test]
async fn forgetting_a_chain_deletes_its_refs_in_the_clone() {
    let f = fixture("ws-forget-chain", "main").await;
    let ws = a_job_repo(&f, 7).await;
    let repo = ws.job_repo();
    let refs = |f: &Fixture| {
        git(
            &f.clone,
            &[
                "for-each-ref",
                "--format=%(refname)",
                "refs/hunter/chains/7/",
            ],
        )
    };

    let (snapshot, forgotten) = permit(&f)
        .await
        .blocking(move |hold| {
            let snapshot = hold.snapshot(&repo, 7, &[], 60);
            (snapshot, hold.forget_chain(7, 30))
        })
        .await
        .unwrap();

    assert_eq!(snapshot.0, 0, "{snapshot:?}");
    assert_eq!(forgotten, Ok(()));
    assert_eq!(refs(&f), "");
}

/// Every history override goes, whatever another does: a directory at
/// `.git/shallow` (with a file in it, and a mode-000 directory below) is
/// removed with all in it, and a `.git/commondir` beside it goes too; a
/// replace ref is deleted. Nothing is left to report as not removed.
#[tokio::test]
async fn every_history_override_goes_whatever_another_does() {
    let f = fixture("ws-drop-overrides", "main").await;
    let spec = TreeSpec::Branch {
        name: "fix/own".to_owned(),
        at: "origin/main".to_owned(),
    };
    create(&f, &f.cfg.work_root, 7, spec).await.unwrap();
    let ws = Workspace::for_chain(&f.cfg.work_root, &f.clone, 7);
    let git_dir = ws.tree.join(".git");
    let head = git(&ws.tree, &["rev-parse", "HEAD"]);
    git(
        &ws.tree,
        &[
            "update-ref",
            &format!("refs/replace/{}", head.trim()),
            head.trim(),
        ],
    );
    let shallow = git_dir.join("shallow");
    std::fs::create_dir_all(shallow.join("deep/locked")).unwrap();
    std::fs::write(shallow.join("deep/file"), "x\n").unwrap();
    std::fs::set_permissions(
        shallow.join("deep/locked"),
        std::os::unix::fs::PermissionsExt::from_mode(0o000),
    )
    .unwrap();
    std::fs::write(git_dir.join("commondir"), "elsewhere\n").unwrap();
    let repo = ws.job_repo();

    let (dropped, failed) = permit(&f)
        .await
        .blocking(move |_| repo.drop_overrides(30))
        .await
        .unwrap();

    assert_eq!(failed, Vec::<String>::new());
    assert!(!git_dir.join("commondir").exists(), "{dropped:?}");
    assert!(!shallow.exists(), "{dropped:?}");
    assert_eq!(
        dropped,
        [
            ".git/shallow".to_owned(),
            ".git/commondir".to_owned(),
            format!("refs/replace/{}", head.trim()),
        ]
    );
}

/// A job repo's `.git/commondir`, naming another directory, does not
/// make the daemon's git read that directory's config (git's refs
/// backend still follows it to that directory's refs, the worker's
/// either way); a `.git` file in place of the directory, pointing
/// elsewhere, is no repository to it.
#[tokio::test]
async fn neither_a_commondir_nor_a_git_file_leads_the_daemons_git_elsewhere() {
    let f = fixture("ws-planted-commondir", "main").await;
    let spec = TreeSpec::Branch {
        name: "fix/own".to_owned(),
        at: "origin/main".to_owned(),
    };
    create(&f, &f.cfg.work_root, 7, spec).await.unwrap();
    let ws = Workspace::for_chain(&f.cfg.work_root, &f.clone, 7);
    let head = git(&ws.tree, &["rev-parse", "HEAD"]).trim().to_owned();
    let git_dir = ws.tree.join(".git");
    let common = git_dir.join("common");
    git(
        ws.tree.parent().unwrap(),
        &["init", "-q", "--bare", common.to_str().unwrap()],
    );
    std::fs::write(
        common.join("config"),
        "[core]\n\trepositoryformatversion = 0\n\tbare = true\n\
         [hook \"common\"]\n\tcommand = touch planted-common\n\
         \tevent = reference-transaction\n",
    )
    .unwrap();
    std::fs::write(git_dir.join("commondir"), "common\n").unwrap();
    let repo = ws.job_repo();
    let at = head.clone();
    let moved = permit(&f)
        .await
        .blocking(move |_| repo.change(&["update-ref", "refs/heads/moved", &at], 30))
        .await
        .unwrap();
    assert_eq!(moved.0, 0, "{moved:?}");
    assert!(
        !ws.tree.join("planted-common").exists(),
        "the commondir's config hook ran"
    );

    std::fs::remove_file(git_dir.join("commondir")).unwrap();
    std::fs::rename(&git_dir, ws.tree.parent().unwrap().join("moved.git")).unwrap();
    std::fs::write(&git_dir, "gitdir: ../moved.git\n").unwrap();
    let repo = ws.job_repo();
    let jailed = permit(&f)
        .await
        .blocking(move |_| repo.head(30).ok())
        .await
        .unwrap();
    assert_eq!(
        jailed, None,
        "a .git file is no repository to the daemon's git"
    );
}

/// Join a new session keyring named `name` on this thread and put a user
/// key in it: the key's serial. A process this thread starts inherits
/// that keyring, unless it is confined in one of its own.
fn a_key_in_a_new_session_keyring(name: &std::ffi::CStr) -> i64 {
    // SAFETY: NUL-terminated strings and a payload of the length given.
    #[allow(unsafe_code)]
    let (joined, serial) = unsafe {
        let joined = libc::syscall(libc::SYS_keyctl, 1, name.as_ptr());
        let serial = libc::syscall(
            libc::SYS_add_key,
            c"user".as_ptr(),
            c"hunter-test-secret".as_ptr(),
            b"s3cret".as_ptr(),
            6usize,
            -3i64,
        );
        (joined, serial)
    };
    assert!(
        joined > 0 && serial > 0,
        "{}",
        std::io::Error::last_os_error()
    );
    serial
}

/// Every git the daemon runs in a job repo's jail, and the snapshot's
/// fetch that starts the jailed upload-pack, runs confined as a worker
/// does: in a Landlock domain, so a process it starts signals nothing
/// outside it, and in a session keyring of its own, so it reads no key of
/// the daemon's. Seen from a stand-in bwrap, which runs on the host,
/// outside the jail's namespaces: `kill -0` of the test process fails
/// there, and so does `keyctl print` of a key in the daemon's session
/// keyring.
#[tokio::test]
async fn the_git_jail_runs_confined_as_a_worker_does() {
    let bins = FakeBins::acquire("ws-jail-landlock");
    let real_bwrap = std::process::Command::new("sh")
        .args(["-c", "command -v bwrap"])
        .output()
        .unwrap();
    let real_bwrap = String::from_utf8(real_bwrap.stdout)
        .unwrap()
        .trim()
        .to_owned();
    let f = fixture("ws-jail-landlock", "main").await;
    let spec = TreeSpec::Branch {
        name: "fix/own".to_owned(),
        at: "origin/main".to_owned(),
    };
    create(&f, &f.cfg.work_root, 7, spec).await.unwrap();
    let ws = Workspace::for_chain(&f.cfg.work_root, &f.clone, 7);
    let reached = f.dir.join("reached");
    let key = f.dir.join("key");
    bins.script(
        "bwrap",
        &format!(
            "kill -0 {pid} 2>/dev/null && echo signalled >> '{r}' || echo refused >> '{r}'\n\
             keyctl print \"$(cat '{k}')\" >/dev/null 2>&1 && echo key-read >> '{r}' \
             || echo key-hidden >> '{r}'\n\
             exec '{real_bwrap}' \"$@\"",
            pid = std::process::id(),
            r = reached.display(),
            k = key.display(),
        ),
    );
    let head = git(&ws.tree, &["rev-parse", "HEAD"]);
    let repo = ws.job_repo();

    let (jailed, (rc, out)) = permit(&f)
        .await
        .blocking(move |hold| {
            let serial = a_key_in_a_new_session_keyring(c"hunter-test-daemon");
            std::fs::write(&key, serial.to_string()).unwrap();
            (repo.head(30).ok(), hold.snapshot(&repo, 7, &[], 60))
        })
        .await
        .unwrap();

    assert_eq!(jailed.as_deref(), Some(head.trim()), "jailed git");
    assert_eq!(rc, 0, "{out}");
    let reached = std::fs::read_to_string(&reached).unwrap();
    let lines: Vec<&str> = reached.lines().collect();
    assert!(
        !lines.is_empty() && lines.iter().all(|l| matches!(*l, "refused" | "key-hidden")),
        "{reached}"
    );
    assert!(lines.contains(&"key-hidden"), "{reached}");
}

/// What the daemon reads of a job repo it reads in the clone, once
/// fetched there: the worker's `HEAD` and branches, and a commit asked
/// for by id, under the chain's refs. A branch the worker deleted goes
/// from there too, and a ref the worker made outside its branches (one
/// of `refs/remotes/`) is not fetched. The serving side runs jailed, so
/// the job repo's config runs nothing of the daemon's.
#[tokio::test]
async fn a_snapshot_fetches_the_job_repos_commits_into_the_clone() {
    let f = fixture("ws-snapshot", "main").await;
    let spec = TreeSpec::Branch {
        name: "fix/own".to_owned(),
        at: "origin/main".to_owned(),
    };
    let pinned = create(&f, &f.cfg.work_root, 7, spec).await.unwrap();
    let ws = Workspace::for_chain(&f.cfg.work_root, &f.clone, 7);
    let tree = ws.tree.clone();
    let commit = |name: &str| {
        std::fs::write(tree.join(name), "x\n").unwrap();
        git(&tree, &["add", "-A"]);
        git(&tree, &["commit", "-q", "-m", name]);
        git(&tree, &["rev-parse", "HEAD"]).trim().to_owned()
    };
    let first = commit("ONE.md");
    git(&tree, &["branch", "doomed"]);
    let second = commit("TWO.md");
    git(&tree, &["update-ref", "refs/remotes/origin/main", &second]);
    let snapshot = async |wants: Vec<String>| {
        let repo = ws.job_repo();
        permit(&f)
            .await
            .blocking(move |hold| {
                let wants: Vec<&str> = wants.iter().map(String::as_str).collect();
                hold.snapshot(&repo, 7, &wants, 60)
            })
            .await
            .unwrap()
    };
    let fetched = |name: &str| {
        git(
            &f.clone,
            &["rev-parse", &format!("refs/hunter/chains/7/{name}")],
        )
    };

    let (rc, out) = snapshot(Vec::new()).await;
    assert_eq!(rc, 0, "{out}");
    assert_eq!(fetched("HEAD").trim(), second);
    assert_eq!(fetched("heads/fix/own").trim(), second);
    assert_eq!(fetched("heads/doomed").trim(), first);
    assert_eq!(git(&f.clone, &["rev-parse", "origin/main"]).trim(), pinned);

    git(&tree, &["reset", "-q", "--hard", &pinned]);
    git(&tree, &["branch", "-D", "doomed"]);
    let (rc, out) = snapshot(vec![second.clone()]).await;
    assert_eq!(rc, 0, "{out}");
    assert_eq!(fetched("HEAD").trim(), pinned);
    assert_eq!(fetched(&format!("commits/{second}")).trim(), second);
    assert!(
        git(
            &f.clone,
            &["for-each-ref", "refs/hunter/chains/7/heads/doomed"]
        )
        .is_empty(),
        "a deleted branch goes"
    );

    let (rc, _) = snapshot(vec!["HEAD:refs/heads/main".to_owned()]).await;
    assert_eq!(rc, 128, "only a commit id is a want");
}

/// A `worktree add` under way looks exactly like the killed one above: a
/// registration locked `initializing` whose directory is not there yet.
/// The sweep's prune would unlock and drop it under the add. So the sweep
/// changes a clone only under its permit, and waits while another holder
/// (the runner making that tree) has it.
#[tokio::test]
async fn the_sweep_waits_for_the_clones_holder_before_pruning() {
    let f = fixture("ws-permit", "main").await;
    let adding = f.cfg.work_root.join("jobs").join("42").join("tree");
    let a = adding.to_string_lossy().into_owned();
    git(
        &f.clone,
        &["worktree", "add", "-b", "adding-branch", &a, "origin/main"],
    );
    git(
        &f.clone,
        &["worktree", "lock", "--reason", "initializing", &a],
    );
    std::fs::remove_dir_all(adding.parent().unwrap()).unwrap();
    let registered = || git(&f.clone, &["worktree", "list", "--porcelain"]).contains(a.as_str());

    let held = permit(&f).await;
    let sweep = tokio::spawn({
        let (store, root) = (f.store.clone(), f.cfg.work_root.clone());
        async move {
            workspace::sweep(&support::admin(&store), &root, hunter::util::now_ms(), None).await
        }
    });
    support::until_waiting(&f.store, 1, 1).await;
    assert!(!sweep.is_finished(), "the sweep waits for the clone");
    assert!(registered(), "the add under way keeps its registration");

    drop(held);
    sweep.await.unwrap().unwrap();
    assert!(
        !registered(),
        "once the clone is free the stale registration goes"
    );
}

/// A repo flagged deleted keeps its clone until it is reaped, and its
/// clone has a permit like any other: a Renovate scan of it, or the
/// reaper removing it, may hold that permit right now. The sweep holds it
/// too before it touches that repo's scan tree, so it waits for the
/// holder instead of removing the tree as a leftover under it.
#[tokio::test]
async fn the_sweep_waits_for_a_deleted_repos_clone_before_its_scan_tree() {
    let f = fixture("ws-deleted-scan", "main").await;
    let gone = f.dir.subdir("repos").join("repo-2");
    sqlx::query(
        "INSERT INTO repos (id, name, url, path, forge, default_branch, enabled, added_at, deleted_at) \
         VALUES (2, 'gone', 'https://example.com/gone.git', ?1, 'github', 'main', 1, 1000, 2000)",
    )
    .bind(gone.to_string_lossy().to_string())
    .execute(&f.pool)
    .await
    .unwrap();
    let scan = f.cfg.work_root.join("scan").join("repo-2");
    std::fs::create_dir_all(scan.join("package.json.d")).unwrap();

    let held = f.store.test_lane().lock_clone(2).await.unwrap();
    let sweep = tokio::spawn({
        let (store, root) = (f.store.clone(), f.cfg.work_root.clone());
        async move {
            workspace::sweep(&support::admin(&store), &root, hunter::util::now_ms(), None).await
        }
    });
    support::until_waiting(&f.store, 2, 1).await;
    assert!(scan.is_dir(), "the scan tree stays while its clone is held");

    drop(held);
    sweep.await.unwrap().unwrap();
    assert!(!scan.exists(), "once the clone is free the leftover goes");
}

/// A repo can be reaped while its Renovate scan runs: the scan holds only
/// its scan lease, not the clone, so the reaper gets the permit and the
/// repo row goes. Its scan tree is then one no listed repo's pass covers.
/// The sweep keeps it while the scan's lease lives, and removes a leftover
/// no scan leases beside it.
#[tokio::test]
async fn the_sweep_keeps_the_live_scan_tree_of_a_reaped_repo() {
    let f = fixture("ws-reaped-scan", "main").await;
    sqlx::query(
        "INSERT INTO repos (id, name, url, path, forge, default_branch, enabled, added_at) \
         VALUES (2, 'reaped', 'https://example.com/reaped.git', ?1, 'github', 'main', 1, 1000)",
    )
    .bind(
        f.dir
            .subdir("repos")
            .join("repo-2")
            .to_string_lossy()
            .to_string(),
    )
    .execute(&f.pool)
    .await
    .unwrap();
    let scan = f.cfg.work_root.join("scan").join("repo-2");
    let leftover = f.cfg.work_root.join("scan").join("repo-99");
    std::fs::create_dir_all(scan.join("package.json.d")).unwrap();
    std::fs::create_dir_all(leftover.join("half-written")).unwrap();
    let lease = f
        .store
        .test_lane()
        .lock_clone(2)
        .await
        .unwrap()
        .lease_scan()
        .unwrap();
    sqlx::query("DELETE FROM repos WHERE id = 2")
        .execute(&f.pool)
        .await
        .unwrap();
    let sweep = async || {
        workspace::sweep(
            &support::admin(&f.store),
            &f.cfg.work_root,
            hunter::util::now_ms(),
            None,
        )
        .await
        .unwrap();
    };

    sweep().await;
    assert!(scan.is_dir(), "the sweep removed a live scan tree");
    assert!(!leftover.exists(), "a scan tree no scan leases is removed");

    drop(lease);
    sweep().await;
    assert!(!scan.exists(), "once the scan ends its tree goes");
}

/// A legacy tree of a clone no repo row names is one no permit covers: the
/// sweep removes the directory but never runs git in that clone, so the
/// clone's registration is only ever dropped by a prune of a clone someone
/// holds. Before, the sweep took every listed repo's permit as leave to
/// run `worktree remove` in whatever clone the tree named.
#[tokio::test]
async fn the_sweep_changes_no_clone_it_holds_no_permit_for() {
    let f = fixture("ws-foreign-clone", "main").await;
    let stranger = f.dir.subdir("stranger");
    git(&stranger, &["init", "-q"]);
    std::fs::write(stranger.join("README.md"), "not a repo of ours\n").unwrap();
    git(&stranger, &["add", "-A"]);
    git(&stranger, &["commit", "-q", "-m", "seed"]);
    let tree = f.cfg.work_root.join("wt").join("x9");
    let t = tree.to_string_lossy().into_owned();
    git(
        &stranger,
        &["worktree", "add", "-q", "--detach", &t, "HEAD"],
    );
    let registered = || git(&stranger, &["worktree", "list", "--porcelain"]).contains(t.as_str());
    assert!(registered());

    workspace::sweep(
        &support::admin(&f.store),
        &f.cfg.work_root,
        hunter::util::now_ms(),
        None,
    )
    .await
    .unwrap();

    assert!(!tree.exists(), "the legacy tree's directory goes");
    assert!(registered(), "the stranger's registration is not touched");
}

// -- invariant 4: a fresh fix takes over a suspended fix's branch ------------

/// A queued bug finding on repo 1, the state `run_fix` expects.
async fn queued_finding(store: &Store) -> i64 {
    let (fid, _) = store
        .upsert_finding(
            1,
            &FindingInsert {
                fingerprint: "fp-fix-1".to_owned(),
                file: "README.md".to_owned(),
                severity: hunter::domain::Severity::Medium,
                confidence: 0.9,
                summary: "a real bug".to_owned(),
                ..Default::default()
            },
            "bug",
            None,
        )
        .await
        .unwrap();
    store
        .set_finding_status(fid, FindingStatus::Queued)
        .await
        .unwrap();
    fid
}

/// Both fix chains of one finding use the same branch name, and git
/// refuses one branch in two worktrees. The fresh fix still gets its
/// tree, because the superseded chain's tree is released first.
#[tokio::test]
async fn a_fresh_fix_superseding_a_suspended_fix_takes_over_its_branch() {
    let f = fixture("ws-fix-supersede", "main").await;
    let fid = queued_finding(&f.store).await;
    let finding = f.store.get_finding(fid).await.unwrap().unwrap();

    let suspending =
        ScriptedBackend::new(|tree| suspended_at_cap(&tree.parent().unwrap().join("session")));
    let first = run_fix(
        &support::scope(&f.store),
        f.store.test_lane(),
        &f.cfg,
        Attempt::Cold(&finding),
        &suspending,
    )
    .await
    .unwrap();
    assert_eq!(first.state, Some(JobState::Suspended), "{first:?}");
    let old = first.job_id.unwrap();
    let old_tree = f
        .cfg
        .work_root
        .join("jobs")
        .join(old.to_string())
        .join("tree");
    assert!(old_tree.is_dir());

    let finding = f.store.get_finding(fid).await.unwrap().unwrap();
    let declining =
        ScriptedBackend::writing("NOT-A-BUG.md", "Classification: wrong\nmisread the code");
    let fresh = run_fix(
        &support::scope(&f.store),
        f.store.test_lane(),
        &f.cfg,
        Attempt::Cold(&finding),
        &declining,
    )
    .await
    .unwrap();

    assert_eq!(
        fresh.outcome.as_deref(),
        Some("rejected"),
        "the fresh fix got a tree on the shared branch and ran: {fresh:?}"
    );
    let (state, reason, _) = job_state(&f.pool, old).await;
    assert_eq!(
        (state.as_str(), reason.as_deref()),
        ("suspended", Some("cap")),
        "the superseded checkpoint's row is left as it ended"
    );
    assert!(
        !old_tree.exists(),
        "the superseded chain's tree was released"
    );
}

// -- invariant 5: the previous layout's leftovers ----------------------------

/// Legacy `wt/` trees go unless a running or suspended job still uses one:
/// a half-removed leftover with no `.git`, and a real worktree still
/// registered in the clone, are both removed; the tree a suspended engage
/// of finding 5 ran in (`wt/e5`) is kept.
#[tokio::test]
async fn the_sweep_removes_legacy_trees_no_live_job_uses() {
    let f = fixture("ws-legacy", "main").await;
    let wt = f.cfg.work_root.join("wt");
    let leftover = wt.join("f57");
    std::fs::create_dir_all(leftover.join("src")).unwrap();
    std::fs::write(leftover.join("src").join("lib.rs"), "half removed\n").unwrap();
    let registered = wt.join("h9");
    git(
        &f.clone,
        &[
            "worktree",
            "add",
            "--detach",
            registered.to_string_lossy().as_ref(),
            "origin/main",
        ],
    );
    let in_use = wt.join("e5");
    std::fs::create_dir_all(&in_use).unwrap();
    sqlx::query(
        "INSERT INTO findings (id, type, repo_id, fingerprint, severity, confidence, summary, \
         status, created_at, updated_at) \
         VALUES (5, 'bug', 1, 'fp5', 'high', 0.9, 'bug 5', 'pr_open', 1000, 1000)",
    )
    .execute(&f.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO jobs (id, kind, repo_id, finding_id, state, session_file, started_at) \
         VALUES (30, 'engage', 1, 5, 'suspended', '/legacy/sessions/x/s.jsonl', 1000)",
    )
    .execute(&f.pool)
    .await
    .unwrap();
    support::point_checkpoint(&f.pool, 5, "engage", 30).await;

    let report = workspace::sweep(
        &support::admin(&f.store),
        &f.cfg.work_root,
        hunter::util::now_ms(),
        None,
    )
    .await
    .unwrap();

    assert!(!leftover.exists(), "an unreferenced leftover is removed");
    assert!(!registered.exists(), "an unreferenced worktree is removed");
    assert!(
        !git(&f.clone, &["worktree", "list", "--porcelain"]).contains("/wt/h9"),
        "and unregistered from its clone"
    );
    assert!(in_use.is_dir(), "a checkpoint's legacy tree is kept");
    assert_eq!(
        (report.legacy_trees_removed, report.legacy_trees_kept),
        (2, 1)
    );
}

/// A pass whose legacy trees a live job all keeps has nothing to remove,
/// so it takes no clone's permit for them: while it waits for a clone a
/// runner holds, every other clone stays free. Before, any pass with a
/// kept tree took every clone's permit in id order, and waiting for one
/// held all those before it.
#[tokio::test]
async fn a_sweep_that_keeps_every_legacy_tree_holds_no_clone_while_it_waits() {
    let f = fixture("ws-legacy-kept", "main").await;
    sqlx::query(
        "INSERT INTO repos (id, name, url, path, forge, default_branch, enabled, added_at) \
         VALUES (2, 'beta', 'https://example.com/beta.git', ?1, 'github', 'main', 1, 1000)",
    )
    .bind(
        f.dir
            .subdir("repos")
            .join("repo-2")
            .to_string_lossy()
            .to_string(),
    )
    .execute(&f.pool)
    .await
    .unwrap();
    let in_use = f.cfg.work_root.join("wt").join("e5");
    std::fs::create_dir_all(&in_use).unwrap();
    sqlx::query(
        "INSERT INTO findings (id, type, repo_id, fingerprint, severity, confidence, summary, \
         status, created_at, updated_at) \
         VALUES (5, 'bug', 1, 'fp5', 'high', 0.9, 'bug 5', 'pr_open', 1000, 1000)",
    )
    .execute(&f.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO jobs (id, kind, repo_id, finding_id, state, session_file, started_at) \
         VALUES (30, 'engage', 1, 5, 'suspended', '/legacy/sessions/x/s.jsonl', 1000)",
    )
    .execute(&f.pool)
    .await
    .unwrap();
    support::point_checkpoint(&f.pool, 5, "engage", 30).await;

    let held = f.store.test_lane().lock_clone(2).await.unwrap();
    let sweep = tokio::spawn({
        let (store, root) = (f.store.clone(), f.cfg.work_root.clone());
        async move {
            workspace::sweep(&support::admin(&store), &root, hunter::util::now_ms(), None).await
        }
    });
    support::until_waiting(&f.store, 2, 1).await;
    let other = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        f.store.test_lane().lock_clone(1),
    )
    .await;
    assert!(
        other.is_ok_and(|p| p.is_ok()),
        "repo 1's clone was held while the sweep waited for repo 2's"
    );

    drop(held);
    let report = sweep.await.unwrap().unwrap();
    assert!(in_use.is_dir(), "the checkpoint's legacy tree is kept");
    assert_eq!(report.legacy_trees_kept, 1);
}

/// A legacy tree to remove needs every clone's permit, and the sweep runs
/// beside admin duties that hold one for a fetch: it takes them only if
/// every one is free, and otherwise leaves the tree for the next sweep.
/// Waiting for a held clone while keeping the others would keep a job on
/// any of those waiting behind a fetch of an unrelated repo.
#[tokio::test]
async fn a_sweep_never_holds_one_clone_while_waiting_for_another() {
    let f = fixture("ws-legacy-busy", "main").await;
    sqlx::query(
        "INSERT INTO repos (id, name, url, path, forge, default_branch, enabled, added_at) \
         VALUES (2, 'beta', 'https://example.com/beta.git', ?1, 'github', 'main', 1, 1000)",
    )
    .bind(
        f.dir
            .subdir("repos")
            .join("repo-2")
            .to_string_lossy()
            .to_string(),
    )
    .execute(&f.pool)
    .await
    .unwrap();
    let leftover = f.cfg.work_root.join("wt").join("f57");
    std::fs::create_dir_all(leftover.join("src")).unwrap();
    let sweep = |store: hunter::store::Store, root: std::path::PathBuf| async move {
        workspace::sweep(&support::admin(&store), &root, hunter::util::now_ms(), None).await
    };

    let held = f.store.test_lane().lock_clone(2).await.unwrap();
    let first = tokio::spawn(sweep(f.store.clone(), f.cfg.work_root.clone()));
    // Its per-clone pass waits for repo 2 holding nothing; before that,
    // the legacy step must not have waited for repo 2 holding repo 1.
    support::until_waiting(&f.store, 2, 1).await;
    let other = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        f.store.test_lane().lock_clone(1),
    )
    .await;
    assert!(
        other.is_ok_and(|p| p.is_ok()),
        "repo 1's clone was held while the sweep waited for repo 2's"
    );
    drop(held);
    let report = first.await.unwrap().unwrap();
    assert!(leftover.is_dir(), "removed while a clone was busy");
    assert_eq!(report.legacy_trees_removed, 0);

    let report = sweep(f.store.clone(), f.cfg.work_root.clone())
        .await
        .unwrap();
    assert!(!leftover.exists(), "the next sweep removes it");
    assert_eq!(report.legacy_trees_removed, 1);
}

// -- invariant 6: a tree that cannot be made ---------------------------------

/// A cold job whose tree cannot be created is recorded `failed` with the
/// reason, leaves no workspace directory behind, and is counted on its
/// work item under the fixed key. Here `jobs/` is a file, so no chain
/// directory can be made under it.
#[tokio::test]
async fn a_cold_job_whose_tree_cannot_be_made_fails_and_leaves_nothing() {
    let f = fixture("ws-no-tree", "main").await;
    std::fs::create_dir_all(&f.cfg.work_root).unwrap();
    std::fs::write(f.cfg.work_root.join("jobs"), "not a directory").unwrap();
    let row = f.store.get_repo_by_id(1).await.unwrap().unwrap();
    let backend = ScriptedBackend::new(|_| panic!("nothing may run without a tree"));

    let summary = run_test_gap(
        &support::scope(&f.store),
        f.store.test_lane(),
        &f.cfg,
        Attempt::Cold(&row),
        &backend,
    )
    .await
    .unwrap();

    assert_eq!(summary.state, Some(JobState::Failed), "{summary:?}");
    let job = summary
        .job_id
        .expect("the job row exists and records the failure");
    let (state, _, notes) = job_state(&f.pool, job).await;
    assert_eq!(state, "failed");
    assert!(
        notes
            .as_deref()
            .is_some_and(|n| n.contains("workspace not created")),
        "{notes:?}"
    );
    assert!(
        !f.cfg.work_root.join("jobs").join(job.to_string()).is_dir(),
        "no half-made workspace may be left"
    );
    let streak = f
        .store
        .repo_work_streak(1, hunter::domain::RepoWorkKind::TestGap)
        .await
        .unwrap();
    assert_eq!(
        (streak.streak, streak.last_failure.as_deref()),
        (1, Some("workspace not created"))
    );
    assert_eq!(summary.outcome.as_deref(), Some("retry"));
}

/// Creating a workspace that already exists is refused, and the existing
/// directory is left exactly as it was. A job id is brand new when its
/// workspace is made, so a directory already there belongs to something
/// else — and a cold worker started against a session directory that
/// holds a transcript would be continued by omp's `autoResume`.
#[tokio::test]
async fn creating_over_an_existing_workspace_is_refused() {
    let f = fixture("ws-exists", "main").await;
    let ws = Workspace::for_chain(&f.cfg.work_root, &f.clone, 7);
    std::fs::create_dir_all(&ws.session).unwrap();
    std::fs::write(ws.session.join("other.jsonl"), "someone else's\n").unwrap();

    let made = create(
        &f,
        &f.cfg.work_root,
        7,
        TreeSpec::Detached {
            at: "origin/main".to_owned(),
        },
    )
    .await;

    assert!(made.is_err(), "{made:?}");
    assert!(!ws.tree.exists());
    assert_eq!(
        std::fs::read_to_string(ws.session.join("other.jsonl")).unwrap(),
        "someone else's\n"
    );
}

// -- the clone is fetch-only -------------------------------------------------

/// A cold job fetches the clone and builds its tree at the fetched tip,
/// but never checks out or pulls in the clone itself: the clone's HEAD is
/// not anyone's working tree any more, and the worker is pointed at its
/// chain's tree, not at the clone.
#[tokio::test]
async fn a_cold_job_fetches_the_clone_but_never_moves_its_checkout() {
    let f = fixture("ws-fetch-only", "main").await;
    let before = git(&f.clone, &["rev-parse", "HEAD"]).trim().to_owned();
    let moved = advance_origin(&f.dir, &f.repo.origin);
    let row = f.store.get_repo_by_id(1).await.unwrap().unwrap();
    let backend = StagedBackend::new(|_, _| RunResult {
        exit_code: Some(0),
        killed_reason: None,
        tokens_new: 1_000,
        tokens_worked: 1_000,
        calls: 1,
        session_file: None,
        duration_s: 1.0,
        stdout_tail: String::new(),
        usage_delta: None,
    });

    run_hunt(
        &support::scope(&f.store),
        f.store.test_lane(),
        &f.cfg,
        Attempt::Cold(&row),
        &backend,
    )
    .await
    .unwrap();

    let seen = backend.only_run();
    assert_eq!(seen.head, moved, "the tree is built at the fetched tip");
    assert_eq!(
        git(&f.clone, &["rev-parse", "HEAD"]).trim(),
        before,
        "the clone's own checkout never moves"
    );
    assert!(
        seen.prompt.contains(seen.tree.to_string_lossy().as_ref()),
        "the playbook names the chain's tree, not the stale clone: {}",
        seen.prompt
    );
}

// -- fix: a suspension is not a failure --------------------------------------

/// A fix whose worker concluded before the cap stopped it — here it left
/// its verdict — keeps no checkpoint: the finding left the fix's tier, so
/// nothing could ever resume it, and a checkpoint kept around would pin
/// its tree and be offered every cycle. The job row stays `suspended`, as
/// the attempt ended. Every status a decline can land at counts, not only
/// `rejected`.
#[tokio::test]
async fn a_suspended_fix_whose_work_concluded_keeps_no_checkpoint_and_is_released() {
    for (report, outcome) in [
        ("Classification: wrong\nmisread the code", "rejected"),
        ("Classification: superseded\nfixed by abc1234", "superseded"),
        ("Classification: unwanted\nCI pins Node 24", "wontfix"),
        ("misread the code", "new"),
    ] {
        let f = fixture("ws-fix-concluded", "main").await;
        let fid = queued_finding(&f.store).await;
        let finding = f.store.get_finding(fid).await.unwrap().unwrap();
        let concluded = ScriptedBackend::new(move |tree| {
            std::fs::write(tree.join("NOT-A-BUG.md"), report).unwrap();
            suspended_at_cap(&tree.parent().unwrap().join("session"))
        });

        let summary = run_fix(
            &support::scope(&f.store),
            f.store.test_lane(),
            &f.cfg,
            Attempt::Cold(&finding),
            &concluded,
        )
        .await
        .unwrap();

        assert_eq!(summary.outcome.as_deref(), Some(outcome));
        let job = summary.job_id.unwrap();
        assert_eq!(job_state(&f.pool, job).await.0, "suspended", "{outcome}");
        assert!(
            f.store.list_resumable_jobs().await.unwrap().is_empty(),
            "{outcome}"
        );
        assert!(
            !f.cfg
                .work_root
                .join("jobs")
                .join(job.to_string())
                .join("tree")
                .exists(),
            "{outcome}"
        );
    }
}

// -- harvest keeps a suspended tree ------------------------------------------

/// Minimal `gh pr view --json` payload that `view_pr_engage` can parse.
const PR_VIEW_JSON: &str = r#"{"state":"MERGED","mergeable":"MERGEABLE","title":"a fix","body":"because","comments":[],"reviews":[],"statusCheckRollup":[],"headRefName":"feature","headRefOid":"deadbeef"}"#;

/// A suspended harvest keeps its tree for the resume. The harvest used
/// to remove its worktree after every run, suspended or not, so no
/// harvest suspension could ever be continued.
#[tokio::test]
async fn a_suspended_harvest_keeps_its_tree() {
    let bins = FakeBins::acquire("ws-harvest");
    bins.ok("gh", PR_VIEW_JSON);
    let f = fixture("ws-harvest", "main").await;
    let url = "https://github.com/acme/widget";
    sqlx::query("UPDATE repos SET url = ?1 WHERE id = 1")
        .bind(url)
        .execute(&f.pool)
        .await
        .unwrap();
    support::record_origin(&f.clone, url);
    let fid = queued_finding(&f.store).await;
    sqlx::query(
        "INSERT INTO pr_state (finding_id, pr_number, state, synced_at) \
         VALUES (?1, 7, 'MERGED', 1)",
    )
    .bind(fid)
    .execute(&f.pool)
    .await
    .unwrap();
    f.store
        .set_finding_status(fid, hunter::domain::FindingStatus::Merged)
        .await
        .unwrap();
    std::fs::write(
        f.dir.join("playbooks").join("harvest.md"),
        "harvest {{WORKTREE}}\n",
    )
    .unwrap();
    let finding = f.store.get_finding(fid).await.unwrap().unwrap();
    let suspending =
        ScriptedBackend::new(|tree| suspended_at_cap(&tree.parent().unwrap().join("session")));

    let summary = hunter::scheduler::run_harvest(
        &support::scope(&f.store),
        f.store.test_lane(),
        &f.cfg,
        Attempt::Cold(&finding),
        &suspending,
    )
    .await
    .unwrap();

    assert_eq!(summary.state, Some(JobState::Suspended), "{summary:?}");
    let tree = f
        .cfg
        .work_root
        .join("jobs")
        .join(summary.job_id.unwrap().to_string())
        .join("tree");
    assert!(tree.is_dir(), "the suspended harvest's tree is its resume");
}

// -- the previous layout's transcripts ---------------------------------------

/// Stamp a directory's mtime `age_ms` into the past.
fn age_dir(dir: &Path, age_ms: i64) {
    let when = std::time::SystemTime::now()
        - std::time::Duration::from_millis(u64::try_from(age_ms).unwrap());
    std::fs::File::open(dir)
        .and_then(|d| d.set_modified(when))
        .unwrap();
}

/// Legacy per-run transcript directories go once past retention — aged by
/// the finish time of the job that recorded a transcript there, else by
/// the directory's mtime — and never while a live job recorded one there.
#[tokio::test]
async fn the_sweep_ages_out_legacy_session_dirs_no_live_job_recorded() {
    let f = fixture("ws-legacy-sessions", "main").await;
    let now = hunter::util::now_ms();
    let old = SESSION_RETENTION_MS + 86_400_000;
    let sessions = f.cfg.work_root.join("sessions");
    let dir_of = |name: &str| {
        let d = sessions.join(name);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("s.jsonl"), format!("{USAGE}\n")).unwrap();
        d
    };
    let stale = dir_of("stale");
    let recent = dir_of("recent");
    let live = dir_of("live");
    let finished_long_ago = dir_of("finished-long-ago");
    for d in [&stale, &live] {
        age_dir(d, old);
    }
    for (id, state, finished, dir) in [
        (40, "suspended", now - old, &live),
        (41, "done", now - old, &finished_long_ago),
    ] {
        sqlx::query(
            "INSERT INTO jobs (id, kind, repo_id, state, session_file, started_at, \
             finished_at) VALUES (?1, 'hunt', 1, ?2, ?3, 1000, ?4)",
        )
        .bind(id)
        .bind(state)
        .bind(dir.join("s.jsonl").to_string_lossy().to_string())
        .bind(finished)
        .execute(&f.pool)
        .await
        .unwrap();
    }

    let report = workspace::sweep(&support::admin(&f.store), &f.cfg.work_root, now, None)
        .await
        .unwrap();

    assert!(!stale.exists(), "unreferenced and old by mtime");
    assert!(
        !finished_long_ago.exists(),
        "aged by its job's finish time, whatever the mtime says"
    );
    assert!(recent.exists(), "inside retention");
    assert!(
        live.exists(),
        "a suspended job's transcript is never removed"
    );
    assert_eq!(report.legacy_sessions_removed, 2);
}

// -- Renovate scans a tree at the fetched tip --------------------------------

/// The zero-token Renovate scan reads the manifests of a throwaway tree at
/// the freshly fetched default branch, not the clone's stale checkout, and
/// the tree is gone once the scan is.
#[tokio::test]
async fn renovate_scans_a_tree_at_the_fetched_tip() {
    let bins = FakeBins::acquire("ws-renovate");
    let f = fixture("ws-renovate", "main").await;
    advance_origin(&f.dir, &f.repo.origin);
    let seen_cwd = f.dir.join("renovate-cwd");
    let seen_ls = f.dir.join("renovate-ls");
    // Fails after recording, so Renovate has no answer; what matters here
    // is where it was run.
    bins.script(
        "renovate",
        &format!(
            "pwd > '{}'\nls > '{}'\nexit 1",
            seen_cwd.display(),
            seen_ls.display()
        ),
    );
    let row = f.store.get_repo_by_id(1).await.unwrap().unwrap();

    hunter::scheduler::scan_dependencies(
        f.store.test_lane(),
        &support::admin(&f.store),
        &f.cfg,
        &row,
    )
    .await
    .unwrap();

    let scan = f.cfg.work_root.join("scan").join("repo-1");
    let cwd = std::fs::read_to_string(&seen_cwd).expect("renovate ran");
    assert_eq!(
        Path::new(cwd.trim()),
        scan.canonicalize().unwrap_or(scan.clone())
    );
    assert!(
        std::fs::read_to_string(&seen_ls)
            .unwrap()
            .lines()
            .any(|l| l == "LATER.md"),
        "the scan sees the fetched tip, which only origin has"
    );
    assert!(!scan.exists(), "the scan tree does not outlive the scan");
}

/// Renovate's lookups go to the network, so the scan holds the clone only
/// to make and remove its tree: while Renovate runs, another lane gets
/// the clone at once, and the sweep, under that same permit, keeps the
/// live scan tree.
#[tokio::test]
async fn renovate_runs_holding_no_clone_and_the_sweep_keeps_its_tree() {
    let bins = FakeBins::acquire("ws-renovate-free");
    let f = fixture("ws-renovate-free", "main").await;
    let started = f.dir.join("renovate-started");
    let release = f.dir.join("renovate-release");
    bins.script(
        "renovate",
        &format!(
            // Bounded, so a failing assertion below cannot leave it waiting.
            "touch '{}'\ni=0\nwhile [ ! -e '{}' ] && [ $i -lt 200 ]; do sleep 0.05; i=$((i+1)); done\nexit 1",
            started.display(),
            release.display()
        ),
    );
    let row = f.store.get_repo_by_id(1).await.unwrap().unwrap();
    let scan = f.cfg.work_root.join("scan").join("repo-1");

    let admin = support::admin(&f.store);
    let runner = hunter::scheduler::scan_dependencies(f.store.test_lane(), &admin, &f.cfg, &row);
    let meanwhile = async {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while !started.exists() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("renovate started");
        let free = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            f.store.test_lane().lock_clone(1),
        )
        .await;
        assert!(
            free.is_ok_and(|p| p.is_ok()),
            "the clone is held while Renovate runs"
        );
        workspace::sweep(
            &support::admin(&f.store),
            &f.cfg.work_root,
            hunter::util::now_ms(),
            None,
        )
        .await
        .unwrap();
        assert!(scan.is_dir(), "the sweep removed a live scan tree");
        std::fs::write(&release, "").unwrap();
    };
    let (ran, ()) = tokio::join!(runner, meanwhile);
    ran.unwrap();
    assert!(!scan.exists(), "the scan tree does not outlive the scan");
}

/// A clone moved to another disk, `repos/repo-<id>` a link to it: the
/// sweep measures and clears its build caches through the link, and the
/// link stays.
#[tokio::test]
async fn the_sweep_caps_a_clone_reached_through_a_link() {
    let f = own_clone_fixture("ws-cache-clone-link").await;
    let moved = f.dir.subdir("other-disk").join("repo-1");
    std::fs::rename(&f.clone, &moved).unwrap();
    std::os::unix::fs::symlink(&moved, &f.clone).unwrap();
    let caches = add_build_caches(&f.clone);

    let report = sweep_with_cap(&f, 1).await;

    assert_eq!(report.caches_cleared, 1, "{report:?}");
    assert!(caches.iter().all(|c| !c.exists()));
    assert!(std::fs::symlink_metadata(&f.clone).unwrap().is_symlink());
}
