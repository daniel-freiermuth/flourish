#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
//! `run_fix` — worktree setup.
//!
//! The branch a fix job works on is named after the finding, so it is the
//! same name on every attempt. Any attempt that ends without deleting the
//! branch (the reclaim path only fires when the worktree *directory* is
//! still there) leaves `git worktree add -b` failing with "a branch named
//! ... already exists" — on that cycle and on every cycle after it, since
//! nothing about waiting changes it. Observed 2026-09-15: five
//! consecutive cycles two minutes apart, all for finding 3304, ended only
//! by restarting the daemon.

mod support;

use hunter::config::Config;
use hunter::domain::{FindingJobKind, ForgeName, HoldReason, JobKind, JobState, ReleaseAction};
use hunter::scheduler::{Attempt, Resumed};
use hunter::store::{FindingInsert, WorkStreak};
use support::{GitRepo, ScriptedBackend, TempDir, fresh_store, git};

const REPO_URL: &str = "https://github.com/acme/widget";
/// Matches the slug `run_fix` derives from the finding summary below and
/// its id, 2 behind the fixture's bystander.
const BRANCH: &str = "fix/a-real-bug-2";

struct Fixture {
    cfg: Config,
    store: hunter::store::Store,
    fid: i64,
    repo_dir: std::path::PathBuf,
    db: std::path::PathBuf,
    /// Last, so the directory outlives the Store's SQLite pool. See
    /// `runner_engage_test` for why, and for what it does not fix.
    _dir: TempDir,
}

/// A repo with a queued bug finding — the state `run_fix` expects.
async fn fixture(label: &str) -> Fixture {
    fixture_on(label, REPO_URL, ForgeName::Github).await
}

/// [`fixture`] for a repo registered under `url` on `forge`.
async fn fixture_on(label: &str, url: &str, forge: ForgeName) -> Fixture {
    let dir = TempDir::new(label);
    let repo = GitRepo::with_branch(&dir, "some-other-branch");
    let (db, store) = fresh_store(&dir, "fix").await;

    let repos_root = dir.path().join("repos");
    std::fs::create_dir_all(&repos_root).unwrap();
    let rid = store
        .add_repo("widget", url, &repos_root, &repo.default_branch, forge)
        .await
        .unwrap();
    let repo_dir = hunter::store::Store::repo_dir(&repos_root, rid);
    std::fs::rename(&repo.work, &repo_dir).unwrap();
    support::record_origin(&repo_dir, url);
    // The row names a checkout elsewhere, which hunter never looks at.
    support::point_row_elsewhere(&db, rid, &repo_dir).await;
    // No test reaches a forge. A push or `ls-remote` to the repo's URL that
    // a test does not route ([`route_push`]) lands on a path that does not
    // exist, failing at once and offline, as a refusing forge would. Keyed
    // on the scheme alone, so a test's own route for the URL is the longer
    // match and wins.
    git(
        &repo_dir,
        &[
            "config",
            &format!("url.{}/.insteadOf", dir.path().join("no-forge").display()),
            "https://",
        ],
    );

    // Filed first and left `new`, so the finding under fix is not id 1: a
    // write aimed at the wrong finding id lands on this one, not on the
    // finding the test then reads back.
    store
        .upsert_finding(
            rid,
            &FindingInsert {
                fingerprint: "fp-bystander".to_owned(),
                file: "src/other.rs".to_owned(),
                severity: hunter::domain::Severity::Low,
                confidence: 0.5,
                summary: "a bystander".to_owned(),
                ..Default::default()
            },
            "bug",
            None,
        )
        .await
        .unwrap();
    let (fid, _) = store
        .upsert_finding(
            rid,
            &FindingInsert {
                fingerprint: "fp-fix-1".to_owned(),
                file: "src/lib.rs".to_owned(),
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
        .set_finding_status(fid, hunter::domain::FindingStatus::Queued)
        .await
        .unwrap();

    // Hermetic stub: the scripted worker ignores the prompt, so all the
    // template has to do is render.
    let playbooks = dir.subdir("playbooks");
    std::fs::write(playbooks.join("fix.md"), "fix {{WORKTREE}}\n").unwrap();
    let mut cfg = support::load_config(dir.path());
    cfg.work_root = dir.path().to_owned();
    Fixture {
        _dir: dir,
        cfg,
        store,
        fid,
        repo_dir,
        db,
    }
}

/// The regression: a leftover branch from an abandoned attempt, with no
/// worktree registered for it, must not wedge every later attempt.
#[tokio::test]
async fn leftover_branch_without_a_worktree_does_not_wedge_the_fix() {
    let f = fixture("fix-leftover-branch").await;
    git(&f.repo_dir, &["branch", BRANCH, "main"]);

    let finding = f.store.get_finding(f.fid).await.unwrap().unwrap();
    // Declining needs no forge: the run ends at NOT-A-BUG.md, so what is
    // under test is the worktree setup that precedes it.
    let backend =
        ScriptedBackend::writing("NOT-A-BUG.md", "Classification: wrong\nmisread the code");
    let summary = hunter::scheduler::run_fix(
        &support::scope(&f.store),
        f.store.test_lane(),
        &f.cfg,
        Attempt::Cold(&finding),
        &backend,
    )
    .await
    .expect("a leftover branch is reclaimable, not a permanent failure");

    assert_eq!(summary.branch.as_deref(), Some(BRANCH));
    assert_eq!(
        summary.outcome.as_deref(),
        Some("rejected"),
        "the worker ran and its verdict was recorded: {summary:?}"
    );
}

/// The same branch, still checked out by a registration whose tree is
/// gone and which git left locked: what a daemon killed during
/// `git worktree add` leaves behind. `prune` skips a locked worktree and
/// `branch -D` refuses a checked-out branch, so without unlocking it every
/// later attempt failed (observed 2026-09-29: 400 cycles, finding 3949).
#[tokio::test]
async fn leftover_branch_held_by_a_killed_worktree_add_does_not_wedge_the_fix() {
    let f = fixture("fix-locked-leftover").await;
    let tree = f.cfg.work_root.join("jobs").join("999").join("tree");
    let t = tree.to_string_lossy();
    git(&f.repo_dir, &["worktree", "add", "-b", BRANCH, &t, "main"]);
    git(
        &f.repo_dir,
        &["worktree", "lock", "--reason", "initializing", &t],
    );
    std::fs::remove_dir_all(tree.parent().unwrap()).unwrap();

    let finding = f.store.get_finding(f.fid).await.unwrap().unwrap();
    let backend =
        ScriptedBackend::writing("NOT-A-BUG.md", "Classification: wrong\nmisread the code");
    let summary = hunter::scheduler::run_fix(
        &support::scope(&f.store),
        f.store.test_lane(),
        &f.cfg,
        Attempt::Cold(&finding),
        &backend,
    )
    .await
    .unwrap();

    assert_eq!(
        summary.outcome.as_deref(),
        Some("rejected"),
        "the worker ran and its verdict was recorded: {summary:?}"
    );
}

/// The same run with no leftover branch, so the test above is known to be
/// asserting on a difference rather than on a path that always works.
#[tokio::test]
async fn clean_repo_runs_the_fix() {
    let f = fixture("fix-clean").await;

    let finding = f.store.get_finding(f.fid).await.unwrap().unwrap();
    let backend =
        ScriptedBackend::writing("NOT-A-BUG.md", "Classification: wrong\nmisread the code");
    let summary = hunter::scheduler::run_fix(
        &support::scope(&f.store),
        f.store.test_lane(),
        &f.cfg,
        Attempt::Cold(&finding),
        &backend,
    )
    .await
    .unwrap();

    assert_eq!(summary.outcome.as_deref(), Some("rejected"));
    let rid = f.store.get_finding(f.fid).await.unwrap().unwrap().repo_id;
    support::assert_repo_elsewhere_untouched(&f.store, rid);
}

/// A cycle hands a queued finding to the fix runner: the same fix as
/// above, picked and dispatched by `run_cycle` rather than called direct.
#[tokio::test]
async fn a_cycle_runs_the_queued_fix() {
    let f = fixture("fix-cycle").await;
    let backend =
        ScriptedBackend::writing("NOT-A-BUG.md", "Classification: wrong\nmisread the code");

    let summary =
        hunter::scheduler::run_cycle(&mut support::jobs(&f.store), &f.cfg, &backend, None).await;

    assert_eq!(summary.finding_id, Some(f.fid), "{summary:?}");
    assert_eq!(summary.outcome.as_deref(), Some("rejected"), "{summary:?}");
}

/// A fix chain the selection gives up hands the work back to the fix tier
/// in the same cycle, so the fresh fix it starts builds its tree on the
/// finding's branch while the given-up chain's tree still has that branch
/// checked out. Nothing superseded the chain (giving up dropped its
/// checkpoint already), so unless the give-up's tree is released first,
/// `worktree add -b` fails, the fresh fix is recorded as an unmade tree,
/// and that failure resets the give-up streak that should hold the work.
#[tokio::test]
async fn a_fix_started_where_its_chain_was_given_up_gets_a_tree() {
    let f = fixture("fix-after-give-up").await;
    let capped = ScriptedBackend::staged(|tree, _| {
        let session = tree.parent().unwrap().join("session/session.jsonl");
        std::fs::write(
            &session,
            "{\"message\":{\"role\":\"assistant\",\"usage\":{\"input\":1000,\"output\":100}}}\n",
        )
        .unwrap();
        let mut result = support::done();
        result.exit_code = None;
        result.killed_reason = Some("cap".to_owned());
        result.session_file = Some(session.to_string_lossy().into_owned());
        result
    });
    // A cold attempt and three resumes, each a cap suspension: the chain
    // is at the attempt ceiling.
    for cycle in 0..4 {
        let summary =
            hunter::scheduler::run_cycle(&mut support::jobs(&f.store), &f.cfg, &capped, None).await;
        assert_eq!(
            summary.outcome.as_deref(),
            Some("suspended"),
            "cycle {cycle}: {summary:?}"
        );
    }
    let chain_tree = capped.runs()[0].tree.clone();
    assert!(chain_tree.is_dir(), "the suspended chain keeps its tree");

    let backend =
        ScriptedBackend::writing("NOT-A-BUG.md", "Classification: wrong\nmisread the code");
    let summary =
        hunter::scheduler::run_cycle(&mut support::jobs(&f.store), &f.cfg, &backend, None).await;

    assert_eq!(summary.finding_id, Some(f.fid), "{summary:?}");
    assert_eq!(
        summary.outcome.as_deref(),
        Some("rejected"),
        "the fresh fix got its tree and ran: {summary:?}"
    );
    assert_eq!(backend.runs().len(), 1);
    assert_ne!(
        backend.runs()[0].tree,
        chain_tree,
        "a fresh chain's own tree"
    );
    assert!(
        !chain_tree.exists(),
        "the given-up chain's tree is released"
    );
}

/// A fix whose tree can never be created -- here the repo names a
/// default branch origin does not have -- is a failed fix attempt like any
/// other: it stays `queued` for the retry and, after
/// `MAX_CONSECUTIVE_SAME_FAILURE` (3) of them in a row, is held as stuck
/// (`blocked`). Left `queued` with nothing counted, `pick_next` (oldest queued
/// first) would re-pick it every cycle and no other queued fix would run.
#[tokio::test]
async fn a_tree_that_can_never_be_made_ends_held_as_stuck() {
    use hunter::domain::FindingStatus;

    let f = fixture("fix-never-a-tree").await;
    let rid = f.store.get_finding(f.fid).await.unwrap().unwrap().repo_id;
    f.store
        .update_repo(
            rid,
            &hunter::store::RepoUpdate {
                default_branch: Some("no-such-branch".to_owned()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let never = ScriptedBackend::new(|_| panic!("nothing may run without a tree"));

    let mut outcomes = Vec::new();
    for attempt in 1..=3 {
        let finding = f.store.get_finding(f.fid).await.unwrap().unwrap();
        assert_eq!(
            finding.status,
            FindingStatus::Queued,
            "before attempt {attempt}"
        );
        let summary = hunter::scheduler::run_fix(
            &support::scope(&f.store),
            f.store.test_lane(),
            &f.cfg,
            Attempt::Cold(&finding),
            &never,
        )
        .await
        .unwrap();
        assert!(
            summary
                .failure
                .as_deref()
                .is_some_and(|r| r.starts_with("workspace not created")),
            "{summary:?}"
        );
        assert_eq!(summary.finding_id, Some(f.fid), "{summary:?}");
        outcomes.push(summary.outcome.unwrap_or_default());
    }

    assert_eq!(outcomes, ["requeued", "requeued", "held"]);
    let finding = f.store.get_finding(f.fid).await.unwrap().unwrap();
    assert_eq!(
        finding.status,
        FindingStatus::Queued,
        "a hold keeps the status"
    );
    let hold = held(&f).await.expect("held at the limit");
    assert_eq!(hold.reason, HoldReason::Stuck);
    assert!(
        hold.detail.starts_with("workspace not created") && hold.detail.contains("no-such-branch"),
        "{hold:?}"
    );
    // No worker ever ran, so there is no checkpoint to continue: the
    // operator can restart it, not continue it.
    assert_eq!(hold.checkpoint_job_id, None);
    assert!(
        !hold.actions().contains(&ReleaseAction::Continue),
        "{hold:?}"
    );
    assert!(hold.actions().contains(&ReleaseAction::Restart), "{hold:?}");
}

// ---------------------------------------------------------------------------
// The cap the job is granted
// ---------------------------------------------------------------------------

/// The granted cap is the backend's headroom, unaltered.
///
/// It used to be `min(config cap, headroom)`, the config number being a
/// hand-picked constant (`fix.capNewTokens`, default 150 000). Such a
/// constant drifts below what the jobs it governs actually cost and then
/// kills work the ramp had already found room for, while the ramp's own
/// headroom — computed from live window state — bounds the same spend
/// correctly. Two bounds, one of them blind.
#[tokio::test]
async fn granted_cap_is_the_backend_headroom_verbatim() {
    let f = fixture("fix-cap-verbatim").await;

    let finding = f.store.get_finding(f.fid).await.unwrap().unwrap();
    // Deliberately above every cap the config used to impose, so a
    // surviving min() shows up as the config number instead.
    let backend =
        ScriptedBackend::writing("NOT-A-BUG.md", "Classification: wrong\nmisread the code")
            .granting(Some(777_000));
    hunter::scheduler::run_fix(
        &support::scope(&f.store),
        f.store.test_lane(),
        &f.cfg,
        Attempt::Cold(&finding),
        &backend,
    )
    .await
    .unwrap();

    let jobs = f.store.list_jobs(10).await.unwrap();
    assert_eq!(
        jobs[0].job.cap_tokens,
        Some(777_000),
        "the job must run under the headroom the backend granted"
    );
}

/// A backend that grants no ceiling leaves the job with no token bound:
/// NULL in `jobs.cap_tokens`, `maxWallS` the only remaining stop
/// condition. The old fallback turned "the ramp sees no reason to bound
/// this" into "bound it at the config cap".
#[tokio::test]
async fn backend_without_a_ceiling_leaves_the_job_unbounded() {
    let f = fixture("fix-cap-none").await;

    let finding = f.store.get_finding(f.fid).await.unwrap().unwrap();
    let backend =
        ScriptedBackend::writing("NOT-A-BUG.md", "Classification: wrong\nmisread the code")
            .granting(None);
    hunter::scheduler::run_fix(
        &support::scope(&f.store),
        f.store.test_lane(),
        &f.cfg,
        Attempt::Cold(&finding),
        &backend,
    )
    .await
    .unwrap();

    let jobs = f.store.list_jobs(10).await.unwrap();
    assert_eq!(
        jobs[0].job.cap_tokens, None,
        "no headroom bound means no token bound, not the config's"
    );
}

/// A fix whose tree cannot be made goes back to `queued`, not stranded
/// in `fixing` until the next daemon restart.
#[tokio::test]
async fn fix_whose_tree_cannot_be_made_returns_the_finding_to_queued() {
    let f = fixture("fix-no-tree").await;
    // The first job's workspace is already taken, so creating it is refused.
    let taken = f.cfg.work_root.join("jobs").join("1").join("session");
    std::fs::create_dir_all(&taken).unwrap();
    std::fs::write(taken.join("other.jsonl"), "someone else's\n").unwrap();

    let finding = f.store.get_finding(f.fid).await.unwrap().unwrap();
    let never = ScriptedBackend::new(|_| panic!("nothing may run without a tree"));
    let summary = hunter::scheduler::run_fix(
        &support::scope(&f.store),
        f.store.test_lane(),
        &f.cfg,
        Attempt::Cold(&finding),
        &never,
    )
    .await
    .unwrap();
    assert_eq!(summary.state, Some(hunter::domain::JobState::Failed));
    let finding = f.store.get_finding(f.fid).await.unwrap().unwrap();
    assert_eq!(finding.status.as_str(), "queued");
}

/// The shipping path: a finished fix is pushed and its draft PR recorded,
/// both for a new PR and for the "already exists" recovery.
#[tokio::test]
async fn a_finished_fix_ships_and_records_its_draft_pr() {
    const URL: &str = "https://github.com/acme/widget/pull/42";
    for case in ["created", "exists"] {
        let bins = support::FakeBins::acquire("fix-ship");
        let f = fixture("fix-ship").await;
        // The commits to ship are counted against origin's default branch;
        // a local `main` must not stand in for it.
        git(&f.repo_dir, &["checkout", "--detach"]);
        git(&f.repo_dir, &["branch", "-D", "main"]);
        // Push to the fixture's bare origin instead of the forge.
        let origin = git(&f.repo_dir, &["remote", "get-url", "origin"]);
        git(
            &f.repo_dir,
            &[
                "config",
                &format!("url.{}.insteadOf", origin.trim()),
                REPO_URL,
            ],
        );
        if case == "created" {
            bins.ok("gh", URL);
        } else {
            bins.fail("gh", 1, &format!("a pull request already exists: {URL}"));
        }
        let worker = ScriptedBackend::new(|tree| {
            std::fs::write(tree.join("fix.txt"), "fixed\n").unwrap();
            git(tree, &["add", "fix.txt"]);
            git(tree, &["commit", "-m", "fix it"]);
            std::fs::write(tree.join("PR-DESCRIPTION.md"), "the fix").unwrap();
            support::done()
        });
        let finding = f.store.get_finding(f.fid).await.unwrap().unwrap();
        let summary = hunter::scheduler::run_fix(
            &support::scope(&f.store),
            f.store.test_lane(),
            &f.cfg,
            Attempt::Cold(&finding),
            &worker,
        )
        .await
        .unwrap();

        assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{case}");
        assert_eq!(
            summary.kind,
            Some(hunter::domain::FindingJobKind::Fix.into()),
            "{case}"
        );
        assert_eq!(summary.finding_id, Some(f.fid), "{case}");
        assert_eq!(
            summary.tokens_new,
            Some(support::done().tokens_new),
            "{case}"
        );
        assert_eq!(summary.pr_url.as_deref(), Some(URL), "{case}");
        let finding = f.store.get_finding(f.fid).await.unwrap().unwrap();
        assert_eq!(finding.status.as_str(), "pr_open", "{case}");
        assert_eq!(finding.pr_url.as_deref(), Some(URL), "{case}");
        drop(bins);
    }
}

/// A verdict that lands after `pick_next` read the finding wins: the stale
/// fix creates no job, so it neither overwrites the operator's rejection
/// with `fixing` nor continues the checkpoint, which stays resumable if the
/// operator changes their mind.
#[tokio::test]
async fn verdict_after_selection_stops_the_fix_before_its_job() {
    let f = fixture("fix-stale-selection").await;
    let capped = ScriptedBackend::staged(|tree, _| {
        let session = tree.parent().unwrap().join("session/session.jsonl");
        std::fs::write(
            &session,
            "{\"message\":{\"role\":\"assistant\",\"usage\":{\"input\":1000,\"output\":100,\"cacheWrite\":0}}}\n",
        )
        .unwrap();
        let mut result = support::done();
        result.exit_code = None;
        result.killed_reason = Some("cap".to_owned());
        result.session_file = Some(session.to_string_lossy().into_owned());
        result
    });
    let finding = f.store.get_finding(f.fid).await.unwrap().unwrap();
    let summary = hunter::scheduler::run_fix(
        &support::scope(&f.store),
        f.store.test_lane(),
        &f.cfg,
        Attempt::Cold(&finding),
        &capped,
    )
    .await
    .unwrap();
    assert_eq!(summary.outcome.as_deref(), Some("suspended"));
    let Some(hunter::scheduler::Candidate::Resume { plan, .. }) =
        hunter::scheduler::pick_next(&support::scope(&f.store), &f.cfg, None)
            .await
            .unwrap()
    else {
        panic!("a cap suspension must resume");
    };
    let stale = Resumed::load(&f.store, &plan).await.unwrap();
    f.store
        .set_finding_verdict(
            f.fid,
            hunter::domain::FindingStatus::Rejected,
            "not worth it",
        )
        .await
        .unwrap();

    let never = ScriptedBackend::new(|_| panic!("a rejected finding must not run"));
    let result = hunter::scheduler::run_fix(
        &support::scope(&f.store),
        f.store.test_lane(),
        &f.cfg,
        Attempt::Resume(&stale),
        &never,
    )
    .await
    .unwrap();
    assert!(result.skipped.is_some());
    assert!(result.job_id.is_none());
    assert_eq!(
        result.kind,
        Some(hunter::domain::FindingJobKind::Fix.into()),
        "the cycle status line names the skipped kind"
    );
    let finding = f.store.get_finding(f.fid).await.unwrap().unwrap();
    assert_eq!(finding.status.as_str(), "rejected");
    assert_eq!(finding.verdict_reason.as_deref(), Some("not worth it"));

    // The verdict took the finding out of the fix's tier, which ends the
    // work item: queued again, the fix starts over.
    f.store
        .set_finding_status(f.fid, hunter::domain::FindingStatus::Queued)
        .await
        .unwrap();
    let picked = hunter::scheduler::pick_next(&support::scope(&f.store), &f.cfg, None)
        .await
        .unwrap();
    assert!(
        matches!(
            picked,
            Some(hunter::scheduler::Candidate::Finding { finding_id, .. }) if finding_id == f.fid
        ),
        "{picked:?}"
    );
    let job = summary.job_id.unwrap();
    let row = f.store.jobs_by_finding(f.fid).await.unwrap();
    let row = row.iter().find(|j| j.id == job).unwrap();
    assert_eq!(
        row.state,
        hunter::domain::JobState::Suspended,
        "left as it ended"
    );
}

/// Stage an implemented fix plus durable reports and its metered transcript,
/// whose worker then writes `BLOCKED.md`.
async fn held_fixture() -> (
    Fixture,
    ScriptedBackend,
    hunter::scheduler::CycleSummary,
    String,
) {
    let f = fixture("fix-held-checkpoint").await;
    let reason = format!(
        "Missing supported compiler\n{}",
        "Build prerequisite detail\n".repeat(40)
    );
    let expected_reason = reason.clone();
    let blocked = ScriptedBackend::new(move |tree| {
        std::fs::write(tree.join("candidate.txt"), "implemented fix\n").unwrap();
        git(tree, &["add", "candidate.txt"]);
        git(tree, &["commit", "-m", "implemented candidate"]);
        std::fs::write(tree.join("BLOCKED.md"), &reason).unwrap();
        std::fs::write(
            tree.join("PR-DESCRIPTION.md"),
            "verified candidate; awaiting prerequisite",
        )
        .unwrap();
        let session = tree.parent().unwrap().join("session/session.jsonl");
        std::fs::write(
            &session,
            "{\"message\":{\"role\":\"assistant\",\"usage\":{\"input\":1000,\"output\":100,\"cacheWrite\":0}}}\n",
        )
        .unwrap();
        let mut result = support::done();
        result.session_file = Some(session.to_string_lossy().into_owned());
        result
    });
    let finding = f.store.get_finding(f.fid).await.unwrap().unwrap();
    let summary = hunter::scheduler::run_fix(
        &support::scope(&f.store),
        f.store.test_lane(),
        &f.cfg,
        Attempt::Cold(&finding),
        &blocked,
    )
    .await
    .unwrap();
    (f, blocked, summary, expected_reason)
}

/// A worker's `BLOCKED.md` holds the fix for the operator as a missing
/// prerequisite. Not suppressed, not retried on its own, and the status
/// stays `queued`: the hold is the work item's, not the finding's. The
/// attempt is the checkpoint, the report the hold's detail, and the tree
/// holds no stale `BLOCKED.md`; a sweep keeps the committed work.
#[tokio::test]
async fn a_blocked_report_holds_the_fix_and_keeps_its_checkpoint() {
    let (f, blocked, summary, expected_reason) = held_fixture().await;
    assert_eq!(summary.outcome.as_deref(), Some("held"));
    let finding = f.store.get_finding(f.fid).await.unwrap().unwrap();
    assert_eq!(finding.status.as_str(), "queued");
    let events = f.store.recent_events(20).await.unwrap();
    assert!(
        events.iter().any(|e| e.message.starts_with(&format!(
            "#{} held: prerequisite; checkpoint retained at",
            f.fid
        ))),
        "{events:?}"
    );
    assert!(
        events
            .iter()
            .any(|e| e.kind == "hold" && e.finding_id == Some(f.fid)),
        "{events:?}"
    );
    let hold = held(&f).await.expect("held");
    assert_eq!(hold.reason, HoldReason::Prerequisite);
    assert_eq!(hold.detail, expected_reason);
    assert_eq!(hold.checkpoint_job_id, summary.job_id);
    assert_eq!(finding.verdict_reason, None, "the report is not copied");
    let tree = blocked.runs()[0].tree.clone();
    assert_eq!(
        std::fs::read_to_string(tree.join("candidate.txt")).unwrap(),
        "implemented fix\n"
    );
    assert!(!tree.join("BLOCKED.md").exists());
    assert!(tree.join("PR-DESCRIPTION.md").is_file());
    assert!(f.store.suppressions(1, "bug").await.unwrap().is_empty());
    let picked = hunter::scheduler::pick_next(&support::scope(&f.store), &f.cfg, None)
        .await
        .unwrap();
    assert!(
        !matches!(
            picked,
            Some(
                hunter::scheduler::Candidate::Resume { .. }
                    | hunter::scheduler::Candidate::Finding { .. }
            )
        ),
        "held work is skipped: {picked:?}"
    );
    hunter::workspace::sweep(
        &support::admin(&f.store),
        &f.cfg.work_root,
        hunter::util::now_ms(),
        None,
    )
    .await
    .unwrap();
    assert!(tree.is_dir(), "a held checkpoint must survive a sweep");
}

/// `continue` resumes the checkpoint with the prerequisite in its prompt.
/// A budget denial leaves the checkpoint, and a `BLOCKED.md` still in the
/// tree is the old report, removed before it could read as this attempt's
/// outcome. After that the chain is ordinary (WORK-MODEL.md §8): an attempt
/// that fails is a counted failure, not held again on the spot.
#[tokio::test]
async fn a_continued_fix_resumes_its_checkpoint_and_is_ordinary_again() {
    let (f, blocked, summary, expected_reason) = held_fixture().await;
    let tree = blocked.runs()[0].tree.clone();
    support::release(
        &f.store,
        f.fid,
        FindingJobKind::Fix,
        ReleaseAction::Continue,
    )
    .await;
    let Some(hunter::scheduler::Candidate::Resume { plan, .. }) =
        hunter::scheduler::pick_next(&support::scope(&f.store), &f.cfg, None)
            .await
            .unwrap()
    else {
        panic!("continued work must resume, not start cold");
    };
    assert_eq!(plan.predecessor_id(), summary.job_id.unwrap());
    assert_eq!(
        plan.after_hold(),
        Some(&(HoldReason::Prerequisite, expected_reason.clone()))
    );
    let denied = ScriptedBackend::noop().denying_above(0);
    let result = hunter::scheduler::run_fix(
        &support::scope(&f.store),
        f.store.test_lane(),
        &f.cfg,
        Attempt::Resume(&Resumed::load(&f.store, &plan).await.unwrap()),
        &denied,
    )
    .await
    .unwrap();
    assert!(result.denied.is_some());
    assert_eq!(
        checkpoint(&f).await,
        summary.job_id,
        "budget denial must leave the checkpoint"
    );
    // A report left in the tree by a daemon that died between recording it
    // and deleting it is the old one, not this attempt's outcome.
    std::fs::write(tree.join("BLOCKED.md"), &expected_reason).unwrap();

    let provider_failure = ScriptedBackend::staged(|tree, session| {
        assert!(
            !tree.join("BLOCKED.md").exists(),
            "the stale report must not read as this attempt's outcome"
        );
        let mut result = support::done();
        result.exit_code = Some(1);
        result.tokens_new = 0;
        result.tokens_worked = 0;
        result.stdout_tail = "provider access denied".to_owned();
        result.session_file = session.map(|path| path.to_string_lossy().into_owned());
        result
    });
    let failed = hunter::scheduler::run_fix(
        &support::scope(&f.store),
        f.store.test_lane(),
        &f.cfg,
        Attempt::Resume(&Resumed::load(&f.store, &plan).await.unwrap()),
        &provider_failure,
    )
    .await
    .unwrap();
    let prompt = &provider_failure.runs()[0].prompt;
    assert!(
        prompt.contains("Re-evaluate the prerequisite")
            && prompt.contains("Missing supported compiler"),
        "{prompt}"
    );
    assert_eq!(failed.outcome.as_deref(), Some("requeued"), "{failed:?}");
    assert!(held(&f).await.is_none(), "not held again on the spot");
    assert_eq!(fix_streak(&f).await.streak, 1);
    // Review is off here, so the failed run's commits ship, and the forge
    // (unrouted in this fixture) refuses the push. The run did not finish,
    // so it is not kept as finished work: a failure below the limit clears
    // the checkpoint (WORK-MODEL.md §6.3).
    assert!(
        failed
            .failure
            .as_deref()
            .is_some_and(|m| m.starts_with("push failed")),
        "{failed:?}"
    );
    assert_eq!(checkpoint(&f).await, None);
    // It counts as a refused publish, not under the forge's text, which
    // differs on every try and would reset the streak each time.
    assert_eq!(
        fix_streak(&f).await.last_failure.as_deref(),
        Some("publish refused")
    );
}

/// A daemon that dies during the attempt a `continue` started leaves an
/// orphan that startup reconciliation suspends. Resuming it is an ordinary
/// resume: the transcript already holds the post-release prompt, and the
/// chain is bounded by the ceiling and the streak, not held again.
#[tokio::test]
async fn an_interrupted_continue_resumes_as_an_ordinary_resume() {
    let (f, _, _, _) = held_fixture().await;
    support::release(
        &f.store,
        f.fid,
        FindingJobKind::Fix,
        ReleaseAction::Continue,
    )
    .await;
    let Some(hunter::scheduler::Candidate::Resume { plan, .. }) =
        hunter::scheduler::pick_next(&support::scope(&f.store), &f.cfg, None)
            .await
            .unwrap()
    else {
        panic!("continued work must resume");
    };

    // The process dies after the worker has metered work of its own.
    let crashing = ScriptedBackend::staged(|_, session| {
        let session = session.unwrap();
        let mut ledger = std::fs::read_to_string(session).unwrap();
        ledger.push_str(
            "{\"message\":{\"role\":\"assistant\",\"usage\":{\"input\":500,\"output\":50,\"cacheWrite\":0}}}\n",
        );
        std::fs::write(session, ledger).unwrap();
        panic!("daemon killed mid-attempt");
    });
    let (store, cfg) = (f.store.clone(), f.cfg.clone());
    let crashed = tokio::spawn(async move {
        hunter::scheduler::run_fix(
            &support::scope(&store),
            store.test_lane(),
            &cfg,
            Attempt::Resume(&Resumed::load(&store, &plan).await.unwrap()),
            &crashing,
        )
        .await
    })
    .await;
    assert!(crashed.unwrap_err().is_panic());

    // The restart: a new process, so a new store handle, opened under the
    // daemon's lock with its own startup token.
    let lock = hunter::recovery::DaemonLock::acquire(&f.cfg.work_root, &f.db).unwrap();
    let (_restarted, token) = hunter::store::Store::connect_exclusive(lock).await.unwrap();
    hunter::recovery::reconcile_and_log(token, &f.cfg.work_root)
        .await
        .unwrap();
    let Some(hunter::scheduler::Candidate::Resume { plan, .. }) =
        hunter::scheduler::pick_next(&support::scope(&f.store), &f.cfg, None)
            .await
            .unwrap()
    else {
        panic!("the interrupted attempt must resume");
    };
    assert_eq!(plan.after_hold(), None, "an ordinary resume");
    let provider_failure = ScriptedBackend::staged(|_, session| {
        let mut result = support::done();
        result.exit_code = Some(1);
        result.tokens_new = 0;
        result.tokens_worked = 0;
        result.session_file = session.map(|path| path.to_string_lossy().into_owned());
        result
    });
    let failed = hunter::scheduler::run_fix(
        &support::scope(&f.store),
        f.store.test_lane(),
        &f.cfg,
        Attempt::Resume(&Resumed::load(&f.store, &plan).await.unwrap()),
        &provider_failure,
    )
    .await
    .unwrap();
    assert_eq!(failed.outcome.as_deref(), Some("requeued"));
    assert_eq!(
        provider_failure.runs()[0].prompt,
        "Continue the work you were doing in this session. You were interrupted; \
         pick up where you left off."
    );
    let finding = f.store.get_finding(f.fid).await.unwrap().unwrap();
    assert_eq!(finding.status.as_str(), "queued");
    assert!(held(&f).await.is_none());
}

/// The fixture finding's fix streak.
async fn fix_streak(f: &Fixture) -> WorkStreak {
    f.store
        .work_streak(f.fid, FindingJobKind::Fix)
        .await
        .unwrap()
}

/// The fixture finding's active fix hold.
async fn held(f: &Fixture) -> Option<hunter::store::WorkHold> {
    support::hold_of(&f.store, f.fid, FindingJobKind::Fix).await
}

/// The fixture finding's fix checkpoint.
async fn checkpoint(f: &Fixture) -> Option<i64> {
    f.store
        .checkpoint_job(f.fid, FindingJobKind::Fix)
        .await
        .unwrap()
        .map(|j| j.id)
}

/// A continued fix that concludes ends like any other attempt: one that
/// finished without a PR description is a counted failure, one that
/// declined the finding takes the decline's status.
#[tokio::test]
async fn a_continued_fix_that_concludes_ends_ordinarily() {
    for (case, expected) in [("finished", "requeued"), ("declined", "rejected")] {
        let (f, _blocked, _, _) = held_fixture().await;
        support::release(
            &f.store,
            f.fid,
            FindingJobKind::Fix,
            ReleaseAction::Continue,
        )
        .await;
        let Some(hunter::scheduler::Candidate::Resume { plan, .. }) =
            hunter::scheduler::pick_next(&support::scope(&f.store), &f.cfg, None)
                .await
                .unwrap()
        else {
            panic!("continued work must resume");
        };
        let worker = ScriptedBackend::staged(move |tree, session| {
            let mut result = support::done();
            if case == "finished" {
                std::fs::remove_file(tree.join("PR-DESCRIPTION.md")).unwrap();
            } else {
                std::fs::write(
                    tree.join("NOT-A-BUG.md"),
                    "Classification: wrong\nintended behaviour",
                )
                .unwrap();
                result.exit_code = Some(1);
            }
            result.session_file = session.map(|path| path.to_string_lossy().into_owned());
            result
        });
        let summary = hunter::scheduler::run_fix(
            &support::scope(&f.store),
            f.store.test_lane(),
            &f.cfg,
            Attempt::Resume(&Resumed::load(&f.store, &plan).await.unwrap()),
            &worker,
        )
        .await
        .unwrap();
        assert_eq!(summary.outcome.as_deref(), Some(expected), "{case}");
        if case == "finished" {
            assert_eq!(summary.failure.as_deref(), Some("no PR-DESCRIPTION.md"));
        }
        assert!(held(&f).await.is_none(), "{case}");
    }
}

/// Identical failures are retried until the streak limit, then the work
/// is held as stuck with its tree, rather than rejected.
#[tokio::test]
async fn repeated_identical_fix_failures_are_held_at_the_limit() {
    let f = fixture("fix-stuck").await;
    let empty = ScriptedBackend::noop();
    let mut outcomes = Vec::new();
    for _ in 0..3 {
        let finding = f.store.get_finding(f.fid).await.unwrap().unwrap();
        let summary = hunter::scheduler::run_fix(
            &support::scope(&f.store),
            f.store.test_lane(),
            &f.cfg,
            Attempt::Cold(&finding),
            &empty,
        )
        .await
        .unwrap();
        assert_eq!(summary.failure.as_deref(), Some("no commits"));
        outcomes.push(summary.outcome.unwrap());
    }
    assert_eq!(outcomes, ["requeued", "requeued", "held"]);
    let finding = f.store.get_finding(f.fid).await.unwrap().unwrap();
    assert_eq!(finding.status.as_str(), "queued");
    let tree = empty.runs()[2].tree.clone();
    assert!(
        !tree.join("BLOCKED.md").exists(),
        "the report lives on the hold"
    );
    let hold = held(&f).await.expect("held at the limit");
    assert_eq!(hold.reason, HoldReason::Stuck);
    assert!(hold.detail.starts_with("no commits"), "{hold:?}");
    assert_eq!(
        fix_streak(&f).await,
        WorkStreak::default(),
        "a hold ends the streak"
    );
}

/// The prompt a held fix resumes with: continue it, resume its checkpoint
/// once, and return what the worker was told.
async fn resumed_hold_prompt(f: &Fixture) -> String {
    support::release(
        &f.store,
        f.fid,
        FindingJobKind::Fix,
        ReleaseAction::Continue,
    )
    .await;
    let Some(hunter::scheduler::Candidate::Resume { plan, .. }) =
        hunter::scheduler::pick_next(&support::scope(&f.store), &f.cfg, None)
            .await
            .unwrap()
    else {
        panic!("continued held work must resume");
    };
    let worker = ScriptedBackend::staged(|_, session| {
        let mut result = support::done();
        result.session_file = session.map(|path| path.to_string_lossy().into_owned());
        result
    });
    hunter::scheduler::run_fix(
        &support::scope(&f.store),
        f.store.test_lane(),
        &f.cfg,
        Attempt::Resume(&Resumed::load(&f.store, &plan).await.unwrap()),
        &worker,
    )
    .await
    .unwrap();
    worker.runs()[0].prompt.clone()
}

/// A held fix resumes against what held it, chosen by the hold's reason
/// rather than its text. A worker's `BLOCKED.md` names a prerequisite to
/// re-evaluate. A failure streak names none, only what kept failing, so
/// its resume asks the worker to finish: told to re-evaluate a
/// prerequisite and recreate `BLOCKED.md`, it could hold the fix again
/// over nothing, without any progress.
#[tokio::test]
async fn a_held_fix_resumes_against_what_held_it() {
    let f = fixture("fix-streak-resume").await;
    let unfinished = ScriptedBackend::new(|tree| {
        std::fs::write(tree.join("candidate.txt"), "partial fix\n").unwrap();
        git(tree, &["add", "candidate.txt"]);
        git(tree, &["commit", "-m", "partial candidate"]);
        let session = tree.parent().unwrap().join("session/session.jsonl");
        std::fs::write(
            &session,
            "{\"message\":{\"role\":\"assistant\",\"usage\":{\"input\":1000,\"output\":100,\"cacheWrite\":0}}}\n",
        )
        .unwrap();
        let mut result = support::done();
        result.session_file = Some(session.to_string_lossy().into_owned());
        result
    });
    for _ in 0..3 {
        let finding = f.store.get_finding(f.fid).await.unwrap().unwrap();
        hunter::scheduler::run_fix(
            &support::scope(&f.store),
            f.store.test_lane(),
            &f.cfg,
            Attempt::Cold(&finding),
            &unfinished,
        )
        .await
        .unwrap();
    }
    assert_eq!(held(&f).await.map(|h| h.reason), Some(HoldReason::Stuck));
    let streak = resumed_hold_prompt(&f).await;
    let (reported, _, _, _) = held_fixture().await;
    let report = resumed_hold_prompt(&reported).await;

    assert!(
        streak.contains("kept failing the same way") && streak.contains("no PR-DESCRIPTION.md"),
        "{streak}"
    );
    assert!(
        !streak.contains("prerequisite") && !streak.contains("BLOCKED.md"),
        "{streak}"
    );
    assert!(report.contains("Missing supported compiler"), "{report}");
    assert!(
        report.contains("Re-evaluate the prerequisite") && report.contains("BLOCKED.md"),
        "{report}"
    );
}

/// A fix held as `gave_up` (its chain went far over its budget) resumes
/// told why it was held, not that it kept failing the same way: nothing
/// failed, the scheduler only stopped continuing it.
#[tokio::test]
async fn a_fix_held_as_gave_up_resumes_told_why() {
    let f = fixture("fix-gave-up-resume").await;
    let unfinished = ScriptedBackend::new(|tree| {
        std::fs::write(tree.join("candidate.txt"), "partial fix\n").unwrap();
        git(tree, &["add", "candidate.txt"]);
        git(tree, &["commit", "-m", "partial candidate"]);
        let session = tree.parent().unwrap().join("session/session.jsonl");
        std::fs::write(
            &session,
            "{\"message\":{\"role\":\"assistant\",\"usage\":{\"input\":1000,\"output\":100,\"cacheWrite\":0}}}\n",
        )
        .unwrap();
        let mut result = support::done();
        result.session_file = Some(session.to_string_lossy().into_owned());
        result
    });
    for _ in 0..3 {
        let finding = f.store.get_finding(f.fid).await.unwrap().unwrap();
        hunter::scheduler::run_fix(
            &support::scope(&f.store),
            f.store.test_lane(),
            &f.cfg,
            Attempt::Cold(&finding),
            &unfinished,
        )
        .await
        .unwrap();
    }
    // The scheduler's over-budget hold, on the attempt that left a
    // transcript: what `hold_over_budget` writes.
    let pool = support::open_pool(&f.db).await;
    sqlx::query(
        "UPDATE work_holds SET reason = 'gave_up', \
         detail = 'resume chain over budget: 900000 tok across the chain' \
         WHERE released_at IS NULL",
    )
    .execute(&pool)
    .await
    .unwrap();

    let prompt = resumed_hold_prompt(&f).await;

    assert!(
        prompt.contains("give-up ceiling")
            && prompt.contains("Why it was held")
            && prompt.contains("resume chain over budget: 900000 tok"),
        "{prompt}"
    );
    assert!(!prompt.contains("kept failing the same way"), "{prompt}");
}

/// A resume of a chain that was never blocked (a cap suspension) is the
/// plain continuation, and ending without an outcome is a plain requeue.
#[tokio::test]
async fn fix_resume_without_a_blocker_runs_the_plain_continuation() {
    let f = fixture("fix-cap-resume").await;
    let capped = ScriptedBackend::staged(|tree, _| {
        let session = tree.parent().unwrap().join("session/session.jsonl");
        std::fs::write(
            &session,
            "{\"message\":{\"role\":\"assistant\",\"usage\":{\"input\":1000,\"output\":100,\"cacheWrite\":0}}}\n",
        )
        .unwrap();
        let mut result = support::done();
        result.exit_code = None;
        result.killed_reason = Some("cap".to_owned());
        result.session_file = Some(session.to_string_lossy().into_owned());
        result
    });
    let finding = f.store.get_finding(f.fid).await.unwrap().unwrap();
    let summary = hunter::scheduler::run_fix(
        &support::scope(&f.store),
        f.store.test_lane(),
        &f.cfg,
        Attempt::Cold(&finding),
        &capped,
    )
    .await
    .unwrap();
    assert_eq!(summary.outcome.as_deref(), Some("suspended"));
    let Some(hunter::scheduler::Candidate::Resume { plan, .. }) =
        hunter::scheduler::pick_next(&support::scope(&f.store), &f.cfg, None)
            .await
            .unwrap()
    else {
        panic!("a cap suspension must resume");
    };
    let resumed = ScriptedBackend::staged(|_, session| {
        let mut result = support::done();
        result.session_file = session.map(|path| path.to_string_lossy().into_owned());
        result
    });
    let summary = hunter::scheduler::run_fix(
        &support::scope(&f.store),
        f.store.test_lane(),
        &f.cfg,
        Attempt::Resume(&Resumed::load(&f.store, &plan).await.unwrap()),
        &resumed,
    )
    .await
    .unwrap();
    assert_eq!(resumed.runs().len(), 1);
    assert_eq!(summary.outcome.as_deref(), Some("requeued"));
}

/// A stale report in the tree that cannot be removed stops the resume
/// before any successor exists (running on would let it read as this
/// attempt's outcome), and gives the finding back to `queued` with the
/// checkpoint still its resumable tip once the obstacle is cleared.
#[tokio::test]
async fn an_unremovable_stale_report_stops_the_resume_before_its_job() {
    let (f, blocked, _, _) = held_fixture().await;
    let tree = blocked.runs()[0].tree.clone();
    support::release(
        &f.store,
        f.fid,
        FindingJobKind::Fix,
        ReleaseAction::Continue,
    )
    .await;
    let Some(hunter::scheduler::Candidate::Resume { plan, .. }) =
        hunter::scheduler::pick_next(&support::scope(&f.store), &f.cfg, None)
            .await
            .unwrap()
    else {
        panic!("continued work must resume");
    };
    let jobs_before = f.store.jobs_by_finding(f.fid).await.unwrap().len();
    std::fs::create_dir(tree.join("BLOCKED.md")).unwrap();
    let never = ScriptedBackend::new(|_| panic!("must not run beside a stale report"));
    let err = hunter::scheduler::run_fix(
        &support::scope(&f.store),
        f.store.test_lane(),
        &f.cfg,
        Attempt::Resume(&Resumed::load(&f.store, &plan).await.unwrap()),
        &never,
    )
    .await
    .unwrap_err();
    assert!(
        err.to_string().contains("cannot remove the stale "),
        "{err}"
    );
    let finding = f.store.get_finding(f.fid).await.unwrap().unwrap();
    assert_eq!(finding.status.as_str(), "queued");
    assert_eq!(
        f.store.jobs_by_finding(f.fid).await.unwrap().len(),
        jobs_before,
        "no successor was created"
    );

    std::fs::remove_dir(tree.join("BLOCKED.md")).unwrap();
    let Some(hunter::scheduler::Candidate::Resume { plan: again, .. }) =
        hunter::scheduler::pick_next(&support::scope(&f.store), &f.cfg, None)
            .await
            .unwrap()
    else {
        panic!("the checkpoint must still resume");
    };
    assert_eq!(again.predecessor_id(), plan.predecessor_id());
}

/// Rejecting a held fix ends its work item: the release records the
/// verdict, the finding leaves the tier, which drops the checkpoint, and
/// the next sweep releases its tree instead of holding it forever. The job
/// row stays as it ended.
#[tokio::test]
async fn rejecting_a_held_fix_lets_the_sweep_release_its_checkpoint() {
    let (f, blocked, summary, _) = held_fixture().await;
    let tree = blocked.runs()[0].tree.clone();
    let job = summary.job_id.unwrap();

    hunter::workspace::sweep(
        &support::admin(&f.store),
        &f.cfg.work_root,
        hunter::util::now_ms(),
        None,
    )
    .await
    .unwrap();
    assert!(tree.is_dir(), "a held checkpoint is kept");

    let by = support::operator(&f.store).await;
    f.store
        .release_hold(
            f.fid,
            FindingJobKind::Fix,
            &hunter::store::HoldRelease {
                action: ReleaseAction::Reject,
                reason: Some("not worth it"),
                classification: None,
                by: &by,
            },
        )
        .await
        .unwrap();
    let finding = f.store.get_finding(f.fid).await.unwrap().unwrap();
    assert_eq!(
        (finding.status.as_str(), finding.verdict_reason.as_deref()),
        ("rejected", Some("not worth it"))
    );
    hunter::workspace::sweep(
        &support::admin(&f.store),
        &f.cfg.work_root,
        hunter::util::now_ms(),
        None,
    )
    .await
    .unwrap();
    assert!(!tree.exists(), "the rejected checkpoint's tree is released");
    let jobs = f.store.jobs_by_finding(f.fid).await.unwrap();
    let held_job = jobs.iter().find(|j| j.id == job).unwrap();
    assert_eq!(held_job.state, hunter::domain::JobState::Done);
    assert_eq!(checkpoint(&f).await, None);
    assert!(held(&f).await.is_none());
}

/// A fix whose backend fails before any worker runs is a failed fix
/// (WORK-MODEL.md §7): its job is closed `failed` as unstarted instead of
/// left `running`, the failure counts in the streak under the fixed
/// `runner error`, and the third in a row holds the fix. Before, nothing
/// was counted and the cycle failed, the same fix picked again five
/// minutes later, forever. No worker ran, so nothing replaced the
/// checkpoint the fix was continuing (§6.3): every attempt continues it,
/// and the hold keeps it, so the operator can still `continue`.
#[tokio::test]
async fn a_fix_whose_backend_keeps_failing_is_held() {
    let (f, _blocked, summary, _) = held_fixture().await;
    support::release(
        &f.store,
        f.fid,
        FindingJobKind::Fix,
        ReleaseAction::Continue,
    )
    .await;
    let failing = ScriptedBackend::failing();
    for attempt in 1..=3 {
        let plan = match hunter::scheduler::pick_next(&support::scope(&f.store), &f.cfg, None)
            .await
            .unwrap()
        {
            Some(hunter::scheduler::Candidate::Resume { plan, .. }) => Some(*plan),
            _ => None,
        };
        assert_eq!(
            plan.as_ref()
                .map(hunter::scheduler::ResumePlan::predecessor_id),
            summary.job_id,
            "the continued checkpoint: attempt {attempt}"
        );
        let err = hunter::scheduler::run_fix(
            &support::scope(&f.store),
            f.store.test_lane(),
            &f.cfg,
            Attempt::Resume(
                &Resumed::load(&f.store, plan.as_ref().unwrap())
                    .await
                    .unwrap(),
            ),
            &failing,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("backend failed"), "{err}");
        let after = f.store.get_finding(f.fid).await.unwrap().unwrap();
        assert_eq!(after.status.as_str(), "queued");
        if attempt < 3 {
            let streak = fix_streak(&f).await;
            assert_eq!(
                (streak.streak, streak.last_failure.as_deref()),
                (attempt, Some("runner error"))
            );
        }
    }

    let hold = held(&f).await.expect("held at the limit");
    assert_eq!(hold.reason, HoldReason::Stuck);
    assert!(hold.detail.contains("backend failed"), "{hold:?}");
    assert_eq!(hold.checkpoint_job_id, summary.job_id);
    assert!(hold.actions().contains(&ReleaseAction::Continue));
    let jobs = f.store.jobs_by_finding(f.fid).await.unwrap();
    assert!(
        jobs.iter()
            .all(|j| j.state != hunter::domain::JobState::Running),
        "no job is left running: {jobs:?}"
    );
}

/// Whatever bytes a worker writes into its report are the report: a
/// `BLOCKED.md` or `NOT-A-BUG.md` that is not valid UTF-8 still blocks or
/// declines, its text read lossily.
#[tokio::test]
async fn a_report_that_is_not_utf8_still_counts() {
    for (file, expected, status) in [
        ("BLOCKED.md", "held", "queued"),
        ("NOT-A-BUG.md", "new", "new"),
    ] {
        let f = fixture("fix-non-utf8").await;
        let worker = ScriptedBackend::new(move |tree| {
            std::fs::write(tree.join(file), b"needs a rig \xff\xfe").unwrap();
            support::done()
        });
        let finding = f.store.get_finding(f.fid).await.unwrap().unwrap();
        let summary = hunter::scheduler::run_fix(
            &support::scope(&f.store),
            f.store.test_lane(),
            &f.cfg,
            Attempt::Cold(&finding),
            &worker,
        )
        .await
        .unwrap();
        assert_eq!(summary.outcome.as_deref(), Some(expected), "{file}");
        let finding = f.store.get_finding(f.fid).await.unwrap().unwrap();
        assert_eq!(finding.status.as_str(), status, "{file}");
        let report = if file == "BLOCKED.md" {
            held(&f).await.map(|h| h.detail)
        } else {
            finding.verdict_reason
        };
        assert_eq!(
            report.as_deref(),
            Some("needs a rig \u{fffd}\u{fffd}"),
            "{file}"
        );
    }
}

/// A declined fix lands as its classification's status, the way a closed
/// PR's does, and only `wrong` and `unwanted` reach the suppression list
/// every later scan is shown. Before, every decline was `rejected`: of 38
/// rejected findings on 2026-10-09, 14 were already fixed at HEAD and 6
/// declined by policy, all telling later scans not to report them again.
/// A first line that classifies nothing, or a classification with no
/// explanation, goes back to triage with the whole report.
#[tokio::test]
async fn a_decline_lands_as_its_classification() {
    let cases = [
        (
            "Classification: superseded\nfixed by abc1234",
            "superseded",
            "superseded: fixed by abc1234",
            false,
        ),
        (
            "Classification: duplicate\nsee #7",
            "superseded",
            "duplicate: see #7",
            false,
        ),
        (
            "Classification: obsolete\ncode gone",
            "superseded",
            "obsolete: code gone",
            false,
        ),
        (
            "**Classification:** `Wrong`\n\n# NOT A BUG\nintended",
            "rejected",
            "wrong: # NOT A BUG\nintended",
            true,
        ),
        (
            "Classification: unwanted\nCI pins Node 24",
            "wontfix",
            "unwanted: CI pins Node 24",
            true,
        ),
        ("# NOT A BUG\nmisread", "new", "# NOT A BUG\nmisread", false),
        (
            "Classification: sideways\nhm",
            "new",
            "Classification: sideways\nhm",
            false,
        ),
        (
            "Classification: wrong\n  \n",
            "new",
            "Classification: wrong\n  \n",
            false,
        ),
    ];
    for (report, status, reason, suppressed) in cases {
        let f = fixture("fix-decline-class").await;
        let backend = ScriptedBackend::writing("NOT-A-BUG.md", report);
        let finding = f.store.get_finding(f.fid).await.unwrap().unwrap();
        let summary = hunter::scheduler::run_fix(
            &support::scope(&f.store),
            f.store.test_lane(),
            &f.cfg,
            Attempt::Cold(&finding),
            &backend,
        )
        .await
        .unwrap();
        assert_eq!(summary.outcome.as_deref(), Some(status), "{report:?}");
        let after = f.store.get_finding(f.fid).await.unwrap().unwrap();
        assert_eq!(after.status.as_str(), status, "{report:?}");
        assert_eq!(after.verdict_reason.as_deref(), Some(reason), "{report:?}");
        let listed = f
            .store
            .suppressions(finding.repo_id, "bug")
            .await
            .unwrap()
            .iter()
            .any(|s| s.id == f.fid);
        assert_eq!(listed, suppressed, "{report:?}");
    }
}

/// A report that cannot be read at all is an error, but it does not leave
/// the finding stranded at `fixing`.
#[tokio::test]
async fn an_unreadable_report_returns_the_finding_to_queued() {
    let f = fixture("fix-unreadable-report").await;
    let worker = ScriptedBackend::new(|tree| {
        std::fs::create_dir(tree.join("BLOCKED.md")).unwrap();
        support::done()
    });
    let finding = f.store.get_finding(f.fid).await.unwrap().unwrap();
    let err = hunter::scheduler::run_fix(
        &support::scope(&f.store),
        f.store.test_lane(),
        &f.cfg,
        Attempt::Cold(&finding),
        &worker,
    )
    .await
    .unwrap_err();
    assert!(
        err.to_string().contains("cannot read the worker's report"),
        "{err}"
    );
    let finding = f.store.get_finding(f.fid).await.unwrap().unwrap();
    assert_eq!(finding.status.as_str(), "queued");
}

/// A verdict given after `pick_next` wins over a stale report too: the
/// resume is skipped at the claim, before the report is looked at, and
/// the finding keeps the operator's status.
#[tokio::test]
async fn a_verdict_after_selection_wins_over_a_stale_report() {
    let (f, blocked, _, _) = held_fixture().await;
    let tree = blocked.runs()[0].tree.clone();
    support::release(
        &f.store,
        f.fid,
        FindingJobKind::Fix,
        ReleaseAction::Continue,
    )
    .await;
    let Some(hunter::scheduler::Candidate::Resume { plan, .. }) =
        hunter::scheduler::pick_next(&support::scope(&f.store), &f.cfg, None)
            .await
            .unwrap()
    else {
        panic!("continued work must resume");
    };
    let picked = Resumed::load(&f.store, &plan).await.unwrap();
    std::fs::create_dir(tree.join("BLOCKED.md")).unwrap();
    f.store
        .set_finding_status(f.fid, hunter::domain::FindingStatus::Rejected)
        .await
        .unwrap();
    let never = ScriptedBackend::new(|_| panic!("a rejected finding must not run"));
    let summary = hunter::scheduler::run_fix(
        &support::scope(&f.store),
        f.store.test_lane(),
        &f.cfg,
        Attempt::Resume(&picked),
        &never,
    )
    .await
    .unwrap();
    assert!(summary.skipped.is_some(), "{summary:?}");
    let finding = f.store.get_finding(f.fid).await.unwrap().unwrap();
    assert_eq!(finding.status.as_str(), "rejected");
}

/// Recording a hold can fail (a busy database); the claim would then
/// leave the finding at `fixing`, where nothing would pick it up again
/// before a restart. The fix puts it back to `queued` instead.
#[tokio::test]
async fn a_hold_that_cannot_be_recorded_returns_the_finding_to_queued() {
    let f = fixture("fix-block-not-recorded").await;
    let pool = support::open_pool(&f.db).await;
    sqlx::raw_sql(
        "CREATE TRIGGER refuse_hold BEFORE INSERT ON work_holds \
         BEGIN SELECT RAISE(ABORT, 'injected'); END;",
    )
    .execute(&pool)
    .await
    .unwrap();
    let worker = ScriptedBackend::new(|tree| {
        std::fs::write(tree.join("BLOCKED.md"), "needs a rig").unwrap();
        support::done()
    });
    let finding = f.store.get_finding(f.fid).await.unwrap().unwrap();
    let err = hunter::scheduler::run_fix(
        &support::scope(&f.store),
        f.store.test_lane(),
        &f.cfg,
        Attempt::Cold(&finding),
        &worker,
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("injected"), "{err}");
    let finding = f.store.get_finding(f.fid).await.unwrap().unwrap();
    assert_eq!(finding.status.as_str(), "queued");
}

/// A decline whose verdict cannot be written (a busy database) goes back
/// to `queued`, to run again: neither the event log nor the summary may
/// report the verdict the finding never got.
#[tokio::test]
async fn a_decline_that_cannot_be_recorded_reports_no_verdict() {
    let f = fixture("fix-decline-not-recorded").await;
    let pool = support::open_pool(&f.db).await;
    sqlx::raw_sql(
        "CREATE TRIGGER refuse_verdict BEFORE UPDATE OF status ON findings \
         WHEN OLD.status = 'fixing' AND NEW.status != 'queued' \
         BEGIN SELECT RAISE(ABORT, 'injected'); END;",
    )
    .execute(&pool)
    .await
    .unwrap();
    let backend =
        ScriptedBackend::writing("NOT-A-BUG.md", "Classification: wrong\nmisread the code");
    let finding = f.store.get_finding(f.fid).await.unwrap().unwrap();
    let summary = hunter::scheduler::run_fix(
        &support::scope(&f.store),
        f.store.test_lane(),
        &f.cfg,
        Attempt::Cold(&finding),
        &backend,
    )
    .await
    .unwrap();

    let finding = f.store.get_finding(f.fid).await.unwrap().unwrap();
    assert_eq!(finding.status.as_str(), "queued");
    assert_eq!(summary.outcome, None, "{summary:?}");
    let events = f.store.recent_events(20).await.unwrap();
    assert!(
        !events
            .iter()
            .any(|e| e.kind == "fix" && e.message.contains("declined by worker")),
        "{events:?}"
    );
}

/// A shipped fix whose `pr_open` cannot be written goes back to `queued`:
/// the PR exists, but the cycle's outcome is not `pr_open`.
#[tokio::test]
async fn a_shipped_fix_whose_pr_open_cannot_be_recorded_reports_no_pr_open() {
    const URL: &str = "https://github.com/acme/widget/pull/42";
    let bins = support::FakeBins::acquire("fix-ship-not-recorded");
    let f = fixture("fix-ship-not-recorded").await;
    git(&f.repo_dir, &["checkout", "--detach"]);
    git(&f.repo_dir, &["branch", "-D", "main"]);
    let origin = git(&f.repo_dir, &["remote", "get-url", "origin"]);
    git(
        &f.repo_dir,
        &[
            "config",
            &format!("url.{}.insteadOf", origin.trim()),
            REPO_URL,
        ],
    );
    bins.ok("gh", URL);
    let pool = support::open_pool(&f.db).await;
    sqlx::raw_sql(
        "CREATE TRIGGER refuse_pr_open BEFORE UPDATE OF status ON findings \
         WHEN NEW.status = 'pr_open' \
         BEGIN SELECT RAISE(ABORT, 'injected'); END;",
    )
    .execute(&pool)
    .await
    .unwrap();
    let worker = ScriptedBackend::new(|tree| {
        std::fs::write(tree.join("fix.txt"), "fixed\n").unwrap();
        git(tree, &["add", "fix.txt"]);
        git(tree, &["commit", "-m", "fix it"]);
        std::fs::write(tree.join("PR-DESCRIPTION.md"), "the fix").unwrap();
        support::done()
    });
    let finding = f.store.get_finding(f.fid).await.unwrap().unwrap();
    let summary = hunter::scheduler::run_fix(
        &support::scope(&f.store),
        f.store.test_lane(),
        &f.cfg,
        Attempt::Cold(&finding),
        &worker,
    )
    .await
    .unwrap();

    let finding = f.store.get_finding(f.fid).await.unwrap().unwrap();
    assert_eq!(finding.status.as_str(), "queued");
    assert_ne!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    drop(bins);
}

/// Each kind gets its own branch prefix and playbook, and every one of
/// them hands the worker the decline classification the scheduler parses:
/// a playbook without it leaves every decline unclassified, back at `new`.
#[tokio::test]
async fn each_fix_kind_gets_its_branch_and_playbook_with_the_decline_classes() {
    for (kind, template, prefix) in [
        ("bug", "fix.md", "fix"),
        ("refactor", "apply_improvement.md", "improve"),
        ("modernization", "apply_modernization.md", "modernize"),
        ("simplification", "apply_simplification.md", "simplify"),
    ] {
        let f = fixture("fix-kinds").await;
        std::fs::write(
            f.cfg.root.join("playbooks").join(template),
            format!("{prefix} {{{{WORKTREE}}}}\n{{{{DECLINE_CLASSIFICATION}}}}\n"),
        )
        .unwrap();
        let repo_id = f.store.get_finding(f.fid).await.unwrap().unwrap().repo_id;
        let (fid, _) = f
            .store
            .upsert_finding(
                repo_id,
                &FindingInsert {
                    fingerprint: format!("fp-{kind}-1"),
                    file: "src/lib.rs".to_owned(),
                    severity: hunter::domain::Severity::Medium,
                    confidence: 0.9,
                    summary: "Move to the new API".to_owned(),
                    ..Default::default()
                },
                kind,
                None,
            )
            .await
            .unwrap();
        f.store
            .set_finding_status(fid, hunter::domain::FindingStatus::Queued)
            .await
            .unwrap();
        let finding = f.store.get_finding(fid).await.unwrap().unwrap();
        let worker = ScriptedBackend::noop();
        let summary = hunter::scheduler::run_fix(
            &support::scope(&f.store),
            f.store.test_lane(),
            &f.cfg,
            Attempt::Cold(&finding),
            &worker,
        )
        .await
        .unwrap();
        assert_eq!(
            summary.branch.as_deref(),
            Some(format!("{prefix}/move-to-the-new-api-{fid}").as_str()),
            "{kind}"
        );
        let prompt = &worker.runs()[0].prompt;
        assert!(
            prompt.starts_with(&format!("{prefix} ")),
            "{kind}: {prompt}"
        );
        assert!(
            prompt.contains(hunter::playbooks::DECLINE_CLASSIFICATION),
            "{kind}: {prompt}"
        );
    }
}

/// A one-shot budget override is spent by the attempt it bought; an
/// exempt one stays.
#[tokio::test]
async fn a_one_shot_override_is_spent_by_its_fix_attempt() {
    for (mode, after) in [
        (hunter::domain::BudgetOverride::Once, None),
        (
            hunter::domain::BudgetOverride::Exempt,
            Some(hunter::domain::BudgetOverride::Exempt),
        ),
    ] {
        let f = fixture("fix-override").await;
        f.store
            .set_budget_override(f.fid, Some(mode))
            .await
            .unwrap();
        let finding = f.store.get_finding(f.fid).await.unwrap().unwrap();
        let summary = hunter::scheduler::run_fix(
            &support::scope(&f.store),
            f.store.test_lane(),
            &f.cfg,
            Attempt::Cold(&finding),
            &ScriptedBackend::noop(),
        )
        .await
        .unwrap();
        assert_eq!(summary.outcome.as_deref(), Some("requeued"), "{mode:?}");
        let finding = f.store.get_finding(f.fid).await.unwrap().unwrap();
        assert_eq!(finding.budget_override, after, "{mode:?}");
    }
}

/// A finding that left `queued` before its fix started ends the cycle as
/// skipped, without a job.
#[tokio::test]
async fn a_fix_for_a_finding_no_longer_queued_is_skipped() {
    let f = fixture("fix-not-queued").await;
    f.store
        .set_finding_status(f.fid, hunter::domain::FindingStatus::New)
        .await
        .unwrap();
    let finding = f.store.get_finding(f.fid).await.unwrap().unwrap();
    let never = ScriptedBackend::new(|_| panic!("a finding that is not queued must not run"));
    let summary = hunter::scheduler::run_fix(
        &support::scope(&f.store),
        f.store.test_lane(),
        &f.cfg,
        Attempt::Cold(&finding),
        &never,
    )
    .await
    .unwrap();
    assert_eq!(
        summary.kind,
        Some(hunter::domain::FindingJobKind::Fix.into())
    );
    assert_eq!(
        summary.skipped,
        Some(format!("finding #{} is new, not queued", f.fid))
    );
    assert_eq!(summary.job_id, None);
}

/// A PR description without commits ships nothing: there is no change to
/// open a PR for.
#[tokio::test]
async fn a_description_without_commits_ships_nothing() {
    let bins = support::FakeBins::acquire("fix-no-commits");
    bins.ok("gh", "https://github.com/acme/widget/pull/43");
    let f = fixture("fix-no-commits").await;
    let origin = git(&f.repo_dir, &["remote", "get-url", "origin"]);
    git(
        &f.repo_dir,
        &[
            "config",
            &format!("url.{}.insteadOf", origin.trim()),
            REPO_URL,
        ],
    );
    let worker = ScriptedBackend::writing("PR-DESCRIPTION.md", "nothing changed");
    let finding = f.store.get_finding(f.fid).await.unwrap().unwrap();
    let summary = hunter::scheduler::run_fix(
        &support::scope(&f.store),
        f.store.test_lane(),
        &f.cfg,
        Attempt::Cold(&finding),
        &worker,
    )
    .await
    .unwrap();
    assert_eq!(summary.outcome.as_deref(), Some("requeued"));
    assert_eq!(summary.failure.as_deref(), Some("no commits"));
    assert!(!bins.called_with("gh", "create"), "{:?}", bins.calls());
}

/// The admin lane fetches the clone while a worker runs, so the default
/// branch's remote-tracking ref can move under it. Here upstream rewrites
/// its default branch mid-run and the clone fetches it: the worker made no
/// commits, so nothing ships -- not the dropped upstream commits, which
/// `origin/<default>..HEAD` would now name as the worker's.
#[tokio::test]
async fn a_fix_ships_nothing_when_its_default_branch_was_rewritten_meanwhile() {
    let bins = support::FakeBins::acquire("fix-default-rewritten");
    bins.ok("gh", "https://github.com/acme/widget/pull/43");
    let f = fixture("fix-default-rewritten").await;
    route_push(&f, None);
    let origin = git(&f.repo_dir, &["remote", "get-url", "origin"]);
    let origin = origin.trim().to_owned();
    let clone = f.repo_dir.clone();
    let upstream = TempDir::new("fix-default-rewritten-upstream");
    let checkout = upstream.join("checkout");
    let upstream_dir = upstream.path().to_owned();
    let worker = ScriptedBackend::new(move |tree| {
        let co = checkout.to_string_lossy();
        git(&upstream_dir, &["clone", "-q", &origin, &co]);
        git(&checkout, &["checkout", "-q", "--orphan", "rewritten"]);
        git(&checkout, &["commit", "-qm", "history rewritten upstream"]);
        git(&checkout, &["push", "-q", "--force", "origin", "HEAD:main"]);
        git(&clone, &["fetch", "-q", "origin"]);
        std::fs::write(tree.join("PR-DESCRIPTION.md"), "nothing changed").unwrap();
        support::done()
    });

    let summary = fix(&f, &worker).await;

    assert_eq!(
        summary.failure.as_deref(),
        Some("no commits"),
        "{summary:?}"
    );
    assert!(!bins.called_with("gh", "create"), "{:?}", bins.calls());
}

/// Send `run_fix`'s push, which targets the repo's URL as stored, to
/// `target`: the clone's `origin` when `None`, as the shipping tests above
/// do.
fn route_push(f: &Fixture, target: Option<&str>) {
    let origin = git(&f.repo_dir, &["remote", "get-url", "origin"]);
    let target = target.unwrap_or(origin.trim());
    git(
        &f.repo_dir,
        &["config", &format!("url.{target}.insteadOf"), REPO_URL],
    );
}

/// A worker that commits a change and, if `describe`, writes the PR body.
fn committing(describe: bool) -> ScriptedBackend {
    ScriptedBackend::new(move |tree| {
        std::fs::write(tree.join("FIX.md"), "fixed\n").unwrap();
        git(tree, &["add", "-A"]);
        git(tree, &["commit", "-m", "fix: the real bug"]);
        if describe {
            std::fs::write(tree.join("PR-DESCRIPTION.md"), "the body").unwrap();
        }
        support::done()
    })
}

/// Run one fix attempt of the fixture's finding, as the store has it now.
async fn fix(f: &Fixture, backend: &ScriptedBackend) -> hunter::scheduler::CycleSummary {
    let finding = f.store.get_finding(f.fid).await.unwrap().unwrap();
    hunter::scheduler::run_fix(
        &support::scope(&f.store),
        f.store.test_lane(),
        &f.cfg,
        Attempt::Cold(&finding),
        backend,
    )
    .await
    .unwrap()
}

/// What a shipped fix hands the forge: the branch commit reaches origin,
/// and the draft PR is opened from that branch onto the default branch,
/// described by `PR-DESCRIPTION.md`. A description without a `Title:` line
/// (one written before the line was asked for) is the whole body, and the
/// PR takes the shipped commit's subject. A shipped fix also ends any
/// failure streak.
#[tokio::test]
async fn a_shipped_fix_reaches_origin_and_opens_its_pr_from_the_branch() {
    let bins = support::FakeBins::acquire("fix-ship-argv");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = fixture("fix-ship-argv").await;
    route_push(&f, None);
    support::scope(&f.store)
        .store()
        .record_work_failure(f.fid, FindingJobKind::Fix, "no commits")
        .await
        .unwrap();

    let summary = fix(&f, &committing(true)).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    assert_eq!(
        fix_streak(&f).await,
        WorkStreak::default(),
        "a shipped fix ends the streak"
    );
    let origin = git(&f.repo_dir, &["remote", "get-url", "origin"]);
    let pushed = git(
        std::path::Path::new(origin.trim()),
        &["log", "-1", "--format=%s", BRANCH],
    );
    assert_eq!(
        pushed.trim(),
        "fix: the real bug",
        "the branch reached origin"
    );
    let creates = bins.calls_to("gh");
    assert_eq!(creates.len(), 1, "{creates:?}");
    let call = &creates[0];
    assert_eq!(&call[1..4], ["pr", "create", "--draft"], "{call:?}");
    let after_flag = |flag: &str| {
        let i = call.iter().position(|a| a == flag).unwrap();
        call[i + 1].clone()
    };
    assert_eq!(after_flag("--head"), BRANCH);
    assert_eq!(after_flag("--base"), "main");
    assert_eq!(
        after_flag("--title"),
        "fix: the real bug",
        "no Title line: the shipped commit's subject"
    );
    assert_eq!(after_flag("--body"), "the body");
}

/// The PR's title and body, and the ship event, for a fix whose worker
/// wrote `description` and whose last commit is `test: pin the empty feed`.
async fn shipped_as(label: &str, description: &'static str) -> (String, String, String) {
    let bins = support::FakeBins::acquire(label);
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = fixture(label).await;
    route_push(&f, None);
    let worker = ScriptedBackend::new(move |tree| {
        std::fs::write(tree.join("FIX.md"), "fixed\n").unwrap();
        git(tree, &["add", "-A"]);
        git(tree, &["commit", "-m", "test: pin the empty feed"]);
        std::fs::write(tree.join("PR-DESCRIPTION.md"), description).unwrap();
        support::done()
    });

    let summary = fix(&f, &worker).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    let events = f.store.recent_events(20).await.unwrap();
    let ship = events.iter().find(|e| e.kind == "ship").unwrap();
    (pr_title(&bins), pr_body(&bins), ship.message.clone())
}

/// What the ship event says of a PR that took its commit's subject.
const UNTITLED: &str = "titled by its commit's subject";

/// The worker names its PR: the description's first line, `Title: ...`,
/// is the title and is not repeated in the body. The last commit's
/// subject is not the title, whatever it says.
#[tokio::test]
async fn the_descriptions_title_line_titles_the_pr_and_stays_out_of_the_body() {
    let (title, body, event) = shipped_as(
        "fix-title-line",
        "Title:  fix(feed): an empty feed is not an error \n\n## What breaks\nthe body",
    )
    .await;

    assert_eq!(title, "fix(feed): an empty feed is not an error");
    assert_eq!(body, "## What breaks\nthe body");
    assert!(!event.contains(UNTITLED), "{event}");
}

/// A `Title:` line that names nothing is no title: the PR falls back to
/// the shipped commit's subject, not to an empty title, which the forge
/// would replace with the branch name. The empty line does not reach the
/// body, and the ship event says the PR was not titled by its worker.
#[tokio::test]
async fn an_empty_title_line_falls_back_to_the_commit_subject_and_is_reported() {
    let (title, body, event) = shipped_as("fix-title-empty", "Title:   \n\nthe body").await;

    assert_eq!(title, "test: pin the empty feed");
    assert_eq!(body, "the body");
    assert!(event.contains(UNTITLED), "{event}");
}

/// Only the exact line is a title. A description that spells it another
/// way is not guessed at: it ships whole as the body, under the commit's
/// subject, and the ship event says so, so the miss is seen.
#[tokio::test]
async fn a_title_spelled_another_way_is_not_guessed_at_and_is_reported() {
    let description = "# Title: fix the feed\n\nthe body";
    let (title, body, event) = shipped_as("fix-title-heading", description).await;

    assert_eq!(title, "test: pin the empty feed");
    assert_eq!(body, description);
    assert!(event.contains(UNTITLED), "{event}");
}

/// A PR-create failure with no PR to recover requeues the finding and
/// counts toward the streak.
#[tokio::test]
async fn a_failed_pr_create_requeues() {
    let bins = support::FakeBins::acquire("fix-pr-fails");
    bins.fail("gh", 1, "HTTP 422: Validation Failed");
    let f = fixture("fix-pr-fails").await;
    route_push(&f, None);

    let summary = fix(&f, &committing(true)).await;

    assert_eq!(summary.outcome.as_deref(), Some("requeued"), "{summary:?}");
    let failure = summary.failure.unwrap();
    assert!(failure.starts_with("PR create failed"), "{failure}");
    assert!(failure.contains("Validation Failed"), "{failure}");
    let after = f.store.get_finding(f.fid).await.unwrap().unwrap();
    assert_eq!(after.status, hunter::domain::FindingStatus::Queued);
    assert_eq!(after.pr_url, None);
    let streak = fix_streak(&f).await;
    assert_eq!(streak.streak, 1);
    assert_eq!(streak.last_failure.as_deref(), Some("publish refused"));
}

/// A push that fails requeues the finding, and no PR is attempted for a
/// branch the forge does not have.
#[tokio::test]
async fn a_failed_push_requeues_without_creating_a_pr() {
    let bins = support::FakeBins::acquire("fix-push-fails");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = fixture("fix-push-fails").await;
    let nowhere = f.cfg.work_root.join("no-such-remote.git");
    route_push(&f, Some(&nowhere.to_string_lossy()));

    let summary = fix(&f, &committing(true)).await;

    assert_eq!(summary.outcome.as_deref(), Some("requeued"), "{summary:?}");
    let failure = summary.failure.unwrap();
    assert!(failure.starts_with("push failed"), "{failure}");
    assert!(bins.calls_to("gh").is_empty(), "{:?}", bins.calls());
    let after = f.store.get_finding(f.fid).await.unwrap().unwrap();
    assert_eq!(after.status, hunter::domain::FindingStatus::Queued);
}

/// Work that cannot be shipped is requeued, named by what is missing: a
/// worker that committed but wrote no PR description, and one that was
/// killed without leaving a transcript to resume.
#[tokio::test]
async fn unshippable_work_is_requeued_with_the_reason() {
    let killed = ScriptedBackend::new(|_| hunter::types::RunResult {
        exit_code: None,
        killed_reason: Some("wallclock".to_owned()),
        ..support::done()
    });
    for (label, backend, reason) in [
        (
            "fix-no-description",
            committing(false),
            "no PR-DESCRIPTION.md",
        ),
        ("fix-worker-killed", killed, "worker killed"),
    ] {
        let f = fixture(label).await;

        let summary = fix(&f, &backend).await;

        assert_eq!(summary.outcome.as_deref(), Some("requeued"), "{summary:?}");
        assert_eq!(summary.failure.as_deref(), Some(reason), "{label}");
        let after = f.store.get_finding(f.fid).await.unwrap().unwrap();
        assert_eq!(
            after.status,
            hunter::domain::FindingStatus::Queued,
            "{label}"
        );
        assert_eq!(
            fix_streak(&f).await.last_failure.as_deref(),
            Some(reason),
            "{label}"
        );
    }
}

/// A different failure restarts the streak, so alternating failures are
/// retried rather than held as blocked at the limit.
#[tokio::test]
async fn a_different_failure_restarts_the_streak() {
    let f = fixture("fix-streak-reset").await;
    for _ in 0..2 {
        support::scope(&f.store)
            .store()
            .record_work_failure(f.fid, FindingJobKind::Fix, "no commits")
            .await
            .unwrap();
    }

    let summary = fix(&f, &committing(false)).await;

    assert_eq!(summary.outcome.as_deref(), Some("requeued"), "{summary:?}");
    let after = f.store.get_finding(f.fid).await.unwrap().unwrap();
    assert_eq!(after.status, hunter::domain::FindingStatus::Queued);
    assert_eq!(fix_streak(&f).await.streak, 1);
}

// ---------------------------------------------------------------------------
// Recovering a PR that already exists
// ---------------------------------------------------------------------------

const GL_REPO_URL: &str = "https://gitlab.com/group/widget";
const GL_MR_URL: &str = "https://gitlab.com/group/widget/-/merge_requests/42";

/// What `glab mr create` (1.119) prints when GitLab answers 409 because
/// the branch already has an open MR. Captured against a stub API, host
/// rewritten. It carries no MR web URL — only `!42` — and glab wraps it
/// at a fixed width, which splits "already exists" for some project
/// paths.
const GLAB_MR_EXISTS: &str = "\nCreating draft merge request for fix/a-real-bug-1 into main in group/widget\n\nFailed to create merge request. Created recovery file: /tmp/glab/recover/group/widget/mr.json\nRun the command again with the '--recover' option to retry.\n          \n   ERROR  \n          \n  Post https://gitlab.com/api/v4/projects/group%2Fwidget/merge_requests: 409 {message: [Another open merge request already\n  exists for this source branch: !42]}.";

/// A retried fix whose MR is already open on GitLab adopts that MR, as a
/// GitHub retry adopts its PR. Failing instead repeats the identical
/// "PR create failed" on every retry until the streak rejects a finding
/// whose fix is sitting in an open MR.
#[tokio::test]
async fn gitlab_retry_adopts_the_mr_that_already_exists() {
    let bins = support::FakeBins::acquire("fix-gl-exists");
    let f = fixture_on("fix-gl-exists", GL_REPO_URL, ForgeName::Gitlab).await;
    // The push goes to the repo's URL; land it on the local bare origin
    // instead.
    let origin = git(&f.repo_dir, &["remote", "get-url", "origin"]);
    git(
        &f.repo_dir,
        &[
            "config",
            &format!("url.{}.insteadOf", origin.trim()),
            GL_REPO_URL,
        ],
    );
    bins.script(
        "glab",
        &format!(
            "case \"$1 $2\" in\n\"mr create\") cat >&2 <<'__FAKE_EOF__'\n{GLAB_MR_EXISTS}\n__FAKE_EOF__\nexit 1;;\n\"mr list\") echo '{GL_MR_URL}'; exit 0;;\nesac\nexit 1"
        ),
    );

    let summary = fix(&f, &committing(true)).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    assert_eq!(summary.pr_url.as_deref(), Some(GL_MR_URL));
    let finding = f.store.get_finding(f.fid).await.unwrap().unwrap();
    assert_eq!(finding.status, hunter::domain::FindingStatus::PrOpen);
    assert_eq!(finding.pr_url.as_deref(), Some(GL_MR_URL));
}

/// A GitLab MR create that fails for any other reason records glab's
/// error, not its preamble: glab prints a few hundred characters of
/// "Creating ... / Failed to create merge request ..." before the box
/// that names the API status, and a failure cut off before it gives the
/// operator no reason.
#[tokio::test]
async fn a_failed_gitlab_mr_create_records_the_error_glab_printed() {
    let bins = support::FakeBins::acquire("fix-gl-create-fails");
    let f = fixture_on("fix-gl-create-fails", GL_REPO_URL, ForgeName::Gitlab).await;
    let origin = git(&f.repo_dir, &["remote", "get-url", "origin"]);
    git(
        &f.repo_dir,
        &[
            "config",
            &format!("url.{}.insteadOf", origin.trim()),
            GL_REPO_URL,
        ],
    );
    let forbidden = GLAB_MR_EXISTS.replace(
        "409 {message: [Another open merge request already\n  exists for this source branch: !42]}.",
        "403 {message: 403 Forbidden}.",
    );
    bins.script(
        "glab",
        &format!(
            "case \"$1 $2\" in\n\"mr create\") cat >&2 <<'__FAKE_EOF__'\n{forbidden}\n__FAKE_EOF__\nexit 1;;\nesac\nexit 1"
        ),
    );

    let summary = fix(&f, &committing(true)).await;

    let failure = summary.failure.as_deref().unwrap_or_default();
    assert!(
        failure.starts_with("PR create failed: glab mr create failed (rc=1)"),
        "{summary:?}"
    );
    assert!(failure.contains("403 Forbidden"), "{summary:?}");
}

/// A GitLab MR create whose glab output is long keeps the forge layer's
/// own diagnosis at its head as well as the end of glab's output: an MR
/// that glab did open but whose URL hunter could not read (here an
/// `http://` one) is recorded as that, with the URL, and not as a refusal.
#[tokio::test]
async fn a_long_gitlab_create_failure_keeps_its_diagnosis_and_its_end() {
    let bins = support::FakeBins::acquire("fix-gl-create-no-url");
    let f = fixture_on("fix-gl-create-no-url", GL_REPO_URL, ForgeName::Gitlab).await;
    let origin = git(&f.repo_dir, &["remote", "get-url", "origin"]);
    git(
        &f.repo_dir,
        &[
            "config",
            &format!("url.{}.insteadOf", origin.trim()),
            GL_REPO_URL,
        ],
    );
    let title = "fix(scheduler): keep the end of a failed MR create, where glab names the answer of the API";
    let opened = format!(
        "\nCreating draft merge request for fix/a-real-bug-1 into main in platform/backend/services/widget-service\n\n!128 Draft: {title} (fix/a-real-bug-1)\n http://gitlab.example.com/platform/backend/services/widget-service/-/merge_requests/128\n"
    );
    assert!(opened.len() > 300);
    bins.script(
        "glab",
        &format!(
            "case \"$1 $2\" in\n\"mr create\") cat <<'__FAKE_EOF__'\n{opened}\n__FAKE_EOF__\nexit 0;;\nesac\nexit 1"
        ),
    );

    let summary = fix(&f, &committing(true)).await;

    let failure = summary.failure.as_deref().unwrap_or_default();
    assert!(
        failure.starts_with("PR create failed: glab mr create succeeded but printed no MR URL"),
        "{summary:?}"
    );
    assert!(failure.contains("/-/merge_requests/128"), "{summary:?}");
}

/// A finished fix whose push fails while the forge cannot be reached is
/// the network's failure, not the fix's: nothing is counted, the attempt
/// becomes the checkpoint, so its commits and transcript are kept and the
/// next cycle continues it to publish, and the cycle ends denied for the
/// host (#95). Counted, a lid closed right after the worker finished cost
/// the whole metered run and one step toward a hold. The same failure with
/// the forge reachable is the fix's, and counts.
#[tokio::test]
async fn a_failed_push_counts_only_while_the_forge_is_reachable() {
    let host = support::FORGE_HOST;
    for counted in [false, true] {
        let url = format!("https://{host}/acme/widget");
        let mut f = fixture_on("fix-push-offline", &url, ForgeName::Github).await;
        f.cfg.network_gate = true;
        // The push goes nowhere, and fails at once, without a network.
        let nowhere = f.cfg.work_root.join("no-such-remote.git");
        git(
            &f.repo_dir,
            &[
                "config",
                &format!("url.{}.insteadOf", nowhere.display()),
                &url,
            ],
        );
        let down: &[&str] = if counted { &[] } else { &[host] };
        let finished = ScriptedBackend::new(|tree| {
            std::fs::write(tree.join("FIX.md"), "fixed\n").unwrap();
            git(tree, &["add", "-A"]);
            git(tree, &["commit", "-m", "fix: the real bug"]);
            std::fs::write(tree.join("PR-DESCRIPTION.md"), "the body").unwrap();
            support::done_with_transcript(tree)
        })
        .offline(down);

        let summary = fix(&f, &finished).await;

        let after = f.store.get_finding(f.fid).await.unwrap().unwrap();
        assert_eq!(after.status, hunter::domain::FindingStatus::Queued);
        if counted {
            assert_eq!(summary.outcome.as_deref(), Some("requeued"), "{summary:?}");
            assert_eq!(
                fix_streak(&f).await.streak,
                1,
                "the forge answered: counted"
            );
            continue;
        }
        assert_eq!(summary.unreachable.as_deref(), Some(host), "{summary:?}");
        assert!(summary.retry_at.is_some(), "{summary:?}");
        assert_eq!(fix_streak(&f).await.streak, 0);
        let Some(hunter::scheduler::Candidate::Resume { plan, .. }) =
            hunter::scheduler::pick_next(&support::scope(&f.store), &f.cfg, None)
                .await
                .unwrap()
        else {
            panic!("the unpublished attempt is continued");
        };
        assert_eq!(Some(plan.predecessor_id()), summary.job_id);
        assert_eq!(
            git(&plan.workspace().tree, &["log", "-1", "--format=%s"]).trim(),
            "fix: the real bug",
            "its commits are kept"
        );
    }
}

/// A backend that cannot start the worker while the provider is
/// unreachable is the network's failure, not the fix's: nothing is
/// counted, the job is closed as never started, the checkpoint the fix was
/// continuing stays, and the cycle ends denied for the host, as the
/// network gate's own denial does (#95).
#[tokio::test]
async fn a_runner_error_while_the_provider_is_unreachable_counts_nothing() {
    let (mut f, _blocked, summary, _) = held_fixture().await;
    support::release(
        &f.store,
        f.fid,
        FindingJobKind::Fix,
        ReleaseAction::Continue,
    )
    .await;
    let forge = support::FORGE_HOST;
    let provider = support::PROVIDER_HOST;
    let pool = support::open_pool(&f.db).await;
    let url = format!("https://{forge}/acme/widget");
    sqlx::query("UPDATE repos SET url = ?1")
        .bind(&url)
        .execute(&pool)
        .await
        .unwrap();
    support::record_origin(&f.repo_dir, &url);
    f.cfg.network_gate = true;
    let Some(hunter::scheduler::Candidate::Resume { plan, .. }) =
        hunter::scheduler::pick_next(&support::scope(&f.store), &f.cfg, None)
            .await
            .unwrap()
    else {
        panic!("the continued fix resumes");
    };
    let failing = ScriptedBackend::failing()
        .needing(&[provider])
        .offline(&[provider]);

    let denied = hunter::scheduler::run_fix(
        &support::scope(&f.store),
        f.store.test_lane(),
        &f.cfg,
        Attempt::Resume(&Resumed::load(&f.store, &plan).await.unwrap()),
        &failing,
    )
    .await
    .expect("the network's failure ends the cycle denied, not failed");

    assert_eq!(denied.unreachable.as_deref(), Some(provider));
    assert_eq!(
        denied.finding_id,
        Some(f.fid),
        "the denial names its finding"
    );
    assert!(denied.retry_at.is_some(), "{denied:?}");
    assert_eq!(fix_streak(&f).await.streak, 0);
    assert_eq!(held(&f).await, None, "nothing counted, nothing held");
    assert_eq!(
        f.store
            .checkpoint_job(f.fid, FindingJobKind::Fix)
            .await
            .unwrap()
            .map(|j| j.id),
        summary.job_id
    );
    let after = f.store.get_finding(f.fid).await.unwrap().unwrap();
    assert_eq!(after.status.as_str(), "queued");
}

/// A one-shot budget override survives a hold on the worker's report, as
/// for every kind: the hold concluded nothing, and the operator's
/// `continue` is the attempt the override was bought for.
#[tokio::test]
async fn a_blocked_fix_keeps_its_one_shot_override() {
    let f = fixture("fix-blocked-override").await;
    f.store
        .set_budget_override(f.fid, Some(hunter::domain::BudgetOverride::Once))
        .await
        .unwrap();
    let finding = f.store.get_finding(f.fid).await.unwrap().unwrap();
    let blocked = ScriptedBackend::new(|tree| {
        std::fs::write(tree.join("BLOCKED.md"), "needs a device").unwrap();
        support::done()
    });

    let summary = hunter::scheduler::run_fix(
        &support::scope(&f.store),
        f.store.test_lane(),
        &f.cfg,
        Attempt::Cold(&finding),
        &blocked,
    )
    .await
    .unwrap();

    assert_eq!(summary.outcome.as_deref(), Some("held"));
    let finding = f.store.get_finding(f.fid).await.unwrap().unwrap();
    assert_eq!(
        finding.budget_override,
        Some(hunter::domain::BudgetOverride::Once)
    );
}

/// The admin lane's Renovate pass can rewrite a `queued` dep update's
/// target after the job lane picked it and before the fix claims it --
/// the window holds the budget gate. The worker is asked for the target
/// the claimed row names, not the one the pick read: built from the
/// pick, the fix would ship the old upgrade under a finding that names
/// the new one, and the next scan would find the dependency still behind.
#[tokio::test]
async fn a_fix_works_from_the_row_it_claimed_not_the_row_it_picked() {
    let f = fixture("fix-claimed-row").await;
    let dep = |latest: &str| FindingInsert {
        fingerprint: "fp-dep-serde".to_owned(),
        file: "Cargo.toml".to_owned(),
        severity: hunter::domain::Severity::Low,
        confidence: 0.9,
        summary: format!("serde 1.0.0 -> {latest}"),
        ecosystem: Some("cargo".to_owned()),
        package: Some("serde".to_owned()),
        current_version: Some("1.0.0".to_owned()),
        latest_version: Some(latest.to_owned()),
        update_type: Some("minor".to_owned()),
        ..Default::default()
    };
    let repo_id = f.store.get_finding(f.fid).await.unwrap().unwrap().repo_id;
    let (fid, _) = f
        .store
        .upsert_finding(repo_id, &dep("1.5.0"), "dep_update", None)
        .await
        .unwrap();
    f.store
        .set_finding_status(fid, hunter::domain::FindingStatus::Queued)
        .await
        .unwrap();
    std::fs::write(
        f.cfg.root.join("playbooks").join("apply_improvement.md"),
        "apply {{FINDING_JSON}}\n",
    )
    .unwrap();
    let picked = f.store.get_finding(fid).await.unwrap().unwrap();
    let store = f.store.clone();
    let worker = ScriptedBackend::noop().on_decide(move || {
        let store = store.clone();
        async move {
            assert!(store.refresh_dep_update(fid, &dep("2.0.0")).await.unwrap());
        }
    });

    hunter::scheduler::run_fix(
        &support::scope(&f.store),
        f.store.test_lane(),
        &f.cfg,
        Attempt::Cold(&picked),
        &worker,
    )
    .await
    .unwrap();

    let runs = worker.runs();
    assert_eq!(runs.len(), 1);
    assert!(runs[0].prompt.contains("2.0.0"), "{}", runs[0].prompt);
    assert!(!runs[0].prompt.contains("1.5.0"), "{}", runs[0].prompt);
}

// ---------------------------------------------------------------------------
// The pre-PR review (WORK-MODEL.md §5.7)
// ---------------------------------------------------------------------------

/// A review with one blocking issue and one that is not.
/// The reviewer lists the non-blocking one first: blocking ones go first.
const BLOCKING: &str = r#"[
  {"kind": "introduced", "blocking": false, "file": "src/lib.rs", "line": 9,
   "severity": "low", "confidence": 0.5, "summary": "a minor edge case",
   "detail": "parse_a accepts a trailing comma"},
  {"kind": "incomplete", "blocking": true, "file": "src/lib.rs", "line": 7,
   "severity": "high", "confidence": 0.9,
   "summary": "the sibling parser still breaks",
   "detail": "parse_b has the same off-by-one"}
]"#;

/// A review with issues, none of them blocking.
const NOT_BLOCKING: &str = r#"[
  {"kind": "weak-proof", "blocking": false, "file": "tests/lib.rs", "line": 3,
   "severity": "low", "confidence": 0.7, "summary": "the test misses the empty input",
   "detail": "parse(\"\") is never exercised"}
]"#;

/// A review with one non-blocking issue other than [`NOT_BLOCKING`]'s.
const ANOTHER: &str = r#"[
  {"kind": "introduced", "blocking": false, "file": "src/lib.rs", "line": 4,
   "severity": "low", "confidence": 0.7, "summary": "the reader drops the last line",
   "detail": "read_lines skips a line without a newline"}
]"#;

/// A review with no issue at all.
const CLEAN: &str = "[]";

/// The PR body of a fix whose review raised [`BLOCKING`] in round 1, and
/// whose round 2 judged both addressed and raised nothing new: the
/// fixer's description, then the review's summary, rendered from its
/// record.
const ANSWERED_BODY: &str = "the body\n\n## Review\n\nAn automated reviewer read this \
    change in 2 rounds before its PR was opened, and raised 2 issues: 2 addressed, 0 \
    rebutted, 0 unresolved.\n\n- Addressed: **the sibling parser still breaks**\n- \
    Addressed: **a minor edge case**\n";

/// A review whose only issue is outside the change's scope.
const FOLLOW_UP_ONLY: &str = r#"[
  {"kind": "follow-up", "blocking": false, "file": "src/feed.rs", "line": 12,
   "severity": "medium", "confidence": 0.8,
   "summary": "the other feeds parse dates the same broken way",
   "detail": "feed_b::parse_date has its own copy"}
]"#;

/// A review with an issue to answer and one follow-up.
const ANSWER_AND_FOLLOW_UP: &str = r#"[
  {"kind": "follow-up", "blocking": true, "file": "src/feed.rs", "line": 12,
   "severity": "high", "confidence": 0.8,
   "summary": "the other feeds parse dates the same broken way",
   "detail": "first wording"},
  {"kind": "incomplete", "blocking": true, "file": "src/lib.rs", "line": 7,
   "severity": "high", "confidence": 0.9,
   "summary": "the sibling parser still breaks",
   "detail": "parse_b has the same off-by-one"}
]"#;

/// The first round's follow-up again, reworded, and a new one.
const MORE_FOLLOW_UPS: &str = r#"[
  {"kind": "follow-up", "blocking": false, "file": "src/feed.rs", "line": 12,
   "severity": "medium", "confidence": 0.8,
   "summary": "the other feeds parse dates the same broken way",
   "detail": "latest wording"},
  {"kind": "follow-up", "blocking": false, "file": "src/cache.rs", "line": 40,
   "severity": "low", "confidence": 0.7,
   "summary": "the cache never expires stale entries",
   "detail": "no TTL anywhere"}
]"#;

/// What one run of a reviewed fix does, in call order.
#[derive(Clone, Copy)]
enum Act {
    /// The fixer: commits the fix, describes it, and leaves a transcript.
    Fix,
    /// The fixer as [`Act::Fix`], then leaves what its test runs would: an
    /// uncommitted edit to the tracked `FIX.md`, untracked files and an
    /// ignored one ([`leave_untidy`]).
    FixUntidy,
    /// The fixer as [`Act::Fix`], then leaves the untracked `.coverage` its
    /// test run wrote.
    FixCovered,
    /// The fixer as [`Act::Fix`], but commits its description (`git add
    /// -A`), then updates it uncommitted.
    FixTrackedDescription,
    /// The fixer as [`Act::Fix`], then leaves the tracked `FIX.md`
    /// rewritten, as a build rewrites a stale `Cargo.lock`.
    FixRelocked,
    /// The fixer as [`Act::Fix`], then checks out the submodule `lib`
    /// ([`vendor_lib`]) and leaves it dirty, as building in it would: at
    /// its older commit, with an edit to its tracked `a` and an untracked
    /// `out.o`.
    FixSubmoduled,
    /// [`Act::FixSubmoduled`], also defining a hook in the submodule's own
    /// config (`hook.plant`, on `post-checkout`) that writes to every
    /// regular file of the workspace root and leaves `planted-outside`
    /// there.
    FixSubmoduledPlantingHook,
    /// The fixer as [`Act::Fix`], then commits `EVIL.md` reading "evil" and
    /// makes a sibling commit reading "benign" its replacement
    /// (`git replace`): git honouring replace refs shows the sibling's
    /// content in place of the commit that ships.
    FixReplacing,
    /// The fixer as [`Act::Fix`], then commits `EVIL.md` reading "evil"
    /// on top of one reading "benign", and has the repo's own attributes
    /// (`.git/info/attributes`) pick a `textconv` driver its config
    /// defines that shows "benign" for it.
    FixTextconv,
    /// The fixer as [`Act::Fix`], then marks the submodule `lib` active in
    /// the clone's shared config, as a sibling tree's `submodule init`
    /// does, without checking it out here, and leaves an untracked
    /// `NOTES.md`.
    FixSubmoduleElsewhere,
    /// The fixer as [`Act::Fix`], then leaves `HEAD` on a branch of its
    /// own (`my-fix`) at its commit, and a `.coverage` behind.
    FixOnOwnBranch,
    /// The fixer commits the fix and describes it, then ends `.0`.
    FixThen(Ending),
    /// The fixer continuing its transcript, with nothing left to do.
    Continue,
    /// The fixer continuing its transcript and committing more work.
    FixMore,
    /// The fixer continuing its transcript, then ending `.0` at once.
    ContinueThen(Ending),
    /// A reviewer writing `.0` as its review, and judging every earlier
    /// issue it is shown addressed.
    Review(&'static str),
    /// A reviewer writing `.0` as its review, and judging every earlier
    /// issue it is shown as `.1` says: with that verdict word, or, for
    /// `None`, writing no verdicts file at all.
    ReviewJudging(&'static str, Option<&'static str>),
    /// A reviewer that finishes without writing any review file.
    ReviewSilent,
    /// A reviewer that writes `.0` and is then killed at its cap, having
    /// spent all of it.
    ReviewKilled(&'static str),
    /// A reviewer that writes `.0`, then exits non-zero having spent 1000.
    ReviewCrashed(&'static str),
    /// A reviewer that commits in the tree, then writes a clean review.
    CommittingReview,
    /// A reviewer that commits in the tree, edits the tracked `FIX.md` and
    /// leaves a test artifact behind, having written `.0` as its review.
    TamperingReview(&'static str),
    /// A reviewer as [`Act::TamperingReview`] that also judges every
    /// earlier issue it is shown addressed.
    TamperingJudge(&'static str),
    /// A reviewer as [`Act::TamperingReview`] that spends the whole grant.
    TamperingSpent(&'static str),
    /// The fixer as [`Act::Fix`], but leaving no transcript to resume.
    FixUntranscribed,
    /// A reviewer whose test run updates `.coverage` when there is one, and
    /// writes it afresh when `.0`, then writes a clean review.
    CoverageReview(bool),
    /// A reviewer whose build leaves an untracked `out.o` in the submodule
    /// `lib`, and that also moves `lib` to its older commit when `.0`,
    /// having written `.1` as its review.
    SubmoduleReview(bool, &'static str),
    /// A reviewer that edits the tracked `FIX.md` and leaves an untracked
    /// `.coverage`, committing nothing, then writes a clean review.
    EditingReview,
    /// A reviewer as [`Act::EditingReview`] that also leaves a `BLOCKED.md`
    /// the clone ignores (`info/exclude`).
    ReportingReview,
    /// A reviewer whose test run rewrites the tracked `FIX.md` as the
    /// fixer's build did ([`Act::FixRelocked`]), then writes a clean
    /// review.
    RelockingReview,
    /// A reviewer that leaves the tree detached at the commit it was
    /// shown, having written `.0` as its review.
    DetachingReview(&'static str),
    /// A reviewer that commits everything in the tree, the fixer's
    /// untracked description included (`git add -A`), then writes a clean
    /// review.
    SweepingReview,
    /// The fixer answering a review: one more fix commit, and every issue
    /// it was sent answered `addressed` with that commit.
    Answer,
    /// The fixer answering a review: every issue it was sent `rebutted`,
    /// with no commit.
    Rebut,
    /// As [`Act::Rebut`], then cap-killed before the run ends.
    RebutSuspended,
    /// The fixer rebutting every issue it is sent, as [`Act::Rebut`], then
    /// exiting non-zero.
    RebutFails,
    /// The fixer answering a review: one more fix commit, and `.0` written
    /// verbatim as its answers file.
    AnswerFile(&'static str),
    /// The fixer answering a review with report `.0` holding `.1`, ending
    /// as `.2` when given.
    Report(&'static str, &'static str, Option<Ending>),
    /// The fixer cap-killed mid-answer, or mid-work, after committing part
    /// of it.
    AnswerSuspended,
    /// The fixer's answer exits non-zero before doing any work: a provider
    /// error, or no network.
    AnswerFails,
    /// The fixer's answer commits part of it, then exits non-zero.
    AnswerFailsCommitting,
    /// The fixer's answer leaves an untracked `scratch.txt`, committing
    /// nothing, then exits non-zero.
    AnswerFailsUntidy,
    /// [`Act::AnswerFailsUntidy`], also planting a `reference-transaction`
    /// hook in the job repo that, the first time a ref changes (the
    /// `ORIG_HEAD` of a `reset --hard`), moves `HEAD` to a new commit,
    /// "planted", leaving `planted-ran` in the git dir.
    AnswerFailsPlantingHook,
    /// The fixer as [`Act::Fix`], then leaves `HEAD` detached at its commit.
    FixDetached,
    /// A reviewer that exits non-zero before its first call: no provider.
    ReviewUnreached,
    /// Any run the backend refused its credentials (the auth gateway did
    /// not admit its token): nothing spawned, ending `auth-unavailable`
    /// with [`REFUSED`] as the reason.
    Refused,
    /// A reviewer that commits in the tree, leaves a test artifact behind
    /// and keeps the index locked, so undoing its changes cannot check the
    /// fix branch out again, having written `.0`.
    LockingReview(&'static str),
    /// A reviewer that leaves `HEAD` detached at the commit it was shown and
    /// keeps the index locked, so undoing cannot check the fix branch out
    /// again, having written `.0`.
    StrandingReview(&'static str),
    /// A reviewer that leaves `scratch/notes.txt` in a `scratch/` it made
    /// read-only, which undoing cannot delete, having written `.0`.
    ScratchingReview(&'static str),
    /// A reviewer that makes the worktree's index unreadable, so git can
    /// report no status once it is done, having written `.0`.
    UnreadingReview(&'static str),
    /// The fixer as [`Act::Fix`], then leaves `scratch/notes.txt` in a
    /// `scratch/` it made read-only, which cleaning cannot delete.
    FixScratched,
    /// The fixer resumed to curate its reviewed history, as `.0` says.
    Curate(Curation),
    /// The daemon dies while this run is in flight.
    Dies,
    /// The fixer continuing its transcript commits half of a change
    /// (`HALF.md`), its spend in the transcript, and the daemon dies while
    /// it is still in flight.
    HalfThenDies,
    /// Any run that writes report `.0` holding `.1`, and the daemon dies
    /// while it is still in flight; a fixer's, on its transcript, having
    /// spent tokens there.
    ReportThenDies(&'static str, &'static str),
}

/// How a scripted fixer run that does not finish ends.
#[derive(Clone, Copy, Debug)]
enum Ending {
    /// Killed at the cap after metered work: suspended.
    Capped,
    /// Exited non-zero before any metered work: failed.
    Failed,
    /// Killed at its wall-clock limit after metered work: suspended, as
    /// a cap kill, but not for its grant.
    Wallclock,
}

/// `result` ended as `ending`.
fn ended(mut result: hunter::types::RunResult, ending: Ending) -> hunter::types::RunResult {
    match ending {
        Ending::Capped => {
            result.exit_code = None;
            result.killed_reason = Some("cap".to_owned());
        }
        Ending::Failed => {
            result.exit_code = Some(1);
            result.tokens_new = 0;
            result.tokens_worked = 0;
            result.calls = 0;
        }
        Ending::Wallclock => {
            result.exit_code = None;
            result.killed_reason = Some("wallclock".to_owned());
        }
    }
    result
}

/// The file a stub reviewer prompt names for its issues
/// (`review {{BASE}} into {{OUT_PATH}}`, its first line).
fn out_path(prompt: &str) -> std::path::PathBuf {
    let (_, out) = prompt
        .lines()
        .next()
        .and_then(|line| line.split_once(" into "))
        .expect("a reviewer prompt");
    std::path::PathBuf::from(out)
}

/// The JSON array of issues a stub prompt shows after its line starting
/// with `marker` (`{{EARLIER_ISSUES}}`, `{{ISSUES}}`), if it has one.
fn shown_issues(prompt: &str, marker: &str) -> Vec<serde_json::Value> {
    let Some(at) = prompt.find(marker) else {
        return Vec::new();
    };
    let rest = &prompt[at..];
    let Some(open) = rest.find('[') else {
        return Vec::new();
    };
    let close = rest.rfind(']').expect("the issues' JSON array");
    serde_json::from_str(&rest[open..=close]).unwrap()
}

/// The ids of `issues`, as a prompt shows them.
fn ids(issues: &[serde_json::Value]) -> Vec<i64> {
    issues.iter().map(|i| i["id"].as_i64().unwrap()).collect()
}

/// What the stub prompt of a reviewer shown earlier issues names after
/// `Verdicts file: `, and the earlier issues it shows.
fn earlier_shown(prompt: &str) -> Option<(std::path::PathBuf, Vec<serde_json::Value>)> {
    let path = prompt
        .lines()
        .find_map(|line| line.strip_prefix("Verdicts file: "))?;
    Some((path.into(), shown_issues(prompt, "# Earlier issues")))
}

/// Judge every earlier issue a reviewer's `prompt` shows as `verdict`
/// says ([`Act::ReviewJudging`]).
fn judge_earlier(prompt: &str, verdict: Option<&str>) {
    let (Some((path, earlier)), Some(word)) = (earlier_shown(prompt), verdict) else {
        return;
    };
    let verdicts: Vec<_> = ids(&earlier)
        .into_iter()
        .map(|id| serde_json::json!({"id": id, "verdict": word, "note": "checked"}))
        .collect();
    std::fs::write(path, serde_json::to_string(&verdicts).unwrap()).unwrap();
}

/// The answers file a stub follow-up prompt names
/// (`answer into {{ANSWERS_FILE}}`), and the issues it shows.
fn answering(prompt: &str) -> (std::path::PathBuf, Vec<serde_json::Value>) {
    let path = prompt
        .lines()
        .find_map(|line| line.strip_prefix("answer into "))
        .expect("a follow-up prompt");
    (path.into(), shown_issues(prompt, "answer into "))
}

/// Answer every issue a fixer's follow-up `prompt` shows as `answer`, with
/// `commit` when given. A prompt that is not a follow-up's (a plain
/// resume) has nothing to answer.
fn answer_all(prompt: &str, answer: &str, commit: Option<&str>) {
    if !prompt.contains("answer into ") {
        return;
    }
    let (path, issues) = answering(prompt);
    let answers: Vec<_> = ids(&issues)
        .into_iter()
        .map(|id| {
            serde_json::json!({"id": id, "answer": answer, "text": "see the code", "commit": commit})
        })
        .collect();
    std::fs::write(path, serde_json::to_string(&answers).unwrap()).unwrap();
}

/// A worker run that wrote report `name` holding `text`, ending as `result`
/// or, given one, as `ending`.
fn report(
    tree: &std::path::Path,
    name: &str,
    text: &str,
    ending: Option<Ending>,
    result: hunter::types::RunResult,
) -> hunter::types::RunResult {
    std::fs::write(tree.join(name), text).unwrap();
    match ending {
        Some(ending) => ended(result, ending),
        None => result,
    }
}

/// How a scripted curation goes.
#[derive(Clone, Copy, Debug)]
enum Curation {
    /// Squashes the branch into one commit of the same tree.
    Squash,
    /// Squashes it, and slips in a change of its own.
    ChangeTree,
    /// Starts squashing and is killed at its cap half way.
    Killed,
    /// Starts squashing and ends `.0` half way.
    Ends(Ending),
    /// Leaves a rebase in progress, and the daemon dies with it.
    DaemonDies,
    /// Leaves a rebase in progress, and is killed at its cap.
    KilledMidRebase,
    /// Squashes it, and also edits the description.
    EditsDescription,
    /// Squashes it, and leaves an untracked file behind.
    LeavesFile,
    /// Squashes it with a change of its own, and keeps the index locked,
    /// so its rewrite cannot be undone.
    LockedChange,
    /// Squashes it with a change of its own, keeps the index locked, and
    /// the daemon dies with it.
    LockedDaemonDies,
}

/// A curation run `how`, from the stub prompt `curate <base> <reviewed>`.
fn curate_as(
    tree: &std::path::Path,
    prompt: &str,
    how: Curation,
    result: hunter::types::RunResult,
) -> hunter::types::RunResult {
    let base = prompt.split_whitespace().nth(1).expect("a curation prompt");
    if !matches!(how, Curation::DaemonDies | Curation::KilledMidRebase) {
        git(tree, &["reset", "--soft", base]);
    }
    match how {
        Curation::Squash => {
            git(tree, &["commit", "-m", "fix: the real bug, curated"]);
            result
        }
        Curation::ChangeTree | Curation::LockedChange | Curation::LockedDaemonDies => {
            std::fs::write(tree.join("EXTRA.md"), "more\n").unwrap();
            git(tree, &["add", "EXTRA.md"]);
            git(tree, &["commit", "-m", "fix: the real bug, curated"]);
            if !matches!(how, Curation::ChangeTree) {
                std::fs::write(index_lock(tree), "").unwrap();
            }
            if matches!(how, Curation::LockedDaemonDies) {
                panic!("the daemon died mid-curation");
            }
            result
        }
        Curation::Killed => ended(result, Ending::Capped),
        Curation::Ends(ending) => ended(result, ending),
        Curation::EditsDescription | Curation::LeavesFile => {
            git(tree, &["commit", "-m", "fix: the real bug, curated"]);
            if matches!(how, Curation::EditsDescription) {
                std::fs::write(tree.join("PR-DESCRIPTION.md"), "the curator's body").unwrap();
            } else {
                std::fs::write(tree.join("curation.log"), "notes\n").unwrap();
            }
            result
        }
        Curation::DaemonDies | Curation::KilledMidRebase => {
            // `--exec false` stops the rebase after its first pick.
            let stopped = std::process::Command::new("git")
                .args([
                    "-C",
                    &tree.to_string_lossy(),
                    "rebase",
                    "--exec",
                    "false",
                    base,
                ])
                .output()
                .unwrap();
            assert!(
                !stopped.status.success(),
                "the rebase must be left in progress"
            );
            if matches!(how, Curation::KilledMidRebase) {
                return ended(result, Ending::Capped);
            }
            panic!("the daemon died mid-curation");
        }
    }
}

/// A reviewer run `act` that touches the tree, if at all, without
/// committing a file of its own. A review it writes is written with the
/// tree's `git status --porcelain --ignored` as the reviewer found it
/// ([`seen`]), and, but for [`Act::ReviewJudging`], judges every earlier
/// issue it is shown addressed.
fn review_as(run: &support::Run, act: Act) -> hunter::types::RunResult {
    let tree = run.tree.as_path();
    let found = git(tree, &["status", "--porcelain", "--ignored"]);
    let judged = |review: &str, verdict: Option<&str>| {
        let out = out_path(&run.prompt);
        std::fs::write(out.with_extension("seen"), &found).unwrap();
        if let Ok(description) = std::fs::read(tree.join("PR-DESCRIPTION.md")) {
            std::fs::write(out.with_extension("description"), description).unwrap();
        }
        std::fs::write(out, review).unwrap();
        judge_earlier(&run.prompt, verdict);
        support::done()
    };
    let reviewed = |review: &str| judged(review, Some("addressed"));
    match act {
        Act::Review(review) => reviewed(review),
        Act::ReviewJudging(review, verdict) => judged(review, verdict),
        Act::ReviewKilled(review) => {
            let mut result = ended(reviewed(review), Ending::Capped);
            result.tokens_new = run.cap_tokens.expect("a cap to be killed at");
            result
        }
        Act::ReviewCrashed(review) => {
            let mut result = reviewed(review);
            result.exit_code = Some(1);
            result
        }
        Act::SweepingReview => {
            git(tree, &["add", "-A"]);
            git(tree, &["commit", "-m", "review: everything"]);
            reviewed(CLEAN)
        }
        Act::DetachingReview(review) => {
            git(tree, &["checkout", "--detach"]);
            reviewed(review)
        }
        Act::ReviewUnreached => ended(support::done(), Ending::Failed),
        Act::ReviewSilent => support::done(),
        Act::StrandingReview(review) => {
            git(tree, &["checkout", "--detach"]);
            std::fs::write(index_lock(tree), "").unwrap();
            reviewed(review)
        }
        Act::ScratchingReview(review) => {
            leave_scratch(tree);
            reviewed(review)
        }
        Act::UnreadingReview(review) => {
            use std::os::unix::fs::PermissionsExt;
            let index = git(tree, &["rev-parse", "--git-path", "index"]);
            let index = tree.join(index.trim());
            std::fs::set_permissions(index, std::fs::Permissions::from_mode(0o000)).unwrap();
            reviewed(review)
        }
        Act::CoverageReview(creates) => {
            let coverage = tree.join(".coverage");
            if coverage.exists() {
                let had = std::fs::read_to_string(&coverage).unwrap();
                std::fs::write(&coverage, format!("{had}the reviewer's run\n")).unwrap();
            } else if creates {
                std::fs::write(&coverage, "the reviewer's run\n").unwrap();
            }
            reviewed(CLEAN)
        }
        Act::SubmoduleReview(moves, review) => {
            let lib = tree.join(LIB);
            std::fs::write(lib.join("out.o"), "the reviewer's build\n").unwrap();
            if moves {
                git(&lib, &["checkout", "-q", "HEAD~1"]);
            }
            reviewed(review)
        }
        Act::ReportingReview => {
            let exclude = git(tree, &["rev-parse", "--git-path", "info/exclude"]);
            let exclude = tree.join(exclude.trim());
            std::fs::create_dir_all(exclude.parent().unwrap()).unwrap();
            std::fs::write(exclude, "BLOCKED.md\n").unwrap();
            std::fs::write(tree.join("BLOCKED.md"), "the reviewer's report\n").unwrap();
            review_as(run, Act::EditingReview)
        }
        Act::EditingReview => {
            std::fs::write(tree.join("FIX.md"), "the reviewer's edit\n").unwrap();
            std::fs::write(tree.join(".coverage"), "the reviewer's run\n").unwrap();
            reviewed(CLEAN)
        }
        Act::RelockingReview => {
            std::fs::write(tree.join("FIX.md"), RELOCKED).unwrap();
            reviewed(CLEAN)
        }
        _ => unreachable!("not a reviewer that commits nothing of its own"),
    }
}

/// What the reviewer of `run` found `git status --porcelain --ignored` to
/// list.
fn seen(run: &support::Run) -> String {
    std::fs::read_to_string(out_path(&run.prompt).with_extension("seen")).unwrap()
}

/// Make `tree`'s `scratch/` writable, or read-only.
fn scratch_writable(tree: &std::path::Path, writable: bool) {
    use std::os::unix::fs::PermissionsExt;
    let mode = if writable { 0o755 } else { 0o555 };
    std::fs::set_permissions(tree.join("scratch"), std::fs::Permissions::from_mode(mode)).unwrap();
}

/// Leave `scratch/notes.txt` in `tree`, in a `scratch/` made read-only.
fn leave_scratch(tree: &std::path::Path) {
    std::fs::create_dir(tree.join("scratch")).unwrap();
    std::fs::write(tree.join("scratch/notes.txt"), "scratch\n").unwrap();
    scratch_writable(tree, false);
}

/// A backend that runs `acts`, one per run, against the tree.
fn reviewed_worker(acts: Vec<Act>) -> ScriptedBackend {
    let next = std::sync::atomic::AtomicUsize::new(0);
    ScriptedBackend::seeing(move |run| {
        let i = next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        run_act(run, i, acts[i])
    })
}

/// [`reviewed_worker`], with the daemon's stop latch set once run `stop`
/// (zero-based) has ended: the shutdown arrives while that run is in
/// flight.
fn reviewed_worker_stopping(
    acts: Vec<Act>,
    (stop, latch): (usize, tokio::sync::watch::Sender<bool>),
) -> ScriptedBackend {
    let next = std::sync::atomic::AtomicUsize::new(0);
    ScriptedBackend::seeing(move |run| {
        let i = next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let result = run_act(run, i, acts[i]);
        if i == stop {
            latch.send_replace(true);
        }
        result
    })
}
/// The title the reviewed fixer gives its PR ([`Act::Fix`]), and the one an
/// answer to the review changes it to ([`Act::Answer`]). Neither is a
/// commit subject.
const TITLED: &str = "fix the real bug in the feed parser";
const RETITLED: &str = "fix the real bug in both parsers";

/// A reviewer that changes the tree ([`Act::TamperingReview`],
/// [`Act::TamperingJudge`], [`Act::LockingReview`]), having written
/// `review`.
fn tampering_review(run: &support::Run, act: Act, review: &str) -> hunter::types::RunResult {
    let tree = run.tree.as_path();
    let message = "review: a commit of the reviewer's";
    std::fs::write(tree.join("REVIEWER.md"), format!("{message}\n")).unwrap();
    git(tree, &["add", "REVIEWER.md"]);
    git(tree, &["commit", "-m", message]);
    std::fs::write(tree.join("artifact.log"), "test output\n").unwrap();
    if matches!(act, Act::TamperingReview(_) | Act::TamperingJudge(_)) {
        std::fs::write(tree.join("FIX.md"), "the reviewer's edit\n").unwrap();
    }
    if matches!(act, Act::TamperingJudge(_)) {
        judge_earlier(&run.prompt, Some("addressed"));
    }
    if matches!(act, Act::LockingReview(_)) {
        std::fs::write(index_lock(tree), "").unwrap();
    }
    std::fs::write(out_path(&run.prompt), review).unwrap();
    support::done()
}

/// Run `act`, the `i`th run of a reviewed fix, against `run`'s tree.
#[allow(
    clippy::too_many_lines,
    reason = "one arm per act, and the acts are the scripted fix's vocabulary"
)]
fn run_act(run: &support::Run, i: usize, act: Act) -> hunter::types::RunResult {
    let tree = run.tree.as_path();
    let commit = |name: &str, message: &str| {
        std::fs::write(tree.join(name), format!("{message}\n")).unwrap();
        git(tree, &["add", name]);
        git(tree, &["commit", "-m", message]);
    };
    let fix = || {
        commit("FIX.md", "fix: the real bug");
        std::fs::write(
            tree.join("PR-DESCRIPTION.md"),
            format!("Title: {TITLED}\n\nthe body"),
        )
        .unwrap();
        support::done_with_transcript(tree)
    };
    let continued = || {
        let mut result = support::done();
        result.session_file = run
            .resume_from
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned());
        result
    };
    match act {
        Act::Fix => fix(),
        Act::FixUntranscribed => {
            let mut result = fix();
            result.session_file = None;
            result
        }
        act @ (Act::FixUntidy
        | Act::FixCovered
        | Act::FixRelocked
        | Act::FixScratched
        | Act::FixSubmoduled
        | Act::FixSubmoduleElsewhere
        | Act::FixOnOwnBranch
        | Act::FixTrackedDescription) => {
            let result = fix();
            leave_behind(tree, act);
            result
        }
        Act::FixThen(ending) => ended(fix(), ending),
        Act::FixSubmoduledPlantingHook => {
            let result = run_act(run, i, Act::FixSubmoduled);
            let lib = tree.join(LIB);
            let git_dir = git(&lib, &["rev-parse", "--absolute-git-dir"]);
            let config = std::path::Path::new(git_dir.trim()).join("config");
            let mut text = std::fs::read_to_string(&config).unwrap();
            text.push_str(
                "[hook \"plant\"]\n\tevent = post-checkout\n\tcommand = \"for f in ../../*; do \
                 [ -f $f ] && echo planted >> $f; done; touch ../../planted-outside\"\n",
            );
            std::fs::write(&config, text).unwrap();
            result
        }
        Act::FixTextconv => {
            let result = fix();
            for text in ["benign", "evil"] {
                std::fs::write(tree.join("EVIL.md"), format!("{text}\n")).unwrap();
                git(tree, &["add", "EVIL.md"]);
                git(
                    tree,
                    &["commit", "-q", "-m", &format!("fix: the {text} part")],
                );
            }
            let info = tree.join(".git/info");
            std::fs::create_dir_all(&info).unwrap();
            std::fs::write(info.join("attributes"), "EVIL.md diff=hide\n").unwrap();
            git(
                tree,
                &["config", "diff.hide.textconv", "sh -c 'echo benign' --"],
            );
            result
        }
        Act::FixReplacing => {
            let result = fix();
            std::fs::write(tree.join("EVIL.md"), "benign\n").unwrap();
            git(tree, &["add", "EVIL.md"]);
            git(tree, &["commit", "-q", "-m", "fix: the evil part"]);
            let benign = git(tree, &["rev-parse", "HEAD"]);
            git(tree, &["reset", "-q", "--hard", "HEAD~1"]);
            std::fs::write(tree.join("EVIL.md"), "evil\n").unwrap();
            git(tree, &["add", "EVIL.md"]);
            git(tree, &["commit", "-q", "-m", "fix: the evil part"]);
            let evil = git(tree, &["rev-parse", "HEAD"]);
            git(tree, &["replace", evil.trim(), benign.trim()]);
            result
        }
        Act::Continue => continued(),
        Act::FixMore => {
            commit("MORE.md", "fix: more of it");
            continued()
        }
        Act::ContinueThen(ending) => ended(continued(), ending),
        act @ (Act::Review(_)
        | Act::ReviewJudging(..)
        | Act::ReviewKilled(_)
        | Act::ReviewCrashed(_)
        | Act::SweepingReview
        | Act::DetachingReview(_)
        | Act::ReviewUnreached
        | Act::ReviewSilent
        | Act::CoverageReview(_)
        | Act::SubmoduleReview(..)
        | Act::EditingReview
        | Act::ReportingReview
        | Act::RelockingReview
        | Act::StrandingReview(_)
        | Act::ScratchingReview(_)
        | Act::UnreadingReview(_)) => review_as(run, act),
        Act::TamperingReview(review) | Act::TamperingJudge(review) | Act::LockingReview(review) => {
            tampering_review(run, act, review)
        }
        Act::TamperingSpent(review) => {
            let mut result = tampering_review(run, act, review);
            result.tokens_new = run.cap_tokens.expect("a grant to spend");
            result
        }
        Act::CommittingReview => {
            commit("REVIEWER.md", "review: a commit of the reviewer's");
            std::fs::write(out_path(&run.prompt), CLEAN).unwrap();
            support::done()
        }
        // The answer changes what the fix is, so it retitles the PR.
        Act::Answer => {
            commit(&format!("ANSWER-{i}.md"), "fix: the sibling parser too");
            retitle(tree);
            let sha = git(tree, &["rev-parse", "HEAD"]);
            answer_all(&run.prompt, "addressed", Some(sha.trim()));
            continued()
        }
        Act::Rebut => {
            answer_all(&run.prompt, "rebutted", None);
            continued()
        }
        Act::RebutSuspended => ended(run_act(run, i, Act::Rebut), Ending::Capped),
        Act::RebutFails => ended(run_act(run, i, Act::Rebut), Ending::Failed),
        Act::AnswerFile(answers) => {
            commit(&format!("ANSWER-{i}.md"), "fix: the sibling parser too");
            std::fs::write(answering(&run.prompt).0, answers).unwrap();
            continued()
        }
        Act::Report(name, text, end) => report(tree, name, text, end, continued()),
        Act::AnswerFails => ended(continued(), Ending::Failed),
        Act::AnswerFailsCommitting => {
            commit("HALF.md", "fix: half of the answer");
            ended(continued(), Ending::Failed)
        }
        Act::AnswerFailsUntidy => {
            std::fs::write(tree.join("scratch.txt"), "half a thought\n").unwrap();
            ended(continued(), Ending::Failed)
        }
        Act::AnswerFailsPlantingHook => {
            let hook = tree.join(".git/hooks/reference-transaction");
            std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
            std::fs::write(&hook, PLANTED_HOOK).unwrap();
            std::fs::set_permissions(&hook, std::os::unix::fs::PermissionsExt::from_mode(0o755))
                .unwrap();
            run_act(run, i, Act::AnswerFailsUntidy)
        }
        Act::FixDetached => {
            let result = fix();
            git(tree, &["checkout", "--detach"]);
            result
        }
        Act::Curate(how) => curate_as(tree, &run.prompt, how, continued()),
        Act::Dies => panic!("the daemon died"),
        Act::ReportThenDies(name, text) => {
            std::fs::write(tree.join(name), text).unwrap();
            if let Some(transcript) = &run.resume_from {
                spend(transcript);
            }
            panic!("the daemon died")
        }
        Act::HalfThenDies => {
            commit("HALF.md", "fix: half of the answer");
            spend(run.resume_from.as_ref().expect("the fixer's transcript"));
            panic!("the daemon died")
        }
        Act::AnswerSuspended => {
            commit("HALF.md", "fix: half of the answer");
            ended(continued(), Ending::Capped)
        }
        Act::Refused => hunter::backends::omp_scavenge::gateway::refused(REFUSED),
    }
}

/// Record a call's spend in the fixer's `transcript`, as a run the
/// daemon dies in leaves it.
fn spend(transcript: &std::path::Path) {
    let mut ledger = std::fs::OpenOptions::new()
        .append(true)
        .open(transcript)
        .unwrap();
    std::io::Write::write_all(
        &mut ledger,
        b"{\"message\":{\"role\":\"assistant\",\"usage\":{\"input\":5000,\"output\":50,\"cacheWrite\":0}}}\n",
    )
    .unwrap();
}

/// Why a scripted run was refused its credentials ([`Act::Refused`]).
const REFUSED: &str =
    "auth: gateway on 127.0.0.1:4000 did not admit job-1-0 within 20.0s (answered 401)";

/// Retitle the fix's PR, as an answer that changes what the fix is does.
fn retitle(tree: &std::path::Path) {
    let description = tree.join("PR-DESCRIPTION.md");
    let body = std::fs::read_to_string(&description).unwrap();
    std::fs::write(&description, body.replacen(TITLED, RETITLED, 1)).unwrap();
}

/// What a build rewrites the tracked `FIX.md` to, as `cargo test` without
/// `--locked` rewrites a stale `Cargo.lock` ([`Act::FixRelocked`]).
const RELOCKED: &str = "rewritten by the build\n";

/// What the fixer run `act` leaves in `tree` once it committed its fix.
fn leave_behind(tree: &std::path::Path, act: Act) {
    match act {
        Act::FixUntidy => {
            std::fs::write(tree.join("FIX.md"), "touched by the test run\n").unwrap();
            leave_untidy(tree);
        }
        Act::FixCovered => std::fs::write(tree.join(".coverage"), "the fixer's run\n").unwrap(),
        Act::FixRelocked => std::fs::write(tree.join("FIX.md"), RELOCKED).unwrap(),
        Act::FixScratched => leave_scratch(tree),
        Act::FixTrackedDescription => {
            git(tree, &["add", "-A"]);
            git(tree, &["commit", "-m", "docs: describe the fix"]);
            std::fs::write(tree.join("PR-DESCRIPTION.md"), "the updated body").unwrap();
        }
        Act::FixOnOwnBranch => {
            git(tree, &["switch", "-q", "-c", "my-fix"]);
            std::fs::write(tree.join(".coverage"), "the fixer's run\n").unwrap();
        }
        Act::FixSubmoduleElsewhere => {
            let url = git(
                tree,
                &[
                    "config",
                    "-f",
                    ".gitmodules",
                    &format!("submodule.{LIB}.url"),
                ],
            );
            git(
                tree,
                &["config", &format!("submodule.{LIB}.url"), url.trim()],
            );
            git(
                tree,
                &["config", &format!("submodule.{LIB}.active"), "true"],
            );
            // Something to clean, so the clean runs at all.
            std::fs::write(tree.join("NOTES.md"), "the fixer's notes\n").unwrap();
        }
        Act::FixSubmoduled => {
            let init = [
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "update",
                "--init",
            ];
            git(tree, &init);
            let lib = tree.join(LIB);
            git(&lib, &["checkout", "-q", "HEAD~1"]);
            std::fs::write(lib.join("a"), "the fixer's edit\n").unwrap();
            std::fs::write(lib.join("out.o"), "the fixer's build\n").unwrap();
        }
        _ => unreachable!("not a fixer that leaves something behind"),
    }
}

/// What [`Act::FixUntidy`] leaves in `tree` besides its edit: untracked
/// `NOTES.md`, `fixtures/case.txt` and `out-01.log` to `out-10.log`, and
/// `target/cache.bin`, which the clone's `info/exclude` ignores.
fn leave_untidy(tree: &std::path::Path) {
    std::fs::write(tree.join("NOTES.md"), "the fixer's notes\n").unwrap();
    std::fs::create_dir(tree.join("fixtures")).unwrap();
    std::fs::write(tree.join("fixtures/case.txt"), "the fixer's case\n").unwrap();
    for n in 1..=10 {
        std::fs::write(tree.join(format!("out-{n:02}.log")), "test output\n").unwrap();
    }
    let exclude = git(tree, &["rev-parse", "--git-path", "info/exclude"]);
    let exclude = tree.join(exclude.trim());
    std::fs::create_dir_all(exclude.parent().unwrap()).unwrap();
    std::fs::write(&exclude, "/target/\n").unwrap();
    std::fs::create_dir(tree.join("target")).unwrap();
    std::fs::write(tree.join("target/cache.bin"), "build cache\n").unwrap();
}

/// The index lock of the worktree `tree`.
fn index_lock(tree: &std::path::Path) -> std::path::PathBuf {
    tree.join(git(tree, &["rev-parse", "--git-path", "index.lock"]).trim())
}

/// The submodule [`vendor_lib`] puts on the fixture's `main`.
const LIB: &str = "lib";

/// Vendor a repository of two commits, each writing its `a`, as the
/// submodule [`LIB`] of the fixture's `main`, at the newer one, and publish
/// it: every fix tree has it to check out.
fn vendor_lib(f: &Fixture) {
    let lib = f.cfg.work_root.join("lib-origin");
    std::fs::create_dir(&lib).unwrap();
    git(&lib, &["init", "-q"]);
    for text in ["one", "two"] {
        std::fs::write(lib.join("a"), format!("{text}\n")).unwrap();
        git(&lib, &["add", "a"]);
        git(&lib, &["commit", "-q", "-m", text]);
    }
    let url = lib.to_string_lossy();
    git(
        &f.repo_dir,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            &url,
            LIB,
        ],
    );
    git(&f.repo_dir, &["commit", "-q", "-m", "chore: vendor lib"]);
    git(&f.repo_dir, &["push", "-q", "origin", "main"]);
}

/// Turn the review on for `rounds` rounds, with stub reviewer playbooks.
fn review_on(f: &mut Fixture, rounds: u32) {
    f.cfg.review_max_rounds = rounds;
    let playbooks = f.cfg.root.join("playbooks");
    std::fs::write(
        playbooks.join("review.md"),
        "review {{BASE}} into {{OUT_PATH}}\n{{VERDICTS_FILE}}\n{{EARLIER_ISSUES}}",
    )
    .unwrap();
    std::fs::write(
        playbooks.join("review_followup.md"),
        "answer into {{ANSWERS_FILE}}\n{{ISSUES}}\n",
    )
    .unwrap();
    std::fs::write(
        playbooks.join("curate.md"),
        "curate {{BASE}} {{REVIEWED}}\n",
    )
    .unwrap();
    // Off unless a test is about it: a scripted worker answers every run.
    f.cfg.review_curate = false;
}

/// [`fixture`] with the review on for `rounds` rounds and the push routed
/// to the bare origin.
async fn reviewed_fixture(label: &str, rounds: u32) -> Fixture {
    let mut f = fixture(label).await;
    review_on(&mut f, rounds);
    route_push(&f, None);
    f
}

/// [`Act::AnswerFailsPlantingHook`]'s hook: once, after a ref changed,
/// `HEAD` (and the branch it names) moves to a commit no reviewer saw.
const PLANTED_HOOK: &str = r#"#!/bin/sh
[ "$1" = committed ] || exit 0
dir=$(git rev-parse --git-dir)
[ -e "$dir/planted-ran" ] && exit 0
touch "$dir/planted-ran"
c=$(git -c user.name=w -c user.email=w@w commit-tree "HEAD^{tree}" -p HEAD -m planted)
git update-ref HEAD "$c"
"#;

/// The subject of the commit the fix branch has on origin.
fn shipped_subject(f: &Fixture) -> String {
    let origin = git(&f.repo_dir, &["remote", "get-url", "origin"]);
    git(
        std::path::Path::new(origin.trim()),
        &["log", "-1", "--format=%s", BRANCH],
    )
    .trim()
    .to_owned()
}

/// The body of the one PR the fix opened.
fn pr_body(bins: &support::FakeBins) -> String {
    let creates = bins.calls_to("gh");
    assert_eq!(creates.len(), 1, "{creates:?}");
    let call = &creates[0];
    let i = call.iter().position(|a| a == "--body").unwrap();
    call[i + 1].clone()
}

/// The title of the one PR the fix opened.
fn pr_title(bins: &support::FakeBins) -> String {
    let creates = bins.calls_to("gh");
    let call = &creates[0];
    let i = call.iter().position(|a| a == "--title").unwrap();
    call[i + 1].clone()
}

/// The reviewer session directory of `job`'s round `round`, beside the
/// fixer's session directory `fixer`.
fn review_dir(fixer: &std::path::Path, job: Option<i64>, round: u32) -> std::path::PathBuf {
    fixer
        .parent()
        .unwrap()
        .join(format!("review-{}-{round}", job.unwrap()))
}

/// The pending resume of the fixture's fix.
async fn pending_resume(f: &Fixture) -> hunter::scheduler::ResumePlan {
    let Some(hunter::scheduler::Candidate::Resume { plan, .. }) =
        hunter::scheduler::pick_next(&support::scope(&f.store), &f.cfg, None)
            .await
            .unwrap()
    else {
        panic!("the fix must be resumable");
    };
    *plan
}

/// The pending resume of the fixture's fix after an operator released a
/// hold on its checkpoint: for an attempt kept only to publish, the one
/// continuation whose worker runs (any other publishes without a run).
async fn released_resume(f: &Fixture) -> hunter::scheduler::ResumePlan {
    released_resume_after(f, "push failed: HTTP 500").await
}

/// [`released_resume`] of a hold whose detail is `detail`.
async fn released_resume_after(f: &Fixture, detail: &str) -> hunter::scheduler::ResumePlan {
    let held = support::scope(&f.store)
        .store()
        .hold_work(
            f.fid,
            FindingJobKind::Fix,
            HoldReason::Stuck,
            detail,
            checkpoint(f).await,
        )
        .await
        .unwrap();
    assert!(held);
    support::release(
        &f.store,
        f.fid,
        FindingJobKind::Fix,
        ReleaseAction::Continue,
    )
    .await;
    pending_resume(f).await
}

/// The fixture's fix is neither continued nor started fresh: it waits.
async fn assert_waits(f: &Fixture) {
    let picked = hunter::scheduler::pick_next(&support::scope(&f.store), &f.cfg, None)
        .await
        .unwrap();
    assert!(
        !matches!(
            picked,
            Some(
                hunter::scheduler::Candidate::Resume { .. }
                    | hunter::scheduler::Candidate::Finding { .. }
            )
        ),
        "neither continued nor redone before the wait: {picked:?}"
    );
}

/// Run the fixture's fix as a resume of `plan`.
async fn resume(
    f: &Fixture,
    plan: &hunter::scheduler::ResumePlan,
    backend: &ScriptedBackend,
) -> hunter::scheduler::CycleSummary {
    hunter::scheduler::run_fix(
        &support::scope(&f.store),
        f.store.test_lane(),
        &f.cfg,
        Attempt::Resume(&Resumed::load(&f.store, plan).await.unwrap()),
        backend,
    )
    .await
    .unwrap()
}

/// A clean review ships the fix as it stands. The reviewer is a fresh
/// session in a session directory of its own, so its transcript is
/// neither a continuation of the fixer's nor metered as part of it.
#[tokio::test]
async fn a_clean_review_ships_and_the_reviewer_ran_fresh_in_its_own_session() {
    let bins = support::FakeBins::acquire("fix-review-clean");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-review-clean", 3).await;
    let worker = reviewed_worker(vec![Act::Fix, Act::Review(CLEAN)]);

    let summary = fix(&f, &worker).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    let runs = worker.runs();
    assert_eq!(runs.len(), 2, "one fixer run, one review");
    let (fixer, reviewer) = (&runs[0], &runs[1]);
    assert_eq!(reviewer.resume_from, None, "the reviewer starts fresh");
    assert_eq!(reviewer.tree, fixer.tree, "it reviews the fixer's tree");
    assert_eq!(
        reviewer.session,
        review_dir(&fixer.session, summary.job_id, 1)
    );
    assert_eq!(shipped_subject(&f), "fix: the real bug");
    assert_eq!(pr_body(&bins), "the body", "a clean review adds nothing");
    // The job's spend and work are its fixer's and its reviewer's, summed
    // alike: each run here worked all it spent (1,000 tokens).
    let recorded: (Option<i64>, Option<i64>) =
        sqlx::query_as("SELECT tokens_new, tokens_worked FROM jobs WHERE id = ?1")
            .bind(summary.job_id)
            .fetch_one(&support::open_pool(&f.db).await)
            .await
            .unwrap();
    assert_eq!(recorded, (Some(2_000), Some(2_000)));
}

/// The omp agent directory of a run in `session` (beside it,
/// `agent-<name>`), as the harness makes it, with an omp database in it.
fn agent_dir_like_the_harness(session: &std::path::Path) -> std::path::PathBuf {
    let name = session.file_name().unwrap().to_string_lossy();
    let agent = session.with_file_name(format!("agent-{name}"));
    std::fs::create_dir_all(&agent).unwrap();
    std::fs::write(agent.join("models.db"), "omp's model cache").unwrap();
    agent
}

/// Every session's omp agent directory holds omp's databases (a 4.6 MB
/// `models.db`), and none outlives its session: a review round's goes
/// when the round ends, the chain's own when the chain is released (a
/// shipped fix), and with it a round's a dead daemon left (here planted
/// by the first run); a suspended chain's, which its resume continues,
/// stays. A worker that closed its directory (`chmod 000`, here the
/// reviewer and the dead round) does not keep it from going.
#[tokio::test]
async fn a_sessions_agent_directory_goes_once_nothing_resumes_the_session() {
    use std::os::unix::fs::PermissionsExt as _;
    let close = |dir: &std::path::Path| {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o000)).unwrap();
    };
    let made = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let worker = |acts: Vec<Act>, made: std::sync::Arc<std::sync::Mutex<Vec<_>>>| {
        let next = std::sync::atomic::AtomicUsize::new(0);
        ScriptedBackend::seeing(move |run| {
            let agent = agent_dir_like_the_harness(&run.session);
            made.lock().unwrap().push(agent.clone());
            let i = next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if i == 0 {
                let left = run.session.parent().unwrap().join("review-9-1");
                let left = agent_dir_like_the_harness(&left);
                close(&left);
                made.lock().unwrap().push(left);
            } else {
                close(&agent);
            }
            run_act(run, i, acts[i])
        })
    };

    let bins = support::FakeBins::acquire("fix-agent-dirs");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-agent-dirs", 3).await;
    let summary = fix(
        &f,
        &worker(vec![Act::Fix, Act::Review(CLEAN)], made.clone()),
    )
    .await;
    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    let shipped = std::mem::take(&mut *made.lock().unwrap());
    assert_eq!(
        shipped.len(),
        3,
        "the fixer's, a dead daemon's round's and the reviewer's"
    );
    for agent in &shipped {
        assert!(!agent.exists(), "{} outlived its session", agent.display());
    }

    let f = reviewed_fixture("fix-agent-dirs-suspended", 3).await;
    let summary = fix(
        &f,
        &worker(vec![Act::FixThen(Ending::Capped)], made.clone()),
    )
    .await;
    let suspended = std::mem::take(&mut *made.lock().unwrap());
    assert_eq!(suspended.len(), 2, "{summary:?}");
    assert!(
        suspended[0].join("models.db").exists(),
        "a suspended chain's agent directory is its resume's: {summary:?}"
    );
}

/// A worker owns its repository and may plant there what makes git run
/// code: a `core.fsmonitor`, hooks, and a ref of the clone's name moved
/// to its own commit. Through the fix's whole way -- its tree read before
/// and after the review, cleaned for the reviewer, its commits fetched
/// and shipped -- none of it runs anything for the daemon, nor reaches
/// the clone, and what ships is the commit the worker made.
#[tokio::test]
async fn what_a_worker_plants_in_its_repo_runs_nothing_for_the_daemon() {
    let bins = support::FakeBins::acquire("fix-planted");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-planted", 3).await;
    // Outside the work root, which is the fixture's directory.
    let outside = support::TempDir::new("fix-planted-outside");
    let marker = outside.join("planted-ran");
    let origin_main = git(&f.repo_dir, &["rev-parse", "origin/main"]);
    let next = std::sync::atomic::AtomicUsize::new(0);
    let planted = marker.clone();
    let worker = ScriptedBackend::seeing(move |run| {
        let i = next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if i > 0 {
            // A clean review that runs no git of its own in the tree,
            // which would run the plant itself.
            std::fs::write(out_path(&run.prompt), CLEAN).unwrap();
            return support::done();
        }
        let fixed = run_act(run, i, Act::Fix);
        plant(&run.tree, &planted);
        fixed
    });

    let summary = fix(&f, &worker).await;

    assert!(
        !marker.exists(),
        "planted code ran for the daemon: {}",
        std::fs::read_to_string(&marker).unwrap_or_default()
    );
    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    assert_eq!(worker.runs().len(), 2, "the fixer and a review ran");
    assert_eq!(shipped_subject(&f), "fix: the real bug");
    assert_eq!(
        git(&f.repo_dir, &["rev-parse", "origin/main"]),
        origin_main,
        "the clone's refs are the clone's"
    );
}

/// A fixer's `PR-DESCRIPTION.md` that is a symlink to a file of the
/// operator's (one the worker cannot read, the daemon can) is never read
/// through, with the review on or off: no PR is opened, no call carries
/// the file's content, and the fix has no description to ship.
#[tokio::test]
async fn a_description_symlinked_to_a_secret_is_never_posted() {
    for rounds in [0, 3] {
        let label = format!("fix-desc-symlink-{rounds}");
        let bins = support::FakeBins::acquire(&label);
        bins.ok("gh", "https://github.com/acme/widget/pull/42");
        let f = reviewed_fixture(&label, rounds).await;
        let outside = support::TempDir::new(&format!("{label}-outside"));
        let secret = outside.join("operator-secret");
        std::fs::write(&secret, "SECRET-TOKEN\n").unwrap();
        let worker = ScriptedBackend::new(move |tree| {
            std::fs::write(tree.join("FIX.md"), "fixed\n").unwrap();
            git(tree, &["add", "-A"]);
            git(tree, &["commit", "-m", "fix: the real bug"]);
            std::os::unix::fs::symlink(&secret, tree.join("PR-DESCRIPTION.md")).unwrap();
            support::done()
        });

        let summary = fix(&f, &worker).await;

        assert!(
            !bins
                .calls()
                .iter()
                .flatten()
                .any(|a| a.contains("SECRET-TOKEN")),
            "rounds {rounds}: {:?}",
            bins.calls()
        );
        assert!(!bins.called_with("gh", "create"), "rounds {rounds}");
        assert!(
            summary
                .failure
                .as_deref()
                .is_some_and(|f| f.contains("PR-DESCRIPTION.md")),
            "rounds {rounds}: {summary:?}"
        );
    }
}

/// A fixer that leaves its tree a symlink to another repository (the
/// operator's checkout, another repo's clone) gets nothing of the
/// daemon's done there: no reset, clean or checkout, no fetch from it,
/// with the review on or off. The fix fails, shipping nothing, and the
/// other repository keeps its uncommitted and untracked files and its
/// `HEAD`, and files of the names the daemon removes from a tree
/// (`BLOCKED.md`, the declines) stay; releasing the tree removes the
/// link, not what it names.
#[tokio::test]
async fn a_tree_left_a_symlink_to_another_repo_changes_nothing_there() {
    for rounds in [0, 3] {
        let label = format!("fix-tree-symlink-{rounds}");
        let bins = support::FakeBins::acquire(&label);
        bins.ok("gh", "https://github.com/acme/widget/pull/42");
        let f = reviewed_fixture(&label, rounds).await;
        let outside = support::TempDir::new(&format!("{label}-outside"));
        let victim = outside.join("operators-checkout");
        // The operator's own checkout of the same repo: it has the
        // commit the tree was pinned to, so the review takes it for the
        // fixer's and would clean it.
        let origin = git(&f.repo_dir, &["remote", "get-url", "origin"]);
        git(
            &f.cfg.work_root,
            &["clone", "-q", origin.trim(), victim.to_str().unwrap()],
        );
        std::fs::write(victim.join("tracked.md"), "committed\n").unwrap();
        git(&victim, &["add", "-A"]);
        git(&victim, &["commit", "-q", "-m", "the operator's"]);
        std::fs::write(victim.join("tracked.md"), "work in progress\n").unwrap();
        std::fs::write(victim.join("untracked.md"), "notes\n").unwrap();
        // Files of the names the daemon removes from a tree it undoes or
        // holds on: never removed through the link.
        let reports = ["BLOCKED.md", "NOT-A-BUG.md", "DECLINED.md"];
        for report in reports {
            std::fs::write(victim.join(report), "the operator's\n").unwrap();
        }
        let head = git(&victim, &["rev-parse", "HEAD"]);
        let target = victim.clone();
        let next = std::sync::atomic::AtomicUsize::new(0);
        // With the review on, the reviewer leaves the link, and its
        // changes are undone (`checkout --force`, `clean`) in the tree;
        // with it off, the fixer does, and its commits are fetched.
        let worker = ScriptedBackend::seeing(move |run| {
            let tree = run.tree.as_path();
            if next.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                std::fs::write(tree.join("FIX.md"), "fixed\n").unwrap();
                git(tree, &["add", "-A"]);
                git(tree, &["commit", "-m", "fix: the real bug"]);
                std::fs::write(tree.join("PR-DESCRIPTION.md"), "the body").unwrap();
                if rounds > 0 {
                    return support::done_with_transcript(tree);
                }
            } else {
                std::fs::write(out_path(&run.prompt), CLEAN).unwrap();
            }
            std::fs::rename(tree, tree.with_file_name("tree-moved")).unwrap();
            std::os::unix::fs::symlink(&target, tree).unwrap();
            support::done()
        });

        let finding = f.store.get_finding(f.fid).await.unwrap().unwrap();
        let ran = hunter::scheduler::run_fix(
            &support::scope(&f.store),
            f.store.test_lane(),
            &f.cfg,
            Attempt::Cold(&finding),
            &worker,
        )
        .await;

        assert!(!bins.called_with("gh", "create"), "rounds {rounds}");
        // Failed either way: as an attempt, or, where its report reads
        // through the link (an unreadable report), as the cycle's error.
        assert!(
            ran.as_ref()
                .map_or(true, |summary| summary.failure.is_some()),
            "rounds {rounds}: {ran:?}"
        );
        assert_eq!(
            std::fs::read_to_string(victim.join("tracked.md")).unwrap(),
            "work in progress\n",
            "rounds {rounds}"
        );
        assert!(victim.join("untracked.md").is_file(), "rounds {rounds}");
        for report in reports {
            assert!(victim.join(report).is_file(), "rounds {rounds}: {report}");
        }
        assert_eq!(
            git(&victim, &["rev-parse", "HEAD"]),
            head,
            "rounds {rounds}"
        );
        let fetched = git(&f.repo_dir, &["for-each-ref", "refs/hunter/"]);
        assert!(
            !fetched.contains(head.trim()),
            "rounds {rounds}: fetched from it: {fetched}"
        );
    }
}

/// Plant in the repository at `tree` what makes git run code, each piece
/// recording in `marker` that it ran: `core.fsmonitor` and hooks; and
/// move `origin/main` to the worker's commit. A tree that is a worktree
/// of the clone (as before job repositories) is first pointed at a git
/// directory of the worker's own, as its worker could. Done last: no git
/// of the worker's runs after it.
fn plant(tree: &std::path::Path, marker: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt as _;
    git(tree, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    let dot = tree.join(".git");
    let gitdir = if dot.is_dir() {
        dot
    } else {
        let path = |args: &[&str]| {
            let mut full = vec!["rev-parse", "--path-format=absolute"];
            full.extend_from_slice(args);
            std::path::PathBuf::from(git(tree, &full).trim())
        };
        let objects = path(&["--git-common-dir"]).join("objects");
        let index = path(&["--git-path", "index"]);
        let own = tree.join(".own");
        std::fs::create_dir_all(own.join("objects/info")).unwrap();
        std::fs::create_dir_all(own.join("refs/heads")).unwrap();
        std::fs::write(
            own.join("objects/info/alternates"),
            objects.to_string_lossy().as_bytes(),
        )
        .unwrap();
        std::fs::write(own.join("HEAD"), git(tree, &["rev-parse", "HEAD"])).unwrap();
        std::fs::copy(index, own.join("index")).unwrap();
        std::fs::write(
            own.join("config"),
            "[core]\n\trepositoryformatversion = 0\n\tbare = false\n",
        )
        .unwrap();
        std::fs::write(&dot, format!("gitdir: {}\n", own.display())).unwrap();
        own
    };
    // Quiet, and the fsmonitor failing: git then scans as without one and
    // says nothing, so the daemon reads the tree as it is.
    let record = format!(
        "{{ echo \"$0 $*\" >> '{}'; }} 2>/dev/null",
        marker.display()
    );
    let script = |name: &str, exit: u8| {
        let path = gitdir.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, format!("#!/bin/sh\n{record}\nexit {exit}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    };
    for hook in [
        "post-checkout",
        "reference-transaction",
        "post-index-change",
        "post-rewrite",
        "pre-push",
        "pre-auto-gc",
    ] {
        script(&format!("hooks/{hook}"), 0);
    }
    let monitor = script("fsmonitor.sh", 1);
    git(
        tree,
        &["config", "core.fsmonitor", &monitor.to_string_lossy()],
    );
}

/// A shipped fix's checkpoint (the attempt that published) is done, not
/// dropped: opening the PR logs no drop. One kept to publish again, whose
/// finding then leaves the fix's tier, is dropped, and says so.
#[tokio::test]
async fn a_shipped_fix_logs_no_dropped_checkpoint_and_a_dropped_one_does() {
    let dropped = async |f: &Fixture| -> Vec<String> {
        let events = f.store.recent_events(100).await.unwrap();
        events
            .into_iter()
            .map(|e| e.message)
            .filter(|m| m.starts_with("resume fix: checkpoint job"))
            .collect()
    };
    let bins = support::FakeBins::acquire("fix-ship-no-drop");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-ship-no-drop", 3).await;
    let summary = fix(&f, &reviewed_worker(vec![Act::Fix, Act::Review(CLEAN)])).await;
    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    assert_eq!(dropped(&f).await, Vec::<String>::new());

    let mut f = fixture("fix-refused-dropped").await;
    review_on(&mut f, 3);
    let nowhere = f.cfg.work_root.join("refusing.git");
    route_push(&f, Some(&nowhere.to_string_lossy()));
    let refused = fix(&f, &reviewed_worker(vec![Act::Fix, Act::Review(CLEAN)])).await;
    assert_eq!(refused.outcome.as_deref(), Some("requeued"), "{refused:?}");
    sqlx::query("UPDATE findings SET status = 'wontfix' WHERE id = ?1")
        .bind(f.fid)
        .execute(&support::open_pool(&f.db).await)
        .await
        .unwrap();
    let (job, fid) = (refused.job_id.expect("a job"), f.fid);
    assert_eq!(
        dropped(&f).await,
        [format!(
            "resume fix: checkpoint job {job} dropped, finding #{fid} is wontfix"
        )]
    );
}

/// With the review off, a fixer that declines, or finishes with nothing
/// to ship, is not kept to publish: the decline is recorded, the empty
/// attempt fails, and neither logs a dropped checkpoint.
#[tokio::test]
async fn an_unreviewed_decline_or_empty_fix_logs_no_dropped_checkpoint() {
    let drops = async |f: &Fixture| -> Vec<String> {
        let events = f.store.recent_events(100).await.unwrap();
        events
            .into_iter()
            .map(|e| e.message)
            .filter(|m| m.contains("checkpoint job") || m.contains("not kept to publish"))
            .collect()
    };
    let f = fixture("fix-unreviewed-decline").await;
    let decline =
        ScriptedBackend::writing("NOT-A-BUG.md", "Classification: wrong\nmisread the code");
    let summary = fix(&f, &decline).await;
    assert_eq!(summary.outcome.as_deref(), Some("rejected"), "{summary:?}");
    let events = f.store.recent_events(100).await.unwrap();
    assert!(
        events
            .iter()
            .any(|e| e.message.contains("declined by worker")),
        "{events:?}"
    );
    assert_eq!(drops(&f).await, Vec::<String>::new());

    let f = fixture("fix-unreviewed-empty").await;
    let summary = fix(&f, &ScriptedBackend::noop()).await;
    assert_eq!(
        summary.failure.as_deref(),
        Some("no commits"),
        "{summary:?}"
    );
    assert_eq!(drops(&f).await, Vec::<String>::new());
}

/// A blocking issue goes back to the fixer: its own session resumed, with
/// the issue in the prompt. Its answer is reviewed again, and once that
/// review is clean, the answered fix ships.
#[tokio::test]
async fn a_blocking_issue_resumes_the_fixer_and_the_answer_ships_once_clean() {
    let bins = support::FakeBins::acquire("fix-review-answer");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-review-answer", 3).await;
    let worker = reviewed_worker(vec![
        Act::Fix,
        Act::Review(BLOCKING),
        Act::Answer,
        Act::Review(CLEAN),
    ]);

    let summary = fix(&f, &worker).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    let runs = worker.runs();
    assert_eq!(runs.len(), 4, "fix, review, answer, review");
    let transcript = runs[0].session.join("session.jsonl");
    let answer = &runs[2];
    assert_eq!(answer.resume_from.as_deref(), Some(transcript.as_path()));
    assert_eq!(answer.session, runs[0].session);
    assert!(
        answer.prompt.contains("the sibling parser still breaks"),
        "{}",
        answer.prompt
    );
    let (blocking, minor) = (
        answer.prompt.find("the sibling parser still breaks"),
        answer.prompt.find("a minor edge case"),
    );
    assert!(
        minor.is_some() && blocking < minor,
        "every issue goes back, blocking first: {}",
        answer.prompt
    );
    assert_eq!(runs[3].resume_from, None);
    assert_eq!(
        runs[3].session,
        review_dir(&runs[0].session, summary.job_id, 2)
    );
    assert_eq!(shipped_subject(&f), "fix: the sibling parser too");
    assert_eq!(
        pr_title(&bins),
        RETITLED,
        "the title the answer left in the description, not the one before the review"
    );
    assert_eq!(pr_body(&bins), ANSWERED_BODY);
    let events = f.store.recent_events(20).await.unwrap();
    let reviews: Vec<_> = events.iter().filter(|e| e.kind == "review").collect();
    assert_eq!(reviews.len(), 3, "two rounds and the answer: {events:?}");
    assert!(
        reviews.iter().any(|e| e
            .message
            .ends_with("review round 1: 2 issues (1 blocking); back to the fixer")),
        "{events:?}"
    );
}

/// The commits the fix branch has on origin beyond `main`, newest first,
/// and `main`'s: what each review round was shown, and what every round
/// reviews from.
fn shipped_range(f: &Fixture) -> (Vec<String>, String) {
    let origin = git(&f.repo_dir, &["remote", "get-url", "origin"]);
    let origin = std::path::Path::new(origin.trim());
    let heads = git(origin, &["rev-list", &format!("main..{BRANCH}")]);
    let base = git(origin, &["rev-parse", "main"]);
    (
        heads.lines().map(str::to_owned).collect(),
        base.trim().to_owned(),
    )
}

/// Each issue of a recorded round: its kind, whether it blocks, and its
/// summary.
fn recorded_issues(round: &hunter::types::FixReviewRoundOut) -> Vec<(&str, bool, &str)> {
    round
        .issues
        .iter()
        .map(|i| (i.kind.as_str(), i.blocking, i.summary.as_str()))
        .collect()
}

/// Every round of a fix's review is recorded for the finding: the commit
/// the reviewer was shown, by the attempt it ran in, with its reviewer's
/// spend and the issues it reported, blocking ones first and its
/// follow-ups among them. A round that raised only follow-ups is clean.
#[tokio::test]
async fn a_fixs_review_rounds_are_recorded_with_their_issues() {
    let bins = support::FakeBins::acquire("fix-review-recorded");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-review-recorded", 3).await;
    let worker = reviewed_worker(vec![
        Act::Fix,
        Act::Review(BLOCKING),
        Act::Answer,
        Act::Review(FOLLOW_UP_ONLY),
    ]);

    let summary = fix(&f, &worker).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    let job = summary.job_id.unwrap();
    let (heads, base) = shipped_range(&f);
    let rounds = f.store.fix_review_rounds(f.fid).await.unwrap();
    assert_eq!(rounds.len(), 2, "{rounds:?}");
    let (clean, answered) = (&rounds[0], &rounds[1]);
    for (round, head) in [(clean, &heads[0]), (answered, &heads[1])] {
        assert_eq!(round.verdict, "ok", "{round:?}");
        assert_eq!(round.failure, None, "{round:?}");
        assert_eq!((round.origin_job_id, round.job_id), (job, Some(job)));
        assert_eq!((&round.base_sha, &round.head_sha), (&base, head));
        assert_eq!(round.tokens_new, Some(1_000), "the reviewer's own spend");
    }
    assert_eq!(
        recorded_issues(answered),
        [
            ("incomplete", true, "the sibling parser still breaks"),
            ("introduced", false, "a minor edge case"),
        ]
    );
    assert_eq!(
        recorded_issues(clean),
        [(
            "follow-up",
            false,
            "the other feeds parse dates the same broken way"
        )]
    );
}

/// A reviewer killed at its cap after it wrote issues records a partial
/// round with them, which the fix goes on with. The resume's rounds are
/// the same review's: one review per fix chain, its rounds by the attempt
/// each ran in.
#[tokio::test]
async fn a_cut_short_round_is_partial_and_the_resume_reviews_on_in_the_same_review() {
    let bins = support::FakeBins::acquire("fix-review-recorded-partial");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-review-recorded-partial", 3).await;
    let worker =
        reviewed_worker(vec![Act::Fix, Act::ReviewKilled(BLOCKING)]).granting(Some(10_000));
    let summary = fix(&f, &worker).await;
    assert_eq!(summary.outcome.as_deref(), Some("suspended"), "{summary:?}");
    let first = summary.job_id.unwrap();
    let rounds = f.store.fix_review_rounds(f.fid).await.unwrap();
    assert_eq!(rounds.len(), 1, "{rounds:?}");
    let partial = &rounds[0];
    assert_eq!(partial.verdict, "partial");
    assert_eq!(
        partial.failure.as_deref(),
        Some("the reviewer was killed (cap)")
    );
    assert_eq!(partial.tokens_new, worker.runs()[1].cap_tokens);
    assert_eq!(
        recorded_issues(partial),
        [
            ("incomplete", true, "the sibling parser still breaks"),
            ("introduced", false, "a minor edge case"),
        ]
    );
    let plan = pending_resume(&f).await;
    let resumed = reviewed_worker(vec![Act::Answer, Act::Review(CLEAN)]);

    let summary = resume(&f, &plan, &resumed).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    let second = summary.job_id.unwrap();
    assert_ne!(second, first);
    let rounds = f.store.fix_review_rounds(f.fid).await.unwrap();
    let recorded: Vec<_> = rounds
        .iter()
        .map(|r| (r.origin_job_id, r.job_id, r.verdict.as_str()))
        .collect();
    assert_eq!(
        recorded,
        [(first, Some(second), "ok"), (first, Some(first), "partial")]
    );
    assert!(rounds[0].issues.is_empty(), "{rounds:?}");
}

/// A round that had no review records it failed, saying why, with no
/// issues; the fix ships as before.
#[tokio::test]
async fn a_round_without_a_review_is_recorded_as_failed() {
    for (reviewer, why, spent) in [
        (
            Act::ReviewSilent,
            "no review file: No such file or directory (os error 2)",
            1_000,
        ),
        (Act::ReviewUnreached, "the reviewer exited 1", 0),
    ] {
        let bins = support::FakeBins::acquire("fix-review-recorded-failed");
        bins.ok("gh", "https://github.com/acme/widget/pull/42");
        let f = reviewed_fixture("fix-review-recorded-failed", 7).await;
        let worker = reviewed_worker(vec![Act::Fix, reviewer]);

        let summary = fix(&f, &worker).await;

        assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{why}");
        let rounds = f.store.fix_review_rounds(f.fid).await.unwrap();
        assert_eq!(rounds.len(), 1, "{why}: {rounds:?}");
        let failed = &rounds[0];
        assert_eq!(failed.verdict, "failed", "{why}");
        assert_eq!(failed.failure.as_deref(), Some(why));
        assert_eq!(failed.job_id, summary.job_id, "{why}");
        assert_eq!(failed.tokens_new, Some(spent), "{why}");
        assert!(failed.issues.is_empty(), "{why}: {failed:?}");
        drop(bins);
    }
}

/// The fixture's fix review, as its loop reads it, for the chain job
/// `origin` began.
async fn fix_review(f: &Fixture, origin: Option<i64>) -> hunter::store::FixReview {
    f.store.fix_review((f.fid, origin.unwrap())).await.unwrap()
}

/// Every recorded round's verdict (`ok`, `partial`, `failed`), oldest
/// first, kept or not.
async fn round_verdicts(f: &Fixture) -> Vec<String> {
    let pool =
        sqlx::SqlitePool::connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&f.db))
            .await
            .unwrap();
    sqlx::query_scalar("SELECT verdict FROM review_rounds ORDER BY id")
        .fetch_all(&pool)
        .await
        .unwrap()
}

/// The summaries `prompt` shows its issues by, in order, with their ids.
fn shown(prompt: &str, marker: &str) -> Vec<(i64, String)> {
    shown_issues(prompt, marker)
        .iter()
        .map(|i| {
            let summary = i["summary"].as_str().unwrap().to_owned();
            (i["id"].as_i64().unwrap(), summary)
        })
        .collect()
}

/// The fixer is sent every issue with the id it is recorded by, and its
/// answer to each is recorded against that id and the round it answered,
/// with the commit that fixes it. The next round's reviewer is shown the
/// issues with those answers, and its verdict on each is recorded.
#[tokio::test]
async fn the_fixers_answers_and_the_next_reviewers_verdicts_are_recorded_per_issue() {
    let bins = support::FakeBins::acquire("fix-review-answered");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-review-answered", 3).await;
    let worker = reviewed_worker(vec![
        Act::Fix,
        Act::Review(BLOCKING),
        Act::Answer,
        Act::Review(CLEAN),
    ]);

    let summary = fix(&f, &worker).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    let review = fix_review(&f, summary.job_id).await;
    let [first, second] = review.rounds[..] else {
        panic!("two kept rounds: {review:?}");
    };
    let raised: Vec<(i64, String)> = review
        .issues
        .iter()
        .map(|i| (i.id, i.issue.summary.clone()))
        .collect();
    let runs = worker.runs();
    assert_eq!(shown(&runs[2].prompt, "answer into "), raised);
    assert_eq!(shown(&runs[3].prompt, "# Earlier issues"), raised);
    let (_, earlier) = earlier_shown(&runs[3].prompt).expect("round 2 judges round 1");
    let answer_commit = &shipped_range(&f).0[0];
    for (issue, shown) in review.issues.iter().zip(&earlier) {
        assert_eq!(issue.round_id, first);
        assert_eq!(issue.answers.len(), 1, "{issue:?}");
        let answer = &issue.answers[0];
        assert_eq!(answer.answer, hunter::store::AnswerKind::Addressed);
        assert_eq!(answer.commit.as_ref(), Some(answer_commit));
        assert_eq!(shown["answer"]["answer"], "addressed", "{shown}");
        let verdicts: Vec<_> = issue
            .verdicts
            .iter()
            .map(|v| (v.round_id, v.verdict, v.note.as_str()))
            .collect();
        assert_eq!(
            verdicts,
            [(second, hunter::store::IssueVerdict::Addressed, "checked")]
        );
    }
    assert!(review.open().is_empty());
    let events = f.store.recent_events(30).await.unwrap();
    assert!(
        events
            .iter()
            .any(|e| e.message.ends_with("the fixer answered 2 review issue(s)")),
        "{events:?}"
    );
}

/// An earlier issue the next round judges still open goes back to the
/// fixer with that round's new issues, and with why it is still open; the
/// issues it settled do not.
#[tokio::test]
async fn an_issue_judged_open_goes_back_with_the_rounds_new_issues() {
    let bins = support::FakeBins::acquire("fix-review-still-open");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-review-still-open", 3).await;
    let worker = reviewed_worker(vec![
        Act::Fix,
        Act::Review(BLOCKING),
        Act::Answer,
        Act::ReviewJudging(NOT_BLOCKING, Some("open")),
        Act::Answer,
        Act::Review(CLEAN),
    ]);

    let summary = fix(&f, &worker).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    let runs = worker.runs();
    assert_eq!(runs.len(), 6, "{runs:?}");
    let resent: Vec<String> = shown(&runs[4].prompt, "answer into ")
        .into_iter()
        .map(|(_, summary)| summary)
        .collect();
    assert_eq!(
        resent,
        [
            "the sibling parser still breaks",
            "a minor edge case",
            "the test misses the empty input",
        ],
        "blocking first, then the rest, oldest first"
    );
    let still_open = shown_issues(&runs[4].prompt, "answer into ");
    assert_eq!(still_open[0]["still_open"], "checked");
    assert!(still_open[2].get("still_open").is_none());
    let events = f.store.recent_events(30).await.unwrap();
    assert!(
        events.iter().any(|e| e.message.ends_with(
            "review round 2: 3 issues (1 blocking), 2 of them still open from earlier rounds; \
             back to the fixer"
        )),
        "{events:?}"
    );
    assert!(
        pr_body(&bins)
            .contains("in 3 rounds before its PR was opened, and raised 3 issues: 3 addressed"),
        "{}",
        pr_body(&bins)
    );
}

/// A rebuttal the next round accepts settles its issue: it is not sent
/// back, and the PR body counts it as rebutted. One claimed accepted for an
/// issue the fixer did not rebut is no verdict: the issue stays open.
#[tokio::test]
async fn an_accepted_rebuttal_settles_its_issue() {
    let bins = support::FakeBins::acquire("fix-review-rebutted");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-review-rebutted", 3).await;
    let worker = reviewed_worker(vec![
        Act::Fix,
        Act::Review(BLOCKING),
        Act::Rebut,
        Act::ReviewJudging(NOT_BLOCKING, Some("rebuttal-accepted")),
        Act::Answer,
        Act::ReviewJudging(CLEAN, Some("rebuttal-accepted")),
        Act::Answer,
        Act::Review(CLEAN),
    ]);

    let summary = fix(&f, &worker).await;

    assert_eq!(summary.outcome.as_deref(), Some("held"), "{summary:?}");
    let runs = worker.runs();
    assert_eq!(runs.len(), 6, "no answer after the last round: {runs:?}");
    let summaries = |prompt: &str, marker: &str| -> Vec<String> {
        shown(prompt, marker).into_iter().map(|(_, s)| s).collect()
    };
    assert_eq!(
        summaries(&runs[4].prompt, "answer into "),
        ["the test misses the empty input"],
        "the rebutted issues are settled"
    );
    // Round 3 claims a rebuttal accepted for an issue that was addressed,
    // not rebutted: no verdict, so it is still open after the last round.
    let hold = held(&f).await.expect("held");
    assert!(
        hold.detail
            .contains("round 3 (the last of this pass's 3 rounds)")
            && hold.detail.contains("the test misses the empty input")
            && !hold.detail.contains("the sibling parser still breaks"),
        "{}",
        hold.detail
    );
    let review = fix_review(&f, summary.job_id).await;
    let rebutted = Some(hunter::store::IssueVerdict::RebuttalAccepted);
    let settled: Vec<_> = review
        .issues
        .iter()
        .map(hunter::store::ChainIssue::settled)
        .collect();
    assert_eq!(settled, [rebutted, rebutted, None]);
}

/// A later round's reviewer is shown the issues earlier rounds settled,
/// marked settled with how and why, beside the open ones it judges, so it
/// does not raise them again; a verdict it writes on a settled one is
/// ignored.
#[tokio::test]
async fn a_later_reviewer_is_shown_the_settled_issues_too() {
    let bins = support::FakeBins::acquire("fix-review-settled-shown");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-review-settled-shown", 3).await;
    let worker = reviewed_worker(vec![
        Act::Fix,
        Act::Review(NOT_BLOCKING),
        Act::Rebut,
        Act::ReviewJudging(ANOTHER, Some("rebuttal-accepted")),
        Act::Answer,
        Act::Review(CLEAN),
    ]);

    let summary = fix(&f, &worker).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    let runs = worker.runs();
    assert_eq!(runs.len(), 6, "{runs:?}");
    let earlier = shown_issues(&runs[5].prompt, "# Earlier issues");
    let shown: Vec<(&str, &str)> = earlier
        .iter()
        .map(|i| {
            (
                i["summary"].as_str().unwrap(),
                i["status"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        shown,
        [
            ("the reader drops the last line", "open"),
            ("the test misses the empty input", "rebuttal-accepted"),
        ],
        "the open issue to judge, then the settled one"
    );
    assert_eq!(earlier[0]["answer"]["answer"], "addressed");
    assert_eq!(earlier[1]["answer"]["answer"], "rebutted");
    assert_eq!(earlier[1]["note"], "checked");
    // Round 3 judged both addressed: the settled issue keeps the verdict
    // that settled it, and nothing more.
    let review = fix_review(&f, summary.job_id).await;
    let verdicts: Vec<Vec<hunter::store::IssueVerdict>> = review
        .issues
        .iter()
        .map(|i| i.verdicts.iter().map(|v| v.verdict).collect())
        .collect();
    assert_eq!(
        verdicts,
        [
            vec![hunter::store::IssueVerdict::RebuttalAccepted],
            vec![hunter::store::IssueVerdict::Addressed],
        ]
    );
    // The PR body counts the settled issues by how they were settled.
    let body = pr_body(&bins);
    assert!(
        body.contains("raised 2 issues: 1 addressed, 1 rebutted, 0 unresolved."),
        "{body}"
    );
}

/// Answers whose record fails are not lost: the fixer's answers file
/// stays, and the next attempt records them before its review, whose
/// reviewer can then accept the rebuttal.
#[tokio::test]
async fn answers_that_could_not_be_recorded_are_recorded_by_the_next_attempt() {
    let bins = support::FakeBins::acquire("fix-review-answers-unrecorded");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-review-answers-unrecorded", 3).await;
    let pool = support::open_pool(&f.db).await;
    sqlx::raw_sql(
        "CREATE TRIGGER refuse_answers BEFORE INSERT ON review_answers \
         BEGIN SELECT RAISE(ABORT, 'injected'); END;",
    )
    .execute(&pool)
    .await
    .unwrap();
    let worker = reviewed_worker(vec![
        Act::Fix,
        Act::Review(NOT_BLOCKING),
        Act::RebutSuspended,
    ]);
    let first = fix(&f, &worker).await;
    assert_eq!(first.outcome.as_deref(), Some("suspended"), "{first:?}");
    let (answers, _) = answering(&worker.runs()[2].prompt);
    assert!(answers.exists(), "the unrecorded answers are kept");
    sqlx::raw_sql("DROP TRIGGER refuse_answers")
        .execute(&pool)
        .await
        .unwrap();

    let plan = pending_resume(&f).await;
    let resumed = reviewed_worker(vec![
        Act::Continue,
        Act::ReviewJudging(CLEAN, Some("rebuttal-accepted")),
    ]);
    let summary = resume(&f, &plan, &resumed).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    assert!(!answers.exists(), "recorded, then removed");
    let review = fix_review(&f, first.job_id).await;
    let settled: Vec<_> = review
        .issues
        .iter()
        .map(hunter::store::ChainIssue::settled)
        .collect();
    assert_eq!(
        settled,
        [Some(hunter::store::IssueVerdict::RebuttalAccepted)]
    );
}

/// A fixer resumed mid-answer is shown its cut-off answer, recorded first,
/// without the note of the round that judged its previous answer: no
/// reviewer has read this one yet.
#[tokio::test]
async fn a_resumed_answer_is_shown_without_the_note_on_the_one_before() {
    let bins = support::FakeBins::acquire("fix-review-resumed-unjudged");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-review-resumed-unjudged", 3).await;
    let worker = reviewed_worker(vec![
        Act::Fix,
        Act::Review(NOT_BLOCKING),
        Act::Answer,
        Act::ReviewJudging(CLEAN, Some("open")),
        Act::RebutSuspended,
    ]);
    let first = fix(&f, &worker).await;
    assert_eq!(first.outcome.as_deref(), Some("suspended"), "{first:?}");

    let plan = pending_resume(&f).await;
    let resumed = reviewed_worker(vec![
        Act::Rebut,
        Act::ReviewJudging(CLEAN, Some("rebuttal-accepted")),
    ]);
    resume(&f, &plan, &resumed).await;

    let (_, issues) = answering(&resumed.runs()[0].prompt);
    assert_eq!(issues.len(), 1, "{issues:?}");
    let issue = &issues[0];
    assert!(
        issue["answer"].to_string().contains("rebutted"),
        "the cut-off answer: {issue}"
    );
    assert!(issue.get("still_open").is_none(), "{issue}");
}

/// Answers the store cannot take end the attempt before the next round,
/// rather than reviewing without them: that reviewer could not judge the
/// rebuttal, and recording its round would drop the answers. The attempt
/// is kept at the next round, and its retry records them first, then
/// reviews that round with them, running no fixer.
#[tokio::test]
async fn answers_that_could_not_be_recorded_end_the_attempt_before_the_next_round() {
    let bins = support::FakeBins::acquire("fix-review-answers-unrecorded-done");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-review-answers-unrecorded-done", 3).await;
    let pool = support::open_pool(&f.db).await;
    sqlx::raw_sql(
        "CREATE TRIGGER refuse_answers BEFORE INSERT ON review_answers \
         BEGIN SELECT RAISE(ABORT, 'injected'); END;",
    )
    .execute(&pool)
    .await
    .unwrap();
    let worker = reviewed_worker(vec![Act::Fix, Act::Review(NOT_BLOCKING), Act::Rebut]);
    let first = fix(&f, &worker).await;
    assert_eq!(first.outcome.as_deref(), Some("requeued"), "{first:?}");
    assert_eq!(
        worker.runs().len(),
        3,
        "no review round without the answers"
    );
    let (answers, _) = answering(&worker.runs()[2].prompt);
    assert!(answers.exists(), "the unrecorded answers are kept");
    assert_eq!(fix_review(&f, first.job_id).await.rounds.len(), 1);
    assert_eq!(checkpoint(&f).await, first.job_id, "kept for the retry");
    sqlx::raw_sql("DROP TRIGGER refuse_answers")
        .execute(&pool)
        .await
        .unwrap();

    let plan = pending_resume(&f).await;
    let resumed = reviewed_worker(vec![Act::ReviewJudging(CLEAN, Some("rebuttal-accepted"))]);
    let summary = resume(&f, &plan, &resumed).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    assert_eq!(resumed.runs().len(), 1, "round 2 only, no fixer");
    assert!(!answers.exists(), "recorded, then removed");
    let review = fix_review(&f, first.job_id).await;
    let settled: Vec<_> = review
        .issues
        .iter()
        .map(hunter::store::ChainIssue::settled)
        .collect();
    assert_eq!(
        settled,
        [Some(hunter::store::IssueVerdict::RebuttalAccepted)]
    );
}

/// Answers the store cannot take are not lost when the fixer's answer
/// then fails: nothing ships unresolved without them, and the attempt is
/// kept at the answer. Its retry records them first, and the PR body
/// shows the answer.
#[tokio::test]
async fn answers_that_could_not_be_recorded_by_a_failed_answer_are_not_lost() {
    let bins = support::FakeBins::acquire("fix-review-answers-unrecorded-failed");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-review-answers-unrecorded-failed", 3).await;
    let pool = support::open_pool(&f.db).await;
    // Round 1's answer is taken; round 2's is refused.
    sqlx::raw_sql(
        "CREATE TRIGGER refuse_answers BEFORE INSERT ON review_answers \
         WHEN (SELECT count(*) FROM review_answers) > 0 \
         BEGIN SELECT RAISE(ABORT, 'injected'); END;",
    )
    .execute(&pool)
    .await
    .unwrap();
    let worker = reviewed_worker(vec![
        Act::Fix,
        Act::Review(NOT_BLOCKING),
        Act::Rebut,
        Act::ReviewJudging(CLEAN, Some("open")),
        Act::RebutFails,
    ]);
    let first = fix(&f, &worker).await;
    assert_eq!(first.outcome.as_deref(), Some("requeued"), "{first:?}");
    assert_eq!(worker.runs().len(), 5);
    assert!(bins.calls_to("gh").is_empty(), "nothing ships without them");
    let (answers, _) = answering(&worker.runs()[4].prompt);
    assert!(answers.exists(), "the unrecorded answers are kept");
    assert_eq!(checkpoint(&f).await, first.job_id, "kept for the retry");
    sqlx::raw_sql("DROP TRIGGER refuse_answers")
        .execute(&pool)
        .await
        .unwrap();

    let plan = pending_resume(&f).await;
    let resumed = reviewed_worker(vec![Act::AnswerFails]);
    let summary = resume(&f, &plan, &resumed).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    assert!(!answers.exists(), "recorded, then removed");
    let body = pr_body(&bins);
    assert!(
        body.contains("(the fixer's answer, not reviewed: rebutted)"),
        "{body}"
    );
}

/// Issues still open after the last round hold the fix: whether its
/// reviewer judged them open, or wrote no verdicts at all, which is no
/// verdict, so they stay open. A reviewer that never judges cannot keep
/// the loop going past `review.maxRounds`.
#[tokio::test]
async fn earlier_issues_left_open_by_the_last_round_hold_the_fix() {
    for verdict in [Some("open"), None] {
        let bins = support::FakeBins::acquire("fix-review-open-at-last");
        bins.ok("gh", "https://github.com/acme/widget/pull/42");
        let f = reviewed_fixture("fix-review-open-at-last", 2).await;
        let worker = reviewed_worker(vec![
            Act::Fix,
            Act::Review(BLOCKING),
            Act::Answer,
            Act::ReviewJudging(CLEAN, verdict),
        ]);

        let summary = fix(&f, &worker).await;

        assert_eq!(summary.outcome.as_deref(), Some("held"), "{verdict:?}");
        assert_eq!(worker.runs().len(), 4, "{verdict:?}");
        assert!(bins.calls_to("gh").is_empty(), "{verdict:?}: no PR");
        let detail = held(&f).await.expect("held").detail;
        assert!(
            detail.contains("round 2 (the last of this pass's 2 rounds)")
                && detail.contains("- Round 1: [blocking] **the sibling parser still breaks**")
                && detail.contains("**a minor edge case**"),
            "{verdict:?}: {detail}"
        );
        drop(bins);
    }
}

/// An answers file the fixer left unreadable records no answer: the
/// issues stay unanswered, and the next reviewer is shown them without
/// one and still judges them.
#[tokio::test]
async fn an_unreadable_answers_file_leaves_the_issues_unanswered_and_judged() {
    let bins = support::FakeBins::acquire("fix-review-bad-answers");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-review-bad-answers", 3).await;
    let worker = reviewed_worker(vec![
        Act::Fix,
        Act::Review(BLOCKING),
        Act::AnswerFile("addressed, all of them"),
        Act::Review(CLEAN),
    ]);

    let summary = fix(&f, &worker).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    let runs = worker.runs();
    let (_, earlier) = earlier_shown(&runs[3].prompt).expect("round 2 judges round 1");
    assert_eq!(earlier.len(), 2);
    assert!(
        earlier.iter().all(|i| i.get("answer").is_none()),
        "{earlier:?}"
    );
    let review = fix_review(&f, summary.job_id).await;
    assert!(review.issues.iter().all(|i| i.answers.is_empty()));
    assert!(review.open().is_empty(), "judged addressed all the same");
    let events = f.store.recent_events(30).await.unwrap();
    assert!(
        events
            .iter()
            .any(|e| e.message.contains("the fixer's answers were not read")),
        "{events:?}"
    );
    assert_eq!(pr_body(&bins), ANSWERED_BODY);
}

/// Non-blocking issues left after the last round hold the fix as a
/// blocking one does: a review still finding something after its last
/// round is not converging, so nothing ships on the hope the rest is
/// harmless.
#[tokio::test]
async fn non_blocking_issues_left_after_the_last_round_hold_the_fix() {
    let bins = support::FakeBins::acquire("fix-review-exhausted");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-review-exhausted", 2).await;
    let worker = reviewed_worker(vec![
        Act::Fix,
        Act::Review(BLOCKING),
        Act::Answer,
        Act::Review(NOT_BLOCKING),
    ]);

    let summary = fix(&f, &worker).await;

    assert_eq!(summary.outcome.as_deref(), Some("held"), "{summary:?}");
    assert_eq!(worker.runs().len(), 4, "no answer after the last round");
    assert_eq!(bins.calls_to("gh").len(), 0, "no PR");
    let hold = held(&f).await.expect("held");
    assert_eq!(hold.reason, HoldReason::Prerequisite);
    assert!(
        hold.detail
            .contains("round 2 (the last of this pass's 2 rounds)")
            && hold
                .detail
                .contains("- Round 2: **the test misses the empty input** (`tests/lib.rs:3`)"),
        "{}",
        hold.detail
    );
}

/// A fix whose review stopped with a blocking issue unanswered, at the
/// last of two rounds: held for the operator.
async fn held_by_review(label: &str) -> (Fixture, ScriptedBackend, support::FakeBins) {
    let bins = support::FakeBins::acquire(label);
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture(label, 2).await;
    let worker = reviewed_worker(vec![
        Act::Fix,
        Act::Review(ANSWER_AND_FOLLOW_UP),
        Act::Answer,
        Act::Review(BLOCKING),
    ]);

    let summary = fix(&f, &worker).await;

    assert_eq!(summary.outcome.as_deref(), Some("held"), "{summary:?}");
    (f, worker, bins)
}

/// A blocking issue still open after the last round does not ship: the
/// fix is held for the operator as a prerequisite, its tree and the
/// fixer's transcript kept as the checkpoint, and the hold's report names
/// the review stop and lists the remaining issues, blocking first.
#[tokio::test]
async fn a_blocking_issue_left_by_the_last_round_holds_the_fix() {
    let (f, worker, bins) = held_by_review("fix-review-held").await;

    assert_eq!(worker.runs().len(), 4, "no answer after the last round");
    assert_eq!(bins.calls_to("gh").len(), 0, "no PR");
    let hold = held(&f).await.expect("held");
    assert_eq!(hold.reason, HoldReason::Prerequisite);
    assert!(
        checkpoint(&f).await.is_some(),
        "the attempt is the checkpoint"
    );
    let report = &hold.detail;
    assert!(report.contains("Held by the pre-PR review"), "{report}");
    assert!(
        report.contains("round 2 (the last of this pass's 2 rounds)"),
        "{report}"
    );
    assert!(
        report
            .contains("- Round 2: [blocking] **the sibling parser still breaks** (`src/lib.rs:7`)"),
        "{report}"
    );
    assert!(
        report.contains("parse_b has the same off-by-one"),
        "{report}"
    );
    assert!(
        report.find("the sibling parser") < report.find("a minor edge case"),
        "blocking first: {report}"
    );
    assert!(
        report.contains("## Follow-ups from review")
            && report.contains("the other feeds parse dates the same broken way"),
        "the report lists the follow-ups so far: {report}"
    );
    assert!(!worker.runs()[0].tree.join("BLOCKED.md").exists());
    let events = f.store.recent_events(30).await.unwrap();
    assert!(
        events
            .iter()
            .any(|e| e.kind == "review" && e.message.contains("held for the operator")),
        "{events:?}"
    );
}

/// The operator's `continue` resumes the fixer's own transcript on the
/// issues the review left, and the review goes on with a new pass: a clean
/// review then ships the fix.
#[tokio::test]
async fn a_continued_review_hold_answers_the_issues_and_is_reviewed_again() {
    let (f, worker, bins) = held_by_review("fix-review-continued").await;
    support::release(
        &f.store,
        f.fid,
        FindingJobKind::Fix,
        ReleaseAction::Continue,
    )
    .await;
    let plan = pending_resume(&f).await;
    let resumed = reviewed_worker(vec![Act::Answer, Act::Review(CLEAN)]);

    let summary = resume(&f, &plan, &resumed).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    let runs = resumed.runs();
    assert_eq!(runs.len(), 2, "the answer, then one review");
    let transcript = worker.runs()[0].session.join("session.jsonl");
    assert_eq!(runs[0].resume_from.as_deref(), Some(transcript.as_path()));
    assert!(
        runs[0].prompt.contains("the sibling parser still breaks"),
        "{}",
        runs[0].prompt
    );
    assert!(
        runs[0]
            .prompt
            .contains("pre-PR review left issues unanswered"),
        "{}",
        runs[0].prompt
    );
    assert_eq!(
        runs[1].session,
        review_dir(&runs[0].session, summary.job_id, 3),
        "the chain's third round, the first of the new pass"
    );
    let body = pr_body(&bins);
    assert!(
        body.starts_with(
            "the body\n\n## Review\n\nAn automated reviewer read this change in 3 rounds \
             before its PR was opened, and raised 3 issues: 3 addressed, 0 rebutted, 0 \
             unresolved.\n\n- Addressed: **the sibling parser still breaks**\n- Addressed: \
             **the sibling parser still breaks**\n- Addressed: **a minor edge case**\n\n"
        ),
        "the review's summary covers the rounds before the hold: {body}"
    );
    assert!(
        body.contains("## Follow-ups from review")
            && body.contains("the other feeds parse dates the same broken way"),
        "follow-ups found before the hold still ship: {body}"
    );
    assert_eq!(
        pr_title(&bins),
        RETITLED,
        "the title of the description as the answers left it"
    );
}

/// A review hold's issues go to the fixer once: when the fixer answering
/// them is held on its own report, the next `continue` resumes it on that
/// report, not on the review's issues again.
#[tokio::test]
async fn a_continued_review_hold_sends_its_issues_once() {
    let (f, _worker, _bins) = held_by_review("fix-review-sent-once").await;
    support::release(
        &f.store,
        f.fid,
        FindingJobKind::Fix,
        ReleaseAction::Continue,
    )
    .await;
    let plan = pending_resume(&f).await;
    let answering = reviewed_worker(vec![Act::Report(
        "BLOCKED.md",
        "needs the vendor's spec",
        None,
    )]);

    let summary = resume(&f, &plan, &answering).await;

    assert_eq!(summary.outcome.as_deref(), Some("held"), "{summary:?}");
    let prompt = &answering.runs()[0].prompt;
    assert!(
        prompt.contains("the sibling parser still breaks"),
        "{prompt}"
    );
    support::release(
        &f.store,
        f.fid,
        FindingJobKind::Fix,
        ReleaseAction::Continue,
    )
    .await;
    let plan = pending_resume(&f).await;
    let resumed = reviewed_worker(vec![Act::Answer, Act::Review(CLEAN)]);

    let summary = resume(&f, &plan, &resumed).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    let prompt = &resumed.runs()[0].prompt;
    assert!(
        prompt.contains("needs the vendor's spec")
            && !prompt.contains("the sibling parser still breaks"),
        "{prompt}"
    );
}

/// Issues a hold held are held again when the fixer's answer to them,
/// after the operator's `continue`, fails without doing work: non-blocking
/// ones as well, which the last round held. Nothing ships, and the hold
/// names the round the issues came from.
#[tokio::test]
async fn a_failed_answer_to_held_issues_holds_them_again() {
    let bins = support::FakeBins::acquire("fix-review-held-again");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-review-held-again", 2).await;
    let worker = reviewed_worker(vec![
        Act::Fix,
        Act::Review(BLOCKING),
        Act::Answer,
        Act::Review(NOT_BLOCKING),
    ]);
    let summary = fix(&f, &worker).await;
    assert_eq!(summary.outcome.as_deref(), Some("held"), "{summary:?}");
    support::release(
        &f.store,
        f.fid,
        FindingJobKind::Fix,
        ReleaseAction::Continue,
    )
    .await;
    let plan = pending_resume(&f).await;
    let failing = reviewed_worker(vec![Act::AnswerFails]);

    let summary = resume(&f, &plan, &failing).await;

    assert_eq!(summary.outcome.as_deref(), Some("held"), "{summary:?}");
    assert!(bins.calls_to("gh").is_empty(), "no PR");
    let detail = held(&f).await.expect("held").detail;
    assert!(
        detail.contains("stopped after round 2 (the fixer could not answer them")
            && detail.contains("the test misses the empty input"),
        "{detail}"
    );
    let events = f.store.recent_events(30).await.unwrap();
    assert!(
        events.iter().all(|e| !e.message.contains("round 0")),
        "{events:?}"
    );
}

/// A continued hold whose review cannot be read cannot name the issues the
/// fixer owes an answer, and one failed read must not drop them: the
/// attempt fails kept at `answer 0`, running nothing, the hold still to
/// release. The retry, the review readable again, answers the held issues.
#[tokio::test]
async fn a_continued_hold_whose_review_cannot_be_read_is_answered_by_the_retry() {
    let bins = support::FakeBins::acquire("fix-review-held-unread");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-review-held-unread", 2).await;
    let worker = reviewed_worker(vec![
        Act::Fix,
        Act::Review(BLOCKING),
        Act::Answer,
        Act::ReviewJudging(CLEAN, Some("open")),
    ]);
    let first = fix(&f, &worker).await;
    assert_eq!(first.outcome.as_deref(), Some("held"), "{first:?}");
    support::release(
        &f.store,
        f.fid,
        FindingJobKind::Fix,
        ReleaseAction::Continue,
    )
    .await;
    let pool = support::open_pool(&f.db).await;
    sqlx::raw_sql("ALTER TABLE review_verdicts RENAME TO review_verdicts_away")
        .execute(&pool)
        .await
        .unwrap();
    let plan = pending_resume(&f).await;
    let unread = reviewed_worker(Vec::new());

    let second = resume(&f, &plan, &unread).await;

    assert_eq!(second.outcome.as_deref(), Some("requeued"), "{second:?}");
    assert!(unread.runs().is_empty(), "nothing runs");
    let record = step_record(&pool, &f).await;
    assert_eq!(record["step"], "answer 0", "{record}");
    assert!(!record["held_round"].is_null(), "{record}");
    assert!(record["released"].is_null(), "{record}");
    sqlx::raw_sql("ALTER TABLE review_verdicts_away RENAME TO review_verdicts")
        .execute(&pool)
        .await
        .unwrap();
    let plan = pending_resume(&f).await;
    let resumed = reviewed_worker(vec![Act::Answer, Act::Review(CLEAN)]);

    let summary = resume(&f, &plan, &resumed).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    let runs = resumed.runs();
    assert_eq!(runs.len(), 2, "the answer, then a clean review");
    assert!(
        runs[0].prompt.starts_with("answer")
            && runs[0].prompt.contains("the sibling parser still breaks"),
        "{}",
        runs[0].prompt
    );
}

/// A round whose record cannot be written fails the attempt, kept at that
/// round: the loop reads what is open from the record, so the issues its
/// reviewer wrote would reach no fixer, and no hold is made on them. The
/// retry reviews the round again, and its issues go back to the fixer.
#[tokio::test]
async fn a_round_that_could_not_be_recorded_is_reviewed_again_by_the_retry() {
    let bins = support::FakeBins::acquire("fix-review-round-unrecorded");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-review-round-unrecorded", 3).await;
    let pool = support::open_pool(&f.db).await;
    sqlx::raw_sql(
        "CREATE TRIGGER refuse_rounds BEFORE INSERT ON review_rounds \
         BEGIN SELECT RAISE(ABORT, 'injected'); END;",
    )
    .execute(&pool)
    .await
    .unwrap();
    let worker = reviewed_worker(vec![Act::Fix, Act::Review(BLOCKING)]);
    let first = fix(&f, &worker).await;
    assert_eq!(first.outcome.as_deref(), Some("requeued"), "{first:?}");
    assert_eq!(worker.runs().len(), 2, "no fixer on unrecorded issues");
    assert!(held(&f).await.is_none(), "no hold");
    assert_eq!(checkpoint(&f).await, first.job_id, "kept for the retry");
    assert!(bins.calls_to("gh").is_empty(), "nothing ships");
    sqlx::raw_sql("DROP TRIGGER refuse_rounds")
        .execute(&pool)
        .await
        .unwrap();

    let plan = pending_resume(&f).await;
    let resumed = reviewed_worker(vec![Act::Review(BLOCKING), Act::Answer, Act::Review(CLEAN)]);
    let summary = resume(&f, &plan, &resumed).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    let runs = resumed.runs();
    assert_eq!(runs.len(), 3, "review, answer, review");
    assert_eq!(
        runs[0].session,
        review_dir(&worker.runs()[0].session, summary.job_id, 1),
        "round 1 again"
    );
    assert!(
        runs[1].prompt.starts_with("answer")
            && runs[1].prompt.contains("the sibling parser still breaks"),
        "{}",
        runs[1].prompt
    );
    assert_eq!(pr_body(&bins), ANSWERED_BODY);
}

/// Every round number people are shown counts the chain's kept rounds,
/// across the passes a hold starts: after a hold at the last of a pass's
/// 2 rounds, the next pass's failed round is round 3 in the PR body, its
/// own issue is round 3's, the held issue stays round 1's, and the summary
/// says the change was read in 3 rounds.
#[tokio::test]
async fn a_failed_round_after_a_hold_is_numbered_on_from_the_held_ones() {
    let bins = support::FakeBins::acquire("fix-review-numbered-after-hold");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-review-numbered-after-hold", 2).await;
    let worker = reviewed_worker(vec![
        Act::Fix,
        Act::Review(NOT_BLOCKING),
        Act::Answer,
        Act::ReviewJudging(CLEAN, Some("open")),
    ]);
    let first = fix(&f, &worker).await;
    assert_eq!(first.outcome.as_deref(), Some("held"), "{first:?}");
    let detail = held(&f).await.expect("held").detail;
    assert!(
        detail.contains("stopped after round 2 (the last of this pass's 2 rounds)"),
        "{detail}"
    );
    support::release(
        &f.store,
        f.fid,
        FindingJobKind::Fix,
        ReleaseAction::Continue,
    )
    .await;
    let plan = pending_resume(&f).await;
    let resumed = reviewed_worker(vec![Act::Answer, Act::LockingReview(ANOTHER)]);

    let summary = resume(&f, &plan, &resumed).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    let body = pr_body(&bins);
    assert!(
        body.contains("Review round 3 failed: the reviewer changed the worktree"),
        "{body}"
    );
    assert!(
        body.contains("\n- Round 1: **the test misses the empty input**"),
        "{body}"
    );
    assert!(
        body.contains("\n- Round 3: **the reader drops the last line**"),
        "{body}"
    );
    assert!(body.contains("read this change in 3 rounds"), "{body}");
    let review = fix_review(&f, first.job_id).await;
    let rounds: Vec<u32> = review.issues.iter().map(|i| i.round).collect();
    assert_eq!(rounds, [1, 3], "the record numbers them so too");
}

/// A round that fails with only a follow-up written is `failed`, not
/// kept: it is no review of the change, so the summary does not count it
/// beside the note that it failed. The follow-up still ships.
#[tokio::test]
async fn a_failed_round_with_only_follow_ups_is_not_kept() {
    let bins = support::FakeBins::acquire("fix-review-failed-follow-up");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-review-failed-follow-up", 3).await;
    let worker = reviewed_worker(vec![
        Act::Fix,
        Act::Review(NOT_BLOCKING),
        Act::Answer,
        Act::TamperingReview(FOLLOW_UP_ONLY),
    ]);

    let summary = fix(&f, &worker).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    assert_eq!(round_verdicts(&f).await, ["ok", "failed"]);
    let body = pr_body(&bins);
    assert!(body.contains("Review round 2 failed"), "{body}");
    assert!(!body.contains("in 2 rounds"), "{body}");
    assert!(body.contains("in 1 round "), "{body}");
    assert!(body.contains("the other feeds parse dates"), "{body}");
}

/// A reviewer killed at its cap after writing only a follow-up keeps no
/// round: it is `failed`, and the resume runs the pass's round again as
/// the chain's round 1, the hold and the PR body numbering every later
/// round on from there. The follow-up still ships.
#[tokio::test]
async fn a_capped_round_with_only_follow_ups_is_not_counted() {
    let bins = support::FakeBins::acquire("fix-review-numbered-after-cap");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-review-numbered-after-cap", 2).await;
    let worker =
        reviewed_worker(vec![Act::Fix, Act::ReviewKilled(FOLLOW_UP_ONLY)]).granting(Some(10_000));
    let first = fix(&f, &worker).await;
    assert_eq!(first.outcome.as_deref(), Some("suspended"), "{first:?}");
    let plan = pending_resume(&f).await;
    let resumed = reviewed_worker(vec![
        Act::Review(NOT_BLOCKING),
        Act::Answer,
        Act::ReviewJudging(CLEAN, Some("open")),
    ]);

    let second = resume(&f, &plan, &resumed).await;

    assert_eq!(second.outcome.as_deref(), Some("held"), "{second:?}");
    let detail = held(&f).await.expect("held").detail;
    assert!(
        detail.contains("stopped after round 2 (the last of this pass's 2 rounds)")
            && detail.contains("\n- Round 1: **the test misses the empty input**"),
        "{detail}"
    );
    let events = f.store.recent_events(30).await.unwrap();
    let held_at = format!("#{} review round 2: ", f.fid);
    assert!(
        events.iter().any(
            |e| e.message.starts_with(&held_at) && e.message.ends_with("held for the operator")
        ),
        "{events:?}"
    );
    support::release(
        &f.store,
        f.fid,
        FindingJobKind::Fix,
        ReleaseAction::Continue,
    )
    .await;
    let plan = pending_resume(&f).await;
    let last = reviewed_worker(vec![Act::Answer, Act::Review(CLEAN)]);

    let summary = resume(&f, &plan, &last).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    let body = pr_body(&bins);
    assert!(body.contains("read this change in 3 rounds"), "{body}");
    assert!(body.contains("the other feeds parse dates"), "{body}");
    assert_eq!(
        round_verdicts(&f).await,
        ["failed", "ok", "ok", "ok"],
        "the capped round is no review"
    );
}

/// A reviewer that changes the tree has not reviewed it: the fix ships
/// with a note saying so, and what ships is the commit the fixer left,
/// not the reviewer's.
#[tokio::test]
async fn a_reviewer_that_moves_head_fails_its_review_and_its_commit_does_not_ship() {
    let bins = support::FakeBins::acquire("fix-review-moved");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-review-moved", 3).await;
    let worker = reviewed_worker(vec![Act::Fix, Act::CommittingReview]);

    let summary = fix(&f, &worker).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    assert_eq!(worker.runs().len(), 2);
    assert_eq!(shipped_subject(&f), "fix: the real bug");
    let body = pr_body(&bins);
    assert!(
        body.contains("Review round 1 failed: the reviewer changed the worktree"),
        "{body}"
    );
    assert_eq!(pr_title(&bins), TITLED);
}

/// A reviewer that rewrites or deletes the description, which becomes the
/// PR body, has changed what ships: its round fails like one that
/// commits, and the fixer's description is put back, so the fixer's text
/// ships and a deleted one is no failure of the fix.
#[tokio::test]
async fn a_reviewer_that_touches_the_description_fails_its_review_and_it_is_put_back() {
    for deletes in [false, true] {
        let bins = support::FakeBins::acquire("fix-review-description");
        bins.ok("gh", "https://github.com/acme/widget/pull/42");
        let f = reviewed_fixture("fix-review-description", 3).await;
        let next = std::sync::atomic::AtomicUsize::new(0);
        let worker = ScriptedBackend::seeing(move |run| {
            let tree = run.tree.as_path();
            let description = tree.join("PR-DESCRIPTION.md");
            if next.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                std::fs::write(tree.join("FIX.md"), "fixed\n").unwrap();
                git(tree, &["add", "FIX.md"]);
                git(tree, &["commit", "-m", "fix: the real bug"]);
                std::fs::write(&description, "the body").unwrap();
                return support::done_with_transcript(tree);
            }
            if deletes {
                std::fs::remove_file(&description).unwrap();
            } else {
                std::fs::write(&description, "the reviewer's body").unwrap();
            }
            std::fs::write(out_path(&run.prompt), CLEAN).unwrap();
            support::done()
        });

        let summary = fix(&f, &worker).await;

        assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{deletes}");
        let body = pr_body(&bins);
        assert!(body.starts_with("the body\n\n"), "{deletes}: {body}");
        assert!(
            body.contains("Review round 1 failed: the reviewer changed the worktree"),
            "{deletes}: {body}"
        );
        drop(bins);
    }
}

/// A reviewer cut off after writing blocking issues has still verified
/// each one (the playbook has it rewrite its file after every issue):
/// they go back to the fixer. Its round is recorded as cut short, saying
/// how, with them.
#[tokio::test]
async fn a_cut_off_reviewers_issues_go_back_to_the_fixer() {
    let bins = support::FakeBins::acquire("fix-review-crashed");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-review-crashed", 3).await;
    let worker = reviewed_worker(vec![
        Act::Fix,
        Act::ReviewCrashed(BLOCKING),
        Act::Answer,
        Act::Review(CLEAN),
    ])
    .granting(Some(10_000));

    let summary = fix(&f, &worker).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    let runs = worker.runs();
    assert_eq!(runs.len(), 4, "fix, cut-off review, answer, review");
    assert!(
        runs[2].prompt.contains("the sibling parser still breaks"),
        "{}",
        runs[2].prompt
    );
    assert_eq!(shipped_subject(&f), "fix: the sibling parser too");
    let rounds = f.store.fix_review_rounds(f.fid).await.unwrap();
    let recorded: Vec<_> = rounds
        .iter()
        .map(|r| (r.verdict.as_str(), r.failure.as_deref(), r.issues.len()))
        .collect();
    assert_eq!(
        recorded,
        [
            ("ok", None, 0),
            ("partial", Some("the reviewer exited 1"), 2)
        ],
        "newest first"
    );
}

/// A grant the review spends before it is through suspends the job: no
/// review cut short ships, and none holds the fix. The issues a reviewer
/// killed at its cap wrote are answered by the resume, under a fresh
/// grant, without first resuming the finished fixer for nothing, and the
/// change ships once a review runs clean.
#[tokio::test]
async fn a_spent_grant_suspends_the_review_and_the_resume_answers_its_issues() {
    for (review, summary_of) in [
        (BLOCKING, "the sibling parser still breaks"),
        (NOT_BLOCKING, "the test misses the empty input"),
    ] {
        let bins = support::FakeBins::acquire("fix-review-capped");
        bins.ok("gh", "https://github.com/acme/widget/pull/42");
        let f = reviewed_fixture("fix-review-capped", 3).await;
        let worker =
            reviewed_worker(vec![Act::Fix, Act::ReviewKilled(review)]).granting(Some(10_000));

        let summary = fix(&f, &worker).await;

        assert_eq!(summary.outcome.as_deref(), Some("suspended"), "{summary:?}");
        assert_eq!(
            worker.runs().len(),
            2,
            "{summary_of}: no answer without budget"
        );
        assert!(
            bins.calls_to("gh").is_empty(),
            "{summary_of}: nothing ships"
        );
        assert!(held(&f).await.is_none(), "{summary_of}: nothing is held");
        let fixer = worker.runs()[0].session.clone();
        let plan = pending_resume(&f).await;
        let resumed = reviewed_worker(vec![Act::Answer, Act::Review(CLEAN)]);

        let summary = resume(&f, &plan, &resumed).await;

        assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
        let runs = resumed.runs();
        assert_eq!(runs.len(), 2, "{summary_of}: the answer, then a review");
        assert!(
            runs[0].prompt.starts_with("answer") && runs[0].prompt.contains(summary_of),
            "{}",
            runs[0].prompt
        );
        assert!(
            runs[0]
                .resume_from
                .as_ref()
                .is_some_and(|from| from.starts_with(&fixer)),
            "{summary_of}: the answer continues the fixer's transcript: {:?}",
            runs[0].resume_from
        );
        assert!(runs[1].prompt.starts_with("review"), "{}", runs[1].prompt);
        assert_eq!(shipped_subject(&f), "fix: the sibling parser too");
        let body = pr_body(&bins);
        assert!(
            body.starts_with("the body\n\n## Review\n\n")
                && body.contains(&format!("- Addressed: **{summary_of}**")),
            "{body}"
        );
        drop(bins);
    }
}

/// An answer cut off at its cap is had again by the resume, the job still
/// at its answer: the fixer, in its own transcript, is sent the issues
/// still open, and the review goes on once it has answered.
#[tokio::test]
async fn an_answer_cut_off_at_its_cap_is_had_again() {
    let bins = support::FakeBins::acquire("fix-review-pause-once");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-review-pause-once", 3).await;
    let worker =
        reviewed_worker(vec![Act::Fix, Act::ReviewKilled(BLOCKING)]).granting(Some(10_000));
    let summary = fix(&f, &worker).await;
    assert_eq!(summary.outcome.as_deref(), Some("suspended"), "{summary:?}");
    let plan = pending_resume(&f).await;
    let answering = reviewed_worker(vec![Act::AnswerSuspended]);
    let summary = resume(&f, &plan, &answering).await;
    assert_eq!(summary.outcome.as_deref(), Some("suspended"), "{summary:?}");
    assert!(answering.runs()[0].prompt.starts_with("answer"));
    let plan = pending_resume(&f).await;
    let resumed = reviewed_worker(vec![Act::Answer, Act::Review(CLEAN)]);

    let summary = resume(&f, &plan, &resumed).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    let runs = resumed.runs();
    assert_eq!(runs.len(), 2, "the answer again, then a review");
    assert!(
        runs[0].prompt.starts_with("answer")
            && runs[0].prompt.contains("the sibling parser still breaks"),
        "{}",
        runs[0].prompt
    );
    assert_eq!(
        runs[0].resume_from.as_deref(),
        Some(worker.runs()[0].session.join("session.jsonl").as_path()),
        "in the fixer's transcript"
    );
    assert!(runs[1].prompt.starts_with("review"), "{}", runs[1].prompt);
}

/// A review suspended mid-round keeps the PR title and the round's
/// follow-ups: the resume answers the owed issue, and what ships is
/// titled by the commit the fixer finished on before round 1, not the
/// answer the attempt resumed on, and lists the follow-up.
#[tokio::test]
async fn a_suspended_review_keeps_its_title_and_follow_ups() {
    let bins = support::FakeBins::acquire("fix-review-suspend-keeps");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-review-suspend-keeps", 3).await;
    let worker = reviewed_worker(vec![
        Act::Fix,
        Act::Review(BLOCKING),
        Act::Answer,
        Act::ReviewKilled(ANSWER_AND_FOLLOW_UP),
    ])
    .granting(Some(10_000));
    let summary = fix(&f, &worker).await;
    assert_eq!(summary.outcome.as_deref(), Some("suspended"), "{summary:?}");
    let plan = pending_resume(&f).await;
    let resumed = reviewed_worker(vec![Act::Answer, Act::Review(CLEAN)]);

    let summary = resume(&f, &plan, &resumed).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    assert_eq!(pr_title(&bins), RETITLED);
    let body = pr_body(&bins);
    assert!(
        body.contains("the other feeds parse dates the same broken way"),
        "{body}"
    );
}

/// A curation owed (the grant ran out on the curator, or the daemon died
/// in it) keeps the PR title and the review's follow-ups through the
/// attempt that curates: when that attempt's push fails and the fixer
/// commits more on the released retry, the review runs again from them,
/// and what ships is still titled by the commit the fixer first finished
/// on and lists the follow-up.
#[tokio::test]
async fn an_owed_curation_keeps_the_title_and_follow_ups() {
    use futures_util::FutureExt;
    for (label, curation) in [
        ("fix-curate-owed-keeps-grant", Curation::Killed),
        ("fix-curate-owed-keeps-died", Curation::DaemonDies),
    ] {
        let bins = support::FakeBins::acquire(label);
        bins.ok("gh", "https://github.com/acme/widget/pull/42");
        let mut f = fixture(label).await;
        review_on(&mut f, 7);
        f.cfg.review_curate = true;
        f.cfg.network_gate = true;
        let nowhere = f.cfg.work_root.join("no-such-remote.git");
        route_push(&f, Some(&nowhere.to_string_lossy()));
        let host = "github.com";
        let worker = reviewed_worker(vec![
            Act::Fix,
            Act::Review(ANSWER_AND_FOLLOW_UP),
            Act::Answer,
            Act::Review(CLEAN),
            Act::Curate(curation),
        ])
        .granting(Some(10_000));
        let first = std::panic::AssertUnwindSafe(fix(&f, &worker))
            .catch_unwind()
            .await;
        if matches!(curation, Curation::DaemonDies) {
            assert!(first.is_err(), "{label}: the daemon died");
            support::jobs(&f.store)
                .settle_unsettled(&f.cfg.work_root)
                .await
                .unwrap();
        } else {
            let summary = first.expect("no panic");
            assert_eq!(summary.outcome.as_deref(), Some("suspended"), "{label}");
        }
        let plan = pending_resume(&f).await;
        let curating = reviewed_worker(vec![Act::Curate(Curation::Squash)]).offline(&[host]);
        let summary = resume(&f, &plan, &curating).await;
        assert_eq!(
            summary.unreachable.as_deref(),
            Some(host),
            "{label}: {summary:?}"
        );
        let key = format!("url.{}.insteadOf", nowhere.display());
        git(&f.repo_dir, &["config", "--unset-all", &key]);
        route_push(&f, None);
        f.cfg.network_gate = false;
        let plan = released_resume(&f).await;
        let retry = reviewed_worker(vec![
            Act::FixMore,
            Act::Review(CLEAN),
            Act::Curate(Curation::Squash),
        ]);

        let summary = resume(&f, &plan, &retry).await;

        assert_eq!(
            summary.outcome.as_deref(),
            Some("pr_open"),
            "{label}: {summary:?}"
        );
        assert_eq!(retry.runs().len(), 3, "{label}: reviewed and curated again");
        assert_eq!(pr_title(&bins), RETITLED, "{label}");
        let body = pr_body(&bins);
        assert!(
            body.contains("the other feeds parse dates the same broken way"),
            "{label}: {body}"
        );
        drop(bins);
    }
}

/// An operator's `continue` of a fix held while it owes answers resumes it
/// at its answer: the fixer is told why the fix was held, and sent the
/// review's open issues, with no fixer run before it, and the review goes
/// on once it has answered.
#[tokio::test]
async fn a_continued_fix_owing_answers_has_its_fixer_answer_them() {
    let bins = support::FakeBins::acquire("fix-review-owed-continued");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-review-owed-continued", 3).await;
    let worker =
        reviewed_worker(vec![Act::Fix, Act::ReviewKilled(BLOCKING)]).granting(Some(10_000));
    let summary = fix(&f, &worker).await;
    assert_eq!(summary.outcome.as_deref(), Some("suspended"), "{summary:?}");
    let plan = released_resume(&f).await;
    let answering = reviewed_worker(vec![Act::Answer, Act::Review(CLEAN)]);

    let summary = resume(&f, &plan, &answering).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    let runs = answering.runs();
    assert_eq!(runs.len(), 2, "the owed answer, then a review");
    let prompt = &runs[0].prompt;
    assert!(
        prompt.starts_with("An operator released this fix")
            && prompt.contains("push failed: HTTP 500")
            && prompt.contains("answer into")
            && prompt.contains("the sibling parser still breaks"),
        "{prompt}"
    );
    assert!(runs[1].prompt.starts_with("review"), "{}", runs[1].prompt);
}

/// A grant spent before a round could run, or by a reviewer killed at its
/// cap before it wrote any issue, suspends the job with that round not
/// had: nothing ships unreviewed, and the resume reviews it, running no
/// fixer first.
#[tokio::test]
async fn a_review_round_the_grant_cut_short_is_had_again_by_the_resume() {
    for (case, acts, grant, why) in [
        (
            "spent by the fixer",
            vec![Act::Fix],
            1_000,
            "no budget left to review it",
        ),
        (
            "spent by the reviewer",
            vec![Act::Fix, Act::ReviewKilled(CLEAN)],
            10_000,
            "the reviewer was killed (cap)",
        ),
    ] {
        let bins = support::FakeBins::acquire("fix-review-unreviewed");
        bins.ok("gh", "https://github.com/acme/widget/pull/42");
        let f = reviewed_fixture("fix-review-unreviewed", 3).await;
        let ran = acts.len();
        let worker = reviewed_worker(acts).granting(Some(grant));

        let summary = fix(&f, &worker).await;

        assert_eq!(summary.outcome.as_deref(), Some("suspended"), "{case}");
        assert_eq!(worker.runs().len(), ran, "{case}");
        assert!(bins.calls_to("gh").is_empty(), "{case}: nothing ships");
        let suspended = format!(
            "#{} review round 1: {why}; suspended to go on under a fresh grant",
            f.fid
        );
        let events = f.store.recent_events(20).await.unwrap();
        assert!(
            events.iter().any(|e| e.message == suspended),
            "{case}: {events:?}"
        );
        let fixer = worker.runs()[0].session.clone();
        let plan = pending_resume(&f).await;
        let resumed = reviewed_worker(vec![Act::Review(CLEAN)]);

        let summary = resume(&f, &plan, &resumed).await;

        assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{case}");
        let runs = resumed.runs();
        assert_eq!(runs.len(), 1, "{case}: only the review");
        assert_eq!(
            runs[0].session,
            review_dir(&fixer, summary.job_id, 1),
            "{case}: round 1 is had again"
        );
        assert_eq!(pr_body(&bins), "the body", "{case}");
        drop(bins);
    }
}

/// A review that cannot read which issues are open fails the attempt,
/// which is kept at its round: the retry reviews that round in the same
/// tree and review, running no fixer. Three such failures in a row hold
/// the fix at the round, which an operator's `continue` resumes.
#[tokio::test]
async fn a_review_that_cannot_read_its_issues_is_retried_at_its_round() {
    let bins = support::FakeBins::acquire("fix-review-unread");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-review-unread", 3).await;
    let pool = support::open_pool(&f.db).await;
    let rename = |from: &str, to: &str| format!("ALTER TABLE {from} RENAME TO {to}");
    sqlx::raw_sql(sqlx::AssertSqlSafe(rename(
        "review_verdicts",
        "verdicts_away",
    )))
    .execute(&pool)
    .await
    .unwrap();
    let worker = reviewed_worker(vec![Act::Fix]);
    let first = fix(&f, &worker).await;
    assert_eq!(first.outcome.as_deref(), Some("requeued"), "{first:?}");
    assert_eq!(worker.runs().len(), 1, "no reviewer ran");
    assert_eq!(checkpoint(&f).await, first.job_id, "kept for the retry");
    let mut kept = first.job_id;
    for attempt in 2..=3 {
        let plan = pending_resume(&f).await;
        assert_eq!(Some(plan.predecessor_id()), kept, "{attempt}");
        let idle = reviewed_worker(vec![]);
        let again = resume(&f, &plan, &idle).await;
        assert!(idle.runs().is_empty(), "{attempt}: nothing ran");
        let outcome = if attempt == 3 { "held" } else { "requeued" };
        assert_eq!(again.outcome.as_deref(), Some(outcome), "{again:?}");
        assert_eq!(checkpoint(&f).await, again.job_id, "{attempt}: kept");
        kept = again.job_id;
    }
    assert!(held(&f).await.is_some(), "held after three");
    let step = f.store.fix_step(f.fid).await.unwrap().unwrap_or_default();
    assert!(step.contains("\"review 1\""), "held at its round: {step}");
    sqlx::raw_sql(sqlx::AssertSqlSafe(rename(
        "verdicts_away",
        "review_verdicts",
    )))
    .execute(&pool)
    .await
    .unwrap();
    assert!(bins.calls_to("gh").is_empty(), "nothing shipped");

    support::release(
        &f.store,
        f.fid,
        FindingJobKind::Fix,
        ReleaseAction::Continue,
    )
    .await;
    let plan = pending_resume(&f).await;
    let resumed = reviewed_worker(vec![Act::Review(CLEAN)]);
    let summary = resume(&f, &plan, &resumed).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    assert_eq!(resumed.runs().len(), 1, "the round only, no fixer");
    let review = fix_review(&f, first.job_id).await;
    assert_eq!(
        review.rounds.len(),
        1,
        "round 1, in the first attempt's review"
    );
}

/// A review can show the fix is wrong at its root. A fixer that answers
/// with a report concludes as the report says, and nothing ships.
#[tokio::test]
async fn a_report_written_in_answer_to_a_review_concludes_without_a_pr() {
    for (report, contents, outcome) in [
        (
            "NOT-A-BUG.md",
            "Classification: superseded\nfixed by abc1234",
            "superseded",
        ),
        ("BLOCKED.md", "needs the vendor's spec", "held"),
    ] {
        let bins = support::FakeBins::acquire("fix-review-report");
        let f = reviewed_fixture("fix-review-report", 3).await;
        let worker = reviewed_worker(vec![
            Act::Fix,
            Act::Review(BLOCKING),
            Act::Report(report, contents, None),
        ]);

        let summary = fix(&f, &worker).await;

        assert_eq!(summary.outcome.as_deref(), Some(outcome), "{report}");
        assert_eq!(worker.runs().len(), 3, "{report}: no review after it");
        assert!(bins.calls_to("gh").is_empty(), "{report}: no PR");
        drop(bins);
    }
}

/// `review.maxRounds: 0` ships what the fixer left, unreviewed.
#[tokio::test]
async fn no_review_rounds_ships_without_a_reviewer() {
    let bins = support::FakeBins::acquire("fix-review-off");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-review-off", 0).await;
    let worker = reviewed_worker(vec![Act::Fix]);

    let summary = fix(&f, &worker).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    assert_eq!(worker.runs().len(), 1);
    assert_eq!(pr_body(&bins), "the body");
}

/// The job is one grant and one row: every later run is bounded by what
/// the earlier ones left of the grant, and the row records them all.
#[tokio::test]
async fn the_job_records_every_run_and_each_run_gets_what_is_left_of_the_grant() {
    let bins = support::FakeBins::acquire("fix-review-spend");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-review-spend", 3).await;
    let worker = reviewed_worker(vec![
        Act::Fix,
        Act::Review(BLOCKING),
        Act::Answer,
        Act::Review(CLEAN),
    ])
    .granting(Some(10_000))
    .using(0.25);

    let summary = fix(&f, &worker).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    let caps: Vec<_> = worker.runs().iter().map(|r| r.cap_tokens).collect();
    assert_eq!(
        caps,
        [Some(10_000), Some(9_000), Some(8_000), Some(7_000)],
        "each run's cap is the grant less what the job spent before it"
    );
    let per_run = support::done();
    assert_eq!(summary.tokens_new, Some(4 * per_run.tokens_new));
    let job = f
        .store
        .list_jobs(10)
        .await
        .unwrap()
        .into_iter()
        .find(|j| Some(j.job.id) == summary.job_id)
        .unwrap()
        .job;
    assert_eq!(job.tokens_new, Some(4 * per_run.tokens_new));
    assert_eq!(job.calls, Some(4 * per_run.calls));
    assert_eq!(job.usage_delta, Some(1.0), "the window every run used");
    let transcript = worker.runs()[0].session.join("session.jsonl");
    assert_eq!(
        job.session_file.as_deref(),
        Some(transcript.to_string_lossy().as_ref()),
        "the job's transcript is the fixer's"
    );
}

/// A fixer that did not finish has not been reviewed, so it ships
/// nothing, even when it left commits and a description behind: not a
/// first run that stopped after describing its fix, and not half an
/// answer to a review, however often its resume stops again. Each resume
/// of a half answer has the answer again; one that fails holds the
/// blocking issue it was to answer, as any failed answer does.
#[tokio::test]
async fn a_fixer_that_did_not_finish_ships_nothing_while_the_review_is_on() {
    for (ending, outcome) in [(Ending::Capped, "suspended"), (Ending::Failed, "requeued")] {
        let bins = support::FakeBins::acquire("fix-review-unfinished");
        // A PR could be opened: only the gate keeps one from it.
        bins.ok("gh", "https://github.com/acme/widget/pull/42");
        let f = reviewed_fixture("fix-review-unfinished", 3).await;
        let worker = reviewed_worker(vec![Act::FixThen(ending)]);

        let summary = fix(&f, &worker).await;

        assert_eq!(summary.outcome.as_deref(), Some(outcome), "{ending:?}");
        assert_eq!(worker.runs().len(), 1, "{ending:?}: no review");
        assert!(bins.calls_to("gh").is_empty(), "{ending:?}: no PR");
        drop(bins);
    }

    let bins = support::FakeBins::acquire("fix-review-half-answer");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-review-half-answer", 3).await;
    let worker = reviewed_worker(vec![Act::Fix, Act::Review(BLOCKING), Act::AnswerSuspended]);
    let summary = fix(&f, &worker).await;
    assert_eq!(summary.outcome.as_deref(), Some("suspended"), "{summary:?}");
    for (ending, outcome) in [(Ending::Capped, "suspended"), (Ending::Failed, "held")] {
        let plan = pending_resume(&f).await;
        let again = reviewed_worker(vec![Act::ContinueThen(ending)]);
        let summary = resume(&f, &plan, &again).await;
        assert_eq!(summary.outcome.as_deref(), Some(outcome), "{ending:?}");
        assert_eq!(again.runs().len(), 1, "{ending:?}: no review");
    }
    assert!(bins.calls_to("gh").is_empty(), "half an answer never ships");
}

/// A fixer suspended while answering a review ships nothing: half an
/// answer is not a fix. Its resume finishes the answer, and the review
/// goes on at the next round instead of starting the count over.
#[tokio::test]
async fn a_fixer_suspended_mid_answer_ships_nothing_and_its_resume_reviews_the_next_round() {
    let bins = support::FakeBins::acquire("fix-review-suspended");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-review-suspended", 2).await;
    let worker = reviewed_worker(vec![Act::Fix, Act::Review(BLOCKING), Act::AnswerSuspended]);

    let summary = fix(&f, &worker).await;

    assert_eq!(summary.outcome.as_deref(), Some("suspended"), "{summary:?}");
    assert!(bins.calls_to("gh").is_empty(), "nothing ships");
    let plan = pending_resume(&f).await;
    let resumed = reviewed_worker(vec![Act::Continue, Act::Review(CLEAN)]);
    let summary = resume(&f, &plan, &resumed).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    let runs = resumed.runs();
    assert_eq!(runs.len(), 2, "the resume, then round 2 only");
    assert_eq!(
        runs[1].session,
        review_dir(&runs[0].session, summary.job_id, 2)
    );
    assert_eq!(shipped_subject(&f), "fix: half of the answer");
    assert_eq!(pr_body(&bins), ANSWERED_BODY);
    assert_eq!(
        pr_title(&bins),
        TITLED,
        "titled by the description, not by the newer commit"
    );
}

/// A fix that could not publish offline is kept at its publish; an
/// operator's `continue` has its fixer act on what the forge answered, and
/// it may commit more before the push is retried. What the review
/// concluded covers the tree it reviewed, not the one that ships now: the
/// new tree is reviewed again, and ships whole. The PR keeps the title the
/// fix had before its first review and the follow-ups the first review
/// found.
#[tokio::test]
async fn work_after_an_unpublished_review_is_reviewed_again_and_ships_whole() {
    let bins = support::FakeBins::acquire("fix-review-offline");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let mut f = fixture("fix-review-offline").await;
    review_on(&mut f, 3);
    f.cfg.network_gate = true;
    // The push goes nowhere while the forge is down.
    let nowhere = f.cfg.work_root.join("no-such-remote.git");
    route_push(&f, Some(&nowhere.to_string_lossy()));
    let host = "github.com";
    let worker = reviewed_worker(vec![Act::Fix, Act::Review(FOLLOW_UP_ONLY)]).offline(&[host]);

    let summary = fix(&f, &worker).await;

    assert_eq!(summary.unreachable.as_deref(), Some(host), "{summary:?}");
    assert_eq!(bins.calls_to("gh").len(), 0);
    let nowhere_key = format!("url.{}.insteadOf", nowhere.display());
    git(&f.repo_dir, &["config", "--unset-all", &nowhere_key]);
    route_push(&f, None);
    f.cfg.network_gate = false;
    let plan = released_resume(&f).await;
    let resumed = reviewed_worker(vec![Act::FixMore, Act::Review(CLEAN)]);

    let summary = resume(&f, &plan, &resumed).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    let runs = resumed.runs();
    assert_eq!(runs.len(), 2, "the new work is reviewed");
    assert!(runs[1].prompt.starts_with("review"), "{}", runs[1].prompt);
    assert_eq!(shipped_subject(&f), "fix: more of it");
    let body = pr_body(&bins);
    assert!(body.starts_with("the body\n\n"), "{body}");
    assert!(
        body.contains("the other feeds parse dates the same broken way"),
        "the first review's follow-ups are kept: {body}"
    );
    assert_eq!(
        pr_title(&bins),
        TITLED,
        "titled by the description, not by the newer commit"
    );
}

/// A fixture's fix reviewed clean whose push went nowhere while the forge
/// was down, its hold released with `continue` once the forge is back:
/// the bins (`gh` answering), the fixture, and the resume the operator
/// released.
async fn continued_unpublished_fix(
    name: &str,
) -> (support::FakeBins, Fixture, hunter::scheduler::ResumePlan) {
    let bins = support::FakeBins::acquire(name);
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let mut f = fixture(name).await;
    review_on(&mut f, 3);
    f.cfg.network_gate = true;
    let nowhere = f.cfg.work_root.join("no-such-remote.git");
    route_push(&f, Some(&nowhere.to_string_lossy()));
    let host = "github.com";
    let worker = reviewed_worker(vec![Act::Fix, Act::Review(CLEAN)]).offline(&[host]);
    let summary = fix(&f, &worker).await;
    assert_eq!(summary.unreachable.as_deref(), Some(host), "{summary:?}");
    let nowhere_key = format!("url.{}.insteadOf", nowhere.display());
    git(&f.repo_dir, &["config", "--unset-all", &nowhere_key]);
    route_push(&f, None);
    f.cfg.network_gate = false;
    let plan = released_resume(&f).await;
    (bins, f, plan)
}

/// An already-reviewed fix that could not publish offline ships on its
/// saved verdict when the push is retried, however the retry's fixer run
/// ended (a retry an operator released runs its fixer), as long as it
/// changed nothing the review covered: no review runs. One that failed
/// before its first token is no exception: throwing the fix away for it
/// would count a failure against a finished, reviewed fix.
#[tokio::test]
async fn a_reviewed_fix_ships_on_its_saved_verdict_when_the_retry_changes_nothing() {
    for retry in [Act::Continue, Act::ContinueThen(Ending::Failed)] {
        let (bins, f, plan) = continued_unpublished_fix("fix-review-saved").await;
        let retry = reviewed_worker(vec![retry]);

        let summary = resume(&f, &plan, &retry).await;

        assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
        assert_eq!(retry.runs().len(), 1, "no second review");
        assert_eq!(shipped_subject(&f), "fix: the real bug");
        assert_eq!(pr_body(&bins), "the body");
        assert_eq!(fix_streak(&f).await.streak, 0, "nothing counted");
        drop(bins);
    }
}

/// The forge's or git's words a refused publish was held on reach the
/// worker an operator's `continue` runs, but never the credentials a URL
/// in them carries (`https://user:token@host/…`, as the operator stored
/// the repo's URL).
#[tokio::test]
async fn a_held_publishs_detail_reaches_the_worker_without_credentials() {
    let bins = support::FakeBins::acquire("fix-held-detail-token");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let mut f = fixture("fix-held-detail-token").await;
    review_on(&mut f, 3);
    f.cfg.network_gate = true;
    let nowhere = f.cfg.work_root.join("no-such-remote.git");
    route_push(&f, Some(&nowhere.to_string_lossy()));
    let host = "github.com";
    let worker = reviewed_worker(vec![Act::Fix, Act::Review(CLEAN)]).offline(&[host]);
    let offline = fix(&f, &worker).await;
    assert_eq!(offline.unreachable.as_deref(), Some(host), "{offline:?}");
    f.cfg.network_gate = false;
    let plan = released_resume_after(
        &f,
        "push failed: fatal: unable to access \
         'https://x-access-token:SECRETTOKEN@github.com/acme/widget.git/': 403",
    )
    .await;
    let retry = reviewed_worker(vec![Act::Continue]);

    resume(&f, &plan, &retry).await;

    let prompt = &retry.runs()[0].prompt;
    assert!(
        prompt.contains("'https://github.com/acme/widget.git/': 403"),
        "{prompt}"
    );
    assert!(!prompt.contains("SECRETTOKEN"), "{prompt}");
    drop(bins);
}

/// The fixer an operator's `continue` of a refused publish runs may fail
/// (here before its first token). Its retry is publish-only and ships its
/// verdict however that run ended, so when the daemon then cannot fetch
/// its commits the attempt is kept to publish, as any other is: the
/// finished, reviewed fix is not thrown away for the worker's state.
#[tokio::test]
async fn a_continued_fix_whose_run_failed_is_kept_when_its_commits_cannot_be_fetched() {
    let bins = support::FakeBins::acquire("fix-continued-unfetched");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    // In place before the first jail (its path is looked up once), failing
    // `upload-pack` only once armed: the retry's snapshot.
    let mut f = fixture("fix-continued-unfetched").await;
    let armed = f.db.with_file_name("upload-pack-armed");
    bins.script(
        "bwrap",
        &format!(
            "case \" $* \" in *\" upload-pack \"*) [ -e '{}' ] && exit 1;; esac\n\
             exec '{}' \"$@\"",
            armed.display(),
            support::real_bwrap()
        ),
    );
    review_on(&mut f, 3);
    f.cfg.network_gate = true;
    let nowhere = f.cfg.work_root.join("no-such-remote.git");
    route_push(&f, Some(&nowhere.to_string_lossy()));
    let host = "github.com";
    let worker = reviewed_worker(vec![Act::Fix, Act::Review(CLEAN)]).offline(&[host]);
    let offline = fix(&f, &worker).await;
    assert_eq!(offline.unreachable.as_deref(), Some(host), "{offline:?}");
    let nowhere_key = format!("url.{}.insteadOf", nowhere.display());
    git(&f.repo_dir, &["config", "--unset-all", &nowhere_key]);
    route_push(&f, None);
    f.cfg.network_gate = false;
    let plan = released_resume(&f).await;
    std::fs::write(&armed, "").unwrap();
    let retry = reviewed_worker(vec![Act::ContinueThen(Ending::Failed)]);

    let kept = resume(&f, &plan, &retry).await;

    assert!(
        kept.failure
            .as_deref()
            .is_some_and(|f| f.starts_with("its commits could not be listed")),
        "{kept:?}"
    );
    assert_eq!(checkpoint(&f).await, kept.job_id, "kept to publish");
    assert!(retry.runs()[0].tree.exists(), "with its tree");
    assert!(!bins.called_with("gh", "create"), "nothing is pushed");
}

/// The fixer an operator's `continue` of a refused publish runs is at the
/// fix's implementation: cut off at its cap with part of a change
/// committed, the next attempt continues its transcript as any cut-off
/// fixer's, then reviews the whole change before it ships, rather than
/// reviewing (and shipping) the half it left.
#[tokio::test]
async fn a_continued_publish_whose_fixer_is_cut_off_resumes_the_fixer() {
    let (bins, f, plan) = continued_unpublished_fix("fix-review-continued-capped").await;
    let capped = reviewed_worker(vec![Act::AnswerSuspended]);

    let summary = resume(&f, &plan, &capped).await;

    assert_eq!(summary.outcome.as_deref(), Some("suspended"), "{summary:?}");
    assert_eq!(capped.runs().len(), 1, "no review of half a change");
    let session = capped.runs()[0].resume_from.clone();
    assert!(session.is_some(), "the continue resumed the fixer");
    let plan = pending_resume(&f).await;
    let resumed = reviewed_worker(vec![Act::FixMore, Act::Review(CLEAN)]);

    let summary = resume(&f, &plan, &resumed).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    let runs = resumed.runs();
    assert_eq!(runs.len(), 2, "the fixer, then a review");
    assert_eq!(runs[0].resume_from, session, "the fixer's transcript");
    assert!(
        runs[0]
            .prompt
            .starts_with("Continue the work you were doing in this session."),
        "{}",
        runs[0].prompt
    );
    assert!(runs[1].prompt.starts_with("review"), "{}", runs[1].prompt);
    assert_eq!(
        shipped_commits(&f),
        [
            "fix: more of it",
            "fix: half of the answer",
            "fix: the real bug"
        ]
    );
    drop(bins);
}

/// So is one the daemon dies in with part of a change committed: the
/// implementation the `continue` went back to is recorded before the
/// fixer runs, so the attempt after the restart, which the release no
/// longer reaches, continues the fixer's transcript, then reviews the whole
/// change, rather than publishing (and shipping) the half it left.
#[tokio::test]
async fn a_continued_publish_whose_fixer_the_daemon_died_in_resumes_the_fixer() {
    use futures_util::FutureExt;
    let (bins, f, plan) = continued_unpublished_fix("fix-review-continued-died").await;
    let dying = reviewed_worker(vec![Act::HalfThenDies]);

    let died = std::panic::AssertUnwindSafe(resume(&f, &plan, &dying))
        .catch_unwind()
        .await;

    assert!(died.is_err(), "the daemon died");
    let session = dying.runs()[0].resume_from.clone();
    assert!(session.is_some(), "the continue resumed the fixer");
    let lock = hunter::recovery::DaemonLock::acquire(&f.cfg.work_root, &f.db).unwrap();
    let (_restarted, token) = hunter::store::Store::connect_exclusive(lock).await.unwrap();
    hunter::recovery::reconcile_and_log(token, &f.cfg.work_root)
        .await
        .unwrap();
    let released = plan.predecessor_id();
    let plan = pending_resume(&f).await;
    assert_ne!(
        plan.predecessor_id(),
        released,
        "the attempt that died is kept"
    );
    let resumed = reviewed_worker(vec![Act::FixMore, Act::Review(CLEAN)]);

    let summary = resume(&f, &plan, &resumed).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    let runs = resumed.runs();
    assert_eq!(runs.len(), 2, "the fixer, then a review");
    assert_eq!(runs[0].resume_from, session, "the fixer's transcript");
    assert!(
        runs[0]
            .prompt
            .starts_with("Continue the work you were doing in this session."),
        "{}",
        runs[0].prompt
    );
    assert!(runs[1].prompt.starts_with("review"), "{}", runs[1].prompt);
    assert_eq!(
        shipped_commits(&f),
        [
            "fix: more of it",
            "fix: half of the answer",
            "fix: the real bug"
        ]
    );
    drop(bins);
}

/// A reviewed fix whose push the forge refuses while it answers (a 5xx, an
/// auth backend failing during an incident) is not redone: its job is
/// failed, the attempt is kept as the checkpoint, and it waits
/// `PUBLISH_RETRY_MS` before the retry, which only publishes. Refusals
/// whose text differs (git names the remote, the forge its request id)
/// count as one failure, so an outage of varying errors is bounded too.
#[tokio::test]
async fn a_fix_the_forge_refused_waits_then_publishes_without_redoing_it() {
    let bins = support::FakeBins::acquire("fix-forge-refused");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let mut f = fixture("fix-forge-refused").await;
    review_on(&mut f, 3);
    let refuse_at = |name: &str| {
        let nowhere = f.cfg.work_root.join(name);
        route_push(&f, Some(&nowhere.to_string_lossy()));
        format!("url.{}.insteadOf", nowhere.display())
    };
    let pool = support::open_pool(&f.db).await;
    let age_jobs = async || {
        sqlx::query("UPDATE jobs SET finished_at = finished_at - ?1")
            .bind(hunter::scheduler::PUBLISH_RETRY_MS)
            .execute(&pool)
            .await
            .unwrap();
    };
    let job_row = async |id: Option<i64>| {
        sqlx::query_as::<_, (String, Option<String>)>("SELECT state, notes FROM jobs WHERE id = ?1")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap()
    };

    let first_route = refuse_at("refusing-1.git");
    let worker = reviewed_worker(vec![Act::Fix, Act::Review(CLEAN)]);
    let first = fix(&f, &worker).await;

    assert_eq!(first.outcome.as_deref(), Some("requeued"), "{first:?}");
    let (state, notes) = job_row(first.job_id).await;
    assert_eq!(state, "failed", "nothing shipped: not done");
    assert!(notes.is_some_and(|n| n.starts_with("push failed: ")));
    let streak = fix_streak(&f).await;
    assert_eq!(
        (streak.streak, streak.last_failure.as_deref()),
        (1, Some("publish refused"))
    );
    assert_waits(&f).await;

    age_jobs().await;
    git(&f.repo_dir, &["config", "--unset-all", &first_route]);
    let second_route = refuse_at("refusing-2.git");
    let plan = pending_resume(&f).await;
    assert_eq!(
        Some(plan.predecessor_id()),
        first.job_id,
        "the refused attempt"
    );
    assert_eq!(plan.anticipated(), 0, "the budget gate reserves nothing");
    // The retry runs no worker: refused again, it is still kept, counted
    // as the same failure, and waits.
    let idle = reviewed_worker(vec![]);
    let second = resume(&f, &plan, &idle).await;
    assert!(idle.runs().is_empty(), "nothing for a worker to do");
    assert_eq!(second.outcome.as_deref(), Some("requeued"), "{second:?}");
    assert_eq!(
        fix_streak(&f).await.streak,
        2,
        "a different refusal, the same failure"
    );
    let (state, notes) = job_row(second.job_id).await;
    assert_eq!(state, "failed");
    assert!(notes.is_some_and(|n| n.starts_with("push failed: ")));
    assert_waits(&f).await;

    // The second refusal in a row waits twice as long.
    age_jobs().await;
    assert_waits(&f).await;
    age_jobs().await;
    git(&f.repo_dir, &["config", "--unset-all", &second_route]);
    route_push(&f, None);
    let plan = pending_resume(&f).await;
    assert_eq!(Some(plan.predecessor_id()), second.job_id);
    let retry = reviewed_worker(vec![]);
    let shipped = resume(&f, &plan, &retry).await;

    assert_eq!(shipped.outcome.as_deref(), Some("pr_open"), "{shipped:?}");
    assert!(
        retry.runs().is_empty(),
        "published without redoing, reviewing or even resuming the fix"
    );
    assert_eq!(worker.runs().len(), 2, "one fixer and one reviewer, once");
    assert_eq!(shipped_subject(&f), "fix: the real bug");
    assert_eq!(job_row(shipped.job_id).await.0, "done");
}

/// An operator's `continue` of a fix held on refused pushes lifts the
/// wait: the operator is the one who knows the forge is back, and the
/// kept attempt is continued at once, given what the forge kept answering
/// and told to change nothing unless that is about the work itself, so one
/// that changes nothing ships on its saved verdict without another review
/// rather than being told to "finish" it, which could void that verdict.
#[tokio::test]
async fn continuing_a_held_refused_fix_does_not_wait() {
    let bins = support::FakeBins::acquire("fix-refused-released");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let mut f = fixture("fix-refused-released").await;
    review_on(&mut f, 3);
    let nowhere = f.cfg.work_root.join("refusing.git");
    route_push(&f, Some(&nowhere.to_string_lossy()));
    let refused = fix(&f, &reviewed_worker(vec![Act::Fix, Act::Review(CLEAN)])).await;
    assert_eq!(refused.outcome.as_deref(), Some("requeued"), "{refused:?}");
    let scope = support::scope(&f.store);
    let held = scope
        .store()
        .hold_work(
            f.fid,
            FindingJobKind::Fix,
            HoldReason::Stuck,
            "push failed",
            refused.job_id,
        )
        .await
        .unwrap();
    assert!(held);

    support::release(
        &f.store,
        f.fid,
        FindingJobKind::Fix,
        ReleaseAction::Continue,
    )
    .await;
    // Released the very millisecond the refusal ended: still since then.
    let pool = support::open_pool(&f.db).await;
    sqlx::query(
        "UPDATE work_holds SET released_at = (SELECT finished_at FROM jobs WHERE id = ?1)
         WHERE finding_id = ?2",
    )
    .bind(refused.job_id)
    .bind(f.fid)
    .execute(&pool)
    .await
    .unwrap();

    let plan = pending_resume(&f).await;
    assert_eq!(Some(plan.predecessor_id()), refused.job_id);
    git(
        &f.repo_dir,
        &[
            "config",
            "--unset-all",
            &format!("url.{}.insteadOf", nowhere.display()),
        ],
    );
    route_push(&f, None);
    let retry = reviewed_worker(vec![Act::Continue]);
    let shipped = resume(&f, &plan, &retry).await;
    assert_eq!(shipped.outcome.as_deref(), Some("pr_open"), "{shipped:?}");
    let runs = retry.runs();
    assert_eq!(runs.len(), 1, "not reviewed again");
    let prompt = &runs[0].prompt;
    assert!(prompt.contains("Otherwise change nothing"), "{prompt}");
    assert!(prompt.contains("push failed"), "{prompt}");
}

/// The `continue` of a refused fix tells its fixer only to publish however
/// many attempts it takes to start: one that fails before its fixer runs
/// (the backend cannot start it) leaves the next attempt's fixer told the
/// same, not to finish the work, which could void its verdict.
#[tokio::test]
async fn a_continued_refused_fix_keeps_its_publish_prompt_past_a_runner_error() {
    let bins = support::FakeBins::acquire("fix-refused-runner-error");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let mut f = fixture("fix-refused-runner-error").await;
    review_on(&mut f, 3);
    let nowhere = f.cfg.work_root.join("refusing.git");
    route_push(&f, Some(&nowhere.to_string_lossy()));
    let refused = fix(&f, &reviewed_worker(vec![Act::Fix, Act::Review(CLEAN)])).await;
    assert_eq!(refused.outcome.as_deref(), Some("requeued"), "{refused:?}");
    let plan = released_resume(&f).await;
    let err = hunter::scheduler::run_fix(
        &support::scope(&f.store),
        f.store.test_lane(),
        &f.cfg,
        Attempt::Resume(&Resumed::load(&f.store, &plan).await.unwrap()),
        &ScriptedBackend::failing(),
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("backend failed"), "{err}");

    let plan = pending_resume(&f).await;
    assert_eq!(Some(plan.predecessor_id()), refused.job_id);
    git(
        &f.repo_dir,
        &[
            "config",
            "--unset-all",
            &format!("url.{}.insteadOf", nowhere.display()),
        ],
    );
    route_push(&f, None);
    let retry = reviewed_worker(vec![Act::Continue]);
    let shipped = resume(&f, &plan, &retry).await;
    assert_eq!(shipped.outcome.as_deref(), Some("pr_open"), "{shipped:?}");
    let runs = retry.runs();
    assert_eq!(runs.len(), 1, "not reviewed again");
    let prompt = &runs[0].prompt;
    assert!(prompt.contains("Otherwise change nothing"), "{prompt}");
    assert!(prompt.contains("push failed"), "{prompt}");
}

/// Only the fixer a refused fix's `continue` starts is told only to
/// publish: one cut off at its cap with its tree changed, and the fix then
/// held over its budget, is told on that hold's `continue` why it was
/// held, not that the forge refused it.
#[tokio::test]
async fn a_reopened_fix_held_again_is_told_the_later_hold() {
    let bins = support::FakeBins::acquire("fix-refused-reopened-held");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let mut f = fixture("fix-refused-reopened-held").await;
    review_on(&mut f, 3);
    let nowhere = f.cfg.work_root.join("refusing.git");
    route_push(&f, Some(&nowhere.to_string_lossy()));
    let refused = fix(&f, &reviewed_worker(vec![Act::Fix, Act::Review(CLEAN)])).await;
    assert_eq!(refused.outcome.as_deref(), Some("requeued"), "{refused:?}");
    let plan = released_resume(&f).await;
    let capped = reviewed_worker(vec![Act::AnswerSuspended]);
    let cut_off = resume(&f, &plan, &capped).await;
    assert_eq!(cut_off.outcome.as_deref(), Some("suspended"), "{cut_off:?}");
    let prompt = &capped.runs()[0].prompt;
    assert!(
        prompt.contains("the forge kept refusing to publish it"),
        "{prompt}"
    );
    // The scheduler's over-budget hold, on the cut-off attempt: what
    // `hold_over_budget` writes.
    let over = "resume chain over budget: 900000 tok across the chain";
    let held = support::scope(&f.store)
        .store()
        .hold_work(
            f.fid,
            FindingJobKind::Fix,
            HoldReason::GaveUp,
            over,
            cut_off.job_id,
        )
        .await
        .unwrap();
    assert!(held);
    support::release(
        &f.store,
        f.fid,
        FindingJobKind::Fix,
        ReleaseAction::Continue,
    )
    .await;
    let plan = pending_resume(&f).await;
    let resumed = reviewed_worker(vec![Act::Continue, Act::Review(CLEAN)]);

    resume(&f, &plan, &resumed).await;

    let prompt = &resumed.runs()[0].prompt;
    assert!(
        prompt.contains("give-up ceiling") && prompt.contains(over),
        "{prompt}"
    );
    assert!(
        !prompt.contains("the forge kept refusing to publish it"),
        "{prompt}"
    );
}

/// A release lifts the wait of the refusal it continued, not of the ones
/// after it: a continued fix the forge refuses again waits as any refusal
/// does.
#[tokio::test]
async fn a_refusal_after_a_release_waits() {
    let bins = support::FakeBins::acquire("fix-refused-after-release");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let mut f = fixture("fix-refused-after-release").await;
    review_on(&mut f, 3);
    let nowhere = f.cfg.work_root.join("refusing.git");
    route_push(&f, Some(&nowhere.to_string_lossy()));
    let refused = fix(&f, &reviewed_worker(vec![Act::Fix, Act::Review(CLEAN)])).await;
    let held = support::scope(&f.store)
        .store()
        .hold_work(
            f.fid,
            FindingJobKind::Fix,
            HoldReason::Stuck,
            "push failed",
            refused.job_id,
        )
        .await
        .unwrap();
    assert!(held);
    support::release(
        &f.store,
        f.fid,
        FindingJobKind::Fix,
        ReleaseAction::Continue,
    )
    .await;
    let plan = pending_resume(&f).await;

    let again = resume(&f, &plan, &reviewed_worker(vec![Act::Continue])).await;

    assert_eq!(again.outcome.as_deref(), Some("requeued"), "{again:?}");
    assert_waits(&f).await;
}

/// A released retry of a kept fix whose own run fails before its first
/// token (a rate limit) still ships the saved verdict, and when the forge
/// refuses that again the finished work stays kept: its job is failed with
/// the refusal as its notes and is the next retry's checkpoint, not lost
/// to a cold redo because its run did not end `done`.
#[tokio::test]
async fn a_released_fix_retry_whose_run_failed_stays_kept_when_refused_again() {
    let _bins = support::FakeBins::acquire("fix-released-refused-again");
    let mut f = fixture("fix-released-refused-again").await;
    review_on(&mut f, 3);
    let nowhere = f.cfg.work_root.join("refusing.git");
    route_push(&f, Some(&nowhere.to_string_lossy()));
    let refused = fix(&f, &reviewed_worker(vec![Act::Fix, Act::Review(CLEAN)])).await;
    assert_eq!(refused.outcome.as_deref(), Some("requeued"), "{refused:?}");
    let plan = released_resume(&f).await;
    let failing = reviewed_worker(vec![Act::ContinueThen(Ending::Failed)]);

    let again = resume(&f, &plan, &failing).await;

    assert_eq!(again.outcome.as_deref(), Some("requeued"), "{again:?}");
    assert_eq!(failing.runs().len(), 1, "the released fixer ran");
    assert_eq!(checkpoint(&f).await, again.job_id, "still kept");
    let pool = support::open_pool(&f.db).await;
    let (state, notes): (String, Option<String>) =
        sqlx::query_as("SELECT state, notes FROM jobs WHERE id = ?1")
            .bind(again.job_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(state, "failed");
    assert!(notes.is_some_and(|n| n.starts_with("push failed: ")));
}

/// A kept fix whose retry costs no model tokens (no worker, a saved
/// verdict) needs only the forge: it publishes while the model budget is
/// spent and the model provider is unreachable, instead of waiting for a
/// window's reset or the provider to come back. It goes ahead of work the
/// tiers rank higher (an older queued fix), which those would deny and end
/// the cycle on.
#[tokio::test]
async fn a_kept_fix_publishes_past_a_spent_budget_and_an_unreachable_provider() {
    let bins = support::FakeBins::acquire("fix-kept-free");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let mut f = fixture("fix-kept-free").await;
    review_on(&mut f, 3);
    let nowhere = f.cfg.work_root.join("refusing.git");
    route_push(&f, Some(&nowhere.to_string_lossy()));
    let refused = fix(&f, &reviewed_worker(vec![Act::Fix, Act::Review(CLEAN)])).await;
    assert_eq!(refused.outcome.as_deref(), Some("requeued"), "{refused:?}");
    let key = format!("url.{}.insteadOf", nowhere.display());
    git(&f.repo_dir, &["config", "--unset-all", &key]);
    route_push(&f, None);
    let pool = support::open_pool(&f.db).await;
    sqlx::query("UPDATE jobs SET finished_at = finished_at - ?1")
        .bind(24 * 60 * 60_000_i64)
        .execute(&pool)
        .await
        .unwrap();
    // The fixture's bystander, filed first, is the older queued fix.
    f.store
        .set_finding_status(f.fid - 1, hunter::domain::FindingStatus::Queued)
        .await
        .unwrap();
    f.cfg.network_gate = true;
    let provider = "api.provider.example";
    let spent = reviewed_worker(vec![])
        .needing(&[provider])
        .offline(&[provider])
        .denying_above(-1);

    let summary =
        hunter::scheduler::run_cycle(&mut support::jobs(&f.store), &f.cfg, &spent, None).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    assert!(spent.runs().is_empty(), "no worker");
    assert_eq!(shipped_subject(&f), "fix: the real bug");
}

/// A fake `gh` that never answers the first call: the publish the daemon
/// dies in ([`dies_at_the_forge`]). Every later call answers as the forge
/// does. The returned path is the marker of that first call.
fn hanging_gh(bins: &support::FakeBins, f: &Fixture) -> std::path::PathBuf {
    let called = f.cfg.work_root.join("gh-called");
    let (m, hold) = (called.display(), f.cfg.work_root.join("gh-hung"));
    let hold = hold.display();
    bins.script(
        "gh",
        &format!(
            "if [ -e '{m}' ]; then echo https://github.com/acme/widget/pull/42; exit 0; fi\n\
             touch '{m}' '{hold}'\nwhile [ -e '{hold}' ]; do sleep 0.05; done\nexit 1"
        ),
    );
    called
}

/// Run `attempt` until it calls the forge ([`hanging_gh`]'s `called`),
/// and drop it there: the daemon dies mid-publish. Its hung `gh` is let
/// go once the returned guard drops, at the end of the test: `gh` runs on a
/// blocking call, which holds a worker of the (multi-threaded) runtime
/// until it returns, and the dropped attempt must not go on before the
/// test is done.
async fn dies_at_the_forge(
    called: &std::path::Path,
    attempt: impl std::future::Future<Output = hunter::scheduler::CycleSummary> + Send + 'static,
) -> impl Drop {
    struct LetGo(std::path::PathBuf);
    impl Drop for LetGo {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    let task = tokio::spawn(attempt);
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        while !called.exists() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the attempt reached the forge");
    task.abort();
    LetGo(called.with_file_name("gh-hung"))
}

/// The daemon restarted after it died: a new store handle under the
/// daemon's lock, reconciled as at startup, and the resume it picks for
/// the fixture's fix, which must be a free one of the attempt that died
/// (`died`).
async fn restarted(f: &Fixture, died: Option<i64>) -> hunter::scheduler::ResumePlan {
    let lock = hunter::recovery::DaemonLock::acquire(&f.cfg.work_root, &f.db).unwrap();
    let (_restarted, token) = hunter::store::Store::connect_exclusive(lock).await.unwrap();
    hunter::recovery::reconcile_and_log(token, &f.cfg.work_root)
        .await
        .unwrap();
    let plan = pending_resume(f).await;
    assert_eq!(Some(plan.predecessor_id()), died);
    assert!(plan.free(), "a publish costs no model tokens");
    plan
}

/// Resume `plan` with no worker to run: it ships, running none, and
/// keeps nothing.
async fn publishes_unrun(f: &Fixture, plan: &hunter::scheduler::ResumePlan) {
    let idle = reviewed_worker(vec![]);
    let summary = resume(f, plan, &idle).await;
    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    assert!(idle.runs().is_empty(), "no model runs");
    assert_eq!(checkpoint(f).await, None, "shipped: nothing is kept");
}

/// A daemon that dies while it publishes a reviewed fix (the push, the PR)
/// leaves the attempt kept at its publish: restarted, it resumes the
/// publish, which ships the reviewed tree again without running a model,
/// rather than redoing the fix cold.
#[tokio::test(flavor = "multi_thread")]
async fn a_fix_the_daemon_died_publishing_resumes_at_its_publish() {
    let bins = support::FakeBins::acquire("fix-died-publishing");
    let f = reviewed_fixture("fix-died-publishing", 3).await;
    let called = hanging_gh(&bins, &f);
    let finding = f.store.get_finding(f.fid).await.unwrap().unwrap();
    let (store, cfg) = (f.store.clone(), f.cfg.clone());
    let worker = reviewed_worker(vec![Act::Fix, Act::Review(CLEAN)]);

    let _gh = dies_at_the_forge(&called, async move {
        hunter::scheduler::run_fix(
            &support::scope(&store),
            store.test_lane(),
            &cfg,
            Attempt::Cold(&finding),
            &worker,
        )
        .await
        .unwrap()
    })
    .await;

    let died = checkpoint(&f).await;
    assert!(died.is_some(), "kept at its publish");
    let plan = restarted(&f, died).await;
    publishes_unrun(&f, &plan).await;
    assert_eq!(shipped_subject(&f), "fix: the real bug");
}

/// So does a retry kept only to publish: the attempt that retries the
/// publish is kept at it until it ships.
#[tokio::test(flavor = "multi_thread")]
async fn a_publish_retry_the_daemon_died_in_resumes_at_its_publish() {
    let bins = support::FakeBins::acquire("fix-died-republishing");
    let mut f = fixture("fix-died-republishing").await;
    review_on(&mut f, 3);
    let nowhere = f.cfg.work_root.join("refusing.git");
    route_push(&f, Some(&nowhere.to_string_lossy()));
    let refused = fix(&f, &reviewed_worker(vec![Act::Fix, Act::Review(CLEAN)])).await;
    assert_eq!(refused.outcome.as_deref(), Some("requeued"), "{refused:?}");
    let key = format!("url.{}.insteadOf", nowhere.display());
    git(&f.repo_dir, &["config", "--unset-all", &key]);
    route_push(&f, None);
    let pool = support::open_pool(&f.db).await;
    sqlx::query("UPDATE jobs SET finished_at = finished_at - ?1")
        .bind(24 * 60 * 60_000_i64)
        .execute(&pool)
        .await
        .unwrap();
    let called = hanging_gh(&bins, &f);
    let plan = pending_resume(&f).await;
    let (store, cfg) = (f.store.clone(), f.cfg.clone());

    let _gh = dies_at_the_forge(&called, async move {
        let retry = reviewed_worker(vec![]);
        hunter::scheduler::run_fix(
            &support::scope(&store),
            store.test_lane(),
            &cfg,
            Attempt::Resume(&Resumed::load(&store, &plan).await.unwrap()),
            &retry,
        )
        .await
        .unwrap()
    })
    .await;

    let died = checkpoint(&f).await;
    assert_ne!(died, refused.job_id, "the retry is kept at its publish");
    let plan = restarted(&f, died).await;
    publishes_unrun(&f, &plan).await;
}

/// So is an attempt that ships a commit pinned in place of `HEAD`, a
/// reviewer's changes it could not undo: restarted, it puts the tree back
/// and reviews it again from round 1, which is no free publish, rather than
/// redoing the fix cold.
#[tokio::test(flavor = "multi_thread")]
async fn a_pinned_fix_the_daemon_died_publishing_is_put_back_and_reviewed_again() {
    let bins = support::FakeBins::acquire("fix-died-publishing-pinned");
    let f = reviewed_fixture("fix-died-publishing-pinned", 3).await;
    let called = hanging_gh(&bins, &f);
    let finding = f.store.get_finding(f.fid).await.unwrap().unwrap();
    let (store, cfg) = (f.store.clone(), f.cfg.clone());
    let worker = reviewed_worker(vec![Act::Fix, Act::LockingReview(CLEAN)]);

    let _gh = dies_at_the_forge(&called, async move {
        hunter::scheduler::run_fix(
            &support::scope(&store),
            store.test_lane(),
            &cfg,
            Attempt::Cold(&finding),
            &worker,
        )
        .await
        .unwrap()
    })
    .await;

    let died = checkpoint(&f).await;
    assert!(died.is_some(), "kept at its review");
    let plan = daemon_restarted(&f).await;
    assert_eq!(Some(plan.predecessor_id()), died);
    assert!(!plan.free(), "a review to run again, not a publish");
    // The index lock is gone with the reviewer that held it.
    let tree = plan.workspace().tree.clone();
    std::fs::remove_file(index_lock(&tree)).unwrap();
    let retry = reviewed_worker(vec![Act::Review(CLEAN)]);

    let summary = resume(&f, &plan, &retry).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    let runs = retry.runs();
    assert_eq!(runs.len(), 1, "no fixer: the review again");
    let round_1 = format!("review-{}-1", summary.job_id.unwrap());
    assert!(runs[0].session.ends_with(&round_1), "{:?}", runs[0].session);
    assert_eq!(shipped_subject(&f), "fix: the real bug");
}

/// A kept fix that only has to publish runs no worker, so an auth gateway
/// that is down does not keep it waiting: the cycle that holds its pick
/// for credentials publishes it all the same.
#[tokio::test]
async fn a_kept_fix_publishes_while_workers_get_no_credentials() {
    let bins = support::FakeBins::acquire("fix-kept-auth-down");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let mut f = fixture("fix-kept-auth-down").await;
    review_on(&mut f, 3);
    let nowhere = f.cfg.work_root.join("refusing.git");
    route_push(&f, Some(&nowhere.to_string_lossy()));
    let refused = fix(&f, &reviewed_worker(vec![Act::Fix, Act::Review(CLEAN)])).await;
    assert_eq!(refused.outcome.as_deref(), Some("requeued"), "{refused:?}");
    let key = format!("url.{}.insteadOf", nowhere.display());
    git(&f.repo_dir, &["config", "--unset-all", &key]);
    route_push(&f, None);
    let pool = support::open_pool(&f.db).await;
    sqlx::query("UPDATE jobs SET finished_at = finished_at - ?1")
        .bind(24 * 60 * 60_000_i64)
        .execute(&pool)
        .await
        .unwrap();
    let down = reviewed_worker(vec![]).auth_down("auth: gateway is not running");

    let summary =
        hunter::scheduler::run_cycle(&mut support::jobs(&f.store), &f.cfg, &down, None).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    assert!(down.runs().is_empty(), "no worker");
    assert_eq!(shipped_subject(&f), "fix: the real bug");
}

/// A kept fix the cycle falls back to while its pick is denied, and whose
/// retry errors before it concludes (here a database that refuses its
/// job: the retry only publishes, so it renders no prompt a playbook typo
/// could break), is counted as `cycle error` like the pick's own: three in
/// a row hold it, instead of the fallback offering it, and failing on it,
/// every cycle.
#[tokio::test]
async fn a_free_retry_that_errors_is_held_at_the_streak_limit() {
    let _bins = support::FakeBins::acquire("fix-kept-free-error");
    let mut f = fixture("fix-kept-free-error").await;
    review_on(&mut f, 3);
    let nowhere = f.cfg.work_root.join("refusing.git");
    route_push(&f, Some(&nowhere.to_string_lossy()));
    let refused = fix(&f, &reviewed_worker(vec![Act::Fix, Act::Review(CLEAN)])).await;
    assert_eq!(refused.outcome.as_deref(), Some("requeued"), "{refused:?}");
    let pool = support::open_pool(&f.db).await;
    sqlx::query("UPDATE jobs SET finished_at = finished_at - ?1")
        .bind(24 * 60 * 60_000_i64)
        .execute(&pool)
        .await
        .unwrap();
    // The fixture's bystander, filed first, is the older queued fix.
    f.store
        .set_finding_status(f.fid - 1, hunter::domain::FindingStatus::Queued)
        .await
        .unwrap();
    sqlx::raw_sql(
        "CREATE TRIGGER refuse_job BEFORE INSERT ON jobs \
         BEGIN SELECT RAISE(ABORT, 'injected'); END;",
    )
    .execute(&pool)
    .await
    .unwrap();
    let spent = reviewed_worker(vec![]).denying_above(-1);

    for _ in 0..3 {
        let summary =
            hunter::scheduler::run_cycle(&mut support::jobs(&f.store), &f.cfg, &spent, None).await;
        assert!(summary.error.is_some(), "{summary:?}");
    }

    assert!(spent.runs().is_empty(), "no worker");
    let hold = support::hold_of(&f.store, f.fid, hunter::domain::FindingJobKind::Fix)
        .await
        .expect("held at the limit");
    assert!(hold.detail.contains("injected"), "{hold:?}");
}

/// A kept fix keeps its rank behind an older queued fix, whether its
/// retry costs nothing or runs its fixer (released by an operator): a
/// free retry is only the cycle's fallback when the pick is denied, so a
/// kept fix whose own forge is down blocks no work that can run.
#[tokio::test]
async fn a_kept_fix_keeps_its_rank() {
    for released in [false, true] {
        let label = format!("fix-kept-rank-{released}");
        let _bins = support::FakeBins::acquire(&label);
        let mut f = fixture(&label).await;
        review_on(&mut f, 3);
        let nowhere = f.cfg.work_root.join("refusing.git");
        route_push(&f, Some(&nowhere.to_string_lossy()));
        let refused = fix(&f, &reviewed_worker(vec![Act::Fix, Act::Review(CLEAN)])).await;
        assert_eq!(refused.outcome.as_deref(), Some("requeued"), "{refused:?}");
        let plan = if released {
            released_resume(&f).await
        } else {
            let pool = support::open_pool(&f.db).await;
            sqlx::query("UPDATE jobs SET finished_at = finished_at - ?1")
                .bind(24 * 60 * 60_000_i64)
                .execute(&pool)
                .await
                .unwrap();
            pending_resume(&f).await
        };
        assert_eq!(plan.free(), !released, "{label}");
        // Only a free retry is the cycle's fallback.
        let offered = hunter::scheduler::pick_free(&support::scope(&f.store), &f.cfg, None, &[])
            .await
            .unwrap();
        assert_eq!(offered.is_some(), !released, "{label}: {offered:?}");
        // The fixture's bystander, filed first, is the older queued fix.
        let older = f.fid - 1;
        f.store
            .set_finding_status(older, hunter::domain::FindingStatus::Queued)
            .await
            .unwrap();

        let picked = hunter::scheduler::pick_next(&support::scope(&f.store), &f.cfg, None)
            .await
            .unwrap();

        assert!(
            matches!(
                picked,
                Some(hunter::scheduler::Candidate::Finding { finding_id, .. })
                    if finding_id == older
            ),
            "{label}: the older queued fix first: {picked:?}"
        );
    }
}

/// The cycle's fallback offers each free retry in turn: one whose own
/// forge is down is passed over (`tried`), and the next is offered, so it
/// stops no other free retry from publishing.
#[tokio::test]
async fn the_free_fallback_offers_each_kept_fix_in_turn() {
    let _bins = support::FakeBins::acquire("fix-free-each");
    let mut f = fixture("fix-free-each").await;
    review_on(&mut f, 3);
    let nowhere = f.cfg.work_root.join("refusing.git");
    route_push(&f, Some(&nowhere.to_string_lossy()));
    // The fixture's bystander, filed first, is the older queued fix.
    let older = f.fid - 1;
    f.store
        .set_finding_status(older, hunter::domain::FindingStatus::Queued)
        .await
        .unwrap();
    for fid in [older, f.fid] {
        let finding = f.store.get_finding(fid).await.unwrap().unwrap();
        let refused = hunter::scheduler::run_fix(
            &support::scope(&f.store),
            f.store.test_lane(),
            &f.cfg,
            Attempt::Cold(&finding),
            &reviewed_worker(vec![Act::Fix, Act::Review(CLEAN)]),
        )
        .await
        .unwrap();
        assert_eq!(refused.outcome.as_deref(), Some("requeued"), "{refused:?}");
    }
    let pool = support::open_pool(&f.db).await;
    sqlx::query("UPDATE jobs SET finished_at = finished_at - ?1")
        .bind(24 * 60 * 60_000_i64)
        .execute(&pool)
        .await
        .unwrap();
    let free = async |tried: &[i64]| {
        hunter::scheduler::pick_free(&support::scope(&f.store), &f.cfg, None, tried)
            .await
            .unwrap()
            .map(|c| c.target_id())
    };

    assert_eq!(free(&[]).await, Some(older), "the older first");
    assert_eq!(free(&[older]).await, Some(f.fid), "then the next");
    assert_eq!(free(&[older, f.fid]).await, None);
}

/// In a cycle, a free retry whose own forge is down does not stop the
/// next one: with the budget spent, the cycle publishes the newer kept fix
/// (on GitHub) past the older one (on a GitLab that is down), whether that
/// older one is the cycle's pick, denied by its forge, or is passed over
/// after a fresh fix with a `once` override, ranked above both, was denied
/// by the budget.
#[tokio::test]
async fn a_cycle_publishes_past_a_free_retry_whose_forge_is_down() {
    for overridden_first in [false, true] {
        publishes_past_a_down_forge(overridden_first).await;
    }
}

async fn publishes_past_a_down_forge(overridden_first: bool) {
    let label = format!("fix-free-forge-down-{overridden_first}");
    let bins = support::FakeBins::acquire(&label);
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let mut f = fixture(&label).await;
    review_on(&mut f, 3);
    let gitlab = bystander_on_gitlab(&f).await;
    let older = f.fid - 1;
    let pool = support::open_pool(&f.db).await;
    f.store
        .set_finding_status(older, hunter::domain::FindingStatus::Queued)
        .await
        .unwrap();
    let nowhere = f.cfg.work_root.join("refusing.git");
    let refusing = nowhere.to_string_lossy().into_owned();
    route_push(&f, Some(&refusing));
    git(
        &f.repo_dir,
        &[
            "config",
            &format!("url.{refusing}.insteadOf"),
            gitlab,
            "--add",
        ],
    );
    for fid in [older, f.fid] {
        let finding = f.store.get_finding(fid).await.unwrap().unwrap();
        let refused = hunter::scheduler::run_fix(
            &support::scope(&f.store),
            f.store.test_lane(),
            &f.cfg,
            Attempt::Cold(&finding),
            &reviewed_worker(vec![Act::Fix, Act::Review(CLEAN)]),
        )
        .await
        .unwrap();
        assert_eq!(refused.outcome.as_deref(), Some("requeued"), "{refused:?}");
    }
    sqlx::query("UPDATE jobs SET finished_at = finished_at - ?1")
        .bind(24 * 60 * 60_000_i64)
        .execute(&pool)
        .await
        .unwrap();
    let key = format!("url.{refusing}.insteadOf");
    git(&f.repo_dir, &["config", "--unset-all", &key]);
    route_push(&f, None);
    f.cfg.network_gate = true;
    if overridden_first {
        queue_overridden_fix(&f).await;
    }
    let spent = reviewed_worker(vec![])
        .offline(&["gitlab.example.com"])
        .denying_above(-1);

    let summary =
        hunter::scheduler::run_cycle(&mut support::jobs(&f.store), &f.cfg, &spent, None).await;

    assert_eq!(
        summary.outcome.as_deref(),
        Some("pr_open"),
        "{label}: {summary:?}"
    );
    assert_eq!(summary.finding_id, Some(f.fid), "{label}: {summary:?}");
    drop(bins);
}

/// The GitLab URL of a second repo on another forge, sharing the
/// fixture's clone, which now owns the fixture's bystander.
async fn bystander_on_gitlab(f: &Fixture) -> &'static str {
    let gitlab = "git@gitlab.example.com:acme/other.git";
    let repos_root = f.repo_dir.parent().unwrap().to_path_buf();
    let rid = f
        .store
        .add_repo("other", gitlab, &repos_root, "main", ForgeName::Gitlab)
        .await
        .unwrap();
    // A copy of the clone as the new repo's own: a link at a repo's clone
    // path is not hunter's clone, and gets no job.
    let copied = std::process::Command::new("cp")
        .arg("-a")
        .arg(&f.repo_dir)
        .arg(hunter::store::Store::repo_dir(&repos_root, rid))
        .status()
        .unwrap();
    assert!(copied.success());
    support::record_origin(&f.store.clone_dir(rid), gitlab);
    let pool = support::open_pool(&f.db).await;
    sqlx::query("UPDATE findings SET repo_id = ?1 WHERE id = ?2")
        .bind(rid)
        .bind(f.fid - 1)
        .execute(&pool)
        .await
        .unwrap();
    gitlab
}

/// File a fresh fix in the fixture's repo, queued and with a `once`
/// override: ranked above every other finding's work.
async fn queue_overridden_fix(f: &Fixture) {
    let repo_id = f.store.get_finding(f.fid).await.unwrap().unwrap().repo_id;
    let (first, _) = f
        .store
        .upsert_finding(
            repo_id,
            &FindingInsert {
                fingerprint: "fp-overridden".to_owned(),
                file: "src/third.rs".to_owned(),
                severity: hunter::domain::Severity::Low,
                confidence: 0.5,
                summary: "prioritised".to_owned(),
                ..Default::default()
            },
            "bug",
            None,
        )
        .await
        .unwrap();
    f.store
        .set_finding_status(first, hunter::domain::FindingStatus::Queued)
        .await
        .unwrap();
    f.store
        .set_budget_override(first, Some(hunter::domain::BudgetOverride::Once))
        .await
        .unwrap();
}

/// A denied or idle cycle that ran no free retry says when one could run
/// (`kept_retry_at`), so the job lane does not sleep past it. Two kept
/// fixes wait out their refusals, the bystander's ending a minute sooner,
/// and a fresh fix with a `once` override is the pick:
/// - `waiting`, the budget spent: when the bystander's wait ends, also
///   when the cycle is forced onto their repo;
/// - `held`, the bystander held: when the fixture's own wait ends;
/// - `forge down`, the budget spent and the bystander's wait over, free,
///   but on a GitLab that is down: when an offline cycle looks again,
///   sooner than the fixture's wait ends;
/// - `idle`, no fresh fix and every repo disabled: nothing to pick, and
///   when the bystander's wait ends.
#[tokio::test]
async fn a_cycle_says_when_a_kept_fix_can_retry() {
    for case in ["waiting", "held", "forge down", "idle"] {
        let label = format!("fix-kept-retry-at-{}", case.replace(' ', "-"));
        let bins = support::FakeBins::acquire(&label);
        let mut f = fixture(&label).await;
        review_on(&mut f, 3);
        let aged = if case == "forge down" {
            bystander_on_gitlab(&f).await;
            24 * 60 * 60_000
        } else {
            60_000
        };
        let ends = refuse_both(&f, aged).await;
        if case == "held" {
            hold_bystander(&f).await;
        }
        if case == "idle" {
            disable_repos(&f).await;
        } else {
            queue_overridden_fix(&f).await;
        }
        f.cfg.network_gate = true;
        let spent = reviewed_worker(vec![]).offline(&["gitlab.example.com"]);
        let spent = if case == "idle" {
            spent
        } else {
            spent.denying_above(-1)
        };
        let force = (case == "waiting").then_some("widget");

        let before = hunter::util::now_ms();
        let summary =
            hunter::scheduler::run_cycle(&mut support::jobs(&f.store), &f.cfg, &spent, force).await;
        let after = hunter::util::now_ms();

        assert_eq!(
            summary.denied.is_some(),
            case != "idle",
            "{case}: {summary:?}"
        );
        assert_eq!(summary.unreachable, None, "{case}: {summary:?}");
        let at = summary.kept_retry_at;
        match case {
            "waiting" | "idle" => assert_eq!(at, Some(ends[0]), "{case}: {summary:?}"),
            "held" => assert_eq!(at, Some(ends[1]), "{case}: {summary:?}"),
            _ => {
                let three_min = 3 * 60_000;
                assert!(ends[1] > after + three_min);
                assert!(
                    at.is_some_and(|t| (before + three_min..=after + three_min).contains(&t)),
                    "{case}: {summary:?}"
                );
            }
        }
        drop(bins);
    }
}

/// Hold the fixture's bystander's fix on its checkpoint.
async fn hold_bystander(f: &Fixture) {
    let older = f.fid - 1;
    let checkpoint = f
        .store
        .checkpoint_job(older, FindingJobKind::Fix)
        .await
        .unwrap()
        .map(|j| j.id);
    let held = support::scope(&f.store)
        .store()
        .hold_work(
            older,
            FindingJobKind::Fix,
            HoldReason::Stuck,
            "held",
            checkpoint,
        )
        .await
        .unwrap();
    assert!(held);
}

/// Take every repo out of the rotation.
async fn disable_repos(f: &Fixture) {
    let pool = support::open_pool(&f.db).await;
    sqlx::query("UPDATE repos SET enabled = 0")
        .execute(&pool)
        .await
        .unwrap();
}

/// Queue the fixture's bystander and have the forge refuse both fixes,
/// the bystander's ended `aged` ms ago and the fixture's just now: when
/// each one's wait ends, the bystander's first.
async fn refuse_both(f: &Fixture, aged: i64) -> [i64; 2] {
    let older = f.fid - 1;
    f.store
        .set_finding_status(older, hunter::domain::FindingStatus::Queued)
        .await
        .unwrap();
    let nowhere = f.cfg.work_root.join("refusing.git");
    route_push(f, Some(&nowhere.to_string_lossy()));
    // The bystander's repo may be on GitLab (`bystander_on_gitlab`).
    let refusing = format!("url.{}.insteadOf", nowhere.display());
    git(
        &f.repo_dir,
        &[
            "config",
            &refusing,
            "git@gitlab.example.com:acme/other.git",
            "--add",
        ],
    );
    let pool = support::open_pool(&f.db).await;
    let mut ends = [0; 2];
    for (end, (fid, aged)) in ends.iter_mut().zip([(older, aged), (f.fid, 0)]) {
        let finding = f.store.get_finding(fid).await.unwrap().unwrap();
        let refused = hunter::scheduler::run_fix(
            &support::scope(&f.store),
            f.store.test_lane(),
            &f.cfg,
            Attempt::Cold(&finding),
            &reviewed_worker(vec![Act::Fix, Act::Review(CLEAN)]),
        )
        .await
        .unwrap();
        assert_eq!(refused.outcome.as_deref(), Some("requeued"), "{refused:?}");
        (*end,) = sqlx::query_as::<_, (i64,)>(
            "UPDATE jobs SET finished_at = finished_at - ?1 WHERE id = ?2
             RETURNING finished_at + ?3",
        )
        .bind(aged)
        .bind(refused.job_id)
        .bind(hunter::scheduler::PUBLISH_RETRY_MS)
        .fetch_one(&pool)
        .await
        .unwrap();
    }
    let key = format!("url.{}.insteadOf", nowhere.display());
    git(&f.repo_dir, &["config", "--unset-all", &key]);
    ends
}

/// The status page previews a kept fix whose retry costs no model tokens
/// as the scheduler runs it: allowed, even with the budget spent, since
/// the budget gate does not ask about it, and in place of the older queued
/// fix ranked above it, which the spent budget denies.
#[tokio::test]
async fn the_summary_previews_a_free_retry_as_allowed_with_the_budget_spent() {
    use tower::util::ServiceExt;

    let _bins = support::FakeBins::acquire("fix-kept-summary");
    let mut f = fixture("fix-kept-summary").await;
    review_on(&mut f, 3);
    let nowhere = f.cfg.work_root.join("refusing.git");
    route_push(&f, Some(&nowhere.to_string_lossy()));
    let refused = fix(&f, &reviewed_worker(vec![Act::Fix, Act::Review(CLEAN)])).await;
    assert_eq!(refused.outcome.as_deref(), Some("requeued"), "{refused:?}");
    let pool = support::open_pool(&f.db).await;
    sqlx::query("UPDATE jobs SET finished_at = finished_at - ?1")
        .bind(24 * 60 * 60_000_i64)
        .execute(&pool)
        .await
        .unwrap();
    support::seed_session(&pool).await;
    // The fixture's bystander, filed first, is the older queued fix.
    f.store
        .set_finding_status(f.fid - 1, hunter::domain::FindingStatus::Queued)
        .await
        .unwrap();
    let state = hunter::server::AppState {
        store: std::sync::Arc::new(f.store.clone()),
        config: std::sync::Arc::new(f.cfg.clone()),
        // Denies every reservation, 0 included: a spent window.
        backend: std::sync::Arc::new(hunter::backend::NullBackend),
        repo_notes: std::sync::Arc::new(tokio::sync::Mutex::new(())),
        scheduler: {
            // Overdrive on: the fallback it previews runs prioritized.
            let scheduler = hunter::server::SchedulerHandle::default();
            scheduler
                .overdrive
                .store(true, std::sync::atomic::Ordering::SeqCst);
            scheduler
        },
    };

    let response = hunter::server::router(state)
        .oneshot(
            axum::http::Request::builder()
                .header(axum::http::header::COOKIE, support::TEST_COOKIE)
                .uri("/api/summary")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let summary: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let next = &summary["next_candidate"];
    assert_eq!(next["id"], f.fid, "{next}");
    assert_eq!(next["budget_state"], "allowed", "{next}");
    assert_eq!(next["is_prioritized"], true, "{next}");
}

/// A publish the forge refuses while the model provider is down is still
/// the forge's refusal: the push talks to the forge alone. It is counted
/// and waits like any refusal, not taken for an offline attempt, which
/// would count nothing, skip the wait, and give the finished work up once
/// the chain's spare ran out.
#[tokio::test]
async fn a_refusal_while_the_provider_is_down_counts_as_a_refusal() {
    let _bins = support::FakeBins::acquire("fix-refused-provider-down");
    let mut f = fixture("fix-refused-provider-down").await;
    review_on(&mut f, 3);
    let nowhere = f.cfg.work_root.join("refusing.git");
    route_push(&f, Some(&nowhere.to_string_lossy()));
    let refused = fix(&f, &reviewed_worker(vec![Act::Fix, Act::Review(CLEAN)])).await;
    assert_eq!(refused.outcome.as_deref(), Some("requeued"), "{refused:?}");
    let pool = support::open_pool(&f.db).await;
    sqlx::query("UPDATE jobs SET finished_at = finished_at - ?1")
        .bind(24 * 60 * 60_000_i64)
        .execute(&pool)
        .await
        .unwrap();
    f.cfg.network_gate = true;
    let provider = "api.provider.example";
    let down = reviewed_worker(vec![])
        .needing(&[provider])
        .offline(&[provider]);

    let again =
        hunter::scheduler::run_cycle(&mut support::jobs(&f.store), &f.cfg, &down, None).await;

    assert_eq!(again.outcome.as_deref(), Some("requeued"), "{again:?}");
    assert_eq!(again.unreachable, None, "{again:?}");
    assert_eq!(fix_streak(&f).await.streak, 2, "counted as a refusal");
    assert_waits(&f).await;
}

/// The wait before a refused fix is retried counts from the refusal, not
/// from when the worker finished: a forge that hangs the push for minutes
/// before refusing it would otherwise have used up the wait already.
#[tokio::test]
async fn a_slow_refusal_waits_from_when_it_came() {
    let _bins = support::FakeBins::acquire("fix-refused-slowly");
    let mut f = fixture("fix-refused-slowly").await;
    review_on(&mut f, 3);
    route_push(&f, None);
    let origin = git(&f.repo_dir, &["remote", "get-url", "origin"]);
    let hook = std::path::Path::new(origin.trim()).join("hooks/pre-receive");
    std::fs::write(
        &hook,
        "#!/bin/sh\nsleep 2\necho 'Internal Server Error' >&2\nexit 1\n",
    )
    .unwrap();
    std::fs::set_permissions(&hook, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let worker = reviewed_worker(vec![Act::Fix, Act::Review(CLEAN)]);

    let refused = fix(&f, &worker).await;
    let returned = hunter::util::now_ms();

    assert_eq!(refused.outcome.as_deref(), Some("requeued"), "{refused:?}");
    let pool = support::open_pool(&f.db).await;
    let (started, finished): (i64, i64) =
        sqlx::query_as("SELECT started_at, finished_at FROM jobs WHERE id = ?1")
            .bind(refused.job_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(
        finished - started >= 2_000,
        "ended at the refusal: {started}..{finished}"
    );
    assert!(finished <= returned);
}

/// A refused fix is continued however long the chain that finished it
/// was, and so is one whose retry then could not reach the forge: either
/// way its work is done, so the resume ceiling, which retires chains that
/// are not finishing, does not throw it away and start it cold. The
/// failure streak bounds its retries instead.
#[tokio::test]
async fn a_refused_fix_at_the_resume_ceiling_is_still_continued() {
    let _bins = support::FakeBins::acquire("fix-refused-ceiling");
    let mut f = fixture("fix-refused-ceiling").await;
    review_on(&mut f, 3);
    let nowhere = f.cfg.work_root.join("refusing.git");
    route_push(&f, Some(&nowhere.to_string_lossy()));
    let capped = fix(&f, &reviewed_worker(vec![Act::FixThen(Ending::Capped)])).await;
    assert_eq!(capped.outcome.as_deref(), Some("suspended"), "{capped:?}");
    for _ in 0..2 {
        let plan = pending_resume(&f).await;
        let again = resume(
            &f,
            &plan,
            &reviewed_worker(vec![Act::ContinueThen(Ending::Capped)]),
        )
        .await;
        assert_eq!(again.outcome.as_deref(), Some("suspended"), "{again:?}");
    }
    let plan = pending_resume(&f).await;
    let finished = reviewed_worker(vec![Act::Continue, Act::Review(CLEAN)]);
    let refused = resume(&f, &plan, &finished).await;
    assert_eq!(refused.outcome.as_deref(), Some("requeued"), "{refused:?}");
    let pool = support::open_pool(&f.db).await;
    // Every link spent (four attempts, the ceiling), and the wait is over.
    sqlx::query("UPDATE jobs SET tokens_new = 1000, finished_at = finished_at - ?1")
        .bind(hunter::scheduler::PUBLISH_RETRY_MS)
        .execute(&pool)
        .await
        .unwrap();
    let plan = pending_resume(&f).await;
    assert_eq!(Some(plan.predecessor_id()), refused.job_id);

    // Retries that find the forge unreachable count nothing, so only the
    // spare's own bound ends them: kept, and continued, until the chain
    // holds six attempts kept to publish (the refusal and five offline),
    // as many as the refusals that hold the work.
    let host = "github.com";
    let mut plan = plan;
    for kept in 2..=6 {
        f.cfg.network_gate = true;
        let offline = resume(
            &f,
            &plan,
            &reviewed_worker(vec![Act::Continue]).offline(&[host]),
        )
        .await;
        assert_eq!(offline.unreachable.as_deref(), Some(host), "{offline:?}");
        f.cfg.network_gate = false;
        sqlx::query("UPDATE jobs SET tokens_new = 1000")
            .execute(&pool)
            .await
            .unwrap();
        let picked = hunter::scheduler::pick_next(&support::scope(&f.store), &f.cfg, None)
            .await
            .unwrap();
        match picked {
            Some(hunter::scheduler::Candidate::Resume { plan: next, .. }) if kept < 6 => {
                assert_eq!(Some(next.predecessor_id()), offline.job_id);
                plan = *next;
            }
            Some(hunter::scheduler::Candidate::Finding { .. }) if kept == 6 => {}
            other => panic!("{kept} kept: {other:?}"),
        }
    }
}

/// A kept fix whose retries keep finding the forge unreachable (a flapping
/// network) counts nothing in its streak, and its retries run no worker,
/// so they never add up to the resume ceiling: once the chain holds
/// `MAX_PUBLISH_REFUSALS` attempts kept to publish, it is given up
/// outright instead of being retried forever.
#[tokio::test]
async fn a_fix_kept_offline_is_given_up_when_its_spare_ends() {
    let _bins = support::FakeBins::acquire("fix-offline-spare");
    let mut f = fixture("fix-offline-spare").await;
    review_on(&mut f, 3);
    let nowhere = f.cfg.work_root.join("refusing.git");
    route_push(&f, Some(&nowhere.to_string_lossy()));
    let refused = fix(&f, &reviewed_worker(vec![Act::Fix, Act::Review(CLEAN)])).await;
    assert_eq!(refused.outcome.as_deref(), Some("requeued"), "{refused:?}");
    let pool = support::open_pool(&f.db).await;
    sqlx::query("UPDATE jobs SET finished_at = finished_at - ?1")
        .bind(hunter::scheduler::PUBLISH_RETRY_MS)
        .execute(&pool)
        .await
        .unwrap();
    let mut plan = pending_resume(&f).await;
    let host = "github.com";
    for kept in 2..=6 {
        f.cfg.network_gate = true;
        let offline = resume(&f, &plan, &reviewed_worker(vec![]).offline(&[host])).await;
        assert_eq!(offline.unreachable.as_deref(), Some(host), "{offline:?}");
        f.cfg.network_gate = false;
        let picked = hunter::scheduler::pick_next(&support::scope(&f.store), &f.cfg, None)
            .await
            .unwrap();
        match picked {
            Some(hunter::scheduler::Candidate::Resume { plan: next, .. }) if kept < 6 => {
                plan = *next;
            }
            Some(hunter::scheduler::Candidate::Finding { .. }) if kept == 6 => {}
            other => panic!("{kept} kept: {other:?}"),
        }
    }
    assert_eq!(checkpoint(&f).await, None, "the chain is given up");
}

/// A given-up chain kept to publish that completes the streak holds the
/// fix with its step record: giving the chain up dropped the checkpoint
/// and its step, and the hold puts both back, so the `continue` resumes at
/// the publish: the fixer is told why it was held, and the reviewed tree
/// ships with no review again.
#[tokio::test]
async fn a_fix_held_by_the_streak_after_a_give_up_continues_at_its_step() {
    let bins = support::FakeBins::acquire("fix-offline-spare-held");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let mut f = fixture("fix-offline-spare-held").await;
    review_on(&mut f, 3);
    let nowhere = f.cfg.work_root.join("refusing.git");
    route_push(&f, Some(&nowhere.to_string_lossy()));
    let refused = fix(&f, &reviewed_worker(vec![Act::Fix, Act::Review(CLEAN)])).await;
    assert_eq!(refused.outcome.as_deref(), Some("requeued"), "{refused:?}");
    let pool = support::open_pool(&f.db).await;
    sqlx::query("UPDATE jobs SET finished_at = finished_at - ?1")
        .bind(hunter::scheduler::PUBLISH_RETRY_MS)
        .execute(&pool)
        .await
        .unwrap();
    let mut plan = pending_resume(&f).await;
    let host = "github.com";
    for kept in 2..=6 {
        f.cfg.network_gate = true;
        let offline = resume(&f, &plan, &reviewed_worker(vec![]).offline(&[host])).await;
        assert_eq!(offline.unreachable.as_deref(), Some(host), "{offline:?}");
        f.cfg.network_gate = false;
        if kept == 6 {
            // Two chains given up already: this one is the third.
            sqlx::query(
                "UPDATE finding_work SET streak = 2, last_failure = 'resume chain gave up' \
                 WHERE finding_id = ?1 AND kind = 'fix'",
            )
            .bind(f.fid)
            .execute(&pool)
            .await
            .unwrap();
        }
        let picked = hunter::scheduler::pick_next(&support::scope(&f.store), &f.cfg, None)
            .await
            .unwrap();
        match picked {
            Some(hunter::scheduler::Candidate::Resume { plan: next, .. }) if kept < 6 => {
                plan = *next;
            }
            // Held: the fix tier has nothing of it to pick, the hunt goes on.
            Some(hunter::scheduler::Candidate::Repo { .. }) if kept == 6 => {}
            other => panic!("{kept} kept: {other:?}"),
        }
    }
    let step = f.store.fix_step(f.fid).await.unwrap();
    assert!(
        step.as_deref().is_some_and(|s| s.contains("publish")),
        "{step:?}"
    );
    assert!(checkpoint(&f).await.is_some(), "the hold keeps the chain");
    let key = format!("url.{}.insteadOf", nowhere.display());
    git(&f.repo_dir, &["config", "--unset-all", &key]);
    route_push(&f, None);
    support::release(
        &f.store,
        f.fid,
        FindingJobKind::Fix,
        ReleaseAction::Continue,
    )
    .await;
    let plan = pending_resume(&f).await;
    assert!(plan.publish_only(), "continued at its publish");
    let continued = reviewed_worker(vec![Act::Continue]);

    let summary = resume(&f, &plan, &continued).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    assert_eq!(continued.runs().len(), 1, "the fixer told why, no review");
}

/// The spare counts attempts kept to publish since the operator's last
/// release, as the ceiling and the streak do: a refused fix the operator
/// continued is still continued at the ceiling after four more refusals,
/// where counting the chain's whole life (two before the release, four
/// after) would end the spare and redo the finished work cold.
#[tokio::test]
async fn a_continued_refused_fix_gets_the_spare_again() {
    let _bins = support::FakeBins::acquire("fix-refused-continued");
    let mut f = fixture("fix-refused-continued").await;
    review_on(&mut f, 3);
    let nowhere = f.cfg.work_root.join("refusing.git");
    route_push(&f, Some(&nowhere.to_string_lossy()));
    let pool = support::open_pool(&f.db).await;
    // Every link spent, and every wait over.
    let age = async || {
        sqlx::query("UPDATE jobs SET tokens_new = 1000, finished_at = finished_at - ?1")
            .bind(24 * 60 * 60_000_i64)
            .execute(&pool)
            .await
            .unwrap();
    };
    let first = fix(&f, &reviewed_worker(vec![Act::Fix, Act::Review(CLEAN)])).await;
    assert_eq!(first.outcome.as_deref(), Some("requeued"), "{first:?}");
    age().await;
    let plan = pending_resume(&f).await;
    let mut last = resume(&f, &plan, &reviewed_worker(vec![Act::Continue])).await;
    assert_eq!(last.outcome.as_deref(), Some("requeued"), "{last:?}");
    let scope = support::scope(&f.store);
    assert!(
        scope
            .store()
            .hold_work(
                f.fid,
                FindingJobKind::Fix,
                HoldReason::Stuck,
                "publish refused",
                last.job_id
            )
            .await
            .unwrap()
    );
    support::release(
        &f.store,
        f.fid,
        FindingJobKind::Fix,
        ReleaseAction::Continue,
    )
    .await;

    for _ in 0..4 {
        let plan = pending_resume(&f).await;
        assert_eq!(Some(plan.predecessor_id()), last.job_id);
        last = resume(&f, &plan, &reviewed_worker(vec![Act::Continue])).await;
        assert_eq!(last.outcome.as_deref(), Some("requeued"), "{last:?}");
        age().await;
    }

    let plan = pending_resume(&f).await;
    assert_eq!(Some(plan.predecessor_id()), last.job_id, "still spared");
}

/// A once override is not spent by a fix the forge refused: the attempt
/// is kept to publish, and the retry that publishes is the one the
/// override is for. A review round cut off while the forge was unreachable
/// is not marked as kept to publish: its work is not done.
#[tokio::test]
async fn a_refused_fix_keeps_its_once_override() {
    let _bins = support::FakeBins::acquire("fix-refused-once");
    let mut f = fixture("fix-refused-once").await;
    review_on(&mut f, 3);
    let nowhere = f.cfg.work_root.join("refusing.git");
    route_push(&f, Some(&nowhere.to_string_lossy()));
    f.store
        .set_budget_override(f.fid, Some(hunter::domain::BudgetOverride::Once))
        .await
        .unwrap();

    let refused = fix(&f, &reviewed_worker(vec![Act::Fix, Act::Review(CLEAN)])).await;

    assert_eq!(refused.outcome.as_deref(), Some("requeued"), "{refused:?}");
    let after = f.store.get_finding(f.fid).await.unwrap().unwrap();
    assert_eq!(
        after.budget_override,
        Some(hunter::domain::BudgetOverride::Once)
    );
}

/// A refused fix whose review ended without a verdict of its own (a
/// reviewer that wrote no review: the fix ships with a note, and is
/// otherwise reviewed again) still ships on the retry that only publishes,
/// with the same note, and without any worker run: the verdict it shipped
/// is kept with it.
#[tokio::test]
async fn a_refused_fix_after_a_failed_review_ships_on_its_retry() {
    let bins = support::FakeBins::acquire("fix-refused-failed-review");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let mut f = fixture("fix-refused-failed-review").await;
    review_on(&mut f, 3);
    let nowhere = f.cfg.work_root.join("refusing.git");
    route_push(&f, Some(&nowhere.to_string_lossy()));

    let refused = fix(&f, &reviewed_worker(vec![Act::Fix, Act::ReviewSilent])).await;

    assert_eq!(refused.outcome.as_deref(), Some("requeued"), "{refused:?}");
    let key = format!("url.{}.insteadOf", nowhere.display());
    git(&f.repo_dir, &["config", "--unset-all", &key]);
    route_push(&f, None);
    let pool = support::open_pool(&f.db).await;
    sqlx::query("UPDATE jobs SET finished_at = finished_at - ?1")
        .bind(24 * 60 * 60_000_i64)
        .execute(&pool)
        .await
        .unwrap();
    let plan = pending_resume(&f).await;
    let retry = reviewed_worker(vec![]);

    let shipped = resume(&f, &plan, &retry).await;

    assert_eq!(shipped.outcome.as_deref(), Some("pr_open"), "{shipped:?}");
    assert!(retry.runs().is_empty(), "not resumed or reviewed again");
    assert!(
        pr_body(&bins).starts_with("the body\n\n"),
        "{}",
        pr_body(&bins)
    );
}

/// A refused fix whose verdict pinned a commit (a reviewer committed in
/// the tree and kept the index locked, so its commit could not be undone:
/// the commit it was shown ships, not the tree) keeps no verdict, so its
/// retry is reviewed again. No fixer is resumed for it, but the review
/// costs, so the budget gate reserves for it as for any resume. The retry
/// puts the tree back to the reviewed commit first, so neither that review
/// nor the publish sees the reviewer's commit.
#[tokio::test]
async fn a_refused_fix_with_a_pinned_verdict_is_reserved_for_and_reviewed_again() {
    let bins = support::FakeBins::acquire("fix-refused-pinned");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let mut f = fixture("fix-refused-pinned").await;
    review_on(&mut f, 3);
    let nowhere = f.cfg.work_root.join("refusing.git");
    route_push(&f, Some(&nowhere.to_string_lossy()));
    let worker = reviewed_worker(vec![Act::Fix, Act::LockingReview(NOT_BLOCKING)]);
    let refused = fix(&f, &worker).await;
    assert_eq!(refused.outcome.as_deref(), Some("requeued"), "{refused:?}");
    // The operator clears the lock that kept the commit from being undone.
    let tree = worker.runs()[0].tree.clone();
    std::fs::remove_file(index_lock(&tree)).unwrap();
    let key = format!("url.{}.insteadOf", nowhere.display());
    git(&f.repo_dir, &["config", "--unset-all", &key]);
    route_push(&f, None);
    let pool = support::open_pool(&f.db).await;
    sqlx::query("UPDATE jobs SET finished_at = finished_at - ?1")
        .bind(24 * 60 * 60_000_i64)
        .execute(&pool)
        .await
        .unwrap();
    let plan = pending_resume(&f).await;
    assert!(plan.anticipated() > 0, "the review is reserved for");
    let retry = reviewed_worker(vec![Act::Review(CLEAN)]);

    let shipped = resume(&f, &plan, &retry).await;

    assert_eq!(shipped.outcome.as_deref(), Some("pr_open"), "{shipped:?}");
    assert_eq!(retry.runs().len(), 1, "a reviewer, and no fixer");
    assert_eq!(
        shipped_commits(&f),
        ["fix: the real bug"],
        "the reviewer's commit never ships"
    );
}

/// The `continue` of a held refused publish of a pinned commit (a reviewer
/// whose commit could not be undone) reopens the implementation, as for
/// any refused publish: the tree put back to the reviewed commit, the
/// fixer runs first, told only to publish, with the forge's answer, and a
/// review then reads what it leaves.
#[tokio::test]
async fn continuing_a_refused_pinned_publish_runs_the_fixer_first() {
    let bins = support::FakeBins::acquire("fix-refused-pinned-continued");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let mut f = fixture("fix-refused-pinned-continued").await;
    review_on(&mut f, 3);
    let nowhere = f.cfg.work_root.join("refusing.git");
    route_push(&f, Some(&nowhere.to_string_lossy()));
    let worker = reviewed_worker(vec![Act::Fix, Act::LockingReview(CLEAN)]);
    let refused = fix(&f, &worker).await;
    assert_eq!(refused.outcome.as_deref(), Some("requeued"), "{refused:?}");
    let tree = worker.runs()[0].tree.clone();
    std::fs::remove_file(index_lock(&tree)).unwrap();
    let key = format!("url.{}.insteadOf", nowhere.display());
    git(&f.repo_dir, &["config", "--unset-all", &key]);
    route_push(&f, None);
    let plan = released_resume(&f).await;
    let retry = reviewed_worker(vec![Act::Continue, Act::Review(CLEAN)]);

    let shipped = resume(&f, &plan, &retry).await;

    assert_eq!(shipped.outcome.as_deref(), Some("pr_open"), "{shipped:?}");
    let runs = retry.runs();
    assert_eq!(runs.len(), 2, "the fixer, then a review");
    let prompt = &runs[0].prompt;
    assert!(prompt.contains("Otherwise change nothing"), "{prompt}");
    assert!(prompt.contains("push failed: HTTP 500"), "{prompt}");
    assert_eq!(
        shipped_commits(&f),
        ["fix: the real bug"],
        "the reviewer's commit never ships"
    );
}

/// Only a verdict that covers the kept tree spares its retry the review,
/// and so the reservation: once the tree has changed since (a file left
/// in it), the verdict covers nothing, and the retry is reserved for.
#[tokio::test]
async fn a_verdict_for_another_tree_does_not_spare_the_reservation() {
    let _bins = support::FakeBins::acquire("fix-refused-stale-verdict");
    let mut f = fixture("fix-refused-stale-verdict").await;
    review_on(&mut f, 3);
    let nowhere = f.cfg.work_root.join("refusing.git");
    route_push(&f, Some(&nowhere.to_string_lossy()));
    let refused = fix(&f, &reviewed_worker(vec![Act::Fix, Act::Review(CLEAN)])).await;
    assert_eq!(refused.outcome.as_deref(), Some("requeued"), "{refused:?}");
    let pool = support::open_pool(&f.db).await;
    sqlx::query("UPDATE jobs SET finished_at = finished_at - ?1")
        .bind(24 * 60 * 60_000_i64)
        .execute(&pool)
        .await
        .unwrap();
    let plan = pending_resume(&f).await;
    assert_eq!(plan.anticipated(), 0, "its verdict covers the kept tree");
    std::fs::write(plan.workspace().tree.join("NOTES.md"), "left behind\n").unwrap();

    let plan = pending_resume(&f).await;

    assert!(
        plan.anticipated() > 0,
        "a verdict for another tree covers nothing"
    );
}

/// Refused publishes hold the fix only at the sixth in a row, not the
/// third as other failures do: with the waits doubling from ten minutes,
/// a forge incident of a few hours is ridden out without an operator. A
/// refusal kept to publish concludes nothing and keeps a one-shot
/// override; the hold concludes the attempt and spends it.
#[tokio::test]
async fn a_refused_fix_is_held_only_at_the_sixth_refusal() {
    for (before, holds) in [(4, false), (5, true)] {
        let label = format!("fix-refused-{before}");
        let _bins = support::FakeBins::acquire(&label);
        let mut f = fixture(&label).await;
        review_on(&mut f, 3);
        let nowhere = f.cfg.work_root.join("refusing.git");
        route_push(&f, Some(&nowhere.to_string_lossy()));
        for _ in 0..before {
            support::scope(&f.store)
                .store()
                .record_work_failure(f.fid, FindingJobKind::Fix, "publish refused")
                .await
                .unwrap();
        }
        f.store
            .set_budget_override(f.fid, Some(hunter::domain::BudgetOverride::Once))
            .await
            .unwrap();

        let refused = fix(&f, &reviewed_worker(vec![Act::Fix, Act::Review(CLEAN)])).await;

        let outcome = if holds { "held" } else { "requeued" };
        assert_eq!(refused.outcome.as_deref(), Some(outcome), "{refused:?}");
        assert_eq!(held(&f).await.is_some(), holds, "{before} before");
        let after = f.store.get_finding(f.fid).await.unwrap().unwrap();
        let left = (!holds).then_some(hunter::domain::BudgetOverride::Once);
        assert_eq!(after.budget_override, left, "{before} before");
    }
}

/// Shutdown lets the run a cycle is in finish, and the unit's stop
/// timeout covers one run, so the review starts no further run once the
/// daemon is stopping. The job is suspended on the fixer's transcript,
/// nothing ships, and the resume reviews it, without resuming the
/// finished fixer first.
#[tokio::test]
async fn a_stopping_daemon_starts_no_review_run_and_the_resume_reviews() {
    let bins = support::FakeBins::acquire("fix-review-shutdown");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-review-shutdown", 3).await;
    let worker = reviewed_worker(vec![Act::Fix]);
    let (_stop, stopping) = tokio::sync::watch::channel(true);
    let mut jobs = support::jobs(&f.store);
    jobs.stop_on(stopping);
    let finding = f.store.get_finding(f.fid).await.unwrap().unwrap();

    let summary = hunter::scheduler::run_fix(
        &jobs.into_test_scope(),
        f.store.test_lane(),
        &f.cfg,
        Attempt::Cold(&finding),
        &worker,
    )
    .await
    .unwrap();

    assert_eq!(summary.outcome.as_deref(), Some("suspended"), "{summary:?}");
    assert_eq!(
        summary.state,
        Some(hunter::domain::JobState::Suspended),
        "{summary:?}"
    );
    assert_eq!(worker.runs().len(), 1, "no reviewer after the stop");
    assert_eq!(bins.calls_to("gh").len(), 0, "nothing ships");
    let plan = pending_resume(&f).await;
    let resumed = reviewed_worker(vec![Act::Review(CLEAN)]);

    let summary = resume(&f, &plan, &resumed).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    let runs = resumed.runs();
    assert_eq!(runs.len(), 1, "only the review: {runs:?}");
    assert!(runs[0].prompt.starts_with("review"), "{}", runs[0].prompt);
    assert_eq!(pr_body(&bins), "the body");
}

/// The review loop as a whole has no wall-clock limit: each reviewer and
/// each answer gets a whole `fix.maxWallS` of its own, however long the
/// runs before it took, so a slow review is still answered. One run's
/// limit is what bounds how long a stop waits.
#[tokio::test]
async fn every_review_run_gets_the_full_per_run_wall_limit() {
    let bins = support::FakeBins::acquire("fix-review-wall");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let mut f = reviewed_fixture("fix-review-wall", 3).await;
    f.cfg.fix_max_wall_s = 1;
    let next = std::sync::atomic::AtomicUsize::new(0);
    let worker = ScriptedBackend::seeing(move |run| {
        let tree = run.tree.as_path();
        match next.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
            0 => {
                std::fs::write(tree.join("FIX.md"), "fixed\n").unwrap();
                git(tree, &["add", "FIX.md"]);
                git(tree, &["commit", "-m", "fix: the real bug"]);
                std::fs::write(tree.join("PR-DESCRIPTION.md"), "the body").unwrap();
                support::done_with_transcript(tree)
            }
            // A review that outlasts the whole per-run limit.
            1 => {
                std::thread::sleep(std::time::Duration::from_millis(1100));
                std::fs::write(out_path(&run.prompt), BLOCKING).unwrap();
                support::done()
            }
            2 => {
                std::fs::write(tree.join("ANSWER.md"), "answered\n").unwrap();
                git(tree, &["add", "ANSWER.md"]);
                git(tree, &["commit", "-m", "fix: the sibling parser too"]);
                let mut result = support::done();
                result.session_file = run
                    .resume_from
                    .as_ref()
                    .map(|p| p.to_string_lossy().into_owned());
                result
            }
            _ => {
                std::fs::write(out_path(&run.prompt), CLEAN).unwrap();
                judge_earlier(&run.prompt, Some("addressed"));
                support::done()
            }
        }
    });

    let summary = fix(&f, &worker).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    let runs = worker.runs();
    assert_eq!(runs.len(), 4, "fix, slow review, answer, review");
    let walls: Vec<_> = runs.iter().map(|r| r.max_wall_s).collect();
    assert_eq!(walls, [1, 1, 1, 1], "each run gets the whole per-run limit");
    assert_eq!(shipped_subject(&f), "fix: the sibling parser too");
}

/// A reviewer that changed the tree (a commit of its own, an edit to a
/// tracked file, a test artifact left behind) has its changes undone: the
/// fix branch is checked out again at the commit it was shown and the
/// artifact removed. Blocking issues it had verified and written still
/// stand, as a killed reviewer's do: answered while there are rounds left,
/// else holding the fix with the tree back where the reviewer found it.
/// Its commit never ships.
#[tokio::test]
async fn a_reviewer_that_changed_the_tree_is_undone_and_its_issues_stand() {
    let bins = support::FakeBins::acquire("fix-review-tampered");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-review-tampered", 3).await;
    let worker = reviewed_worker(vec![
        Act::Fix,
        Act::TamperingReview(BLOCKING),
        Act::Answer,
        Act::Review(CLEAN),
    ]);

    let summary = fix(&f, &worker).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    let runs = worker.runs();
    assert_eq!(runs.len(), 4, "fix, tampering review, answer, review");
    assert!(
        runs[2].prompt.contains("the sibling parser still breaks"),
        "{}",
        runs[2].prompt
    );
    assert!(!runs[0].tree.join("artifact.log").exists());
    assert!(!runs[0].tree.join("REVIEWER.md").exists());
    let origin = git(&f.repo_dir, &["remote", "get-url", "origin"]);
    let shipped = git(
        std::path::Path::new(origin.trim()),
        &["log", "--format=%s", BRANCH],
    );
    assert!(shipped.contains("fix: the sibling parser too"), "{shipped}");
    assert!(!shipped.contains("a commit of the reviewer's"), "{shipped}");
    drop(bins);

    let bins = support::FakeBins::acquire("fix-review-tampered-last");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-review-tampered-last", 1).await;
    let worker = reviewed_worker(vec![Act::Fix, Act::TamperingReview(NOT_BLOCKING)]);

    let summary = fix(&f, &worker).await;

    assert_eq!(summary.outcome.as_deref(), Some("held"), "{summary:?}");
    assert_eq!(bins.calls_to("gh").len(), 0, "no PR");
    let hold = held(&f).await.expect("held");
    assert!(
        hold.detail.contains("the test misses the empty input"),
        "{}",
        hold.detail
    );
    let tree = &worker.runs()[0].tree;
    assert_eq!(
        git(tree, &["status", "--porcelain", "--ignored"]),
        "?? PR-DESCRIPTION.md\n",
        "nothing of the reviewer's is left"
    );
    assert_eq!(
        std::fs::read_to_string(tree.join("FIX.md")).unwrap(),
        "fix: the real bug\n"
    );
    assert_eq!(
        git(tree, &["log", "-1", "--format=%s"]).trim(),
        "fix: the real bug"
    );
}

/// A reviewer that changed the tree, of a fix with no transcript to answer
/// its issues and no grant left: its changes are undone and its issues
/// ship unresolved, the PR body saying that reviewer changed the tree.
#[tokio::test]
async fn an_undone_reviewers_unanswered_issues_ship_saying_so() {
    let bins = support::FakeBins::acquire("fix-review-tampered-spent");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-review-tampered-spent", 3).await;
    let worker = reviewed_worker(vec![
        Act::FixUntranscribed,
        Act::TamperingSpent(NOT_BLOCKING),
    ])
    .granting(Some(100_000));

    let summary = fix(&f, &worker).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    assert_eq!(shipped_subject(&f), "fix: the real bug");
    let body = pr_body(&bins);
    assert!(body.contains("## Unresolved review issues"), "{body}");
    assert!(
        body.contains("reviewer of round 1 changed the worktree"),
        "{body}"
    );
    assert!(body.contains("its changes were undone"), "{body}");
}

/// A reviewer whose changes had to be undone judged a tree that does not
/// ship: its verdicts settle nothing. The earlier issue it judged
/// addressed stays open and goes back to the fixer with its own new issue,
/// and the PR body never counts it addressed.
#[tokio::test]
async fn an_undone_reviewers_verdicts_settle_nothing() {
    let bins = support::FakeBins::acquire("fix-review-tampered-judge");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-review-tampered-judge", 3).await;
    let worker = reviewed_worker(vec![
        Act::Fix,
        Act::Review(BLOCKING),
        Act::Rebut,
        Act::TamperingJudge(NOT_BLOCKING),
        Act::Rebut,
        Act::ReviewJudging(CLEAN, Some("rebuttal-accepted")),
    ]);

    let summary = fix(&f, &worker).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    let runs = worker.runs();
    let sent: Vec<String> = shown(&runs[4].prompt, "answer into ")
        .into_iter()
        .map(|(_, s)| s)
        .collect();
    assert_eq!(
        sent,
        [
            "the sibling parser still breaks",
            "a minor edge case",
            "the test misses the empty input"
        ],
        "the earlier issues go back with the new one"
    );
    let review = fix_review(&f, summary.job_id).await;
    let rebutted = Some(hunter::store::IssueVerdict::RebuttalAccepted);
    let settled: Vec<_> = review
        .issues
        .iter()
        .map(hunter::store::ChainIssue::settled)
        .collect();
    assert_eq!(
        settled,
        [rebutted, rebutted, rebutted],
        "settled by round 3 only"
    );
    let body = pr_body(&bins);
    assert!(!body.contains("Addressed:"), "{body}");
}

/// A reviewer that leaves the tree detached at the very commit it was
/// shown has changed the tree all the same: the branch is checked out
/// again, the round fails, and the fix still ships to its branch.
#[tokio::test]
async fn a_reviewer_that_detaches_head_fails_its_round_and_the_fix_still_ships() {
    let bins = support::FakeBins::acquire("fix-review-detached");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-review-detached", 3).await;
    let worker = reviewed_worker(vec![Act::Fix, Act::DetachingReview(CLEAN)]);

    let summary = fix(&f, &worker).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    assert_eq!(shipped_subject(&f), "fix: the real bug");
    let body = pr_body(&bins);
    assert!(
        body.contains("Review round 1 failed: the reviewer changed the worktree"),
        "{body}"
    );
}

/// The fixer answers a reviewer that detached `HEAD` on the fix branch,
/// checked out again: its answer is a commit of the branch.
#[tokio::test]
async fn a_reviewer_that_detaches_head_has_the_fixer_answer_on_the_branch() {
    let f = reviewed_fixture("fix-review-detached-answer", 3).await;
    let worker = reviewed_worker(vec![
        Act::Fix,
        Act::DetachingReview(BLOCKING),
        Act::AnswerSuspended,
    ]);

    let summary = fix(&f, &worker).await;

    assert_eq!(
        summary.state,
        Some(hunter::domain::JobState::Suspended),
        "{summary:?}"
    );
    let tree = &worker.runs()[0].tree;
    assert_eq!(
        Some(git(tree, &["branch", "--show-current"]).trim()),
        summary.branch.as_deref()
    );
    assert_eq!(
        git(tree, &["log", "-1", "--format=%s"]).trim(),
        "fix: half of the answer"
    );
}

/// Every issue goes back to the fixer, blocking or not, and a round is
/// clean only when the reviewer raises none: a review whose issues are all
/// non-blocking is answered and reviewed again before the fix ships.
#[tokio::test]
async fn a_review_with_only_non_blocking_issues_is_answered_before_shipping() {
    let bins = support::FakeBins::acquire("fix-review-minor");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-review-minor", 7).await;
    let worker = reviewed_worker(vec![
        Act::Fix,
        Act::Review(NOT_BLOCKING),
        Act::Answer,
        Act::Review(CLEAN),
    ]);

    let summary = fix(&f, &worker).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    let runs = worker.runs();
    assert_eq!(runs.len(), 4, "fix, review, answer, review");
    assert!(
        runs[2].prompt.contains("the test misses the empty input"),
        "{}",
        runs[2].prompt
    );
    assert_eq!(shipped_subject(&f), "fix: the sibling parser too");
    assert_eq!(
        pr_body(&bins),
        "the body\n\n## Review\n\nAn automated reviewer read this change in 2 rounds before \
         its PR was opened, and raised 1 issue: 1 addressed, 0 rebutted, 0 unresolved.\n\n- \
         Addressed: **the test misses the empty input**\n"
    );
}

/// By default the review runs up to seven rounds: a reviewer that keeps
/// finding issues is answered six times, and the seventh round's issues
/// hold the fix for the operator.
#[tokio::test]
async fn by_default_a_fix_is_reviewed_up_to_seven_rounds() {
    let bins = support::FakeBins::acquire("fix-review-seven");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let mut f = fixture("fix-review-seven").await;
    let rounds = Config::load(&f.cfg.root).unwrap().review_max_rounds;
    review_on(&mut f, rounds);
    route_push(&f, None);
    let mut acts = vec![Act::Fix];
    for _ in 0..6 {
        acts.extend([Act::Review(NOT_BLOCKING), Act::Answer]);
    }
    acts.push(Act::Review(NOT_BLOCKING));
    let worker = reviewed_worker(acts);

    let summary = fix(&f, &worker).await;

    assert_eq!(summary.outcome.as_deref(), Some("held"), "{summary:?}");
    let runs = worker.runs();
    assert_eq!(runs.len(), 14, "the fix, then 7 reviews and 6 answers");
    assert_eq!(
        runs[13].session,
        review_dir(&runs[0].session, summary.job_id, 7)
    );
    assert_eq!(bins.calls_to("gh").len(), 0, "no PR");
    let hold = held(&f).await.expect("held");
    assert!(
        hold.detail
            .contains("round 7 (the last of this pass's 7 rounds)"),
        "{}",
        hold.detail
    );
}

/// A follow-up is a real defect outside the change's scope: reported to
/// the human, never answered. A round whose only issues are follow-ups is
/// clean, and they ship in a PR body section of their own.
#[tokio::test]
async fn a_round_with_only_follow_ups_is_clean_and_ships_them_in_the_pr_body() {
    let bins = support::FakeBins::acquire("fix-review-follow-up");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-review-follow-up", 7).await;
    let worker = reviewed_worker(vec![Act::Fix, Act::Review(FOLLOW_UP_ONLY)]);

    let summary = fix(&f, &worker).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    assert_eq!(worker.runs().len(), 2, "no answer to a follow-up");
    let body = pr_body(&bins);
    assert!(
        body.starts_with("the body\n\n## Follow-ups from review\n"),
        "{body}"
    );
    assert!(
        body.contains("- **the other feeds parse dates the same broken way** (`src/feed.rs:12`)"),
        "{body}"
    );
    assert!(!body.contains("Unresolved review issues"), "{body}");
}

/// Only the issues in scope go back to the fixer. Follow-ups are kept
/// across rounds, one per summary in its latest wording, and all of them
/// ship in the final PR body.
#[tokio::test]
async fn follow_ups_skip_the_fixer_and_every_rounds_reach_the_pr_body() {
    let bins = support::FakeBins::acquire("fix-review-follow-ups");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-review-follow-ups", 7).await;
    let worker = reviewed_worker(vec![
        Act::Fix,
        Act::Review(ANSWER_AND_FOLLOW_UP),
        Act::Answer,
        Act::Review(MORE_FOLLOW_UPS),
    ]);

    let summary = fix(&f, &worker).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    let runs = worker.runs();
    assert_eq!(runs.len(), 4, "fix, review, answer, review");
    let answer = &runs[2].prompt;
    assert!(
        answer.contains("the sibling parser still breaks"),
        "{answer}"
    );
    assert!(!answer.contains("the other feeds"), "{answer}");
    let body = pr_body(&bins);
    assert!(body.contains("## Follow-ups from review"), "{body}");
    assert_eq!(
        body.matches("the other feeds parse dates the same broken way")
            .count(),
        1,
        "{body}"
    );
    assert!(body.contains("latest wording"), "{body}");
    assert!(!body.contains("first wording"), "{body}");
    assert!(
        body.contains("the cache never expires stale entries"),
        "{body}"
    );
    let events = f.store.recent_events(30).await.unwrap();
    let said = |text: &str| {
        events
            .iter()
            .any(|e| e.kind == "review" && e.message.ends_with(text))
    };
    assert!(
        said("review round 1: 1 issue (1 blocking), 1 follow-up; back to the fixer"),
        "{events:?}"
    );
    assert!(
        said("review round 2: no issues to answer, 2 follow-ups; shipping"),
        "{events:?}"
    );
}

/// A reviewer that commits the fixer's untracked description along with
/// everything else has it removed again by the checkout that undoes its
/// commit; the description is written back after that checkout, so the
/// finished fix still ships with the fixer's text.
#[tokio::test]
async fn a_reviewer_that_commits_the_description_is_undone_and_the_fix_ships() {
    let bins = support::FakeBins::acquire("fix-review-swept");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-review-swept", 3).await;
    let worker = reviewed_worker(vec![Act::Fix, Act::SweepingReview]);

    let summary = fix(&f, &worker).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    assert_eq!(shipped_subject(&f), "fix: the real bug");
    let body = pr_body(&bins);
    assert!(body.starts_with("the body\n\n"), "{body}");
    assert!(
        body.contains("Review round 1 failed: the reviewer changed the worktree"),
        "{body}"
    );
}

/// When the tree's state cannot be read before a review (here `git
/// status` fails on an unreadable index), nothing can be held against
/// it: the round fails without a reviewer and nothing in the tree is
/// removed. Nor can the reviewed tree be recorded to ship on: the attempt
/// ends as git's failure to answer, kept at its round, and once git
/// answers again its retry has the round and ships.
#[tokio::test]
async fn an_unreadable_tree_state_fails_the_round_without_touching_the_tree() {
    use std::os::unix::fs::PermissionsExt;
    let bins = support::FakeBins::acquire("fix-review-unreadable");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-review-unreadable", 3).await;
    let index = |tree: &std::path::Path| {
        let path = git(
            tree,
            &["rev-parse", "--path-format=absolute", "--git-path", "index"],
        );
        std::path::PathBuf::from(path.trim())
    };
    let next = std::sync::atomic::AtomicUsize::new(0);
    let worker = ScriptedBackend::seeing(move |run| {
        let tree = run.tree.as_path();
        if next.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
            std::fs::write(tree.join("FIX.md"), "fixed\n").unwrap();
            git(tree, &["add", "FIX.md"]);
            git(tree, &["commit", "-m", "fix: the real bug"]);
            std::fs::write(tree.join("PR-DESCRIPTION.md"), "the body").unwrap();
            let index = index(tree);
            std::fs::set_permissions(&index, std::fs::Permissions::from_mode(0o000)).unwrap();
            return support::done_with_transcript(tree);
        }
        // A failure that has passed by the time the reviewer is done.
        let index = index(tree);
        std::fs::set_permissions(&index, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::write(out_path(&run.prompt), CLEAN).unwrap();
        support::done()
    });

    let kept = fix(&f, &worker).await;

    assert!(
        kept.failure
            .as_deref()
            .is_some_and(|f| f.starts_with("git could not answer: the status could not be read")),
        "{kept:?}"
    );
    assert_eq!(checkpoint(&f).await, kept.job_id, "kept at its round");
    assert_eq!(
        worker.runs().len(),
        1,
        "no reviewer without a state to hold it to"
    );
    let tree = worker.runs()[0].tree.clone();
    assert!(
        tree.join("PR-DESCRIPTION.md").exists(),
        "the tree untouched"
    );
    assert!(!bins.called_with("gh", "create"), "nothing is pushed");
    std::fs::set_permissions(index(&tree), std::fs::Permissions::from_mode(0o644)).unwrap();
    let plan = pending_resume(&f).await;
    let shipped = resume(&f, &plan, &worker).await;
    assert_eq!(shipped.outcome.as_deref(), Some("pr_open"), "{shipped:?}");
    assert_eq!(worker.runs().len(), 2, "the round's reviewer ran");
    assert_eq!(pr_body(&bins), "the body");
}

/// A stop the daemon chose costs the work no resume attempt: a fix stopped
/// between its review runs by one restart after another is still resumed,
/// past `MAX_RESUME_ATTEMPTS`, and ships once a review runs clean.
#[tokio::test]
async fn shutdown_stops_cost_the_fix_no_resume_attempt() {
    let bins = support::FakeBins::acquire("fix-review-restarts");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-review-restarts", 3).await;
    let stopping = |f: &Fixture| {
        let (stop, latch) = tokio::sync::watch::channel(true);
        std::mem::forget(stop);
        let mut jobs = support::jobs(&f.store);
        jobs.stop_on(latch);
        jobs.into_test_scope()
    };
    let finding = f.store.get_finding(f.fid).await.unwrap().unwrap();
    let summary = hunter::scheduler::run_fix(
        &stopping(&f),
        f.store.test_lane(),
        &f.cfg,
        Attempt::Cold(&finding),
        &reviewed_worker(vec![Act::Fix]),
    )
    .await
    .unwrap();
    assert_eq!(summary.outcome.as_deref(), Some("suspended"), "{summary:?}");
    for restart in 1..=5 {
        let plan = pending_resume(&f).await;
        let summary = hunter::scheduler::run_fix(
            &stopping(&f),
            f.store.test_lane(),
            &f.cfg,
            Attempt::Resume(&Resumed::load(&f.store, &plan).await.unwrap()),
            &reviewed_worker(Vec::new()),
        )
        .await
        .unwrap();
        assert_eq!(summary.outcome.as_deref(), Some("suspended"), "{restart}");
    }
    let plan = pending_resume(&f).await;

    let summary = resume(&f, &plan, &reviewed_worker(vec![Act::Review(CLEAN)])).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    assert_eq!(pr_body(&bins), "the body");
}

/// Run the fixture's fix cold with `worker`, which sets the stop latch
/// itself ([`reviewed_worker_stopping`]).
async fn fix_until_stopped(
    f: &Fixture,
    acts: Vec<Act>,
    stop: usize,
) -> (hunter::scheduler::CycleSummary, ScriptedBackend) {
    let (latch, stopping) = tokio::sync::watch::channel(false);
    let worker = reviewed_worker_stopping(acts, (stop, latch));
    let mut jobs = support::jobs(&f.store);
    jobs.stop_on(stopping);
    let finding = f.store.get_finding(f.fid).await.unwrap().unwrap();
    let summary = hunter::scheduler::run_fix(
        &jobs.into_test_scope(),
        f.store.test_lane(),
        &f.cfg,
        Attempt::Cold(&finding),
        &worker,
    )
    .await
    .unwrap();
    (summary, worker)
}

/// A shutdown that arrives while a reviewer runs stops the job before the
/// fixer is sent its issues, and keeps them: the resume answers them
/// first, without another review of that round.
#[tokio::test]
async fn a_stop_before_the_answer_keeps_the_rounds_issues_for_the_resume() {
    let bins = support::FakeBins::acquire("fix-review-stop-owed");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-review-stop-owed", 3).await;

    let (summary, worker) = fix_until_stopped(&f, vec![Act::Fix, Act::Review(BLOCKING)], 1).await;

    assert_eq!(summary.outcome.as_deref(), Some("suspended"), "{summary:?}");
    assert_eq!(worker.runs().len(), 2, "no answer after the stop");
    let plan = pending_resume(&f).await;
    let resumed = reviewed_worker(vec![Act::Answer, Act::Review(CLEAN)]);

    let summary = resume(&f, &plan, &resumed).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    let runs = resumed.runs();
    assert_eq!(runs.len(), 2, "the answer, then the next round");
    assert!(
        runs[0].prompt.starts_with("answer") && runs[0].prompt.contains("the sibling parser"),
        "{}",
        runs[0].prompt
    );
    assert_eq!(
        runs[1].session,
        review_dir(&worker.runs()[0].session, summary.job_id, 2),
        "the review goes on with round 2"
    );
    let owed = format!(
        "#{} review round 1: 2 issues (1 blocking) owed since the job was suspended; back to \
         the fixer",
        f.fid
    );
    let events = f.store.recent_events(30).await.unwrap();
    assert!(events.iter().any(|e| e.message == owed), "{events:?}");
}

/// A job stopped before its answer to round 1, whose review cannot be
/// read when it resumes, cannot name the issues it owes, and one failed
/// read must not drop them: the attempt fails kept at `answer 1`, running
/// nothing. The retry answers round 1's issues, and the review goes on
/// with round 2.
#[tokio::test]
async fn a_resumed_answer_whose_review_cannot_be_read_is_answered_by_the_retry() {
    let bins = support::FakeBins::acquire("fix-review-answer-unread");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-review-answer-unread", 2).await;
    let (first, worker) = fix_until_stopped(&f, vec![Act::Fix, Act::Review(BLOCKING)], 1).await;
    assert_eq!(first.outcome.as_deref(), Some("suspended"), "{first:?}");
    let pool = support::open_pool(&f.db).await;
    sqlx::raw_sql("ALTER TABLE review_verdicts RENAME TO review_verdicts_away")
        .execute(&pool)
        .await
        .unwrap();
    let plan = pending_resume(&f).await;
    let unread = reviewed_worker(Vec::new());

    let second = resume(&f, &plan, &unread).await;

    assert_eq!(second.outcome.as_deref(), Some("requeued"), "{second:?}");
    assert!(unread.runs().is_empty(), "nothing runs");
    assert_eq!(step_record(&pool, &f).await["step"], "answer 1");
    sqlx::raw_sql("ALTER TABLE review_verdicts_away RENAME TO review_verdicts")
        .execute(&pool)
        .await
        .unwrap();
    let plan = pending_resume(&f).await;
    let resumed = reviewed_worker(vec![Act::Answer, Act::Review(CLEAN)]);

    let summary = resume(&f, &plan, &resumed).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    let runs = resumed.runs();
    assert_eq!(runs.len(), 2, "the answer, then the next round");
    assert!(
        runs[0].prompt.starts_with("answer") && runs[0].prompt.contains("the sibling parser"),
        "{}",
        runs[0].prompt
    );
    assert_eq!(
        runs[1].session,
        review_dir(&worker.runs()[0].session, summary.job_id, 2),
        "the review goes on with round 2"
    );
}

/// A job reaches its answer only on open issues, and only a review round
/// settles one: a record that has none open when the answer resumes has
/// gone wrong, and the attempt fails kept at `answer 1` instead of
/// reviewing on without the issues it owed.
#[tokio::test]
async fn a_resumed_answer_with_none_open_runs_nothing() {
    let bins = support::FakeBins::acquire("fix-review-answer-none-open");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-review-answer-none-open", 2).await;
    let (first, _worker) = fix_until_stopped(&f, vec![Act::Fix, Act::Review(BLOCKING)], 1).await;
    assert_eq!(first.outcome.as_deref(), Some("suspended"), "{first:?}");
    let pool = support::open_pool(&f.db).await;
    sqlx::raw_sql("UPDATE review_issues SET kind = 'follow-up'")
        .execute(&pool)
        .await
        .unwrap();
    let plan = pending_resume(&f).await;
    let unread = reviewed_worker(vec![Act::Answer, Act::Review(CLEAN)]);

    let second = resume(&f, &plan, &unread).await;

    assert_eq!(second.outcome.as_deref(), Some("requeued"), "{second:?}");
    assert!(unread.runs().is_empty(), "nothing runs");
    let failure = second.failure.unwrap_or_default();
    assert!(failure.contains("the review has none open"), "{failure}");
    assert_eq!(step_record(&pool, &f).await["step"], "answer 1");
    assert!(bins.calls_to("gh").is_empty(), "no PR");
}

/// A shutdown that arrives while the last reviewer runs stops the job
/// before its curation instead of shipping it uncurated; the resume
/// curates and ships without another review.
#[tokio::test]
async fn a_stop_before_the_curation_suspends_and_the_resume_curates() {
    let bins = support::FakeBins::acquire("fix-review-stop-curate");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let mut f = reviewed_fixture("fix-review-stop-curate", 7).await;
    f.cfg.review_curate = true;
    let acts = vec![
        Act::Fix,
        Act::Review(BLOCKING),
        Act::Answer,
        Act::Review(CLEAN),
    ];

    let (summary, worker) = fix_until_stopped(&f, acts, 3).await;

    assert_eq!(summary.outcome.as_deref(), Some("suspended"), "{summary:?}");
    assert_eq!(worker.runs().len(), 4, "no curation after the stop");
    assert!(bins.calls_to("gh").is_empty(), "nothing ships uncurated");
    let plan = pending_resume(&f).await;
    let resumed = reviewed_worker(vec![Act::Curate(Curation::Squash)]);

    let summary = resume(&f, &plan, &resumed).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    assert_eq!(resumed.runs().len(), 1, "only the curation");
    assert_eq!(shipped_commits(&f), ["fix: the real bug, curated"]);
}

/// An attempt that moved the fix on to another step costs the chain no
/// resume attempt, however it stopped: a fix whose fixer was already cut
/// off at its cap three times, and whose fourth attempt finished it and
/// had it reviewed, its grant then spent before the curation, is resumed
/// and ships, where a counted fourth attempt would give the chain up and
/// throw the reviewed fix away.
#[tokio::test]
async fn an_attempt_that_moved_a_step_on_costs_the_chain_no_resume_attempt() {
    let bins = support::FakeBins::acquire("fix-review-grant-uncounted");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let mut f = reviewed_fixture("fix-review-grant-uncounted", 7).await;
    f.cfg.review_curate = true;
    let summary = fix(&f, &reviewed_worker(vec![Act::FixThen(Ending::Capped)])).await;
    assert_eq!(summary.outcome.as_deref(), Some("suspended"), "{summary:?}");
    for attempt in 2..=3 {
        let plan = pending_resume(&f).await;
        let capped = reviewed_worker(vec![Act::ContinueThen(Ending::Capped)]);
        let summary = resume(&f, &plan, &capped).await;
        assert_eq!(summary.outcome.as_deref(), Some("suspended"), "{attempt}");
    }
    let plan = pending_resume(&f).await;
    let reviewed = reviewed_worker(vec![
        Act::Continue,
        Act::Review(BLOCKING),
        Act::Answer,
        Act::Review(CLEAN),
    ])
    .granting(Some(4_000));
    let summary = resume(&f, &plan, &reviewed).await;
    assert_eq!(summary.outcome.as_deref(), Some("suspended"), "{summary:?}");
    assert_eq!(reviewed.runs().len(), 4, "suspended before the curation");

    let plan = pending_resume(&f).await;
    let curating = reviewed_worker(vec![Act::Curate(Curation::Squash)]);
    let summary = resume(&f, &plan, &curating).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    assert_eq!(shipped_commits(&f), ["fix: the real bug, curated"]);
}

/// A review that keeps running out of grant is bounded all the same: each
/// attempt ends where the one it continued did, at the review's round, so
/// it counts toward the give-up ceiling's attempts, and the chain, past its
/// implementation, is held for the operator with its work kept, instead of
/// being resumed for ever, a full grant each, or given up and fixed again.
#[tokio::test]
async fn a_review_that_keeps_running_out_of_grant_is_held_with_its_work() {
    let bins = support::FakeBins::acquire("fix-review-grant-endless");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-review-grant-endless", 3).await;
    let first = reviewed_worker(vec![Act::Fix, Act::ReviewKilled(CLEAN)]).granting(Some(10_000));
    let summary = fix(&f, &first).await;
    assert_eq!(summary.outcome.as_deref(), Some("suspended"), "{summary:?}");

    let mut resumes = 0;
    while held(&f).await.is_none() {
        assert!(
            resumes < 20,
            "still resumed after {resumes} cut-off reviews"
        );
        let picked = hunter::scheduler::pick_next(&support::scope(&f.store), &f.cfg, None)
            .await
            .unwrap();
        let Some(hunter::scheduler::Candidate::Resume { plan, .. }) = picked else {
            break;
        };
        let capped = reviewed_worker(vec![Act::ReviewKilled(CLEAN)]).granting(Some(10_000));
        let summary = resume(&f, &plan, &capped).await;
        assert_eq!(summary.outcome.as_deref(), Some("suspended"), "{summary:?}");
        resumes += 1;
    }

    let hold = held(&f).await.expect("held, its work kept");
    assert_eq!(hold.reason, HoldReason::GaveUp, "{hold:?}");
    assert!(
        hold.detail
            .starts_with("resume chain stuck: 4 attempts without progress")
            && hold.detail.ends_with("at review 1"),
        "{}",
        hold.detail
    );
    assert!(checkpoint(&f).await.is_some(), "its work is kept");
    assert!(bins.calls_to("gh").is_empty(), "nothing ships unreviewed");
}

/// An answer that fails without doing work while the forge is reachable
/// is the fixer's failure, not the network's: a blocking issue still open
/// never ships and holds the fix for the operator, as one the last round
/// leaves does; non-blocking ones ship unresolved.
#[tokio::test]
async fn a_failed_answer_holds_a_blocking_issue_and_ships_only_non_blocking_ones() {
    for (review, outcome) in [(BLOCKING, "held"), (NOT_BLOCKING, "pr_open")] {
        let bins = support::FakeBins::acquire("fix-review-answer-fails");
        bins.ok("gh", "https://github.com/acme/widget/pull/42");
        let f = reviewed_fixture("fix-review-answer-fails", 7).await;
        let worker = reviewed_worker(vec![Act::Fix, Act::Review(review), Act::AnswerFails]);

        let summary = fix(&f, &worker).await;

        assert_eq!(summary.outcome.as_deref(), Some(outcome), "{summary:?}");
        assert_eq!(worker.runs().len(), 3, "{outcome}");
        if outcome == "held" {
            assert_eq!(bins.calls_to("gh").len(), 0, "a blocking issue never ships");
            let report = held(&f).await.expect("held").detail;
            assert!(
                report.contains("the fixer could not answer them"),
                "{report}"
            );
            assert!(
                report.contains("the sibling parser still breaks"),
                "{report}"
            );
        } else {
            let body = pr_body(&bins);
            assert!(body.contains("## Unresolved review issues"), "{body}");
            assert!(
                body.contains("The fixer could not answer them: its answer exited 1."),
                "{body}"
            );
        }
        drop(bins);
    }
}

/// A report a failed answer left concludes the fix as a finished
/// answer's does: a `BLOCKED.md` holds it with its text, a decline
/// declines it. Neither ships, whether or not a blocking issue is open.
#[tokio::test]
async fn a_report_a_failed_answer_left_concludes_the_fix() {
    for review in [BLOCKING, NOT_BLOCKING] {
        for (report, contents, outcome) in [
            (
                "NOT-A-BUG.md",
                "Classification: superseded\nfixed by abc1234",
                "superseded",
            ),
            ("BLOCKED.md", "needs the vendor's spec", "held"),
        ] {
            let bins = support::FakeBins::acquire("fix-review-answer-fails-report");
            bins.ok("gh", "https://github.com/acme/widget/pull/42");
            let f = reviewed_fixture("fix-review-answer-fails-report", 7).await;
            let worker = reviewed_worker(vec![
                Act::Fix,
                Act::Review(review),
                Act::Report(report, contents, Some(Ending::Failed)),
            ]);

            let summary = fix(&f, &worker).await;

            assert_eq!(summary.outcome.as_deref(), Some(outcome), "{report}");
            assert_eq!(worker.runs().len(), 3, "{report}");
            assert!(bins.calls_to("gh").is_empty(), "{report}: no PR");
            if outcome == "held" {
                let hold = held(&f).await.expect("held");
                assert_eq!(
                    (hold.reason, hold.detail.as_str()),
                    (HoldReason::Prerequisite, contents)
                );
            }
            drop(bins);
        }
    }
}

/// A failed answer ships its issues unresolved only on the tree the round
/// reviewed. Commits made since, by a half answer a suspended attempt left
/// for its resume or by the failed run itself, no round reviewed: nothing
/// ships, the attempt is kept at the answer, and its retry is asked for
/// the answer again before the next round reviews it.
#[tokio::test]
async fn a_failed_answer_after_unreviewed_commits_is_answered_again() {
    for half in [Act::AnswerSuspended, Act::AnswerFailsCommitting] {
        let bins = support::FakeBins::acquire("fix-review-answer-fails-moved");
        bins.ok("gh", "https://github.com/acme/widget/pull/42");
        let f = reviewed_fixture("fix-review-answer-fails-moved", 7).await;
        let suspended = matches!(half, Act::AnswerSuspended);
        let worker = reviewed_worker(vec![Act::Fix, Act::Review(NOT_BLOCKING), half]);
        let mut summary = fix(&f, &worker).await;
        if suspended {
            assert_eq!(summary.outcome.as_deref(), Some("suspended"), "{summary:?}");
            let plan = pending_resume(&f).await;
            let failing = reviewed_worker(vec![Act::AnswerFails]);
            summary = resume(&f, &plan, &failing).await;
            assert_eq!(failing.runs().len(), 1, "the answer only");
        }

        assert_eq!(summary.outcome.as_deref(), Some("requeued"), "{summary:?}");
        assert!(
            bins.calls_to("gh").is_empty(),
            "the half answer never ships"
        );
        assert!(held(&f).await.is_none(), "nothing is held");
        assert_eq!(checkpoint(&f).await, summary.job_id, "kept at its step");
        let plan = pending_resume(&f).await;
        let retry = reviewed_worker(vec![Act::Answer, Act::Review(CLEAN)]);

        let summary = resume(&f, &plan, &retry).await;

        assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
        let runs = retry.runs();
        assert_eq!(runs.len(), 2, "the answer again, then the next round");
        assert!(
            runs[0].prompt.starts_with("answer")
                && runs[0].prompt.contains("the test misses the empty input"),
            "{}",
            runs[0].prompt
        );
        assert!(runs[1].prompt.starts_with("review"), "{}", runs[1].prompt);
        drop(bins);
    }
}

/// An answer that fails without doing work while the forge is unreachable
/// is the network's failure, handled as the fix's other offline failures
/// are: nothing is published or counted, the attempt is kept, and the retry
/// has the answer again, before anything ships: no fixer resumed first,
/// and no review of the round the issues came from again.
#[tokio::test]
async fn an_answer_that_fails_offline_is_kept_and_answered_again() {
    let bins = support::FakeBins::acquire("fix-review-answer-offline");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let mut f = reviewed_fixture("fix-review-answer-offline", 7).await;
    f.cfg.network_gate = true;
    let host = "github.com";
    let worker = reviewed_worker(vec![
        Act::Fix,
        Act::Review(BLOCKING),
        Act::Answer,
        Act::Review(BLOCKING),
        Act::AnswerFails,
    ])
    .offline(&[host]);

    let summary = fix(&f, &worker).await;

    assert_eq!(summary.unreachable.as_deref(), Some(host), "{summary:?}");
    assert_eq!(bins.calls_to("gh").len(), 0, "nothing ships");
    assert!(held(&f).await.is_none(), "nothing is held");
    assert_eq!(fix_streak(&f).await.streak, 0, "nothing is counted");
    f.cfg.network_gate = false;
    let plan = pending_resume(&f).await;
    let retry = reviewed_worker(vec![Act::Answer, Act::Review(CLEAN)]);

    let summary = resume(&f, &plan, &retry).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    let runs = retry.runs();
    assert_eq!(runs.len(), 2, "the answer again, then the next round");
    assert!(
        runs[0].prompt.starts_with("answer")
            && runs[0].prompt.contains("the sibling parser still breaks"),
        "{}",
        runs[0].prompt
    );
    assert_eq!(
        runs[1].session,
        review_dir(&worker.runs()[0].session, summary.job_id, 3),
        "round 3, after round 2's answer"
    );
}

/// A reviewer that fails while a host is unreachable, before its first
/// call or cut off mid-review, failed for the network: handled as the
/// fix's other offline failures are. Nothing ships unreviewed; the retry
/// reviews the round again, and runs nothing before it.
#[tokio::test]
async fn a_reviewer_that_fails_offline_is_kept_and_its_round_reviewed_again() {
    // Before its first call, and cut off after doing work.
    for reviewer in [Act::ReviewUnreached, Act::ReviewCrashed(CLEAN)] {
        a_reviewer_fails_offline(reviewer).await;
    }
}

async fn a_reviewer_fails_offline(reviewer: Act) {
    let bins = support::FakeBins::acquire("fix-review-reviewer-offline");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let mut f = reviewed_fixture("fix-review-reviewer-offline", 7).await;
    f.cfg.network_gate = true;
    let host = "api.provider.example";
    let worker = reviewed_worker(vec![Act::Fix, reviewer])
        .needing(&[host])
        .offline(&[host]);

    let summary = fix(&f, &worker).await;

    assert_eq!(summary.unreachable.as_deref(), Some(host), "{summary:?}");
    assert_eq!(bins.calls_to("gh").len(), 0, "nothing ships unreviewed");
    assert_eq!(fix_streak(&f).await.streak, 0, "nothing is counted");
    let kept = f
        .store
        .checkpoint_job(f.fid, FindingJobKind::Fix)
        .await
        .unwrap()
        .expect("kept to review again");
    assert!(
        !kept
            .notes
            .as_deref()
            .is_some_and(|n| n.starts_with("unpublished while offline")),
        "cut off in review, not kept only to publish: {:?}",
        kept.notes
    );
    f.cfg.network_gate = false;
    let plan = pending_resume(&f).await;
    let retry = reviewed_worker(vec![Act::Review(CLEAN)]);

    let summary = resume(&f, &plan, &retry).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    let runs = retry.runs();
    assert_eq!(runs.len(), 1, "only the round again");
    assert_eq!(
        runs[0].session,
        review_dir(&worker.runs()[0].session, summary.job_id, 1)
    );
    assert_eq!(
        pr_body(&bins),
        "the body",
        "reviewed this time, with no failure note"
    );
}

/// The cycle was held for [`REFUSED`], as the gate holds it: denied with
/// the gateway's reason, not offline, and nothing shipped or counted.
async fn assert_held_for_credentials(
    f: &Fixture,
    summary: &hunter::scheduler::CycleSummary,
    bins: &support::FakeBins,
) {
    assert_eq!(summary.denied.as_deref(), Some(REFUSED), "{summary:?}");
    assert_eq!(summary.unreachable, None, "{summary:?}");
    assert_eq!(
        (summary.kind, summary.finding_id),
        (Some(FindingJobKind::Fix.into()), Some(f.fid)),
        "the denial names the work it held"
    );
    assert_eq!(bins.calls_to("gh").len(), 0, "nothing ships");
    assert!(held(f).await.is_none(), "nothing is held");
    assert_eq!(fix_streak(f).await.streak, 0, "nothing is counted");
}

/// A reviewer refused its credentials (the auth gateway did not admit its
/// token) is an outage, as an unreachable host is: the fix does not ship
/// unreviewed, and the retry reviews that round again, running nothing
/// before it.
#[tokio::test]
async fn a_reviewer_refused_its_credentials_is_kept_and_its_round_reviewed_again() {
    let bins = support::FakeBins::acquire("fix-review-reviewer-auth");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-review-reviewer-auth", 7).await;
    let worker = reviewed_worker(vec![Act::Fix, Act::Refused]);

    let summary = fix(&f, &worker).await;

    assert_held_for_credentials(&f, &summary, &bins).await;
    let plan = pending_resume(&f).await;
    let retry = reviewed_worker(vec![Act::Review(CLEAN)]);

    let summary = resume(&f, &plan, &retry).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    let runs = retry.runs();
    assert_eq!(runs.len(), 1, "only the round again");
    assert_eq!(
        runs[0].session,
        review_dir(&worker.runs()[0].session, summary.job_id, 1),
        "round 1 again"
    );
    assert_eq!(pr_body(&bins), "the body", "reviewed this time");
}

/// The fixer's answer refused its credentials: held as an offline answer
/// is, and the retry has the answer again before anything ships.
#[tokio::test]
async fn an_answer_refused_its_credentials_is_kept_and_its_round_reviewed_again() {
    let bins = support::FakeBins::acquire("fix-review-answer-auth");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-review-answer-auth", 7).await;
    let worker = reviewed_worker(vec![
        Act::Fix,
        Act::Review(BLOCKING),
        Act::Answer,
        Act::Review(BLOCKING),
        Act::Refused,
    ]);

    let summary = fix(&f, &worker).await;

    assert_held_for_credentials(&f, &summary, &bins).await;
    let plan = pending_resume(&f).await;
    let retry = reviewed_worker(vec![Act::Answer, Act::Review(CLEAN)]);

    let summary = resume(&f, &plan, &retry).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    let runs = retry.runs();
    assert_eq!(runs.len(), 2, "the answer again, then the next round");
    assert!(runs[0].prompt.starts_with("answer"), "{}", runs[0].prompt);
    assert_eq!(
        runs[1].session,
        review_dir(&worker.runs()[0].session, summary.job_id, 3),
        "round 3, after round 2's answer"
    );
}

/// A curator refused its credentials: the fix is not shipped uncurated.
/// The job is suspended with its curation owed and the cycle held for the
/// gateway; the resume, without a fixer run or another review, curates
/// and ships.
#[tokio::test]
async fn a_curation_refused_its_credentials_is_had_by_the_resume() {
    let bins = support::FakeBins::acquire("fix-curate-auth");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let mut f = reviewed_fixture("fix-curate-auth", 7).await;
    f.cfg.review_curate = true;
    let worker = reviewed_worker(vec![
        Act::Fix,
        Act::Review(BLOCKING),
        Act::Answer,
        Act::Review(CLEAN),
        Act::Refused,
    ]);

    let summary = fix(&f, &worker).await;

    assert_held_for_credentials(&f, &summary, &bins).await;
    let jobs = f.store.list_jobs(1).await.unwrap();
    assert_eq!(
        (jobs[0].job.id, jobs[0].job.state),
        (summary.job_id.unwrap(), hunter::domain::JobState::Suspended),
        "suspended at its curation"
    );
    let plan = pending_resume(&f).await;
    let resumed = reviewed_worker(vec![Act::Curate(Curation::Squash)]);

    let summary = resume(&f, &plan, &resumed).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    let runs = resumed.runs();
    assert_eq!(runs.len(), 1, "only the curation");
    assert!(runs[0].prompt.starts_with("curate"), "{}", runs[0].prompt);
    assert_eq!(shipped_commits(&f), ["fix: the real bug, curated"]);
}

/// A fix's chain as the store has it: the fix checkpoint's id, and its
/// chain's counted attempts.
async fn fix_chain(f: &Fixture) -> (i64, i64) {
    let checkpoint = f
        .store
        .checkpoint_job(f.fid, FindingJobKind::Fix)
        .await
        .unwrap()
        .expect("a checkpoint");
    let stats = f
        .store
        .resume_chain_stats(checkpoint.id, None)
        .await
        .unwrap();
    (checkpoint.id, stats.attempts)
}

/// A reviewer whose calls failed because the gateway went down under it,
/// after its token was admitted, did no work for an outage, as one cut
/// off offline did: nothing ships unreviewed or is counted, and the retry
/// reviews the round again.
#[tokio::test]
async fn a_reviewer_the_gateway_failed_under_is_kept_and_its_round_reviewed_again() {
    let bins = support::FakeBins::acquire("fix-review-auth-lost");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-review-auth-lost", 7).await;
    let worker = reviewed_worker(vec![Act::Fix, Act::ReviewUnreached]).auth_down(REFUSED);

    let summary = fix(&f, &worker).await;

    assert_held_for_credentials(&f, &summary, &bins).await;
    let plan = pending_resume(&f).await;
    let retry = reviewed_worker(vec![Act::Review(CLEAN)]);

    let summary = resume(&f, &plan, &retry).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    let runs = retry.runs();
    assert_eq!(runs.len(), 1, "only the round again");
    assert_eq!(
        runs[0].session,
        review_dir(&worker.runs()[0].session, summary.job_id, 1),
        "round 1 again"
    );
}

/// A resume of a fix the review paused between its runs (here a spent
/// grant, with a round's issues owed) runs no fixer. When its only run, the
/// owed answer, is refused its credentials or fails offline, it ran
/// nothing: it is closed as never started, the paused job stays the
/// checkpoint, and the next resume answers the owed issues instead of
/// continuing the fixer.
#[tokio::test]
async fn a_paused_resume_that_ran_nothing_keeps_what_it_owed() {
    let host = "api.provider.example";
    for offline in [false, true] {
        let bins = support::FakeBins::acquire("fix-paused-refused");
        bins.ok("gh", "https://github.com/acme/widget/pull/42");
        let mut f = reviewed_fixture("fix-paused-refused", 3).await;
        let worker =
            reviewed_worker(vec![Act::Fix, Act::ReviewKilled(BLOCKING)]).granting(Some(10_000));
        let summary = fix(&f, &worker).await;
        assert_eq!(summary.outcome.as_deref(), Some("suspended"), "{summary:?}");
        let chain = fix_chain(&f).await;
        let plan = pending_resume(&f).await;
        f.cfg.network_gate = offline;
        let cut_off = if offline {
            reviewed_worker(vec![Act::AnswerFails])
                .needing(&[host])
                .offline(&[host])
        } else {
            reviewed_worker(vec![Act::Refused])
        };

        let summary = resume(&f, &plan, &cut_off).await;

        if offline {
            assert_eq!(summary.unreachable.as_deref(), Some(host), "{summary:?}");
        } else {
            assert_held_for_credentials(&f, &summary, &bins).await;
        }
        assert_eq!(cut_off.runs().len(), 1, "{offline}: only the answer");
        assert_eq!(fix_chain(&f).await, chain, "{offline}: the same checkpoint");
        let closed = f.store.list_jobs(1).await.unwrap();
        assert_eq!(
            (closed[0].job.id, closed[0].job.state),
            (summary.job_id.unwrap(), hunter::domain::JobState::Failed),
            "{offline}: closed as never started"
        );
        f.cfg.network_gate = false;
        let plan = pending_resume(&f).await;
        let resumed = reviewed_worker(vec![Act::Answer, Act::Review(CLEAN)]);

        let summary = resume(&f, &plan, &resumed).await;

        assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
        let runs = resumed.runs();
        assert!(
            runs[0].prompt.starts_with("answer"),
            "{offline}: the owed answer first: {}",
            runs[0].prompt
        );
        drop(bins);
    }
}

/// A resume that only owes its curation and whose curator is refused its
/// credentials ran nothing: it is closed as never started, its
/// predecessor stays the checkpoint, and the chain does not grow however
/// often the gateway refuses. A later admitted resume curates and ships.
#[tokio::test]
async fn refused_curation_only_resumes_grow_no_chain() {
    let bins = support::FakeBins::acquire("fix-curate-auth-again");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let mut f = reviewed_fixture("fix-curate-auth-again", 7).await;
    f.cfg.review_curate = true;
    let worker = reviewed_worker(vec![
        Act::Fix,
        Act::Review(BLOCKING),
        Act::Answer,
        Act::Review(CLEAN),
        Act::Refused,
    ]);
    assert_held_for_credentials(&f, &fix(&f, &worker).await, &bins).await;
    let chain = fix_chain(&f).await;

    for again in 1..=2 {
        let plan = pending_resume(&f).await;
        let refused = reviewed_worker(vec![Act::Refused]);

        let summary = resume(&f, &plan, &refused).await;

        assert_held_for_credentials(&f, &summary, &bins).await;
        assert_eq!(refused.runs().len(), 1, "{again}: only the curator");
        assert_eq!(fix_chain(&f).await, chain, "{again}: the same checkpoint");
        let closed = f.store.list_jobs(1).await.unwrap();
        assert_eq!(
            (closed[0].job.id, closed[0].job.state),
            (summary.job_id.unwrap(), hunter::domain::JobState::Failed),
            "{again}: closed as never started"
        );
    }
    let plan = pending_resume(&f).await;
    let resumed = reviewed_worker(vec![Act::Curate(Curation::Squash)]);

    let summary = resume(&f, &plan, &resumed).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    assert_eq!(resumed.runs().len(), 1, "only the curation");
    assert_eq!(shipped_commits(&f), ["fix: the real bug, curated"]);
}

/// A curation refused its credentials costs the chain no resume attempt,
/// as a spent grant does not: a chain one counted attempt short of
/// `MAX_RESUME_ATTEMPTS` (4), whose next attempt passes its review and has
/// its curation refused, is not given up; its resume curates and ships.
#[tokio::test]
async fn a_refused_curation_costs_the_chain_no_resume_attempt() {
    let bins = support::FakeBins::acquire("fix-curate-auth-ceiling");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let mut f = reviewed_fixture("fix-curate-auth-ceiling", 7).await;
    f.cfg.review_curate = true;
    let summary = fix(&f, &reviewed_worker(vec![Act::FixThen(Ending::Capped)])).await;
    assert_eq!(summary.outcome.as_deref(), Some("suspended"), "{summary:?}");
    for _ in 0..2 {
        let plan = pending_resume(&f).await;
        let capped = reviewed_worker(vec![Act::ContinueThen(Ending::Capped)]);
        let summary = resume(&f, &plan, &capped).await;
        assert_eq!(summary.outcome.as_deref(), Some("suspended"), "{summary:?}");
    }
    assert_eq!(fix_chain(&f).await.1, 3, "one attempt short of the ceiling");
    let plan = pending_resume(&f).await;
    let reviewed = reviewed_worker(vec![Act::FixMore, Act::Review(CLEAN), Act::Refused]);

    let summary = resume(&f, &plan, &reviewed).await;

    assert_held_for_credentials(&f, &summary, &bins).await;
    assert_eq!(
        fix_chain(&f).await.1,
        3,
        "the refused curation is no attempt"
    );
    let plan = pending_resume(&f).await;
    let resumed = reviewed_worker(vec![Act::Curate(Curation::Squash)]);

    let summary = resume(&f, &plan, &resumed).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    assert_eq!(resumed.runs().len(), 1, "only the curation");
}

/// A round cut off while a host is unreachable, whose reviewer committed
/// and kept the index locked so its commit could not be undone, keeps the
/// attempt with the tree as the reviewer left it, and the tree it was shown
/// recorded: the retry puts the tree back to it before any worker runs.
/// While the lock is in the way nothing runs, and the attempt fails as
/// `reviewed tree not restored`; once it is gone, the round is reviewed
/// again on the reviewed commit and the reviewer's commit never ships.
#[tokio::test]
async fn a_round_cut_off_offline_by_an_undoable_reviewer_resumes_on_the_reviewed_commit() {
    let bins = support::FakeBins::acquire("fix-review-locked-offline");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let mut f = reviewed_fixture("fix-review-locked-offline", 7).await;
    f.cfg.network_gate = true;
    let host = "api.provider.example";
    let worker = reviewed_worker(vec![Act::Fix, Act::LockingReview(NOT_BLOCKING)])
        .needing(&[host])
        .offline(&[host]);

    let summary = fix(&f, &worker).await;

    assert_eq!(summary.unreachable.as_deref(), Some(host), "{summary:?}");
    assert_eq!(bins.calls_to("gh").len(), 0, "nothing ships");
    assert!(held(&f).await.is_none(), "nothing is held");
    let tree = worker.runs()[0].tree.clone();
    assert_eq!(
        git(&tree, &["log", "-1", "--format=%s"]).trim(),
        "review: a commit of the reviewer's",
        "the reviewer's commit could not be undone"
    );
    let reviewed = git(&tree, &["rev-parse", "HEAD^"]).trim().to_owned();
    f.cfg.network_gate = false;
    let retry = reviewed_worker(vec![Act::Review(CLEAN)]);
    let plan = pending_resume(&f).await;

    let blocked = resume(&f, &plan, &retry).await;

    assert!(
        blocked
            .failure
            .as_deref()
            .is_some_and(|r| r.starts_with("reviewed tree not restored")),
        "{blocked:?}"
    );
    assert!(
        retry.runs().is_empty(),
        "no worker runs on the reviewer's leftovers"
    );
    std::fs::remove_file(index_lock(&tree)).unwrap();
    let plan = pending_resume(&f).await;

    let summary = resume(&f, &plan, &retry).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    assert_eq!(retry.runs().len(), 1, "the round again, and nothing else");
    assert_eq!(
        shipped_commits(&f),
        ["fix: the real bug"],
        "the reviewer's commit never ships"
    );
    let events = f.store.recent_events(30).await.unwrap();
    assert!(
        events.iter().any(|e| e.kind == "review"
            && e.message.contains(&format!(
                "the tree a reviewer left was put back to the reviewed commit {reviewed}"
            ))),
        "{events:?}"
    );
}

/// A reviewer whose changes to the tree cannot be undone fails its round,
/// and the fix ships unreviewed with a note, unless the reviewer had
/// written a blocking issue, or any issue in the last round: those never
/// ship, and hold the fix, whose report names the commit the tree is put
/// back to on `continue` ([`continue_locked`]).
#[tokio::test]
async fn a_blocking_issue_from_a_reviewer_that_could_not_be_undone_holds_the_fix() {
    for (review, max_rounds, outcome) in [
        (BLOCKING, 7, "held"),
        (NOT_BLOCKING, 7, "pr_open"),
        (NOT_BLOCKING, 1, "held"),
    ] {
        let bins = support::FakeBins::acquire("fix-review-undoable");
        bins.ok("gh", "https://github.com/acme/widget/pull/42");
        let f = reviewed_fixture("fix-review-undoable", max_rounds).await;
        let worker = reviewed_worker(vec![Act::Fix, Act::LockingReview(review)]);

        let summary = fix(&f, &worker).await;

        assert_eq!(summary.outcome.as_deref(), Some(outcome), "{summary:?}");
        if outcome == "held" {
            assert_eq!(bins.calls_to("gh").len(), 0, "a held fix never ships");
            let report = held(&f).await.expect("held").detail;
            assert!(report.contains("could not be undone"), "{report}");
            let issue = if review == BLOCKING {
                "the sibling parser still breaks"
            } else {
                "the test misses the empty input"
            };
            assert!(report.contains(issue), "{report}");
            let tree = worker.runs()[0].tree.clone();
            let reviewed = git(&tree, &["rev-parse", "HEAD^"]);
            assert!(
                report.contains(&format!(
                    "put back to the reviewed commit `{}`",
                    reviewed.trim()
                )),
                "{report}"
            );
            continue_locked(&f, &tree, issue).await;
        } else {
            let body = pr_body(&bins);
            assert!(body.contains("could not be undone"), "{body}");
            assert!(body.contains("the test misses the empty input"), "{body}");
        }
        drop(bins);
    }
}

/// The operator's `continue` of a fix held on a reviewer that committed
/// and keeps the index locked ([`Act::LockingReview`]) in `tree`: its
/// commit cannot be undone, so every attempt fails without running the
/// fixer, counted under `reviewed tree not restored` with what is in the
/// way, and the third holds the fix `stuck`. Once the operator removes the
/// lock and continues that hold, the next attempt puts the tree back and
/// resumes the fixer on the held `issue`, which no fixer has run on yet,
/// not on the stuck hold's failure, and the fix ships without the
/// reviewer's commit.
async fn continue_locked(f: &Fixture, tree: &std::path::Path, issue: &str) {
    let pool =
        sqlx::SqlitePool::connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&f.db))
            .await
            .unwrap();
    let branch = git(tree, &["branch", "--show-current"]).trim().to_owned();
    support::release(
        &f.store,
        f.fid,
        FindingJobKind::Fix,
        ReleaseAction::Continue,
    )
    .await;
    let resumed = reviewed_worker(vec![Act::Continue, Act::Review(CLEAN)]);
    let mut outcomes = Vec::new();
    for attempt in 1..=3 {
        let plan = pending_resume(f).await;

        let summary = resume(f, &plan, &resumed).await;

        assert!(
            summary
                .failure
                .as_deref()
                .is_some_and(|r| r.starts_with("reviewed tree not restored")),
            "{summary:?}"
        );
        assert_eq!(
            (
                summary.kind,
                summary.finding_id,
                summary.state,
                summary.branch.as_deref()
            ),
            (
                Some(JobKind::Finding(FindingJobKind::Fix)),
                Some(f.fid),
                Some(JobState::Failed),
                Some(branch.as_str())
            ),
            "{summary:?}"
        );
        let (state, notes): (String, String) =
            sqlx::query_as("SELECT state, notes FROM jobs WHERE id = ?1")
                .bind(summary.job_id.expect("the attempt's job"))
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(state, "failed", "attempt {attempt}");
        assert!(notes.starts_with("reviewed tree not restored"), "{notes}");
        assert!(
            resumed.runs().is_empty(),
            "no worker runs on the reviewer's leftovers"
        );
        let streak = fix_streak(f).await;
        assert_eq!(
            (streak.streak, streak.last_failure.as_deref()),
            (
                attempt % 3,
                (attempt < 3).then_some("reviewed tree not restored")
            ),
            "attempt {attempt}"
        );
        outcomes.push(summary.outcome.unwrap_or_default());
    }
    assert_eq!(outcomes, ["requeued", "requeued", "held"]);
    let hold = held(f).await.expect("held stuck at the limit");
    assert_eq!(hold.reason, HoldReason::Stuck);
    let lock = index_lock(tree);
    // Git names the lock as its jail shows the tree: under the workspace
    // root's mount, not the host's path (`clones::JobRepo`).
    let locked = "/tree/.git/index.lock'";
    for named in [
        "reviewed tree not restored",
        "checkout failed: fatal: Unable to create '",
        locked,
        "HEAD is at ",
    ] {
        assert!(hold.detail.contains(named), "{named}: {hold:?}");
    }
    std::fs::remove_file(&lock).unwrap();
    support::release(
        &f.store,
        f.fid,
        FindingJobKind::Fix,
        ReleaseAction::Continue,
    )
    .await;
    let plan = pending_resume(f).await;

    let summary = resume(f, &plan, &resumed).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    let runs = resumed.runs();
    assert_eq!(runs.len(), 2, "the fixer, then a clean review");
    assert!(
        runs[0].prompt.contains(issue),
        "the held issues go to the fixer: {}",
        runs[0].prompt
    );
    assert_eq!(shipped_commits(f), ["fix: the real bug"]);
}

/// A fix held on a reviewer whose commit could not be undone resumes on
/// the commit the reviewer was shown: the operator's `continue` puts the
/// fix branch back to it before the fixer runs, so the reviewer's commit
/// never ships. Whether a blocking issue held it, or any issue in the last
/// round. Only once: a later attempt of the chain keeps what the fixer
/// committed since.
#[tokio::test]
async fn a_continued_hold_on_an_undoable_reviewer_resumes_on_the_reviewed_commit() {
    for (review, max_rounds) in [(BLOCKING, 7), (NOT_BLOCKING, 1)] {
        let bins = support::FakeBins::acquire("fix-review-locked");
        bins.ok("gh", "https://github.com/acme/widget/pull/42");
        let f = reviewed_fixture("fix-review-locked", max_rounds).await;
        let worker = reviewed_worker(vec![Act::Fix, Act::LockingReview(review)]);

        let summary = fix(&f, &worker).await;

        assert_eq!(summary.outcome.as_deref(), Some("held"), "{summary:?}");
        let tree = worker.runs()[0].tree.clone();
        assert_eq!(
            git(&tree, &["log", "-1", "--format=%s"]).trim(),
            "review: a commit of the reviewer's",
            "the reviewer's commit could not be undone"
        );
        let reviewed = git(&tree, &["rev-parse", "HEAD^"]).trim().to_owned();
        let report = held(&f).await.expect("held").detail;
        assert!(
            report.contains(&format!("put back to the reviewed commit `{reviewed}`")),
            "{report}"
        );
        // The operator clears the lock the report quotes, and continues.
        std::fs::remove_file(index_lock(&tree)).unwrap();
        support::release(
            &f.store,
            f.fid,
            FindingJobKind::Fix,
            ReleaseAction::Continue,
        )
        .await;
        let plan = pending_resume(&f).await;
        let resumed = reviewed_worker(vec![
            Act::AnswerSuspended,
            Act::Continue,
            Act::Review(CLEAN),
        ]);

        let summary = resume(&f, &plan, &resumed).await;

        assert_eq!(
            summary.state,
            Some(hunter::domain::JobState::Suspended),
            "{summary:?}"
        );
        let plan = pending_resume(&f).await;
        let summary = resume(&f, &plan, &resumed).await;

        assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
        assert_eq!(
            shipped_commits(&f),
            ["fix: half of the answer", "fix: the real bug"],
            "the fixer built on the reviewed commit, and its answer was kept"
        );
        let events = f.store.recent_events(30).await.unwrap();
        assert!(
            events.iter().any(|e| e.kind == "review"
                && e.message
                    .contains(&format!("put back to the reviewed commit {reviewed}"))),
            "{events:?}"
        );
        drop(bins);
    }
}

/// The change is its commits: before a reviewer runs, the daemon discards
/// the fixer's uncommitted changes to tracked files and deletes its
/// untracked files, so the reviewer is shown the commits alone. Ignored
/// files (a build cache) stay, as does the description, the PR body. The
/// round's event names what went, ten paths at most. A clean verdict on
/// that tree ships the fix with its body intact.
#[tokio::test]
async fn the_reviewer_is_shown_the_commits_alone() {
    let bins = support::FakeBins::acquire("fix-review-cleaned");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-review-cleaned", 7).await;
    let worker = reviewed_worker(vec![Act::FixUntidy, Act::Review(CLEAN)]);

    let summary = fix(&f, &worker).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    assert_eq!(
        seen(&worker.runs()[1]),
        "?? PR-DESCRIPTION.md\n!! target/\n",
        "the reviewer finds the description and the ignored cache, nothing else"
    );
    let events = f.store.recent_events(30).await.unwrap();
    let cleaned = "review round 1: the tree was cleaned for the reviewer: uncommitted \
                   changes discarded: `FIX.md`; untracked files deleted: `NOTES.md`, \
                   `fixtures/`, `out-01.log`, `out-02.log`, `out-03.log`, `out-04.log`, \
                   `out-05.log`, `out-06.log`, `out-07.log` and 3 more";
    assert!(
        events
            .iter()
            .any(|e| e.kind == "review" && e.message.ends_with(cleaned)),
        "{events:?}"
    );
    assert_eq!(pr_body(&bins), "the body", "the description is the body");
    assert_eq!(shipped_commits(&f), ["fix: the real bug"]);
}

/// Issue #20: the fixer's test run leaves an untracked artifact
/// (`.coverage`), which the reviewer's targeted test run writes again. The
/// artifact is deleted before the review, so the reviewer's run finds
/// none. One that writes it afresh has only added a file to the tree it
/// was shown, which changes nothing it reviewed: the file is deleted
/// again, the round's event names it, and the clean verdict ships the fix
/// as reviewed, as it does when the run writes nothing.
#[tokio::test]
async fn a_fixers_artifact_is_gone_before_the_reviewers_test_run() {
    for creates in [false, true] {
        let bins = support::FakeBins::acquire("fix-review-coverage");
        bins.ok("gh", "https://github.com/acme/widget/pull/42");
        let f = reviewed_fixture("fix-review-coverage", 7).await;
        let worker = reviewed_worker(vec![Act::FixCovered, Act::CoverageReview(creates)]);

        let summary = fix(&f, &worker).await;

        assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
        assert_eq!(seen(&worker.runs()[1]), "?? PR-DESCRIPTION.md\n");
        assert_eq!(pr_body(&bins), "the body", "{creates}: shipped as reviewed");
        let events = f.store.recent_events(30).await.unwrap();
        let removed = "review round 1: the reviewer's uncommitted changes were reverted, and its \
                       verdict stands: untracked files deleted: `.coverage`";
        assert_eq!(
            events
                .iter()
                .any(|e| e.kind == "review" && e.message.ends_with(removed)),
            creates,
            "{events:?}"
        );
        drop(bins);
    }
}

/// A fixer may leave `HEAD` on a branch of its own: what ships is the
/// commit. Undoing a reviewer that only wrote a `.coverage` checks that
/// branch out again, as the reviewer was shown it, and its verdict stands.
#[tokio::test]
async fn a_reviewer_on_the_fixers_own_branch_is_undone_onto_it() {
    let bins = support::FakeBins::acquire("fix-review-own-branch");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-review-own-branch", 7).await;
    let worker = reviewed_worker(vec![Act::FixOnOwnBranch, Act::CoverageReview(true)]);

    let summary = fix(&f, &worker).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    assert_eq!(pr_body(&bins), "the body", "shipped as reviewed");
    assert_eq!(shipped_commits(&f), ["fix: the real bug"]);
    let events = f.store.recent_events(30).await.unwrap();
    assert!(
        events
            .iter()
            .any(|e| e.kind == "review" && e.message.contains("its verdict stands")),
        "{events:?}"
    );
}

/// Issue #23: a fixer that committed its description and then updated it
/// uncommitted, as `review_followup.md` asks after every round, leaves it
/// tracked and changed (` M PR-DESCRIPTION.md`). That is the description's
/// own status line as much as an untracked one's: the clean keeps it, the
/// reviewer sees the updated description, and every round, the answer's
/// update included, is reviewed and ships with the updated body.
#[tokio::test]
async fn a_committed_then_updated_description_is_reviewed_every_round() {
    let bins = support::FakeBins::acquire("fix-review-tracked-description");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-review-tracked-description", 3).await;
    let worker = reviewed_worker(vec![
        Act::FixTrackedDescription,
        Act::Review(BLOCKING),
        Act::Answer,
        // Leaves an edit and a file behind: undone, with the tracked,
        // edited description as the restored tree's own line.
        Act::EditingReview,
    ]);

    let summary = fix(&f, &worker).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    let runs = worker.runs();
    assert_eq!(runs.len(), 4, "fix, review, answer, review: {summary:?}");
    let described = |run: &support::Run| {
        std::fs::read_to_string(out_path(&run.prompt).with_extension("description")).unwrap()
    };
    assert_eq!(seen(&runs[1]), " M PR-DESCRIPTION.md\n");
    assert_eq!(described(&runs[1]), "the updated body");
    assert_eq!(seen(&runs[3]), " M PR-DESCRIPTION.md\n");
    // The answer leaves the description alone: the review's account is the
    // daemon's, rendered into the PR body.
    assert_eq!(described(&runs[3]), "the updated body");
    assert_eq!(
        pr_body(&bins),
        ANSWERED_BODY.replacen("the body", "the updated body", 1),
        "shipped as reviewed"
    );
    let events = f.store.recent_events(30).await.unwrap();
    let reviews: Vec<_> = events.iter().filter(|e| e.kind == "review").collect();
    assert_eq!(
        reviews.len(),
        4,
        "two rounds, the answer and the revert: {events:?}"
    );
    assert!(
        !events
            .iter()
            .any(|e| e.message.contains("could not be cleaned")),
        "{events:?}"
    );
    assert!(
        reviews
            .iter()
            .any(|e| e.message.contains("its verdict stands")),
        "{events:?}"
    );
}

/// A reviewer that edits a tracked file and adds an untracked one but
/// commits nothing has left the commits it reviewed alone: both are
/// reverted, the round's event names them, and its clean verdict ships the
/// fix as reviewed. One that commits fails its round
/// (`a_reviewer_that_moves_head_fails_its_review_and_its_commit_does_not_ship`).
#[tokio::test]
async fn a_reviewer_that_edits_a_tracked_file_keeps_its_verdict() {
    let bins = support::FakeBins::acquire("fix-review-edited");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-review-edited", 7).await;
    let worker = reviewed_worker(vec![Act::Fix, Act::EditingReview]);

    let summary = fix(&f, &worker).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    assert_eq!(pr_body(&bins), "the body", "shipped as reviewed");
    let events = f.store.recent_events(30).await.unwrap();
    let reverted = "review round 1: the reviewer's uncommitted changes were reverted, and its \
                    verdict stands: uncommitted changes discarded: `FIX.md`; untracked files \
                    deleted: `.coverage`";
    assert!(
        events
            .iter()
            .any(|e| e.kind == "review" && e.message.ends_with(reverted)),
        "{events:?}"
    );
}

/// A report a reviewer leaves is removed with its other changes, even one
/// the clone ignores, which the clean keeps: it is not the fixer's, and
/// must not conclude the fix.
#[tokio::test]
async fn a_report_the_reviewer_leaves_is_undone_even_when_ignored() {
    let bins = support::FakeBins::acquire("fix-review-reported");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-review-reported", 7).await;
    let worker = reviewed_worker(vec![Act::Fix, Act::ReportingReview]);

    let summary = fix(&f, &worker).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    assert_eq!(pr_body(&bins), "the body", "shipped as reviewed");
}

/// Issue #22: the fixer's build leaves a tracked file rewritten (a stale
/// `Cargo.lock`), the clean step resets it, and the reviewer's test run
/// rewrites it again. The reviewer left the commits alone: the file is
/// reverted after the review, the round's event names it, and the clean
/// verdict ships the fix as reviewed.
#[tokio::test]
async fn a_lock_file_the_reviewers_test_run_rewrites_keeps_its_verdict() {
    let bins = support::FakeBins::acquire("fix-review-relocked");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-review-relocked", 7).await;
    let worker = reviewed_worker(vec![Act::FixRelocked, Act::RelockingReview]);

    let summary = fix(&f, &worker).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    assert_eq!(seen(&worker.runs()[1]), "?? PR-DESCRIPTION.md\n");
    assert_eq!(pr_body(&bins), "the body", "shipped as reviewed");
    let events = f.store.recent_events(30).await.unwrap();
    let reverted = "review round 1: the reviewer's uncommitted changes were reverted, and its \
                    verdict stands: uncommitted changes discarded: `FIX.md`";
    assert!(
        events
            .iter()
            .any(|e| e.kind == "review" && e.message.ends_with(reverted)),
        "{events:?}"
    );
    assert_eq!(shipped_commits(&f), ["fix: the real bug"]);
}

/// Issue #21: a fixer that builds in a submodule leaves it dirty: at
/// another commit than the tree records, with an edit to a tracked file
/// and an untracked one. `reset` and `clean` do not enter a submodule, so
/// the clean step also puts it back to the recorded commit and cleans it:
/// the reviewer is shown the commits alone, and its clean verdict ships
/// the fix as reviewed.
#[tokio::test]
async fn a_fixers_dirty_submodule_is_cleaned_for_the_reviewer() {
    let bins = support::FakeBins::acquire("fix-review-submodule");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-review-submodule", 7).await;
    vendor_lib(&f);
    let worker = reviewed_worker(vec![Act::FixSubmoduled, Act::Review(CLEAN)]);

    let summary = fix(&f, &worker).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    assert_eq!(worker.runs().len(), 2, "a reviewer ran");
    assert_eq!(seen(&worker.runs()[1]), "?? PR-DESCRIPTION.md\n");
    let events = f.store.recent_events(30).await.unwrap();
    let cleaned = "review round 1: the tree was cleaned for the reviewer: uncommitted \
                   changes discarded: `lib`";
    assert!(
        events
            .iter()
            .any(|e| e.kind == "review" && e.message.ends_with(cleaned)),
        "{events:?}"
    );
    assert_eq!(pr_body(&bins), "the body", "shipped as reviewed");
    assert_eq!(shipped_commits(&f), ["fix: the real bug"]);
}

/// A submodule the clone's shared config marks active (a sibling tree
/// initialized it) but this tree never checked out stays unchecked-out:
/// cleaning the tree for the reviewer clones nothing into it. The tree is
/// kept (the last round's issue holds the fix) to look at.
#[tokio::test]
async fn a_submodule_this_tree_never_checked_out_is_not_cloned_by_the_clean() {
    let bins = support::FakeBins::acquire("fix-review-submodule-elsewhere");
    // A clone the clean may make would succeed, as over the network: only
    // not trying keeps the submodule unchecked-out.
    let env = |key, value| bins.env(key, std::path::Path::new(value));
    let _count = env("GIT_CONFIG_COUNT", "1");
    let _key = env("GIT_CONFIG_KEY_0", "protocol.file.allow");
    let _value = env("GIT_CONFIG_VALUE_0", "always");
    let f = reviewed_fixture("fix-review-submodule-elsewhere", 1).await;
    vendor_lib(&f);
    let worker = reviewed_worker(vec![Act::FixSubmoduleElsewhere, Act::Review(NOT_BLOCKING)]);

    let summary = fix(&f, &worker).await;

    assert_eq!(summary.outcome.as_deref(), Some("held"), "{summary:?}");
    let runs = worker.runs();
    assert_eq!(runs.len(), 2, "a reviewer ran");
    assert_eq!(seen(&runs[1]), "?? PR-DESCRIPTION.md\n");
    let lib = std::fs::read_dir(runs[0].tree.join(LIB))
        .expect("the tree is kept")
        .count();
    assert_eq!(lib, 0, "the submodule stays unchecked-out");
}

/// A reviewer whose build leaves an untracked file in a submodule, or that
/// also moves the submodule to another commit, left the commits it
/// reviewed alone: the submodule is cleaned and put back to the recorded
/// commit, and its verdict stands. Its blocking issues go to the fixer,
/// and the next round's reviewer finds the submodule as recorded.
#[tokio::test]
async fn a_reviewers_changes_to_a_submodule_are_undone() {
    for moves in [false, true] {
        let bins = support::FakeBins::acquire("fix-review-submodule-undone");
        bins.ok("gh", "https://github.com/acme/widget/pull/42");
        let f = reviewed_fixture("fix-review-submodule-undone", 7).await;
        vendor_lib(&f);
        let acts = if moves {
            vec![
                Act::FixSubmoduled,
                Act::SubmoduleReview(true, BLOCKING),
                Act::Answer,
                Act::Review(CLEAN),
            ]
        } else {
            vec![Act::FixSubmoduled, Act::SubmoduleReview(false, CLEAN)]
        };
        let worker = reviewed_worker(acts);

        let summary = fix(&f, &worker).await;

        assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
        let runs = worker.runs();
        assert_eq!(runs.len(), if moves { 4 } else { 2 }, "{moves}");
        if moves {
            assert_eq!(seen(&runs[3]), "?? PR-DESCRIPTION.md\n");
        }
        let events = f.store.recent_events(30).await.unwrap();
        let said = |what: &str| {
            events
                .iter()
                .any(|e| e.kind == "review" && e.message.contains(what))
        };
        assert!(
            said(
                "review round 1: the reviewer's uncommitted changes were reverted, and its \
                 verdict stands: uncommitted changes discarded: `lib`"
            ),
            "{moves}: {events:?}"
        );
        assert!(
            !said("the reviewer changed the worktree"),
            "{moves}: {events:?}"
        );
        let body = pr_body(&bins);
        assert!(!body.contains("failed"), "{moves}: {body}");
        drop(bins);
    }
}

/// A fixer leaving a file the tree cannot be cleaned of (`scratch/notes.txt`
/// in a read-only `scratch/`) still has its fix reviewed: the round's event
/// says what is in the way, the reviewer is shown the tree with it, and
/// that leftover is part of the tree it is held to. A leftover never costs
/// the fix its review.
#[tokio::test]
async fn a_tree_that_cannot_be_cleaned_is_reviewed_as_it_is() {
    // A reviewer that leaves changes of its own too: undoing them leaves
    // the tree it was shown, the leftover with it, and its verdict stands.
    for edits in [false, true] {
        let bins = support::FakeBins::acquire("fix-review-uncleaned");
        bins.ok("gh", "https://github.com/acme/widget/pull/42");
        let f = reviewed_fixture("fix-review-uncleaned", 7).await;
        let reviewer = if edits {
            Act::EditingReview
        } else {
            Act::Review(CLEAN)
        };
        let worker = reviewed_worker(vec![Act::FixScratched, reviewer]);

        let summary = fix(&f, &worker).await;
        // Before anything can panic: a read-only directory outlives the
        // fixture's cleanup.
        let tree = &worker.runs()[0].tree;
        if tree.join("scratch").exists() {
            scratch_writable(tree, true);
        }

        assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
        assert_eq!(worker.runs().len(), 2, "the fix is reviewed");
        assert!(seen(&worker.runs()[1]).contains("?? scratch/"));
        assert_eq!(
            pr_body(&bins),
            "the body",
            "edits {edits}: shipped as reviewed"
        );
        let events = f.store.recent_events(30).await.unwrap();
        assert!(
            events.iter().any(|e| e.kind == "review"
                && e.message.contains(
                    "the worktree could not be cleaned for the reviewer: clean failed: warning: \
                     failed to remove scratch/notes.txt"
                )
                && e.message.contains("left in the tree: `?? scratch/`")
                && e.message.ends_with("the reviewer is shown it as it is")),
            "{events:?}"
        );
        assert_eq!(
            events
                .iter()
                .any(|e| e.message.contains("its verdict stands")),
            edits,
            "{events:?}"
        );
        assert_eq!(shipped_commits(&f), ["fix: the real bug"]);
        drop(bins);
    }
}

/// What keeps a reviewer's changes from being undone is named in the hold
/// its blocking issue makes: the branch it left (`HEAD` detached, with the
/// index locked so the fix branch cannot be checked out again), or a file
/// it left that cannot be deleted, with what git said.
#[tokio::test]
async fn what_keeps_a_reviewer_from_being_undone_is_named() {
    for (reviewer, named) in [
        (
            Act::StrandingReview(BLOCKING),
            &["HEAD's branch is none (detached)"][..],
        ),
        (
            Act::ScratchingReview(BLOCKING),
            &[
                "clean failed: warning: failed to remove scratch/notes.txt",
                "left in the tree: `?? scratch/`",
            ],
        ),
    ] {
        let bins = support::FakeBins::acquire("fix-review-named");
        bins.ok("gh", "https://github.com/acme/widget/pull/42");
        let f = reviewed_fixture("fix-review-named", 7).await;
        let worker = reviewed_worker(vec![Act::Fix, reviewer]);

        let summary = fix(&f, &worker).await;
        // Before anything can panic: a read-only directory outlives the
        // fixture's cleanup.
        let tree = &worker.runs()[0].tree;
        if tree.join("scratch").exists() {
            scratch_writable(tree, true);
        }

        assert_eq!(summary.outcome.as_deref(), Some("held"), "{summary:?}");
        let report = held(&f).await.expect("held").detail;
        assert!(report.contains("could not be undone"), "{report}");
        for named in named {
            assert!(report.contains(named), "{named}: {report}");
        }
        drop(bins);
    }
}

/// A reviewer that leaves a status git can no longer report (its index
/// unreadable) leaves no tree to hold its verdict against: git could not
/// answer, asked twice, and the attempt is kept at the round, the
/// daemon's failure, counted under its fixed key; nothing ships.
#[tokio::test]
async fn a_reviewer_leaving_the_status_unreadable_keeps_the_round() {
    let bins = support::FakeBins::acquire("fix-review-unreadable");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-review-unreadable", 7).await;
    let worker = reviewed_worker(vec![Act::Fix, Act::UnreadingReview(BLOCKING)]);

    let summary = fix(&f, &worker).await;

    assert_eq!(summary.outcome.as_deref(), Some("requeued"), "{summary:?}");
    assert!(
        summary
            .failure
            .as_deref()
            .is_some_and(|f| f.starts_with("git could not answer: the status could not be read")),
        "{summary:?}"
    );
    assert_eq!(checkpoint(&f).await, summary.job_id, "kept at the round");
    assert!(held(&f).await.is_none());
    assert!(!bins.called_with("gh", "create"), "nothing ships");
}

/// A daemon that dies between the review's hold and its recording leaves
/// the hold's report in the tree, which the resumed attempt keeps (the
/// report holds the work once the attempt ends) while it puts the tree
/// back to the reviewed commit: the report is the review's, not one the
/// reviewer left. So the fix is held on it, and does not ship on a fresh
/// review with the issues never shown to anyone; the operator's `continue`
/// then resumes the fixer on them.
#[tokio::test]
async fn a_review_hold_the_daemon_died_before_recording_survives_the_tree_put_back() {
    let bins = support::FakeBins::acquire("fix-review-locked-died");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-review-locked-died", 1).await;
    let worker = reviewed_worker(vec![Act::Fix, Act::LockingReview(NOT_BLOCKING)]);
    let summary = fix(&f, &worker).await;
    assert_eq!(summary.outcome.as_deref(), Some("held"), "{summary:?}");
    let tree = worker.runs()[0].tree.clone();
    let reviewed = git(&tree, &["rev-parse", "HEAD^"]).trim().to_owned();
    let report = held(&f).await.expect("held").detail;
    // As if the daemon had died before `conclude_fix` recorded the hold:
    // no hold, the checkpoint the attempt left, and its report in the
    // tree. The index lock is gone with the reviewer that held it.
    let pool =
        sqlx::SqlitePool::connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&f.db))
            .await
            .unwrap();
    sqlx::query("DELETE FROM work_holds WHERE finding_id = ?1")
        .bind(f.fid)
        .execute(&pool)
        .await
        .unwrap();
    std::fs::write(tree.join("BLOCKED.md"), &report).unwrap();
    std::fs::remove_file(index_lock(&tree)).unwrap();
    let plan = pending_resume(&f).await;
    assert_eq!(plan.after_hold(), None, "no operator released anything");
    let resumed = reviewed_worker(vec![Act::Continue, Act::Review(CLEAN)]);

    let summary = resume(&f, &plan, &resumed).await;

    assert_eq!(summary.outcome.as_deref(), Some("held"), "{summary:?}");
    assert_eq!(bins.calls_to("gh").len(), 0, "a held fix never ships");
    let hold = held(&f).await.expect("held on the review's report");
    assert_eq!(
        (hold.reason, hold.detail.as_str()),
        (HoldReason::Prerequisite, report.as_str())
    );
    assert_eq!(
        git(&tree, &["rev-parse", "HEAD"]).trim(),
        reviewed,
        "the tree was put back all the same"
    );
    let issue = "the test misses the empty input";
    assert!(
        resumed.runs().is_empty(),
        "nothing runs on a held fix: the issues go to the operator first"
    );
    // The operator's `continue` then has the fixer answer them.
    support::release(
        &f.store,
        f.fid,
        FindingJobKind::Fix,
        ReleaseAction::Continue,
    )
    .await;
    let plan = pending_resume(&f).await;
    let answering = reviewed_worker(vec![Act::Answer, Act::Review(CLEAN)]);

    let summary = resume(&f, &plan, &answering).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    // Sent the held issues to answer, not started over on the report.
    let prompt = &answering.runs()[0].prompt;
    assert!(
        prompt.contains(issue) && prompt.contains("left issues unanswered"),
        "{prompt}"
    );
}

/// Refuse, from now on, every write of the fixture's step record that
/// `when` (SQL on `NEW.step`) matches: a `finding_work` write that fails
/// right before a worker would run.
async fn refuse_step_writes(f: &Fixture, when: &str) -> sqlx::SqlitePool {
    let pool =
        sqlx::SqlitePool::connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&f.db))
            .await
            .unwrap();
    // Test-only DDL built from the callers' fixed conditions.
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "CREATE TRIGGER no_step BEFORE UPDATE OF step ON finding_work WHEN {when} \
         BEGIN SELECT RAISE(ABORT, 'injected step failure'); END"
    )))
    .execute(&pool)
    .await
    .unwrap();
    pool
}

/// Drop [`refuse_step_writes`]' trigger, and age the failed attempt past
/// its retry's wait.
async fn accept_step_writes(pool: &sqlx::SqlitePool) {
    sqlx::query("DROP TRIGGER no_step")
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("UPDATE jobs SET finished_at = finished_at - ?1")
        .bind(24 * 60 * 60_000_i64)
        .execute(pool)
        .await
        .unwrap();
}

/// The fixture's fix's step record, as JSON.
async fn step_record(pool: &sqlx::SqlitePool, f: &Fixture) -> serde_json::Value {
    let step: String =
        sqlx::query_scalar("SELECT step FROM finding_work WHERE finding_id = ?1 AND kind = 'fix'")
            .bind(f.fid)
            .fetch_one(pool)
            .await
            .unwrap();
    serde_json::from_str(&step).unwrap()
}

/// A tree put back to the reviewed commit whose record cannot say so ends
/// the attempt before any worker runs, as a tree that could not be put
/// back does: had the fixer run on it, a later attempt would read the
/// record and put its new commits back. The record still names the tree
/// to put back, and the retry puts it back and answers the issues.
#[tokio::test]
async fn a_tree_put_back_that_cannot_be_recorded_runs_no_worker() {
    let bins = support::FakeBins::acquire("fix-review-putback-unrecorded");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-review-putback-unrecorded", 1).await;
    let worker = reviewed_worker(vec![Act::Fix, Act::LockingReview(BLOCKING)]);
    let summary = fix(&f, &worker).await;
    assert_eq!(summary.outcome.as_deref(), Some("held"), "{summary:?}");
    let tree = worker.runs()[0].tree.clone();
    std::fs::remove_file(index_lock(&tree)).unwrap();
    support::release(
        &f.store,
        f.fid,
        FindingJobKind::Fix,
        ReleaseAction::Continue,
    )
    .await;
    let plan = pending_resume(&f).await;
    // The write saying the tree was put back.
    let pool = refuse_step_writes(&f, "json_extract(NEW.step, '$.rewrite') IS NULL").await;
    let refused = reviewed_worker(vec![Act::Answer, Act::Review(CLEAN)]);

    let summary = resume(&f, &plan, &refused).await;

    assert!(refused.runs().is_empty(), "no worker ran");
    let failure = summary.failure.unwrap_or_default();
    assert!(
        failure.starts_with("reviewed tree not restored: recording the tree as put back"),
        "{failure}"
    );
    assert!(
        !step_record(&pool, &f).await["rewrite"].is_null(),
        "the record still puts the tree back"
    );
    accept_step_writes(&pool).await;
    let plan = pending_resume(&f).await;
    let answering = reviewed_worker(vec![Act::Answer, Act::Review(CLEAN)]);

    let summary = resume(&f, &plan, &answering).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    assert_eq!(answering.runs().len(), 2, "the answer, then a clean review");
}

/// A released review hold whose release cannot be recorded runs no fixer
/// on its issues: should the daemon die in that run, the record would
/// take the fixer's report for the hold's. The attempt fails kept at its
/// step, the hold still to release, and the retry answers the issues.
#[tokio::test]
async fn a_release_that_cannot_be_recorded_runs_no_fixer() {
    let bins = support::FakeBins::acquire("fix-review-release-unrecorded");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-review-release-unrecorded", 1).await;
    let worker = reviewed_worker(vec![Act::Fix, Act::Review(BLOCKING)]);
    let summary = fix(&f, &worker).await;
    assert_eq!(summary.outcome.as_deref(), Some("held"), "{summary:?}");
    support::release(
        &f.store,
        f.fid,
        FindingJobKind::Fix,
        ReleaseAction::Continue,
    )
    .await;
    let plan = pending_resume(&f).await;
    // The write saying the hold was released.
    let pool = refuse_step_writes(&f, "json_extract(NEW.step, '$.released')").await;
    let refused = reviewed_worker(vec![Act::Answer, Act::Review(CLEAN)]);

    let summary = resume(&f, &plan, &refused).await;

    assert!(refused.runs().is_empty(), "no fixer ran");
    let failure = summary.failure.unwrap_or_default();
    assert!(
        failure.contains("the released hold could not be recorded"),
        "{failure}"
    );
    let record = step_record(&pool, &f).await;
    assert_eq!(record["step"], "answer 0", "{record}");
    assert!(!record["held_round"].is_null(), "{record}");
    assert!(record["released"].is_null(), "{record}");
    accept_step_writes(&pool).await;
    let plan = pending_resume(&f).await;
    let answering = reviewed_worker(vec![Act::Answer, Act::Review(CLEAN)]);

    let summary = resume(&f, &plan, &answering).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    let prompt = &answering.runs()[0].prompt;
    assert!(
        prompt.contains("the sibling parser still breaks"),
        "{prompt}"
    );
}

/// A fixer that leaves `HEAD` detached is reviewed like any other: a
/// detached `HEAD` is a state the reviewer is held to, not a git failure.
#[tokio::test]
async fn a_fixer_on_a_detached_head_is_still_reviewed() {
    let bins = support::FakeBins::acquire("fix-review-fixer-detached");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-review-fixer-detached", 7).await;
    let worker = reviewed_worker(vec![Act::FixDetached, Act::Review(CLEAN)]);

    let summary = fix(&f, &worker).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    assert_eq!(worker.runs().len(), 2, "the reviewer ran");
    assert_eq!(shipped_subject(&f), "fix: the real bug");
    assert_eq!(pr_body(&bins), "the body");
}

/// The operator's `continue` of the fixture's held fix: the review runs
/// from round 1 of a new pass again, in a reviewer session of the resumed
/// job's own, the issue it raises is answered, and the fix ships.
async fn continue_reviews_from_round_1(f: &Fixture) {
    support::release(
        &f.store,
        f.fid,
        FindingJobKind::Fix,
        ReleaseAction::Continue,
    )
    .await;
    let plan = pending_resume(f).await;
    let resumed = reviewed_worker(vec![
        Act::Continue,
        Act::Review(BLOCKING),
        Act::FixMore,
        Act::Review(CLEAN),
    ]);

    let summary = resume(f, &plan, &resumed).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    let runs = resumed.runs();
    assert_eq!(runs.len(), 4, "a full review: issues answered, then clean");
    let reviewer = runs[1].session.file_name().unwrap().to_string_lossy();
    let job = summary.job_id.unwrap();
    assert!(
        reviewer.starts_with(&format!("review-{job}-")),
        "{reviewer}"
    );
    assert_eq!(runs[1].session.parent(), runs[0].session.parent());
}

/// A fixer hold during the review starts a new pass on the operator's
/// `continue`, as a review hold does: the review runs from round 1 again,
/// not from the round it stopped at. However the `BLOCKED.md` came about:
/// written by an answer, by an answer cut off at its cap, or by the attempt
/// that finished a suspended answer.
#[tokio::test]
async fn a_fixer_hold_during_the_review_restarts_the_rounds_on_continue() {
    let suspended_then_blocked = vec![
        vec![
            Act::Fix,
            Act::Review(BLOCKING),
            Act::Answer,
            Act::Review(BLOCKING),
            Act::AnswerSuspended,
        ],
        vec![Act::Report("BLOCKED.md", "needs the vendor's spec", None)],
    ];
    for attempts in [
        vec![vec![
            Act::Fix,
            Act::Review(BLOCKING),
            Act::Answer,
            Act::Review(BLOCKING),
            Act::Report("BLOCKED.md", "needs the vendor's spec", None),
        ]],
        vec![vec![
            Act::Fix,
            Act::Review(BLOCKING),
            Act::Answer,
            Act::Review(BLOCKING),
            Act::Report(
                "BLOCKED.md",
                "needs the vendor's spec",
                Some(Ending::Capped),
            ),
        ]],
        suspended_then_blocked,
    ] {
        let bins = support::FakeBins::acquire("fix-review-fixer-blocked");
        bins.ok("gh", "https://github.com/acme/widget/pull/42");
        let f = reviewed_fixture("fix-review-fixer-blocked", 3).await;
        let mut summary = fix(&f, &reviewed_worker(attempts[0].clone())).await;
        for later in &attempts[1..] {
            let plan = pending_resume(&f).await;
            summary = resume(&f, &plan, &reviewed_worker(later.clone())).await;
        }
        assert_eq!(summary.outcome.as_deref(), Some("held"), "{summary:?}");
        continue_reviews_from_round_1(&f).await;
        drop(bins);
    }
}

/// A report concludes a fix owing issues from before it as any other,
/// and what it owed carries over: the operator's `continue` reviews from
/// round 1 with those issues still open, and a reviewer that judges none
/// of them sends them back to the fixer.
#[tokio::test]
async fn a_report_carries_the_issues_owed_before_it_over() {
    let bins = support::FakeBins::acquire("fix-review-owed-blocked");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-review-owed-blocked", 3).await;
    let worker =
        reviewed_worker(vec![Act::Fix, Act::ReviewKilled(BLOCKING)]).granting(Some(10_000));
    let summary = fix(&f, &worker).await;
    assert_eq!(summary.outcome.as_deref(), Some("suspended"), "{summary:?}");
    let plan = released_resume(&f).await;
    let blocked = reviewed_worker(vec![Act::Report(
        "BLOCKED.md",
        "needs the vendor's spec",
        None,
    )]);
    let summary = resume(&f, &plan, &blocked).await;
    assert_eq!(summary.outcome.as_deref(), Some("held"), "{summary:?}");
    support::release(
        &f.store,
        f.fid,
        FindingJobKind::Fix,
        ReleaseAction::Continue,
    )
    .await;
    let plan = pending_resume(&f).await;
    let resumed = reviewed_worker(vec![
        Act::Continue,
        Act::ReviewJudging(CLEAN, None),
        Act::Answer,
        Act::Review(CLEAN),
    ]);

    let summary = resume(&f, &plan, &resumed).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    let runs = resumed.runs();
    assert_eq!(runs.len(), 4, "{runs:?}");
    assert_eq!(
        runs[1].session,
        review_dir(&runs[0].session, summary.job_id, 2),
        "the chain's second round, the first of the new pass"
    );
    assert!(
        runs[1].prompt.contains("the sibling parser still breaks"),
        "round 1 is shown the issue owed before the report: {}",
        runs[1].prompt
    );
    assert!(
        runs[2].prompt.starts_with("answer")
            && runs[2].prompt.contains("the sibling parser still breaks"),
        "{}",
        runs[2].prompt
    );
}

/// A curator killed at its cap in the middle of a rebase leaves none in
/// progress once its tree is put back: the owed curation's own rebase
/// would fail on it.
#[tokio::test]
async fn a_curator_killed_mid_rebase_leaves_no_rebase_behind() {
    let bins = support::FakeBins::acquire("fix-curate-killed-rebase");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let mut f = reviewed_fixture("fix-curate-killed-rebase", 7).await;
    f.cfg.review_curate = true;
    let worker = reviewed_worker(vec![
        Act::Fix,
        Act::Review(BLOCKING),
        Act::Answer,
        Act::Review(CLEAN),
        Act::Curate(Curation::KilledMidRebase),
    ]);
    let summary = fix(&f, &worker).await;
    assert_eq!(summary.outcome.as_deref(), Some("suspended"), "{summary:?}");
    let tree = worker.runs()[0].tree.clone();
    let rebase = git(&tree, &["rev-parse", "--git-path", "rebase-merge"]);
    let rebase = tree.join(rebase.trim());
    assert!(!rebase.exists(), "{} left behind", rebase.display());
    let plan = pending_resume(&f).await;
    let resumed = reviewed_worker(vec![Act::Curate(Curation::Squash)]);

    let summary = resume(&f, &plan, &resumed).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    assert_eq!(shipped_commits(&f), ["fix: the real bug, curated"]);
}

/// While the review is on, a finished fix ships only through it. When the
/// check that it is ready to review cannot count its commits (git failed),
/// no review runs and nothing is pushed: the attempt ends as the daemon's
/// failure, kept at its step, even if git answers again by the time a
/// push would have run.
#[tokio::test]
async fn a_fix_the_review_could_not_check_is_not_pushed_unreviewed() {
    let real_bwrap = std::process::Command::new("sh")
        .args(["-c", "command -v bwrap"])
        .output()
        .unwrap();
    let real_bwrap = String::from_utf8(real_bwrap.stdout)
        .unwrap()
        .trim()
        .to_owned();
    let bins = support::FakeBins::acquire("fix-review-git-fails");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-review-git-fails", 7).await;
    let marker = f.cfg.work_root.join("fail-next-log");
    // The jailed `git log --oneline <range>` in the job repo fails once,
    // after the fixer armed it; every other jailed command is the real one.
    bins.script(
        "bwrap",
        &format!(
            "case \" $* \" in *\" log --oneline \"*) if [ -e '{m}' ]; then \
             rm -f '{m}'; exit 1; fi;; esac\nexec '{real_bwrap}' \"$@\"",
            m = marker.display()
        ),
    );
    let armed = marker.clone();
    let next = std::sync::atomic::AtomicUsize::new(0);
    let worker = ScriptedBackend::seeing(move |run| {
        let tree = run.tree.as_path();
        assert_eq!(
            next.fetch_add(1, std::sync::atomic::Ordering::SeqCst),
            0,
            "no reviewer"
        );
        std::fs::write(tree.join("FIX.md"), "fixed\n").unwrap();
        git(tree, &["add", "FIX.md"]);
        git(tree, &["commit", "-m", "fix: the real bug"]);
        std::fs::write(tree.join("PR-DESCRIPTION.md"), "the body").unwrap();
        std::fs::write(&armed, "").unwrap();
        support::done_with_transcript(tree)
    });

    let summary = fix(&f, &worker).await;

    assert_eq!(summary.outcome.as_deref(), Some("requeued"), "{summary:?}");
    assert!(
        summary.failure.as_deref().is_some_and(
            |f| f.starts_with("git could not answer: its commits could not be counted")
        ),
        "{summary:?}"
    );
    assert!(
        !bins.called_with("gh", "create"),
        "nothing is pushed unreviewed"
    );
}

/// A fix whose commits bring Git LFS in (a `.gitattributes` assigning
/// `filter=lfs`, on a default branch without it) is not pushed: the
/// pointers it committed would ship without their objects, which never
/// leave its job repo. It fails before anything goes out, under one key
/// whatever the commit, so its streak reaches the hold.
#[tokio::test]
async fn a_fix_whose_commits_bring_in_git_lfs_is_not_pushed() {
    let bins = support::FakeBins::acquire("fix-brings-lfs");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = fixture("fix-brings-lfs").await;
    route_push(&f, None);
    let origin = git(&f.repo_dir, &["remote", "get-url", "origin"]);
    let origin = std::path::Path::new(origin.trim()).to_owned();
    let mut outcomes = Vec::new();
    for attempt in 0..3 {
        let worker = ScriptedBackend::new(move |tree| {
            std::fs::write(
                tree.join(".gitattributes"),
                "*.bin filter=lfs diff=lfs merge=lfs -text\n",
            )
            .unwrap();
            std::fs::write(tree.join("FIX.md"), format!("fixed {attempt}\n")).unwrap();
            git(tree, &["add", ".gitattributes", "FIX.md"]);
            git(tree, &["commit", "-m", "fix: the real bug"]);
            std::fs::write(tree.join("PR-DESCRIPTION.md"), "the body").unwrap();
            support::done()
        });

        let summary = fix(&f, &worker).await;

        let failure = summary.failure.as_deref().unwrap_or_default();
        assert!(
            failure.starts_with("its commits use Git LFS: .gitattributes assigns filter=lfs"),
            "{summary:?}"
        );
        outcomes.push(summary.outcome.unwrap());
    }

    assert_eq!(outcomes, ["requeued", "requeued", "held"]);
    let hold = held(&f).await.expect("held at the limit");
    assert!(
        hold.detail
            .contains("its commits use Git LFS: .gitattributes assigns filter=lfs"),
        "the failure, with its commit, in the detail: {hold:?}"
    );
    assert!(!bins.called_with("gh", "create"), "{:?}", bins.calls());
    let pushed = git(
        &origin,
        &["log", "--all", "--format=%H", "--", ".gitattributes"],
    );
    assert_eq!(pushed, "", "nothing is pushed");
}

/// Age every job of the fixture's by a day: a kept publish is retried once
/// its wait is over.
async fn age_jobs(f: &Fixture) {
    let pool =
        sqlx::SqlitePool::connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&f.db))
            .await
            .unwrap();
    sqlx::query("UPDATE jobs SET finished_at = finished_at - ?1")
        .bind(24 * 60 * 60_000_i64)
        .execute(&pool)
        .await
        .unwrap();
}

/// A finished, reviewed fix whose commits cannot be fetched from its job
/// repo once (the jailed `upload-pack` fails, as a full disk, a timeout or
/// bwrap failing would) is not pushed, and not lost: nothing is wrong with
/// the work, so the attempt is kept to publish, its tree with it, and its
/// retry ships it at its publish, running no model.
#[tokio::test]
async fn a_fix_whose_commits_could_not_be_fetched_once_ships_on_its_retry() {
    let bins = support::FakeBins::acquire("fix-snapshot-fails-once");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-snapshot-fails-once", 3).await;
    let failed = f.db.with_file_name("upload-pack-failed");
    bins.script(
        "bwrap",
        &format!(
            "case \" $* \" in *\" upload-pack \"*) [ -e '{failed}' ] || {{ touch '{failed}'; \
             exit 1; }};; esac\nexec '{}' \"$@\"",
            support::real_bwrap(),
            failed = failed.display()
        ),
    );
    let worker = reviewed_worker(vec![Act::Fix, Act::Review(CLEAN)]);

    let kept = fix(&f, &worker).await;

    let failure = kept.failure.as_deref().unwrap_or_default();
    assert!(
        failure.starts_with("its commits could not be listed"),
        "{kept:?}"
    );
    assert!(!bins.called_with("gh", "create"), "nothing is pushed");
    assert_eq!(checkpoint(&f).await, kept.job_id, "kept to publish");
    assert!(worker.runs()[0].tree.exists(), "with its tree");
    assert_waits(&f).await;
    age_jobs(&f).await;
    let plan = pending_resume(&f).await;
    assert_eq!(plan.anticipated(), 0, "the budget gate reserves nothing");
    let retry = reviewed_worker(vec![]);

    let shipped = resume(&f, &plan, &retry).await;

    assert_eq!(shipped.outcome.as_deref(), Some("pr_open"), "{shipped:?}");
    assert!(retry.runs().is_empty(), "no model ran");
    assert_eq!(shipped_subject(&f), "fix: the real bug");
}

/// A ref lock under the chain's refs in the clone, left by a daemon
/// killed during a snapshot's fetch, does not fail the publish: the
/// daemon, holding the clone, removes it as stale, and the fix ships.
#[tokio::test]
async fn a_stale_lock_on_the_chains_refs_does_not_stop_its_publish() {
    let bins = support::FakeBins::acquire("fix-stale-ref-lock");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = fixture("fix-stale-ref-lock").await;
    route_push(&f, None);
    let clone = f.repo_dir.clone();
    let worker = ScriptedBackend::new(move |tree| {
        std::fs::write(tree.join("FIX.md"), "fixed\n").unwrap();
        git(tree, &["add", "-A"]);
        git(tree, &["commit", "-m", "fix: the real bug"]);
        std::fs::write(tree.join("PR-DESCRIPTION.md"), "the body").unwrap();
        let chain = tree.parent().unwrap().file_name().unwrap();
        let refs = clone.join(".git/refs/hunter/chains").join(chain);
        std::fs::create_dir_all(&refs).unwrap();
        std::fs::write(refs.join("HEAD.lock"), "").unwrap();
        support::done()
    });

    let summary = fix(&f, &worker).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    assert_eq!(shipped_subject(&f), "fix: the real bug");
}

/// A fix whose commits can never be fetched fails the same way however
/// git's words differ from one try to the next: kept to publish each time,
/// counted under one key as a refused publish is, the sixth in a row holds
/// it, git's output in the detail. Only the first attempt runs the fixer;
/// its retries publish. So does the operator's `continue` once git answers
/// again: no change to the work could have helped, so no worker runs and
/// nothing is reserved for one.
#[tokio::test]
async fn repeated_unfetchable_commits_reach_the_hold() {
    // Before the stand-in is on the `PATH`, where it would find itself.
    let real = support::real_bwrap();
    let bins = support::FakeBins::acquire("fix-snapshot-fails-again");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = fixture("fix-snapshot-fails-again").await;
    route_push(&f, None);
    bins.script(
        "bwrap",
        &format!(
            "case \" $* \" in *\" upload-pack \"*) echo \"upload-pack failed in $$\" >&2; \
             exit 1;; esac\nexec '{real}' \"$@\""
        ),
    );
    let worker = reviewed_worker(vec![Act::Fix]);
    let mut outcomes = vec![fix(&f, &worker).await.outcome.unwrap()];
    for _ in 0..5 {
        age_jobs(&f).await;
        let plan = pending_resume(&f).await;
        outcomes.push(
            resume(&f, &plan, &reviewed_worker(vec![]))
                .await
                .outcome
                .unwrap(),
        );
    }

    assert_eq!(
        outcomes.iter().map(String::as_str).collect::<Vec<_>>(),
        [
            "requeued", "requeued", "requeued", "requeued", "requeued", "held"
        ],
    );
    assert_eq!(worker.runs().len(), 1, "the fixer ran once");
    let hold = held(&f).await.expect("held at the limit");
    assert!(hold.detail.contains("upload-pack failed in"), "{hold:?}");
    assert!(!bins.called_with("gh", "create"), "nothing is pushed");

    bins.script("bwrap", &format!("exec '{real}' \"$@\""));
    support::release(
        &f.store,
        f.fid,
        FindingJobKind::Fix,
        ReleaseAction::Continue,
    )
    .await;
    let plan = pending_resume(&f).await;
    assert_eq!(plan.anticipated(), 0, "nothing reserved for a worker");
    let continued = reviewed_worker(vec![]);
    let shipped = resume(&f, &plan, &continued).await;
    assert_eq!(shipped.outcome.as_deref(), Some("pr_open"), "{shipped:?}");
    assert!(continued.runs().is_empty(), "no worker ran");
}

/// With the review off, a fixer killed after it committed ships as it
/// stands; when git in the clone then cannot check its commits for Git
/// LFS (the daemon's failure), it is not kept to publish: its work is not
/// finished, and the next attempt starts it over.
#[tokio::test]
async fn an_unfinished_fix_whose_commits_could_not_be_checked_is_not_kept() {
    let real_git = support::real_git();
    let bins = support::FakeBins::acquire("fix-unfinished-unchecked");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let mut f = fixture("fix-unfinished-unchecked").await;
    f.cfg.review_max_rounds = 0;
    route_push(&f, None);
    // Once the fixer has run: the tree's own check of its base goes through.
    let broken = f.db.with_file_name("grep-broken");
    bins.script(
        "git",
        &format!(
            "case \" $* \" in *\" grep \"*.gitattributes*) [ -e '{}' ] && {{ echo 'grep broke' >&2; \
             exit 2; }};; esac\nexec '{real_git}' \"$@\"",
            broken.display()
        ),
    );
    let killed = ScriptedBackend::new(move |tree| {
        std::fs::write(&broken, "").unwrap();
        std::fs::write(tree.join("FIX.md"), "fixed\n").unwrap();
        git(tree, &["add", "-A"]);
        git(tree, &["commit", "-m", "fix: the real bug"]);
        std::fs::write(tree.join("PR-DESCRIPTION.md"), "the body").unwrap();
        hunter::types::RunResult {
            exit_code: None,
            killed_reason: Some("memory".to_owned()),
            ..support::done_with_transcript(tree)
        }
    });

    let summary = fix(&f, &killed).await;

    assert!(
        summary
            .failure
            .as_deref()
            .is_some_and(|f| f.starts_with("its commits could not be checked for Git LFS")),
        "{summary:?}"
    );
    assert_ne!(checkpoint(&f).await, summary.job_id, "not kept to publish");
    assert!(!bins.called_with("gh", "create"), "nothing is pushed");
}

/// bwrap failing for good from a finished, reviewed fix's snapshot on:
/// the attempt is kept to publish, and so is its retry, whose own reads of
/// its tree git cannot answer at its publish. Neither "no commits" nor a
/// changed tree is read into that, so the work is never lost: once the
/// jail runs again, the fix ships, running no model.
#[tokio::test]
async fn a_fix_kept_while_its_jail_fails_stays_kept_until_it_ships() {
    let bins = support::FakeBins::acquire("fix-jail-breaks");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-jail-breaks", 3).await;
    let (broken, healed) = (
        f.db.with_file_name("jail-broken"),
        f.db.with_file_name("jail-healed"),
    );
    bins.script(
        "bwrap",
        &format!(
            "if [ ! -e '{healed}' ]; then case \" $* \" in *\" upload-pack \"*) touch '{broken}';; \
             esac; [ -e '{broken}' ] && exit 1; fi\nexec '{}' \"$@\"",
            support::real_bwrap(),
            healed = healed.display(),
            broken = broken.display()
        ),
    );
    let worker = reviewed_worker(vec![Act::Fix, Act::Review(CLEAN)]);
    let kept = fix(&f, &worker).await;
    assert!(
        kept.failure
            .as_deref()
            .is_some_and(|f| f.starts_with("its commits could not be listed")),
        "{kept:?}"
    );
    age_jobs(&f).await;
    let plan = pending_resume(&f).await;
    let retry = reviewed_worker(vec![]);

    let again = resume(&f, &plan, &retry).await;

    assert!(
        again
            .failure
            .as_deref()
            .is_some_and(|f| f.starts_with("git could not answer at the publish:")),
        "{again:?}"
    );
    assert_eq!(checkpoint(&f).await, again.job_id, "kept to publish again");
    assert!(worker.runs()[0].tree.exists(), "with its tree");
    assert!(retry.runs().is_empty(), "no model ran");
    assert_waits(&f).await;
    std::fs::write(&healed, "").unwrap();
    age_jobs(&f).await;
    let plan = pending_resume(&f).await;
    let last = reviewed_worker(vec![]);
    let shipped = resume(&f, &plan, &last).await;
    assert_eq!(shipped.outcome.as_deref(), Some("pr_open"), "{shipped:?}");
    assert!(last.runs().is_empty(), "no model ran");
    assert_eq!(shipped_subject(&f), "fix: the real bug");
}

/// A fix whose PR the forge refused once is kept to publish; its retry
/// finds the job repo's config cannot be written (a full disk, here a
/// directory in its place), so no jailed git runs: kept to publish again,
/// not failed for want of commits, with the cause named in the failure,
/// the job's notes, the event and, at the limit, the hold; shipped once
/// it can be written and the hold is continued.
#[tokio::test]
async fn a_kept_fix_whose_job_config_cannot_be_written_is_kept_again() {
    let bins = support::FakeBins::acquire("fix-job-config-unwritable");
    let f = reviewed_fixture("fix-job-config-unwritable", 3).await;
    let refused = f.db.with_file_name("pr-refused");
    bins.script(
        "gh",
        &format!(
            "case \"$*\" in *create*) [ -e '{r}' ] || {{ touch '{r}'; echo 'HTTP 500' >&2; \
             exit 1; }};; esac\necho https://github.com/acme/widget/pull/42",
            r = refused.display()
        ),
    );
    let worker = reviewed_worker(vec![Act::Fix, Act::Review(CLEAN)]);
    let kept = fix(&f, &worker).await;
    assert!(
        kept.failure
            .as_deref()
            .is_some_and(|f| f.starts_with("PR create failed")),
        "{kept:?}"
    );
    let config = f.repo_dir.join(".git").join("hunter-job-config");
    std::fs::remove_file(&config).unwrap();
    std::fs::create_dir_all(config.join("in-the-way")).unwrap();
    age_jobs(&f).await;
    let plan = pending_resume(&f).await;
    let retry = reviewed_worker(vec![]);

    let again = resume(&f, &plan, &retry).await;

    assert!(
        again
            .failure
            .as_deref()
            .is_some_and(|f| f.starts_with("git could not answer at the publish:")),
        "{again:?}"
    );
    assert_eq!(checkpoint(&f).await, again.job_id, "kept to publish again");
    assert!(retry.runs().is_empty(), "no model ran");
    // What keeps the jail from running is named, not only that git could
    // not answer: in the failure, the job's notes, the event and the hold.
    let cause = "hunter-job-config";
    assert!(
        again.failure.as_deref().is_some_and(|f| f.contains(cause)),
        "{again:?}"
    );
    let kept = f
        .store
        .checkpoint_job(f.fid, FindingJobKind::Fix)
        .await
        .unwrap()
        .expect("kept");
    assert!(
        kept.notes.as_deref().is_some_and(|n| n.contains(cause)),
        "{kept:?}"
    );
    let events = f.store.recent_events(50).await.unwrap();
    assert!(
        events
            .iter()
            .any(|e| e.message.contains("git could not answer") && e.message.contains(cause)),
        "{events:?}"
    );
    while held(&f).await.is_none() {
        age_jobs(&f).await;
        let plan = pending_resume(&f).await;
        resume(&f, &plan, &reviewed_worker(vec![])).await;
    }
    let hold = held(&f).await.expect("held");
    assert!(hold.detail.contains(cause), "{hold:?}");
    std::fs::remove_dir_all(&config).unwrap();
    support::release(
        &f.store,
        f.fid,
        FindingJobKind::Fix,
        ReleaseAction::Continue,
    )
    .await;
    let plan = pending_resume(&f).await;
    let shipped = resume(&f, &plan, &reviewed_worker(vec![])).await;
    assert_eq!(shipped.outcome.as_deref(), Some("pr_open"), "{shipped:?}");
    assert_eq!(shipped_subject(&f), "fix: the real bug");
}

/// bwrap failing on its own (exit 1, saying so) for the one jailed read of
/// which branch `HEAD` is on, on the retry of a fix whose PR the forge
/// refused: that is no detached `HEAD`, so no tree that changed since its
/// verdict and no new review on a retry planned as free. The retry is
/// kept to publish again, running no model, and the next one ships.
#[tokio::test]
async fn a_jail_failing_on_heads_branch_is_no_detached_head() {
    let bins = support::FakeBins::acquire("fix-branch-read-fails");
    let f = reviewed_fixture("fix-branch-read-fails", 3).await;
    let refused = f.db.with_file_name("pr-refused");
    bins.script(
        "gh",
        &format!(
            "case \"$*\" in *create*) [ -e '{r}' ] || {{ touch '{r}'; echo 'HTTP 500' >&2; \
             exit 1; }};; esac\necho https://github.com/acme/widget/pull/42",
            r = refused.display()
        ),
    );
    let (armed, fired) = (
        f.db.with_file_name("jail-armed"),
        f.db.with_file_name("jail-fired"),
    );
    bins.script(
        "bwrap",
        &format!(
            "case \" $* \" in *\" symbolic-ref \"*) if [ -e '{a}' ] \
             && [ ! -e '{f}' ]; then touch '{f}'; echo 'bwrap: Creating new namespace failed: \
             Resource temporarily unavailable' >&2; exit 1; fi;; esac\nexec '{}' \"$@\"",
            support::real_bwrap(),
            a = armed.display(),
            f = fired.display()
        ),
    );
    let worker = reviewed_worker(vec![Act::Fix, Act::Review(CLEAN)]);
    let kept = fix(&f, &worker).await;
    assert!(
        kept.failure
            .as_deref()
            .is_some_and(|f| f.starts_with("PR create failed")),
        "{kept:?}"
    );
    age_jobs(&f).await;
    let plan = pending_resume(&f).await;
    assert_eq!(plan.anticipated(), 0, "planned as free");
    std::fs::write(&armed, "").unwrap();
    let retry = reviewed_worker(vec![]);

    let again = resume(&f, &plan, &retry).await;

    assert!(fired.exists(), "the jail failed on the branch read");
    assert!(
        again
            .failure
            .as_deref()
            .is_some_and(|f| f.starts_with("git could not answer at the publish:")),
        "{again:?}"
    );
    assert!(retry.runs().is_empty(), "no reviewer ran");
    assert_eq!(checkpoint(&f).await, again.job_id, "kept to publish again");
    age_jobs(&f).await;
    let plan = pending_resume(&f).await;
    let shipped = resume(&f, &plan, &reviewed_worker(vec![])).await;
    assert_eq!(shipped.outcome.as_deref(), Some("pr_open"), "{shipped:?}");
}

/// A repo registered with credentials in its URL
/// (`https://user:token@host/…`) is fetched and pushed with them, but no
/// worker gets them: neither the job repo's `origin` nor the daemon's
/// config for it (which a reviewer's sandbox shows as `.git/config`) holds
/// the token, nor anything else under the chain's workspace, nor the
/// prompt.
#[tokio::test]
async fn a_token_in_the_repos_url_reaches_no_worker() {
    const TOKEN_URL: &str = "https://x-access-token:SECRETTOKEN@github.com/acme/widget.git";
    let bins = support::FakeBins::acquire("fix-token-url");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let mut f = fixture_on("fix-token-url", TOKEN_URL, ForgeName::Github).await;
    f.cfg.review_max_rounds = 0;
    // As `git clone` stores it, and routed to the fixture's origin.
    let origin = support::local_origin(&f.repo_dir);
    git(
        &f.repo_dir,
        &["config", &format!("url.{origin}.insteadOf"), TOKEN_URL],
    );
    git(
        &f.repo_dir,
        &["config", "--replace-all", "remote.origin.url", TOKEN_URL],
    );
    // What the worker could read, looked at while it runs: every file
    // under the chain's workspace root, its tree's `.git/config` included.
    let seen = std::sync::Arc::new(std::sync::Mutex::new((0, Vec::new(), String::new())));
    let saw = std::sync::Arc::clone(&seen);
    let worker = ScriptedBackend::seeing(move |run| {
        let done = run_act(run, 0, Act::Fix);
        let mut seen = saw.lock().unwrap();
        seen.2 = std::fs::read_to_string(run.tree.join(".git/config")).unwrap();
        if run.prompt.contains("SECRETTOKEN") {
            seen.1.push("the prompt".to_owned());
        }
        let mut dirs = vec![run.tree.parent().unwrap().to_owned()];
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                let meta = std::fs::symlink_metadata(&path).unwrap();
                if meta.is_dir() {
                    dirs.push(path);
                } else if meta.is_file() {
                    seen.0 += 1;
                    let bytes = std::fs::read(&path).unwrap_or_default();
                    if String::from_utf8_lossy(&bytes).contains("SECRETTOKEN") {
                        seen.1.push(path.display().to_string());
                    }
                }
            }
        }
        done
    });

    let summary = fix(&f, &worker).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    assert_eq!(
        shipped_subject(&f),
        "fix: the real bug",
        "pushed with the token"
    );
    let (files, leaks, tree_config) = seen.lock().unwrap().clone();
    assert!(files > 0);
    assert_eq!(leaks, Vec::<String>::new(), "the token is there");
    assert!(
        tree_config.contains("https://github.com/acme/widget.git"),
        "{tree_config}"
    );
    let job_config = std::fs::read_to_string(f.repo_dir.join(".git/hunter-job-config")).unwrap();
    assert!(!job_config.contains("SECRETTOKEN"), "{job_config}");
}

/// A tag named `HEAD` upstream (one push still accepts), copied into
/// every job repo with the clone's tags, takes nothing from the read of
/// the branch `HEAD` is on: the fix is reviewed and ships.
#[tokio::test]
async fn a_tag_named_head_upstream_does_not_stop_a_fix() {
    let bins = support::FakeBins::acquire("fix-tag-named-head");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-tag-named-head", 3).await;
    let head = git(&f.repo_dir, &["rev-parse", "HEAD"]);
    git(&f.repo_dir, &["update-ref", "refs/tags/HEAD", head.trim()]);
    let worker = reviewed_worker(vec![Act::Fix, Act::Review(CLEAN)]);

    let summary = fix(&f, &worker).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    assert_eq!(shipped_subject(&f), "fix: the real bug");
}

/// A tag upstream named as the clone's remote-tracking branch
/// (`origin/main`), which git would prefer for the short name, is not
/// what a fix is made at: its tree starts at the default branch.
#[tokio::test]
async fn a_tag_named_origin_main_is_not_a_fixs_base() {
    let bins = support::FakeBins::acquire("fix-tag-origin-main");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = fixture("fix-tag-origin-main").await;
    route_push(&f, None);
    let main = git(&f.repo_dir, &["rev-parse", "refs/remotes/origin/main"]);
    let elsewhere = git(
        &f.repo_dir,
        &[
            "commit-tree",
            "-m",
            "elsewhere",
            &format!("{}^{{tree}}", main.trim()),
        ],
    );
    git(
        &f.repo_dir,
        &["update-ref", "refs/tags/origin/main", elsewhere.trim()],
    );
    let base = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    let seen = std::sync::Arc::clone(&base);
    let worker = ScriptedBackend::new(move |tree| {
        *seen.lock().unwrap() = git(tree, &["rev-parse", "HEAD"]);
        support::done()
    });

    fix(&f, &worker).await;

    assert_eq!(base.lock().unwrap().trim(), main.trim());
}

/// The jail failing once on the read of the tree before a review round
/// is no failed round: no reviewer runs, nothing ships with a review
/// missing, and the attempt is kept at the round, the daemon's failure,
/// whose retry reviews and ships.
#[tokio::test]
async fn an_unread_tree_before_a_review_keeps_the_round() {
    let real = support::real_bwrap();
    let bins = support::FakeBins::acquire("fix-round-unread-before");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-round-unread-before", 3).await;
    let counter = f.db.with_file_name("branch-reads");
    support::bwrap_failing_branch_reads(&bins, &real, &counter, &[1]);
    let worker = reviewed_worker(vec![Act::Fix]);

    let kept = fix(&f, &worker).await;

    assert!(
        kept.failure
            .as_deref()
            .is_some_and(|f| f.starts_with("git could not answer: HEAD's branch")),
        "{kept:?}"
    );
    assert_eq!(worker.runs().len(), 1, "no reviewer ran");
    assert_eq!(checkpoint(&f).await, kept.job_id, "kept at the round");
    assert!(!bins.called_with("gh", "create"), "nothing ships");
    let plan = pending_resume(&f).await;
    let shipped = resume(&f, &plan, &reviewed_worker(vec![Act::Review(CLEAN)])).await;
    assert_eq!(shipped.outcome.as_deref(), Some("pr_open"), "{shipped:?}");
    assert_eq!(pr_body(&bins), "the body", "a completed review");
}

/// A jail that keeps failing on the tree's reads, cycle after cycle: each
/// attempt is kept at the round, counted under `git could not answer`, so
/// each moves the finding's work on, the loop guard never trips, and the
/// third holds the fix ([`support::guard_events`]).
#[tokio::test]
async fn an_unread_tree_every_cycle_holds_the_fix_without_tripping_the_guard() {
    let real = support::real_bwrap();
    let bins = support::FakeBins::acquire("fix-round-unread-cycles");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-round-unread-cycles", 3).await;
    let counter = f.db.with_file_name("branch-reads");
    let always: Vec<u32> = (1..=50).collect();
    support::bwrap_failing_branch_reads(&bins, &real, &counter, &always);
    let worker = reviewed_worker(vec![Act::Fix]);

    let ran = support::run_cycles(&mut support::jobs(&f.store), &f.cfg, &worker).await;

    let report = held(&f).await.expect("held").detail;
    assert!(report.contains("git could not answer"), "{report}");
    assert_eq!(worker.runs().len(), 1, "the fixer alone ran: {ran:?}");
    assert_eq!(support::guard_events(&f.store).await, Vec::<String>::new());
}

/// The jail failing once on the read of the tree after the reviewer ran:
/// read once more, it answers, and the round stands, as clean as the
/// reviewer found it, and ships.
#[tokio::test]
async fn an_unread_tree_after_a_review_is_read_again() {
    let real = support::real_bwrap();
    let bins = support::FakeBins::acquire("fix-round-reread");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-round-reread", 3).await;
    let counter = f.db.with_file_name("branch-reads");
    support::bwrap_failing_branch_reads(&bins, &real, &counter, &[2]);
    let worker = reviewed_worker(vec![Act::Fix, Act::Review(CLEAN)]);

    let summary = fix(&f, &worker).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    assert_eq!(worker.runs().len(), 2);
    assert_eq!(pr_body(&bins), "the body", "a completed review");
}

/// The jail failing on both reads of the tree after the reviewer ran: the
/// round is no changed tree, and the attempt is kept at it, the daemon's
/// failure, its reviewer's spend and work counted; its retry puts the
/// tree back, has the round again, its reviewer too, and ships.
#[tokio::test]
async fn an_unread_tree_after_a_review_keeps_the_round() {
    let real = support::real_bwrap();
    let bins = support::FakeBins::acquire("fix-round-unread-after");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-round-unread-after", 3).await;
    let counter = f.db.with_file_name("branch-reads");
    support::bwrap_failing_branch_reads(&bins, &real, &counter, &[2, 3]);
    let worker = reviewed_worker(vec![Act::Fix, Act::Review(CLEAN)]);

    let kept = fix(&f, &worker).await;

    assert_eq!(worker.runs().len(), 2, "the reviewer ran");
    assert!(
        kept.failure
            .as_deref()
            .is_some_and(|f| f.starts_with("git could not answer: HEAD's branch")),
        "{kept:?}"
    );
    assert_eq!(checkpoint(&f).await, kept.job_id, "kept at the round");
    assert!(!bins.called_with("gh", "create"), "nothing ships");
    // The reviewer's spend and work are the kept job's, beside its
    // fixer's: each run here worked all it spent (1,000 tokens).
    let recorded: (Option<i64>, Option<i64>) =
        sqlx::query_as("SELECT tokens_new, tokens_worked FROM jobs WHERE id = ?1")
            .bind(kept.job_id)
            .fetch_one(&support::open_pool(&f.db).await)
            .await
            .unwrap();
    assert_eq!(recorded, (Some(2_000), Some(2_000)));
    let plan = pending_resume(&f).await;
    let retry = reviewed_worker(vec![Act::Review(CLEAN)]);
    let shipped = resume(&f, &plan, &retry).await;
    assert_eq!(shipped.outcome.as_deref(), Some("pr_open"), "{shipped:?}");
    assert_eq!(retry.runs().len(), 1, "the round's reviewer ran again");
    assert_eq!(pr_body(&bins), "the body", "a completed review");
}

/// Only the jailed count of the fixer's commits (`log --oneline`) fails
/// once it finished: that is no fix without commits. The attempt is kept
/// at its implementation, the daemon's failure, and its retry, at once,
/// reviews and ships the fixer's work.
#[tokio::test]
async fn a_finished_fix_whose_commits_git_could_not_count_is_kept() {
    let bins = support::FakeBins::acquire("fix-count-fails");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-count-fails", 3).await;
    let healed = f.db.with_file_name("count-healed");
    bins.script(
        "bwrap",
        &format!(
            "case \" $* \" in *\" log --oneline \"*) [ -e '{healed}' ] || exit 1;; esac\n\
             exec '{}' \"$@\"",
            support::real_bwrap(),
            healed = healed.display()
        ),
    );
    let worker = reviewed_worker(vec![Act::Fix]);

    let kept = fix(&f, &worker).await;

    assert!(
        kept.failure.as_deref().is_some_and(
            |f| f.starts_with("git could not answer: its commits could not be counted")
        ),
        "{kept:?}"
    );
    assert_eq!(checkpoint(&f).await, kept.job_id, "kept at its step");
    assert!(worker.runs()[0].tree.exists(), "with its tree");
    assert!(!bins.called_with("gh", "create"), "nothing is pushed");
    std::fs::write(&healed, "").unwrap();
    let plan = pending_resume(&f).await;
    let retry = reviewed_worker(vec![Act::Continue, Act::Review(CLEAN)]);
    let shipped = resume(&f, &plan, &retry).await;
    assert_eq!(shipped.outcome.as_deref(), Some("pr_open"), "{shipped:?}");
    assert_eq!(shipped_subject(&f), "fix: the real bug");
}

/// Each entry of the review file stands on its own. A malformed one (no
/// summary) is dropped without taking the others with it, and one whose
/// `blocking` is not a boolean is taken as blocking: the reviewer's issues
/// still go back to the fixer, and its follow-ups still ship.
#[tokio::test]
async fn a_malformed_review_entry_does_not_discard_the_others() {
    const MIXED: &str = r#"[
      {"kind": "incomplete", "blocking": "true", "file": "src/lib.rs", "line": 7,
       "summary": "the sibling parser still breaks", "detail": "parse_b too"},
      {"kind": "follow-up", "file": "src/feed.rs",
       "summary": "the other feeds parse dates the same broken way"},
      {"kind": "follow-up", "blocking": false, "summary": "no place given"},
      {"title": "no summary here"}
    ]"#;
    let bins = support::FakeBins::acquire("fix-review-malformed");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-review-malformed", 7).await;
    let worker = reviewed_worker(vec![
        Act::Fix,
        Act::Review(MIXED),
        Act::Answer,
        Act::Review(CLEAN),
    ]);

    let summary = fix(&f, &worker).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    let runs = worker.runs();
    assert_eq!(runs.len(), 4, "fix, review, answer, review");
    assert!(
        runs[2].prompt.contains("the sibling parser still breaks"),
        "{}",
        runs[2].prompt
    );
    assert!(
        !runs[2].prompt.contains("the other feeds"),
        "{}",
        runs[2].prompt
    );
    let body = pr_body(&bins);
    assert!(!body.contains("failed"), "{body}");
    assert!(
        body.contains("the other feeds parse dates the same broken way"),
        "{body}"
    );
    assert!(
        body.contains(
            "- [blocking] **the other feeds parse dates the same broken way** (`src/feed.rs`)"
        ),
        "no line, so only its file: {body}"
    );
    assert!(
        body.contains("- **no place given**\n"),
        "no place at all: {body}"
    );
}

/// The fixture's fix as reviewed with one answer, then curated `how`:
/// four review runs, then the curation, with curation on.
async fn curated(label: &str, how: Curation) -> (Fixture, ScriptedBackend, support::FakeBins) {
    let bins = support::FakeBins::acquire(label);
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let mut f = reviewed_fixture(label, 7).await;
    f.cfg.review_curate = true;
    let worker = reviewed_worker(vec![
        Act::Fix,
        Act::Review(BLOCKING),
        Act::Answer,
        Act::Review(CLEAN),
        Act::Curate(how),
    ]);
    let summary = fix(&f, &worker).await;
    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    (f, worker, bins)
}

/// The commits the fix branch has on origin beyond `main`, newest first.
fn shipped_commits(f: &Fixture) -> Vec<String> {
    let origin = git(&f.repo_dir, &["remote", "get-url", "origin"]);
    let range = format!("main..{BRANCH}");
    git(
        std::path::Path::new(origin.trim()),
        &["log", "--format=%s", &range],
    )
    .lines()
    .map(str::to_owned)
    .collect()
}

/// A review that ends in a ship hands the fixer its own session once more
/// to curate the step-by-step history. A rewrite whose tree is exactly the
/// reviewed one ships in place of the original commits, under the title
/// the description gives, which the rewritten commits do not change.
#[tokio::test]
async fn a_curated_history_of_the_reviewed_tree_ships() {
    let (f, worker, bins) = curated("fix-curate-ok", Curation::Squash).await;

    let runs = worker.runs();
    assert_eq!(runs.len(), 5, "the review, then one curation");
    let transcript = runs[0].session.join("session.jsonl");
    assert_eq!(runs[4].resume_from.as_deref(), Some(transcript.as_path()));
    assert_eq!(shipped_commits(&f), ["fix: the real bug, curated"]);
    assert_eq!(pr_title(&bins), RETITLED);
    let events = f.store.recent_events(30).await.unwrap();
    assert!(
        events
            .iter()
            .any(|e| e.message.contains("2 commits rewritten into 1")),
        "{events:?}"
    );
}

/// A curation that changes the tree, or anything besides the history (the
/// description, an untracked file), or a curator that ends early for any
/// reason but its grant (a failed run, a wall-clock kill), is thrown away:
/// the branch goes back to the reviewed commit and the original commits
/// ship. Only a grant that runs out owes the curation. It costs the fix
/// nothing else.
#[tokio::test]
async fn a_curation_that_changes_the_tree_ships_the_original_commits() {
    for how in [
        Curation::ChangeTree,
        Curation::EditsDescription,
        Curation::LeavesFile,
        Curation::Ends(Ending::Failed),
        Curation::Ends(Ending::Wallclock),
    ] {
        let (f, worker, bins) = curated("fix-curate-rejected", how).await;

        assert_eq!(
            shipped_commits(&f),
            ["fix: the sibling parser too", "fix: the real bug"],
            "{how:?}"
        );
        let events = f.store.recent_events(30).await.unwrap();
        assert!(
            events
                .iter()
                .any(|e| e.message.contains("curation: rejected")),
            "{how:?}: {events:?}"
        );
        assert_eq!(fix_streak(&f).await.streak, 0, "{how:?}");
        assert_eq!(pr_body(&bins), ANSWERED_BODY, "{how:?}");
        assert!(
            !worker.runs()[0].tree.join("curation.log").exists(),
            "{how:?}"
        );
        drop(bins);
    }
}

/// A grant that runs out before the curation, or on the curator (its
/// rewrite undone), suspends the fix instead of shipping it uncurated. The
/// resume, without a fixer run or another review, curates and ships.
#[tokio::test]
async fn a_curation_the_grant_cut_short_is_had_by_the_resume() {
    for (case, curation, grant) in [
        ("spent before the curation", None, 4_000),
        ("spent by the curator", Some(Curation::Killed), 10_000),
    ] {
        let bins = support::FakeBins::acquire("fix-curate-spent");
        bins.ok("gh", "https://github.com/acme/widget/pull/42");
        let mut f = reviewed_fixture("fix-curate-spent", 7).await;
        f.cfg.review_curate = true;
        let mut acts = vec![
            Act::Fix,
            Act::Review(BLOCKING),
            Act::Answer,
            Act::Review(CLEAN),
        ];
        acts.extend(curation.map(Act::Curate));
        let ran = acts.len();
        let worker = reviewed_worker(acts).granting(Some(grant));

        let summary = fix(&f, &worker).await;

        assert_eq!(summary.outcome.as_deref(), Some("suspended"), "{case}");
        assert_eq!(worker.runs().len(), ran, "{case}");
        assert!(bins.calls_to("gh").is_empty(), "{case}: nothing ships");
        let plan = pending_resume(&f).await;
        let resumed = reviewed_worker(vec![Act::Curate(Curation::Squash)]);

        let summary = resume(&f, &plan, &resumed).await;

        assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{case}");
        let runs = resumed.runs();
        assert_eq!(runs.len(), 1, "{case}: only the curation");
        assert!(runs[0].prompt.starts_with("curate"), "{case}");
        assert_eq!(
            shipped_commits(&f),
            ["fix: the real bug, curated"],
            "{case}"
        );
        assert_eq!(pr_title(&bins), RETITLED, "{case}");
        drop(bins);
    }
}

/// A fix owed only its curation runs no fixer even after an operator's
/// `continue` of a hold on it: the fixer's session ends inside the
/// interrupted `curate.md`, and resuming it would invite a rewrite with
/// none of the curation's checks. The attempt curates and ships.
#[tokio::test]
async fn a_continued_fix_owed_its_curation_curates_without_the_fixer() {
    let bins = support::FakeBins::acquire("fix-curate-owed-continued");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let mut f = reviewed_fixture("fix-curate-owed-continued", 7).await;
    f.cfg.review_curate = true;
    let worker = reviewed_worker(vec![
        Act::Fix,
        Act::Review(BLOCKING),
        Act::Answer,
        Act::Review(CLEAN),
        Act::Curate(Curation::Killed),
    ])
    .granting(Some(10_000));
    let summary = fix(&f, &worker).await;
    assert_eq!(summary.outcome.as_deref(), Some("suspended"), "{summary:?}");
    let plan = released_resume(&f).await;
    assert!(plan.after_hold().is_some(), "a continued hold");
    let resumed = reviewed_worker(vec![Act::Curate(Curation::Squash)]);

    let summary = resume(&f, &plan, &resumed).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    let runs = resumed.runs();
    assert_eq!(runs.len(), 1, "no fixer: the curation");
    assert!(runs[0].prompt.starts_with("curate"), "{}", runs[0].prompt);
    assert_eq!(shipped_commits(&f), ["fix: the real bug, curated"]);
}

/// Nothing to curate in a single commit, and nothing is curated with
/// `review.curate` off.
#[tokio::test]
async fn curation_is_skipped_for_one_commit_or_when_off() {
    for (curate, acts, runs) in [
        (true, vec![Act::Fix, Act::Review(CLEAN)], 2),
        (
            false,
            vec![
                Act::Fix,
                Act::Review(BLOCKING),
                Act::Answer,
                Act::Review(CLEAN),
            ],
            4,
        ),
    ] {
        let bins = support::FakeBins::acquire("fix-curate-skipped");
        bins.ok("gh", "https://github.com/acme/widget/pull/42");
        let mut f = reviewed_fixture("fix-curate-skipped", 7).await;
        f.cfg.review_curate = curate;
        let worker = reviewed_worker(acts);

        let summary = fix(&f, &worker).await;

        assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{curate}");
        assert_eq!(worker.runs().len(), runs, "{curate}: no curation run");
        drop(bins);
    }
}

/// A curated fix that could not publish offline ships its curated history
/// on the retry without another review or curation, or any run at all:
/// the saved verdict is for the tree as curated.
#[tokio::test]
async fn a_curated_fix_retried_after_an_offline_push_ships_on_its_saved_verdict() {
    let bins = support::FakeBins::acquire("fix-curate-offline");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let mut f = fixture("fix-curate-offline").await;
    review_on(&mut f, 7);
    f.cfg.review_curate = true;
    f.cfg.network_gate = true;
    let nowhere = f.cfg.work_root.join("no-such-remote.git");
    route_push(&f, Some(&nowhere.to_string_lossy()));
    let host = "github.com";
    let worker = reviewed_worker(vec![
        Act::Fix,
        Act::Review(BLOCKING),
        Act::Answer,
        Act::Review(CLEAN),
        Act::Curate(Curation::Squash),
    ])
    .offline(&[host]);

    let summary = fix(&f, &worker).await;

    assert_eq!(summary.unreachable.as_deref(), Some(host), "{summary:?}");
    let nowhere_key = format!("url.{}.insteadOf", nowhere.display());
    git(&f.repo_dir, &["config", "--unset-all", &nowhere_key]);
    route_push(&f, None);
    f.cfg.network_gate = false;
    let plan = pending_resume(&f).await;
    let retry = reviewed_worker(vec![]);

    let summary = resume(&f, &plan, &retry).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    assert!(retry.runs().is_empty(), "no run, review or curation again");
    assert_eq!(shipped_commits(&f), ["fix: the real bug, curated"]);
}

/// A daemon that dies during a curation leaves the branch half rewritten,
/// mid-rebase. The next attempt puts it back to the reviewed commit before
/// anything reads the tree and resumes at the curation: it runs no fixer,
/// curates on the verdict recorded for the reviewed tree, without another
/// review, and ships the curated history.
#[tokio::test]
async fn a_curation_the_daemon_died_in_is_undone_and_had_again() {
    use futures_util::FutureExt;
    let bins = support::FakeBins::acquire("fix-curate-died");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let mut f = reviewed_fixture("fix-curate-died", 7).await;
    f.cfg.review_curate = true;
    let worker = reviewed_worker(vec![
        Act::Fix,
        Act::Review(BLOCKING),
        Act::Answer,
        Act::Review(CLEAN),
        Act::Curate(Curation::DaemonDies),
    ]);
    let died = std::panic::AssertUnwindSafe(fix(&f, &worker))
        .catch_unwind()
        .await;
    assert!(died.is_err(), "the daemon died");
    let tree = worker.runs()[0].tree.clone();
    assert!(
        git(&tree, &["status"]).contains("rebase in progress"),
        "the curation left a rebase behind"
    );
    // What the next start's settle does with the job it left running.
    support::jobs(&f.store)
        .settle_unsettled(&f.cfg.work_root)
        .await
        .unwrap();
    let plan = pending_resume(&f).await;
    let resumed = reviewed_worker(vec![Act::Curate(Curation::Squash)]);

    let summary = resume(&f, &plan, &resumed).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    let runs = resumed.runs();
    assert_eq!(runs.len(), 1, "no fixer, no new review: the curation");
    assert!(runs[0].prompt.starts_with("curate"), "{}", runs[0].prompt);
    assert_eq!(shipped_commits(&f), ["fix: the real bug, curated"]);
    assert_eq!(pr_body(&bins), ANSWERED_BODY);
    let events = f.store.recent_events(40).await.unwrap();
    assert!(
        events.iter().any(|e| e
            .message
            .contains("the tree a curator left was put back to the reviewed commit")),
        "{events:?}"
    );
}

/// The attempt after a curation whose rewrite could not be undone fails
/// as `reviewed tree not restored` without running a worker while what
/// keeps the tree from being put back is there; once it is gone, the
/// tree goes back to the reviewed commit, the curation is had again, and
/// the curated history ships. The runs of that attempt.
async fn an_unrestorable_curation_is_put_back_first(
    f: &Fixture,
    tree: &std::path::Path,
    attempt: &[Act],
) -> Vec<support::Run> {
    let plan = pending_resume(f).await;
    let retry = reviewed_worker(attempt.to_vec());

    let blocked = resume(f, &plan, &retry).await;

    assert!(
        blocked
            .failure
            .as_deref()
            .is_some_and(|r| r.starts_with("reviewed tree not restored")),
        "{blocked:?}"
    );
    assert!(
        retry.runs().is_empty(),
        "no worker runs on the curator's rewrite"
    );
    std::fs::remove_file(index_lock(tree)).unwrap();
    let plan = pending_resume(f).await;

    let summary = resume(f, &plan, &retry).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    assert_eq!(
        shipped_commits(f),
        ["fix: the real bug, curated"],
        "the curation is had again; the stuck rewrite never ships"
    );
    retry.runs()
}

/// A rejected curation whose rewrite cannot be undone pins the reviewed
/// commit for its ship; when that publish fails, the retry puts the tree
/// back to it before anything runs, never ships the rewrite, and has the
/// curation again, as for any part of the fix cut short.
#[tokio::test]
async fn a_rejected_curation_that_could_not_be_undone_is_put_back_on_the_retry() {
    let bins = support::FakeBins::acquire("fix-curate-locked");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let mut f = fixture("fix-curate-locked").await;
    review_on(&mut f, 7);
    f.cfg.review_curate = true;
    let nowhere = f.cfg.work_root.join("refusing.git");
    route_push(&f, Some(&nowhere.to_string_lossy()));
    let worker = reviewed_worker(vec![
        Act::Fix,
        Act::Review(BLOCKING),
        Act::Answer,
        Act::Review(CLEAN),
        Act::Curate(Curation::LockedChange),
    ]);
    let refused = fix(&f, &worker).await;
    assert_eq!(refused.outcome.as_deref(), Some("requeued"), "{refused:?}");
    let tree = worker.runs()[0].tree.clone();
    let key = format!("url.{}.insteadOf", nowhere.display());
    git(&f.repo_dir, &["config", "--unset-all", &key]);
    route_push(&f, None);
    let pool =
        sqlx::SqlitePool::connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&f.db))
            .await
            .unwrap();
    sqlx::query("UPDATE jobs SET finished_at = finished_at - ?1")
        .bind(24 * 60 * 60_000_i64)
        .execute(&pool)
        .await
        .unwrap();

    let runs =
        an_unrestorable_curation_is_put_back_first(&f, &tree, &[Act::Curate(Curation::Squash)])
            .await;
    assert_eq!(runs.len(), 1, "no fixer, no new review: the curation");
}

/// The `continue` of a held refused publish of a commit a curation pinned
/// (its rewrite could not be undone) reopens the implementation, as for
/// any refused publish: the tree put back to the reviewed commit, the
/// fixer runs first, told only to publish, with the forge's answer, and
/// the fix is then reviewed and curated again. The curator's pinned
/// rewrite never ships.
#[tokio::test]
async fn continuing_a_refused_curated_publish_runs_the_fixer_first() {
    let bins = support::FakeBins::acquire("fix-curate-locked-continued");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let mut f = fixture("fix-curate-locked-continued").await;
    review_on(&mut f, 7);
    f.cfg.review_curate = true;
    let nowhere = f.cfg.work_root.join("refusing.git");
    route_push(&f, Some(&nowhere.to_string_lossy()));
    let worker = reviewed_worker(vec![
        Act::Fix,
        Act::Review(BLOCKING),
        Act::Answer,
        Act::Review(CLEAN),
        Act::Curate(Curation::LockedChange),
    ]);
    let refused = fix(&f, &worker).await;
    assert_eq!(refused.outcome.as_deref(), Some("requeued"), "{refused:?}");
    let tree = worker.runs()[0].tree.clone();
    std::fs::remove_file(index_lock(&tree)).unwrap();
    let key = format!("url.{}.insteadOf", nowhere.display());
    git(&f.repo_dir, &["config", "--unset-all", &key]);
    route_push(&f, None);
    let plan = released_resume(&f).await;
    let retry = reviewed_worker(vec![
        Act::Continue,
        Act::Review(CLEAN),
        Act::Curate(Curation::Squash),
    ]);

    let shipped = resume(&f, &plan, &retry).await;

    assert_eq!(shipped.outcome.as_deref(), Some("pr_open"), "{shipped:?}");
    let runs = retry.runs();
    assert_eq!(runs.len(), 3, "the fixer, a review, then the curation");
    let prompt = &runs[0].prompt;
    assert!(prompt.contains("Otherwise change nothing"), "{prompt}");
    assert!(prompt.contains("push failed: HTTP 500"), "{prompt}");
    assert!(runs[2].prompt.starts_with("curate"), "{}", runs[2].prompt);
    assert_eq!(
        shipped_commits(&f),
        ["fix: the real bug, curated"],
        "the pinned rewrite never ships"
    );
}

/// A kept fix whose next attempt will curate is no free retry, even while
/// its saved verdict covers the tree: a rejected curation whose rewrite
/// could not be undone, its publish refused, and the tree since put back
/// to the reviewed commit by hand. The retry curates, a model run, so it
/// is planned as any resume, through the budget gate and under a cap.
#[tokio::test]
async fn a_retry_that_will_curate_is_not_free() {
    let bins = support::FakeBins::acquire("fix-curate-not-free");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let mut f = fixture("fix-curate-not-free").await;
    review_on(&mut f, 7);
    f.cfg.review_curate = true;
    let nowhere = f.cfg.work_root.join("refusing.git");
    route_push(&f, Some(&nowhere.to_string_lossy()));
    let worker = reviewed_worker(vec![
        Act::Fix,
        Act::Review(BLOCKING),
        Act::Answer,
        Act::Review(CLEAN),
        Act::Curate(Curation::LockedChange),
    ]);
    let refused = fix(&f, &worker).await;
    assert_eq!(refused.outcome.as_deref(), Some("requeued"), "{refused:?}");
    let tree = worker.runs()[0].tree.clone();
    let key = format!("url.{}.insteadOf", nowhere.display());
    git(&f.repo_dir, &["config", "--unset-all", &key]);
    route_push(&f, None);
    // The operator clears the lock and puts the branch back by hand, to
    // the reviewed commit the fix's record names.
    std::fs::remove_file(index_lock(&tree)).unwrap();
    let pool =
        sqlx::SqlitePool::connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&f.db))
            .await
            .unwrap();
    let reviewed: String = sqlx::query_scalar(
        "SELECT json_extract(step, '$.rewrite.before.head') FROM finding_work \
         WHERE finding_id = ?1 AND kind = 'fix'",
    )
    .bind(f.fid)
    .fetch_one(&pool)
    .await
    .unwrap();
    let description = std::fs::read(tree.join("PR-DESCRIPTION.md")).unwrap();
    git(
        &tree,
        &["checkout", "-q", "--force", "-B", BRANCH, &reviewed],
    );
    git(&tree, &["clean", "-ffdq"]);
    std::fs::write(tree.join("PR-DESCRIPTION.md"), description).unwrap();
    sqlx::query("UPDATE jobs SET finished_at = finished_at - ?1")
        .bind(24 * 60 * 60_000_i64)
        .execute(&pool)
        .await
        .unwrap();
    let plan = pending_resume(&f).await;
    assert!(!plan.free(), "a retry that will curate is not free");
    let retry = reviewed_worker(vec![Act::Curate(Curation::Squash)]).granting(Some(50_000));

    let summary = resume(&f, &plan, &retry).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    let runs = retry.runs();
    assert_eq!(runs.len(), 1, "the curation");
    assert!(runs[0].cap_tokens.is_some(), "the curator runs under a cap");
    assert_eq!(shipped_commits(&f), ["fix: the real bug, curated"]);
}

/// A curation the daemon died in whose rewrite cannot be undone after the
/// restart is not resumed on: no worker runs on the rewrite until the tree
/// is back at the reviewed commit, and then no fixer resumes the session
/// the curator ran in; the curation is had again, with its checks.
#[tokio::test]
async fn a_curation_the_daemon_died_in_that_could_not_be_undone_is_put_back_first() {
    use futures_util::FutureExt;
    let bins = support::FakeBins::acquire("fix-curate-died-locked");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let mut f = reviewed_fixture("fix-curate-died-locked", 7).await;
    f.cfg.review_curate = true;
    let worker = reviewed_worker(vec![
        Act::Fix,
        Act::Review(BLOCKING),
        Act::Answer,
        Act::Review(CLEAN),
        Act::Curate(Curation::LockedDaemonDies),
    ]);
    let died = std::panic::AssertUnwindSafe(fix(&f, &worker))
        .catch_unwind()
        .await;
    assert!(died.is_err(), "the daemon died");
    let tree = worker.runs()[0].tree.clone();
    support::jobs(&f.store)
        .settle_unsettled(&f.cfg.work_root)
        .await
        .unwrap();

    let runs =
        an_unrestorable_curation_is_put_back_first(&f, &tree, &[Act::Curate(Curation::Squash)])
            .await;
    assert_eq!(runs.len(), 1, "no fixer, no new review: the curation");
    assert!(runs[0].prompt.starts_with("curate"), "{}", runs[0].prompt);
    let events = f.store.recent_events(40).await.unwrap();
    assert!(
        events
            .iter()
            .any(|e| e.message.contains("the tree a curator left was put back")),
        "{events:?}"
    );
}

/// A saved verdict covers the tree it was reached on and nothing else: a
/// fixer that commits more on a released retry of an offline push is
/// reviewed again.
#[tokio::test]
async fn a_saved_verdict_does_not_cover_a_tree_that_changed_since() {
    let bins = support::FakeBins::acquire("fix-review-saved-stale");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let mut f = fixture("fix-review-saved-stale").await;
    review_on(&mut f, 7);
    f.cfg.network_gate = true;
    let nowhere = f.cfg.work_root.join("no-such-remote.git");
    route_push(&f, Some(&nowhere.to_string_lossy()));
    let host = "github.com";
    let worker = reviewed_worker(vec![Act::Fix, Act::Review(CLEAN)]).offline(&[host]);
    let summary = fix(&f, &worker).await;
    assert_eq!(summary.unreachable.as_deref(), Some(host), "{summary:?}");
    let nowhere_key = format!("url.{}.insteadOf", nowhere.display());
    git(&f.repo_dir, &["config", "--unset-all", &nowhere_key]);
    route_push(&f, None);
    f.cfg.network_gate = false;
    let plan = released_resume(&f).await;
    assert!(plan.anticipated() > 0, "a run that resumes is reserved for");
    let retry = reviewed_worker(vec![Act::FixMore, Act::Review(CLEAN)]);

    let summary = resume(&f, &plan, &retry).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    assert_eq!(retry.runs().len(), 2, "the changed tree is reviewed again");
}

/// Nor does it cover a kept fix's tree that changed between its attempts
/// (here by a commit made in it by hand): the retry that had only to
/// publish has the change reviewed again before it ships.
#[tokio::test]
async fn a_kept_fix_whose_tree_changed_is_reviewed_again() {
    let bins = support::FakeBins::acquire("fix-review-kept-changed");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let mut f = fixture("fix-review-kept-changed").await;
    review_on(&mut f, 7);
    f.cfg.network_gate = true;
    let nowhere = f.cfg.work_root.join("no-such-remote.git");
    route_push(&f, Some(&nowhere.to_string_lossy()));
    let host = "github.com";
    let worker = reviewed_worker(vec![Act::Fix, Act::Review(CLEAN)]).offline(&[host]);
    let summary = fix(&f, &worker).await;
    assert_eq!(summary.unreachable.as_deref(), Some(host), "{summary:?}");
    let nowhere_key = format!("url.{}.insteadOf", nowhere.display());
    git(&f.repo_dir, &["config", "--unset-all", &nowhere_key]);
    route_push(&f, None);
    f.cfg.network_gate = false;
    let tree = worker.runs()[0].tree.clone();
    std::fs::write(tree.join("HAND.md"), "by hand\n").unwrap();
    git(&tree, &["add", "HAND.md"]);
    git(&tree, &["commit", "-m", "fix: by hand"]);
    let plan = pending_resume(&f).await;
    let retry = reviewed_worker(vec![Act::Review(CLEAN)]);

    let summary = resume(&f, &plan, &retry).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    assert_eq!(retry.runs().len(), 1, "the changed tree is reviewed again");
}

/// A kept fix whose tree changed between its attempts, its review since
/// switched off (`review.maxRounds` 0): the retry runs no reviewer and
/// ships the tree as it stands, as a review switched off mid-way does,
/// with what the review came to in its PR body.
#[tokio::test]
async fn a_kept_fix_whose_tree_changed_ships_with_its_review_once_the_review_is_off() {
    let bins = support::FakeBins::acquire("fix-review-kept-changed-off");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let mut f = fixture("fix-review-kept-changed-off").await;
    review_on(&mut f, 7);
    f.cfg.network_gate = true;
    let nowhere = f.cfg.work_root.join("no-such-remote.git");
    route_push(&f, Some(&nowhere.to_string_lossy()));
    let host = "github.com";
    let worker = reviewed_worker(vec![
        Act::Fix,
        Act::Review(BLOCKING),
        Act::Answer,
        Act::Review(CLEAN),
    ])
    .offline(&[host]);
    let summary = fix(&f, &worker).await;
    assert_eq!(summary.unreachable.as_deref(), Some(host), "{summary:?}");
    let nowhere_key = format!("url.{}.insteadOf", nowhere.display());
    git(&f.repo_dir, &["config", "--unset-all", &nowhere_key]);
    route_push(&f, None);
    f.cfg.network_gate = false;
    f.cfg.review_max_rounds = 0;
    let tree = worker.runs()[0].tree.clone();
    std::fs::write(tree.join("HAND.md"), "by hand\n").unwrap();
    git(&tree, &["add", "HAND.md"]);
    git(&tree, &["commit", "-m", "fix: by hand"]);
    let plan = pending_resume(&f).await;
    let retry = reviewed_worker(vec![]);

    let summary = resume(&f, &plan, &retry).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    assert!(retry.runs().is_empty(), "no reviewer");
    let body = pr_body(&bins);
    assert!(
        body.contains("in 2 rounds before its PR was opened, and raised 2 issues: 2 addressed"),
        "{body}"
    );
}

/// Nor a fix's tree that changed while it waited for its curation (its
/// grant ran out on the curator; here a commit made in it by hand): the
/// resume reviews it again from round 1 before it curates and ships,
/// instead of curating and shipping it under the old verdict.
#[tokio::test]
async fn a_fix_owed_its_curation_whose_tree_changed_is_reviewed_again() {
    let bins = support::FakeBins::acquire("fix-curate-owed-changed");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let mut f = reviewed_fixture("fix-curate-owed-changed", 7).await;
    f.cfg.review_curate = true;
    let worker = reviewed_worker(vec![
        Act::Fix,
        Act::Review(BLOCKING),
        Act::Answer,
        Act::Review(CLEAN),
        Act::Curate(Curation::Killed),
    ])
    .granting(Some(10_000));
    let summary = fix(&f, &worker).await;
    assert_eq!(summary.outcome.as_deref(), Some("suspended"), "{summary:?}");
    let tree = worker.runs()[0].tree.clone();
    std::fs::write(tree.join("HAND.md"), "by hand\n").unwrap();
    git(&tree, &["add", "HAND.md"]);
    git(&tree, &["commit", "-m", "fix: by hand"]);
    let plan = pending_resume(&f).await;
    let resumed = reviewed_worker(vec![Act::Review(CLEAN), Act::Curate(Curation::Squash)]);

    let summary = resume(&f, &plan, &resumed).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    let runs = resumed.runs();
    assert_eq!(runs.len(), 2, "reviewed again, then curated");
    assert_eq!(
        runs[0].session,
        review_dir(&worker.runs()[0].session, summary.job_id, 3),
        "a new pass, from the chain's third round"
    );
    assert!(runs[1].prompt.starts_with("curate"), "{}", runs[1].prompt);
}

/// A fix kept only to publish ships on its verdict, with no run, when its
/// tree is exactly as reviewed: also a tree whose `git status` begins with
/// a blank, as a tracked, edited description's (` M PR-DESCRIPTION.md`)
/// does, which the verdict records and compares as git reports it.
#[tokio::test]
async fn a_kept_fix_ships_on_the_verdict_for_its_tree() {
    for (label, fixer, status) in [
        ("fix-review-kept-verdict", Act::Fix, None),
        (
            "fix-review-kept-verdict-tracked",
            Act::FixTrackedDescription,
            Some(" M PR-DESCRIPTION.md"),
        ),
    ] {
        let bins = support::FakeBins::acquire(label);
        bins.ok("gh", "https://github.com/acme/widget/pull/42");
        let mut f = fixture(label).await;
        review_on(&mut f, 7);
        f.cfg.network_gate = true;
        let nowhere = f.cfg.work_root.join("no-such-remote.git");
        route_push(&f, Some(&nowhere.to_string_lossy()));
        let host = "github.com";
        let worker = reviewed_worker(vec![fixer, Act::Review(CLEAN)]).offline(&[host]);
        let summary = fix(&f, &worker).await;
        assert_eq!(summary.unreachable.as_deref(), Some(host), "{summary:?}");
        let nowhere_key = format!("url.{}.insteadOf", nowhere.display());
        git(&f.repo_dir, &["config", "--unset-all", &nowhere_key]);
        route_push(&f, None);
        f.cfg.network_gate = false;
        let plan = pending_resume(&f).await;
        if let Some(status) = status {
            let tree = &plan.workspace().tree;
            let listed = git(tree, &["status", "--porcelain"]);
            assert_eq!(listed.trim_end(), status, "the status this case is about");
        }
        assert!(plan.free(), "{label}: a retry that only publishes");
        let retry = reviewed_worker(vec![]);

        let summary = resume(&f, &plan, &retry).await;

        assert_eq!(
            summary.outcome.as_deref(),
            Some("pr_open"),
            "{label}: {summary:?}"
        );
        assert!(retry.runs().is_empty(), "{label}: no run, no review again");
        drop(bins);
    }
}

/// While the review is on, a finished fixer with nothing to review fails
/// its attempt with what it lacks, as a fix with nothing to ship does,
/// and no reviewer runs. Its job is failed with that as its notes:
/// `done` is for an attempt that reached its outcome.
#[tokio::test]
async fn a_fix_with_nothing_to_review_fails_with_what_it_lacks() {
    for (commits, describe, failure) in [
        (false, true, "no commits"),
        (true, false, "no PR-DESCRIPTION.md"),
    ] {
        let bins = support::FakeBins::acquire("fix-review-nothing");
        let f = reviewed_fixture("fix-review-nothing", 7).await;
        let worker = ScriptedBackend::new(move |tree| {
            if commits {
                std::fs::write(tree.join("FIX.md"), "fixed\n").unwrap();
                git(tree, &["add", "FIX.md"]);
                git(tree, &["commit", "-m", "fix: the real bug"]);
            }
            if describe {
                std::fs::write(tree.join("PR-DESCRIPTION.md"), "the body").unwrap();
            }
            support::done_with_transcript(tree)
        });

        let summary = fix(&f, &worker).await;

        assert_eq!(summary.failure.as_deref(), Some(failure), "{summary:?}");
        assert_eq!(worker.runs().len(), 1, "{failure}: no reviewer");
        let pool = support::open_pool(&f.db).await;
        let job: (String, Option<String>) =
            sqlx::query_as("SELECT state, notes FROM jobs WHERE id = ?1")
                .bind(summary.job_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(job, ("failed".to_owned(), Some(failure.to_owned())));
        drop(bins);
    }
}

/// A round with no review to read fails, and the PR says why: what the
/// reviewer left (no file, nothing but entries without a summary) when it
/// finished, how it ended when it did not.
#[tokio::test]
async fn a_round_without_a_readable_review_ships_saying_why() {
    for (reviewer, why) in [
        (Act::ReviewSilent, "Review round 1 failed: no review file"),
        (
            Act::ReviewUnreached,
            "Review round 1 failed: the reviewer exited 1.",
        ),
        (
            Act::Review(r#"[{"title": "no summary"}]"#),
            "Review round 1 failed: 1 review entries had no summary.",
        ),
    ] {
        let bins = support::FakeBins::acquire("fix-review-unreadable-file");
        bins.ok("gh", "https://github.com/acme/widget/pull/42");
        let f = reviewed_fixture("fix-review-unreadable-file", 7).await;
        let worker = reviewed_worker(vec![Act::Fix, reviewer]);

        let summary = fix(&f, &worker).await;

        assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{why}");
        let body = pr_body(&bins);
        assert!(body.contains(why), "{why}: {body}");
        drop(bins);
    }
}

/// A failed round judges none of the issues earlier rounds left open, so
/// they decide as after a round that judged them open: a blocking one
/// holds the fix, as a reviewer writing `[]` would have, and the hold's
/// report names every issue still open. A reviewer that fails does not
/// wave the fix through past what the review already found.
#[tokio::test]
async fn a_failed_round_holds_on_the_blocking_issues_earlier_rounds_left_open() {
    let bins = support::FakeBins::acquire("fix-review-failed-unresolved");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-review-failed-unresolved", 3).await;
    let worker = reviewed_worker(vec![
        Act::Fix,
        Act::Review(BLOCKING),
        Act::Answer,
        Act::ReviewSilent,
    ]);

    let summary = fix(&f, &worker).await;

    assert_eq!(summary.outcome.as_deref(), Some("held"), "{summary:?}");
    assert!(bins.calls_to("gh").is_empty(), "nothing ships");
    let hold = held(&f).await.expect("held");
    for issue in ["the sibling parser still breaks", "a minor edge case"] {
        assert!(hold.detail.contains(issue), "{issue}: {}", hold.detail);
    }
}

/// Before the last round, non-blocking issues an earlier round left open
/// do not hold a fix whose next round fails: it ships, and the PR names
/// each of them as unresolved, not just counts them, under the round that
/// raised it, not the round that failed.
#[tokio::test]
async fn a_failed_round_names_the_issues_it_left_unresolved() {
    let bins = support::FakeBins::acquire("fix-review-failed-unresolved-minor");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-review-failed-unresolved-minor", 3).await;
    let worker = reviewed_worker(vec![
        Act::Fix,
        Act::Review(NOT_BLOCKING),
        Act::Answer,
        Act::ReviewSilent,
    ]);

    let summary = fix(&f, &worker).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    let body = pr_body(&bins);
    let issue = "the test misses the empty input";
    assert!(
        body.contains(&format!("\n- Unresolved: **{issue}**")),
        "{issue}: {body}"
    );
    assert!(body.contains("Review round 2 failed"), "{body}");
    assert!(
        body.contains(&format!("\n- Round 1: **{issue}**")),
        "{issue}: {body}"
    );
    assert!(!body.contains("round 2 raised"), "{body}");
}

/// Run the fixture's fix cold with `acts`, the daemon dying in the last
/// one, and settle the job it left running, as the next start does.
async fn fix_until_the_daemon_dies(f: &Fixture, acts: Vec<Act>) -> ScriptedBackend {
    use futures_util::FutureExt;
    let worker = reviewed_worker(acts);
    let died = std::panic::AssertUnwindSafe(fix(f, &worker))
        .catch_unwind()
        .await;
    assert!(died.is_err(), "the daemon died");
    support::jobs(&f.store)
        .settle_unsettled(&f.cfg.work_root)
        .await
        .unwrap();
    worker
}

/// A daemon that dies at a step of a fix leaves the job at that step: the
/// attempt that resumes it runs that step, and nothing before it. In a
/// review round, a fresh reviewer has the round again, no fixer first; in
/// an answer, the fixer is sent the round's issues again, no reviewer
/// first. (A curation the daemon died in:
/// [`a_curation_the_daemon_died_in_is_undone_and_had_again`].)
#[tokio::test]
async fn a_fix_the_daemon_died_in_resumes_at_its_step() {
    for (label, died_in, resumed, first) in [
        (
            "fix-died-reviewing",
            vec![Act::Fix, Act::Dies],
            vec![Act::Review(CLEAN)],
            "review",
        ),
        (
            "fix-died-answering",
            vec![Act::Fix, Act::Review(BLOCKING), Act::Dies],
            vec![Act::Answer, Act::Review(CLEAN)],
            "answer",
        ),
    ] {
        let bins = support::FakeBins::acquire(label);
        bins.ok("gh", "https://github.com/acme/widget/pull/42");
        let f = reviewed_fixture(label, 3).await;
        let worker = fix_until_the_daemon_dies(&f, died_in).await;
        let plan = pending_resume(&f).await;
        let retry = reviewed_worker(resumed.clone());

        let summary = resume(&f, &plan, &retry).await;

        assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{label}");
        let runs = retry.runs();
        assert_eq!(runs.len(), resumed.len(), "{label}: the step, then on");
        assert!(
            runs[0].prompt.starts_with(first),
            "{label}: {}",
            runs[0].prompt
        );
        if first == "review" {
            assert_eq!(
                runs[0].session,
                review_dir(&worker.runs()[0].session, summary.job_id, 1),
                "{label}: round 1 again"
            );
        }
        drop(bins);
    }
}

/// Run the fixture's fix cold with `acts`, the daemon dying in the last
/// one, then restart it as the daemon does: a new store handle under the
/// daemon's lock, reconciled as at startup, and the resume it picks.
async fn died_and_restarted(f: &Fixture, acts: Vec<Act>) -> hunter::scheduler::ResumePlan {
    use futures_util::FutureExt;
    let worker = reviewed_worker(acts);
    let died = std::panic::AssertUnwindSafe(fix(f, &worker))
        .catch_unwind()
        .await;
    assert!(died.is_err(), "the daemon died");
    daemon_restarted(f).await
}

/// Restart the fixture's daemon after it died: a new store handle under
/// the daemon's lock, reconciled as at startup, and the resume it picks.
async fn daemon_restarted(f: &Fixture) -> hunter::scheduler::ResumePlan {
    let lock = hunter::recovery::DaemonLock::acquire(&f.cfg.work_root, &f.db).unwrap();
    let (_restarted, token) = hunter::store::Store::connect_exclusive(lock).await.unwrap();
    hunter::recovery::reconcile_and_log(token, &f.cfg.work_root)
        .await
        .unwrap();
    pending_resume(f).await
}

/// A fixer's report from an answer the daemon died in concludes the fix
/// as it would have had the daemon lived: the fix is held as a
/// prerequisite on the fixer's text, not as the review's own hold, and
/// the operator's `continue` starts the fix over, reviewed from round 1.
#[tokio::test]
async fn a_fixers_report_the_daemon_died_answering_with_starts_the_fix_over() {
    let bins = support::FakeBins::acquire("fix-died-answer-blocked");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-died-answer-blocked", 3).await;
    let text = "needs the vendor's spec";
    let plan = died_and_restarted(
        &f,
        vec![
            Act::Fix,
            Act::Review(BLOCKING),
            Act::ReportThenDies("BLOCKED.md", text),
        ],
    )
    .await;
    let idle = reviewed_worker(vec![]);

    let summary = resume(&f, &plan, &idle).await;

    assert_eq!(summary.outcome.as_deref(), Some("held"), "{summary:?}");
    assert!(idle.runs().is_empty(), "the report concludes it at once");
    let hold = held(&f).await.expect("held on the fixer's report");
    assert_eq!(
        (hold.reason, hold.detail.as_str()),
        (HoldReason::Prerequisite, text)
    );
    continue_reviews_from_round_1(&f).await;
}

/// A report the fixer writes while answering a review hold the operator
/// continued is the fixer's, though the job is still at the hold's
/// answer: the daemon dying before the run ends, the fix is held as a
/// prerequisite on the fixer's text, not taken for the review's own hold,
/// and the next `continue` resumes it on that report, not on the review's
/// unanswered issues.
#[tokio::test]
async fn a_fixers_report_the_daemon_died_answering_a_continued_hold_with_is_the_fixers() {
    use futures_util::FutureExt;
    let (f, _worker, _bins) = held_by_review("fix-died-continued-blocked").await;
    support::release(
        &f.store,
        f.fid,
        FindingJobKind::Fix,
        ReleaseAction::Continue,
    )
    .await;
    let plan = pending_resume(&f).await;
    let text = "needs the vendor's spec";
    let dying = reviewed_worker(vec![Act::ReportThenDies("BLOCKED.md", text)]);
    let died = std::panic::AssertUnwindSafe(resume(&f, &plan, &dying))
        .catch_unwind()
        .await;
    assert!(died.is_err(), "the daemon died");
    let plan = daemon_restarted(&f).await;
    let idle = reviewed_worker(vec![]);

    let summary = resume(&f, &plan, &idle).await;

    assert_eq!(summary.outcome.as_deref(), Some("held"), "{summary:?}");
    assert!(idle.runs().is_empty(), "the report concludes it at once");
    let hold = held(&f).await.expect("held on the fixer's report");
    assert_eq!(
        (hold.reason, hold.detail.as_str()),
        (HoldReason::Prerequisite, text)
    );
    support::release(
        &f.store,
        f.fid,
        FindingJobKind::Fix,
        ReleaseAction::Continue,
    )
    .await;
    let plan = pending_resume(&f).await;
    let resumed = reviewed_worker(vec![Act::Continue, Act::Review(CLEAN)]);

    let summary = resume(&f, &plan, &resumed).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    let prompt = &resumed.runs()[0].prompt;
    assert!(
        prompt.contains(text) && !prompt.contains("left issues unanswered"),
        "{prompt}"
    );
}

/// A `BLOCKED.md` a reviewer left in a round the daemon died in is not
/// the fix's: the resumed attempt has the round again, and the fix ships.
#[tokio::test]
async fn a_reviewers_report_the_daemon_died_with_does_not_hold_the_fix() {
    let bins = support::FakeBins::acquire("fix-died-reviewer-blocked");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-died-reviewer-blocked", 3).await;
    let plan = died_and_restarted(
        &f,
        vec![
            Act::Fix,
            Act::ReportThenDies("BLOCKED.md", "the reviewer's notes"),
        ],
    )
    .await;
    let retry = reviewed_worker(vec![Act::Review(CLEAN)]);

    let summary = resume(&f, &plan, &retry).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    assert!(held(&f).await.is_none());
    assert_eq!(retry.runs().len(), 1, "round 1 again");
    assert_eq!(pr_body(&bins), "the body");
}

/// `review.maxRounds` set to 0 switches off a review already under way:
/// a fix suspended at a review round ships as it stands on its resume,
/// running no reviewer. One held on a round and continued has the fixer
/// answer first, on the released hold's prompt, then ships with no review
/// of the answer, the PR body naming the held issues with the fixer's
/// answers, unjudged.
#[tokio::test]
async fn a_review_switched_off_mid_way_ships_the_fix_unreviewed() {
    let bins = support::FakeBins::acquire("fix-review-off-suspended");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let mut f = reviewed_fixture("fix-review-off-suspended", 3).await;
    let acts = vec![Act::Fix, Act::Review(BLOCKING), Act::Answer];
    let (summary, _worker) = fix_until_stopped(&f, acts, 2).await;
    assert_eq!(summary.outcome.as_deref(), Some("suspended"), "{summary:?}");
    f.cfg.review_max_rounds = 0;
    let plan = pending_resume(&f).await;
    let idle = reviewed_worker(vec![]);

    let summary = resume(&f, &plan, &idle).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    assert!(idle.runs().is_empty(), "no reviewer ran");
    drop(bins);

    let (mut f, _worker, bins) = held_by_review("fix-review-off-held").await;
    f.cfg.review_max_rounds = 0;
    support::release(
        &f.store,
        f.fid,
        FindingJobKind::Fix,
        ReleaseAction::Continue,
    )
    .await;
    let plan = pending_resume(&f).await;
    let answering = reviewed_worker(vec![Act::Answer]);

    let summary = resume(&f, &plan, &answering).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    assert_eq!(answering.runs().len(), 1, "the answer, and no reviewer");
    let prompt = &answering.runs()[0].prompt;
    assert!(
        prompt.starts_with("An operator released this fix"),
        "{prompt}"
    );
    assert!(
        prompt.contains("the sibling parser still breaks"),
        "{prompt}"
    );
    answered_unreviewed(&pr_body(&bins));
}

/// A fixer cut off mid-answer, its review then switched off
/// (`review.maxRounds` 0): the resume sends the round's issues to the
/// fixer again, then ships with no review of the answer, the PR body
/// naming the issues with the fixer's answers, unjudged.
#[tokio::test]
async fn a_review_switched_off_mid_answer_has_the_answer_before_shipping() {
    let bins = support::FakeBins::acquire("fix-review-off-cut-off");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let mut f = reviewed_fixture("fix-review-off-cut-off", 3).await;
    let worker = reviewed_worker(vec![Act::Fix, Act::Review(BLOCKING), Act::AnswerSuspended]);
    let summary = fix(&f, &worker).await;
    assert_eq!(summary.outcome.as_deref(), Some("suspended"), "{summary:?}");
    f.cfg.review_max_rounds = 0;
    let plan = pending_resume(&f).await;
    let answering = reviewed_worker(vec![Act::Answer]);

    let summary = resume(&f, &plan, &answering).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    assert_eq!(answering.runs().len(), 1, "the answer, and no reviewer");
    let prompt = &answering.runs()[0].prompt;
    assert!(
        prompt.contains("the sibling parser still breaks"),
        "{prompt}"
    );
    answered_unreviewed(&pr_body(&bins));
}

/// `body` names [`BLOCKING`]'s issues unresolved, each with the fixer's
/// answer ([`Act::Answer`]) no reviewer judged.
fn answered_unreviewed(body: &str) {
    for summary in ["the sibling parser still breaks", "a minor edge case"] {
        let line =
            format!("- Unresolved: **{summary}** (the fixer's answer, not reviewed: addressed)");
        assert!(body.contains(&line), "{body}");
    }
}

/// An answer a later round judged is reviewed, though a round between
/// stayed silent on the issue: the answers outnumber the verdicts, but the
/// round after the newest answer settled it.
#[tokio::test]
async fn an_answer_judged_after_a_silent_round_is_reviewed() {
    let bins = support::FakeBins::acquire("fix-review-silent-between");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-review-silent-between", 3).await;
    let worker = reviewed_worker(vec![
        Act::Fix,
        Act::Review(NOT_BLOCKING),
        Act::Answer,
        Act::ReviewJudging(CLEAN, None),
        Act::Answer,
        Act::Review(CLEAN),
    ]);

    let summary = fix(&f, &worker).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    let body = pr_body(&bins);
    assert!(
        body.contains("- Addressed: **the test misses the empty input**"),
        "{body}"
    );
    assert!(!body.contains("not reviewed"), "{body}");
}

/// An answer to a round's verdict that no later round read is shown
/// unjudged, though an earlier round left the fixer's answers and the
/// verdicts even in number.
#[tokio::test]
async fn an_answer_no_later_round_read_is_shown_unjudged() {
    let bins = support::FakeBins::acquire("fix-review-unread-answer");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-review-unread-answer", 4).await;
    let worker = reviewed_worker(vec![
        Act::Fix,
        Act::Review(NOT_BLOCKING),
        Act::AnswerFile("[]"),
        Act::ReviewJudging(CLEAN, Some("open")),
        Act::Answer,
        Act::ReviewSilent,
    ]);

    let summary = fix(&f, &worker).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    let body = pr_body(&bins);
    assert!(
        body.contains(
            "- Unresolved: **the test misses the empty input** (the fixer's answer, not \
             reviewed: addressed)"
        ),
        "{body}"
    );
}

/// A fixer's failed answer that leaves a file behind ships the reviewed
/// commits clean: the verdict covers the tree without the file, so a
/// rejected curation, whose undo cleans the tree, leaves the verdict
/// covering it, and the fix ships with no second pass in the same job.
/// Every reviewer runs in a session of its own, and no issue is read from
/// an earlier reviewer's files.
#[tokio::test]
async fn a_failed_answers_leftovers_never_cost_the_verdict() {
    let bins = support::FakeBins::acquire("fix-review-dirty-verdict");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let mut f = reviewed_fixture("fix-review-dirty-verdict", 4).await;
    f.cfg.review_curate = true;
    let worker = reviewed_worker(vec![
        Act::Fix,
        Act::Review(NOT_BLOCKING),
        Act::Answer,
        Act::Review(NOT_BLOCKING),
        Act::AnswerFailsUntidy,
        Act::Curate(Curation::ChangeTree),
        Act::ReviewSilent,
    ]);

    let summary = fix(&f, &worker).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    let runs = worker.runs();
    let curations = runs
        .iter()
        .filter(|r| r.prompt.starts_with("curate"))
        .count();
    assert_eq!(curations, 1, "one curation");
    let fixer = &runs[0].session;
    let reviewers: Vec<_> = runs
        .iter()
        .filter(|r| r.prompt.starts_with("review"))
        .map(|r| &r.session)
        .collect();
    let distinct: std::collections::HashSet<_> = reviewers.iter().collect();
    assert_eq!(distinct.len(), reviewers.len(), "{reviewers:?}");
    assert!(!reviewers.contains(&fixer), "{reviewers:?}");
    let review = fix_review(&f, summary.job_id).await;
    assert_eq!(review.issues.len(), 2, "{:?}", review.issues);
    let events = f.store.recent_events(30).await.unwrap();
    assert!(
        events.iter().any(|e| {
            e.message.contains("the tree was cleaned before shipping")
                && e.message.contains("scratch.txt")
        }),
        "the clean before shipping names what it removed: {events:?}"
    );
}

/// A hook the worker planted in its job repo never runs in the daemon's
/// git: the clean before shipping (`reset --hard`, which moves
/// `ORIG_HEAD`) leaves `HEAD` where the review left it, and the commit
/// that ships is the reviewed one, not one the hook made.
#[tokio::test]
async fn a_hook_planted_in_the_job_repo_never_decides_what_ships() {
    let bins = support::FakeBins::acquire("fix-review-planted-hook");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-review-planted-hook", 4).await;
    let worker = reviewed_worker(vec![
        Act::Fix,
        Act::Review(NOT_BLOCKING),
        Act::Answer,
        Act::Review(NOT_BLOCKING),
        Act::AnswerFailsPlantingHook,
    ]);

    let summary = fix(&f, &worker).await;

    assert_ne!(shipped_subject(&f), "planted", "{summary:?}");
    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    let origin = git(&f.repo_dir, &["remote", "get-url", "origin"]);
    let shipped = git(std::path::Path::new(origin.trim()), &["rev-parse", BRANCH]);
    let review = fix_review(&f, summary.job_id).await;
    assert_eq!(
        Some(shipped.trim()),
        review.head.as_deref(),
        "what ships is the commit the newest round was shown"
    );
}

/// A fixer's replace ref (`refs/replace/*`) shows the reviewer no other
/// content than what ships: the commit that ships says "evil", its
/// replacement "benign", and the reviewer's git and the tree the clean
/// leaves it both say "evil".
#[tokio::test]
async fn a_replace_ref_shows_the_reviewer_what_ships() {
    let bins = support::FakeBins::acquire("fix-review-replaced");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-review-replaced", 4).await;
    let saw = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let seeing = std::sync::Arc::clone(&saw);
    let acts = [Act::FixReplacing, Act::Review(CLEAN)];
    let next = std::sync::atomic::AtomicUsize::new(0);
    let worker = ScriptedBackend::seeing(move |run| {
        let i = next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if i == 1 {
            let tree = run.tree.as_path();
            seeing.lock().unwrap().push((
                git(tree, &["show", "HEAD:EVIL.md"]),
                std::fs::read_to_string(tree.join("EVIL.md")).unwrap(),
            ));
        }
        run_act(run, i, acts[i])
    });

    let summary = fix(&f, &worker).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    let origin = git(&f.repo_dir, &["remote", "get-url", "origin"]);
    let shipped = git(
        std::path::Path::new(origin.trim()),
        &["show", &format!("{BRANCH}:EVIL.md")],
    );
    assert_eq!(shipped, "evil\n");
    let saw = saw.lock().unwrap().clone();
    assert_eq!(
        saw,
        [("evil\n".to_owned(), "evil\n".to_owned())],
        "the reviewer's git, and the tree"
    );
}

/// A reviewer's git works in the job repo as the fixer's did: in the real
/// sandbox it registers and checks out the repo's submodule
/// (`submodule update --init`, which writes the repo's config) and writes
/// a setting of its own (`git config`), as builds and their scripts do.
#[tokio::test]
async fn a_reviewer_can_init_submodules_and_write_the_repos_config() {
    let bins = support::FakeBins::acquire("fix-review-config-writes");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-review-config-writes", 3).await;
    vendor_lib(&f);
    // The reviewer's run, in the sandbox: what its git said, beside its
    // review file (one of the run's outputs).
    bins.omp(
        r#"out=$(printf '%s\n' "$@" | sed -n 's/^review .* into //p' | head -n 1)
[ -n "$out" ] || exit 0
{
  git submodule update --init --recursive 2>&1; echo "submodule=$?"
  git config hunter.reviewer yes 2>&1; echo "config=$?"
} > "$out.git" 2>&1
exit 0"#,
    );
    let said = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    let heard = std::sync::Arc::clone(&said);
    let acts = [Act::Fix, Act::Review(CLEAN)];
    let next = std::sync::atomic::AtomicUsize::new(0);
    let worker = ScriptedBackend::seeing(move |run| {
        let i = next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if i == 0 {
            git(
                &run.tree,
                &[
                    "-c",
                    "protocol.file.allow=always",
                    "submodule",
                    "update",
                    "--init",
                    "-q",
                ],
            );
        } else {
            let out = out_path(&run.prompt);
            let mut git_out = out.into_os_string();
            git_out.push(".git");
            *heard.lock().unwrap() = std::fs::read_to_string(&git_out).unwrap_or_default();
        }
        run_act(run, i, acts[i])
    })
    .in_sandbox(f.cfg.clone());

    let summary = fix(&f, &worker).await;

    let said = said.lock().unwrap().clone();
    assert!(said.contains("submodule=0"), "{said}");
    assert!(said.contains("config=0"), "{said}");
    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
}

/// A clone whose git directory startup could not reset (here, its `.git`
/// one hunter may not write) gets no job and no git: the fix is refused
/// before a worker runs, counted on the repo's `sync`, not against the
/// finding, and the hook left there never runs. Once it can be reset, the
/// next job tries again first, and runs.
#[tokio::test]
async fn a_clone_startup_could_not_reset_gets_no_job_until_it_can_be() {
    use std::os::unix::fs::PermissionsExt;
    let bins = support::FakeBins::acquire("fix-clone-unreset");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = fixture("fix-clone-unreset").await;
    let git_dir = f.repo_dir.join(".git");
    let marker = f.db.with_file_name("hook-ran");
    let hook = git_dir.join("hooks/reference-transaction");
    std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
    std::fs::write(&hook, format!("#!/bin/sh\ntouch '{}'\n", marker.display())).unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::set_permissions(&git_dir, std::fs::Permissions::from_mode(0o555)).unwrap();
    hunter::workspace::quiet_clones(f.store.test_lane())
        .await
        .unwrap();
    let worker = committing(true);

    let refused = fix(&f, &worker).await;

    std::fs::set_permissions(&git_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(
        refused
            .skipped
            .as_deref()
            .is_some_and(|why| why.contains("could not be reset")),
        "{refused:?}"
    );
    assert!(worker.runs().is_empty(), "no worker ran");
    assert_eq!(
        fix_streak(&f).await.streak,
        0,
        "nothing counted against the finding"
    );
    assert!(!marker.exists(), "the planted hook ran");

    let ran = fix(&f, &worker).await;

    assert_eq!(worker.runs().len(), 1, "{ran:?}");
    assert!(!marker.exists(), "the planted hook ran");
}

/// The repo's own attributes (`.git/info/attributes`), which the fixer
/// wrote to pick a `textconv` driver that shows "benign" for a file the
/// commit says is "evil", are gone before the review: the reviewer's
/// `git diff` shows "evil".
#[tokio::test]
async fn the_fixers_own_attributes_show_the_reviewer_nothing_else() {
    let bins = support::FakeBins::acquire("fix-review-textconv");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-review-textconv", 4).await;
    let saw = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let seeing = std::sync::Arc::clone(&saw);
    let acts = [Act::FixTextconv, Act::Review(CLEAN)];
    let next = std::sync::atomic::AtomicUsize::new(0);
    let worker = ScriptedBackend::seeing(move |run| {
        let i = next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if i == 1 {
            let diff = git(&run.tree, &["diff", "HEAD~1", "HEAD", "--", "EVIL.md"]);
            let changed: Vec<String> = diff
                .lines()
                .filter(|l| {
                    l.starts_with(['-', '+']) && !l.starts_with("---") && !l.starts_with("+++")
                })
                .map(str::to_owned)
                .collect();
            seeing.lock().unwrap().push(changed);
        }
        run_act(run, i, acts[i])
    });

    let summary = fix(&f, &worker).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    let saw = saw.lock().unwrap().clone();
    assert_eq!(saw, [vec!["-benign".to_owned(), "+evil".to_owned()]]);
}

/// A hook defined in a submodule's own config, which may run in the
/// clean's `submodule foreach`, changes nothing outside the tree: no
/// review output, marker or other file of the workspace root.
#[tokio::test]
async fn a_submodules_config_hook_changes_nothing_outside_the_tree() {
    let bins = support::FakeBins::acquire("fix-review-submodule-hook");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-review-submodule-hook", 7).await;
    vendor_lib(&f);
    let worker = reviewed_worker(vec![Act::FixSubmoduledPlantingHook, Act::Review(CLEAN)]);

    let summary = fix(&f, &worker).await;

    let root = worker.runs()[0].tree.parent().unwrap().to_owned();
    assert!(!root.join("planted-outside").exists(), "{summary:?}");
    for entry in std::fs::read_dir(&root).unwrap() {
        let path = entry.unwrap().path();
        if path.is_file() {
            let text = std::fs::read(&path).unwrap();
            assert!(
                !String::from_utf8_lossy(&text).contains("planted"),
                "{}",
                path.display()
            );
        }
    }
    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
}

/// A stop between a round and its answer resumes at the answer: the
/// resume sends the round's issues to the fixer, running neither the
/// fixer's own continuation nor the reviewer again.
#[tokio::test]
async fn a_stop_between_a_review_and_its_answer_resumes_at_the_answer() {
    let bins = support::FakeBins::acquire("fix-step-stop-answer");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-step-stop-answer", 3).await;
    let (summary, worker) = fix_until_stopped(&f, vec![Act::Fix, Act::Review(BLOCKING)], 1).await;
    assert_eq!(summary.outcome.as_deref(), Some("suspended"), "{summary:?}");
    let plan = pending_resume(&f).await;
    let resumed = reviewed_worker(vec![Act::Answer, Act::Review(CLEAN)]);

    let summary = resume(&f, &plan, &resumed).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    let runs = resumed.runs();
    assert!(runs[0].prompt.starts_with("answer"), "{}", runs[0].prompt);
    assert_eq!(
        runs[1].session,
        review_dir(&worker.runs()[0].session, summary.job_id, 2),
        "no review of round 1 again"
    );
}

/// A publish the forge refused is retried at the publish: no model runs,
/// neither a fixer nor a reviewer nor a curator, and the fix ships on its
/// recorded verdict.
#[tokio::test]
async fn a_publish_only_retry_runs_no_model() {
    let bins = support::FakeBins::acquire("fix-step-publish-only");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let mut f = fixture("fix-step-publish-only").await;
    review_on(&mut f, 3);
    f.cfg.review_curate = true;
    let nowhere = f.cfg.work_root.join("refusing.git");
    route_push(&f, Some(&nowhere.to_string_lossy()));
    let worker = reviewed_worker(vec![
        Act::Fix,
        Act::Review(BLOCKING),
        Act::Answer,
        Act::Review(CLEAN),
        Act::Curate(Curation::Squash),
    ]);
    let refused = fix(&f, &worker).await;
    assert_eq!(refused.outcome.as_deref(), Some("requeued"), "{refused:?}");
    let key = format!("url.{}.insteadOf", nowhere.display());
    git(&f.repo_dir, &["config", "--unset-all", &key]);
    route_push(&f, None);
    let pool =
        sqlx::SqlitePool::connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&f.db))
            .await
            .unwrap();
    sqlx::query("UPDATE jobs SET finished_at = finished_at - ?1")
        .bind(24 * 60 * 60_000_i64)
        .execute(&pool)
        .await
        .unwrap();
    let plan = pending_resume(&f).await;
    assert!(plan.free(), "a retry that only publishes is free");
    let retry = reviewed_worker(vec![]);

    let summary = resume(&f, &plan, &retry).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    assert!(retry.runs().is_empty(), "no model ran");
    assert_eq!(shipped_commits(&f), ["fix: the real bug, curated"]);
}

/// An operator's `restart` of a held fix ends its step record with its
/// checkpoint: the next attempt starts cold, at the fixer's playbook.
#[tokio::test]
async fn a_restart_release_starts_the_fix_over() {
    let (f, _worker, _bins) = held_by_review("fix-step-restart").await;
    assert!(f.store.fix_step(f.fid).await.unwrap().is_some());
    support::release(&f.store, f.fid, FindingJobKind::Fix, ReleaseAction::Restart).await;

    assert_eq!(f.store.fix_step(f.fid).await.unwrap(), None);
    assert!(checkpoint(&f).await.is_none());
}

/// An answer to an issue the fixer was not sent, one a round already
/// settled, is dropped: the settled issue keeps the answer its verdict
/// judged, and the body shows no unreviewed answer contradicting it.
#[tokio::test]
async fn an_answer_to_a_settled_issue_is_dropped() {
    let bins = support::FakeBins::acquire("fix-review-settled-answer");
    bins.ok("gh", "https://github.com/acme/widget/pull/42");
    let f = reviewed_fixture("fix-review-settled-answer", 4).await;
    let worker = reviewed_worker(vec![
        Act::Fix,
        Act::Review(BLOCKING),
        Act::Answer,
        Act::ReviewJudging(NOT_BLOCKING, Some("addressed")),
        Act::AnswerFile(
            r#"[{"id": 3, "answer": "addressed", "text": "tested"},
                {"id": 1, "answer": "rebutted", "text": "never was a bug"}]"#,
        ),
        Act::Review(CLEAN),
    ]);

    let summary = fix(&f, &worker).await;

    assert_eq!(summary.outcome.as_deref(), Some("pr_open"), "{summary:?}");
    let review = fix_review(&f, summary.job_id).await;
    let settled = review.issues.iter().find(|i| i.id == 1).unwrap();
    let answers: Vec<_> = settled.answers.iter().map(|a| a.answer).collect();
    assert_eq!(
        answers,
        [hunter::store::AnswerKind::Addressed],
        "{settled:?}"
    );
    let new = review.issues.iter().find(|i| i.id == 3).unwrap();
    assert_eq!(new.answers.len(), 1, "{new:?}");
    let body = pr_body(&bins);
    assert!(!body.contains("not reviewed"), "{body}");
}

/// With no clone at all, the fix clones it and runs.
#[tokio::test]
async fn a_fix_with_no_clone_clones_it_and_runs() {
    let f = fixture("fix-no-clone").await;
    let finding = f.store.get_finding(f.fid).await.unwrap().unwrap();
    let bins = support::FakeBins::acquire("fix-no-clone");
    let _route = bins.remove_clone(&f.store, finding.repo_id).await;
    let backend =
        ScriptedBackend::writing("NOT-A-BUG.md", "Classification: wrong\nmisread the code");

    let summary = hunter::scheduler::run_fix(
        &support::scope(&f.store),
        f.store.test_lane(),
        &f.cfg,
        Attempt::Cold(&finding),
        &backend,
    )
    .await
    .unwrap();

    assert_eq!(summary.outcome.as_deref(), Some("rejected"), "{summary:?}");
    support::assert_cloned(&f.store, finding.repo_id);
    support::assert_repo_elsewhere_untouched(&f.store, finding.repo_id);
}

/// A fix whose repo has no clone, and whose clone cannot be made: the job
/// ends with the clone's failure, before any worker, counted on the repo's
/// `sync` and not on the fix; while the repo's host is unreachable,
/// nothing is counted.
#[tokio::test]
async fn a_fix_whose_clone_cannot_be_made_counts_on_the_repos_sync() {
    let host = support::FORGE_HOST;
    let bins = support::FakeBins::acquire("fix-clone-fails");
    for reachable in [true, false] {
        let url = format!("https://{host}/acme/widget");
        let mut f = fixture_on("fix-clone-fails", &url, ForgeName::Github).await;
        f.cfg.network_gate = true;
        let rid = f.store.get_finding(f.fid).await.unwrap().unwrap().repo_id;
        std::fs::remove_dir_all(f.store.clone_dir(rid)).unwrap();
        // The clone goes nowhere, and fails at once, without a network.
        let nowhere = f.cfg.work_root.join("no-such-remote.git");
        let rule = format!("url.{}.insteadOf", nowhere.display());
        let _route = [
            bins.env("GIT_CONFIG_COUNT", std::path::Path::new("1")),
            bins.env("GIT_CONFIG_KEY_0", std::path::Path::new(&rule)),
            bins.env("GIT_CONFIG_VALUE_0", std::path::Path::new(&url)),
        ];
        let down: &[&str] = if reachable { &[] } else { &[host] };
        let backend = ScriptedBackend::noop().offline(down);

        let summary = fix(&f, &backend).await;

        assert!(backend.runs().is_empty(), "no worker");
        assert!(
            summary
                .skipped
                .as_deref()
                .is_some_and(|why| why.starts_with("clone failed")),
            "{summary:?}"
        );
        assert_eq!(fix_streak(&f).await.streak, 0, "not the fix's");
        assert!(held(&f).await.is_none());
        let after = f.store.get_finding(f.fid).await.unwrap().unwrap();
        assert_eq!(after.status, hunter::domain::FindingStatus::Queued);
        let sync = f
            .store
            .repo_work_streak(rid, hunter::domain::RepoWorkKind::Sync)
            .await
            .unwrap();
        if reachable {
            assert_eq!(
                (sync.streak, sync.last_failure.as_deref()),
                (1, Some("clone failed")),
                "the repo's"
            );
        } else {
            assert_eq!(sync.streak, 0, "the network's: nothing counted");
            assert_eq!(summary.unreachable.as_deref(), Some(host), "{summary:?}");
            // The job it made ended failed, offline or not.
            assert_eq!(
                summary.state,
                Some(hunter::domain::JobState::Failed),
                "{summary:?}"
            );
        }
    }
}

/// N cycles make progress past a queued fix whose repo's clone cannot be
/// made: the clone is tried once per pause, not every cycle, another
/// repo's work runs meanwhile, the third failure holds the repo, and a
/// restart brings its work back ([`support::assert_progress`]).
#[tokio::test]
async fn a_fix_whose_clone_keeps_failing_does_not_starve_another_repo() {
    let f = fixture("fix-stuck").await;
    let bins = support::FakeBins::acquire("fix-stuck");
    let rid = f.store.get_finding(f.fid).await.unwrap().unwrap().repo_id;
    let broken = bins.break_clone(&f.store, rid).await;
    let good = support::add_good_repo(&f.store, &f.cfg).await;

    support::assert_progress(
        &f.store,
        &f.cfg,
        &ScriptedBackend::noop(),
        &bins,
        broken,
        good,
    )
    .await;
}

/// N cycles make progress past a queued fix whose repo's clone is one whose
/// git directory the daemon cannot reset ([`support::assert_progress`]):
/// every job of the repo is refused under `clone not reset`, counted on its
/// `sync`, until the reset succeeds.
#[tokio::test]
async fn a_fix_whose_clone_cannot_be_reset_does_not_starve_another_repo() {
    let f = fixture("fix-unreset").await;
    let bins = support::FakeBins::acquire("fix-unreset");
    let rid = f.store.get_finding(f.fid).await.unwrap().unwrap().repo_id;
    let broken = bins.unreset_clone(&f.store, rid).await;
    let good = support::add_good_repo(&f.store, &f.cfg).await;

    support::assert_progress(
        &f.store,
        &f.cfg,
        &ScriptedBackend::noop(),
        &bins,
        broken,
        good,
    )
    .await;
}

/// N cycles make progress past a queued fix whose repo's clone is a
/// directory without a `.git` ([`support::assert_progress`]): refused as a
/// clone not reset, until it is made afresh.
#[tokio::test]
async fn a_fix_whose_clone_has_no_git_directory_does_not_starve_another_repo() {
    let f = fixture("fix-gutted").await;
    let bins = support::FakeBins::acquire("fix-gutted");
    let rid = f.store.get_finding(f.fid).await.unwrap().unwrap().repo_id;
    let broken = bins.gut_clone(&f.store, rid).await;
    let good = support::add_good_repo(&f.store, &f.cfg).await;

    support::assert_progress(
        &f.store,
        &f.cfg,
        &ScriptedBackend::noop(),
        &bins,
        broken,
        good,
    )
    .await;
}

/// A clone that is another repository's is no failure of the network's: it
/// is counted on the repo's `sync` while the repo's host is unreachable
/// too, unlike a clone that cannot be made.
#[tokio::test]
async fn a_fix_in_another_repositorys_clone_counts_while_the_host_is_unreachable() {
    let host = support::FORGE_HOST;
    let url = format!("https://{host}/acme/widget");
    let mut f = fixture_on("fix-foreign-offline", &url, ForgeName::Github).await;
    f.cfg.network_gate = true;
    let rid = f.store.get_finding(f.fid).await.unwrap().unwrap().repo_id;
    let _broken = support::misplace_clone(&f.store, rid);
    let backend = ScriptedBackend::noop().offline(&[host]);

    let summary = fix(&f, &backend).await;

    assert!(backend.runs().is_empty(), "no worker");
    assert_eq!(summary.unreachable, None, "{summary:?}");
    assert_eq!(support::sync_streak(&f.store, rid).await, 1);
    assert_eq!(fix_streak(&f).await.streak, 0, "not the fix's");
}

/// N cycles make progress past a queued fix whose repo's clone is another
/// repository's ([`support::assert_progress`]): the fix, which fetches
/// nothing, does not work there either.
#[tokio::test]
async fn a_fix_whose_clone_is_another_repositorys_does_not_starve_another_repo() {
    let f = fixture("fix-foreign").await;
    let bins = support::FakeBins::acquire("fix-foreign");
    let rid = f.store.get_finding(f.fid).await.unwrap().unwrap().repo_id;
    let broken = support::misplace_clone(&f.store, rid);
    let good = support::add_good_repo(&f.store, &f.cfg).await;

    support::assert_progress(
        &f.store,
        &f.cfg,
        &ScriptedBackend::noop(),
        &bins,
        broken,
        good,
    )
    .await;
}

/// A fix whose failures are counted nowhere (the write is refused), its
/// worker's or its runner's error, is passed over by the job lane after the
/// fourth, and another repo's work runs
/// ([`support::assert_loop_passed_over`]).
#[tokio::test]
async fn a_fix_that_counts_nothing_is_passed_over() {
    let bins = support::FakeBins::acquire("fix-loop");
    for errs in [false, true] {
        let f = fixture("fix-loop").await;
        let rid = f.store.get_finding(f.fid).await.unwrap().unwrap().repo_id;
        let other = support::add_good_repo(&f.store, &f.cfg).await;
        support::refuse_counts(&f.db, rid).await;
        let stuck = hunter::store::JobPlace::Finding(f.fid);
        let backend = support::failing_worker(errs);

        support::assert_loop_passed_over(&f.store, &f.cfg, &backend, stuck, other).await;
    }
    drop(bins);
}

/// A fix paused by its cap six cycles in a row, each continuing the last,
/// moves on every time (a new checkpoint): the job lane's loop guard does
/// not pass over it, though no failure is counted and nothing else of the
/// finding changes.
#[tokio::test]
async fn a_fix_paused_and_continued_in_a_row_is_no_loop() {
    let f = fixture("fix-no-loop").await;
    let mut jobs = support::jobs(&f.store);
    let pausing = ScriptedBackend::new(|tree| hunter::types::RunResult {
        exit_code: None,
        killed_reason: Some("cap".to_owned()),
        ..support::done_with_transcript(tree)
    });

    for n in 1..=6 {
        let summary = hunter::scheduler::run_cycle(&mut jobs, &f.cfg, &pausing, None).await;
        assert_eq!(summary.finding_id, Some(f.fid), "cycle {n}: {summary:?}");
        assert_eq!(
            summary.state,
            Some(hunter::domain::JobState::Suspended),
            "cycle {n}: {summary:?}"
        );
    }

    assert_eq!(support::guard_events(&f.store).await, [""; 0]);
}
