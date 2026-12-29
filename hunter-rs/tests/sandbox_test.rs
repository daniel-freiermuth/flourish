#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
//! The worker sandbox (`hunter::sandbox`), through `run_worker` with a
//! scripted `omp`: what a worker sees and what it cannot, what it keeps
//! in its repo's home, what it may change in the clone, the outputs it
//! writes, and the startup probe.
//!
//! The scripted `omp` lives in a [`FakeBins`] directory, which every
//! sandbox shows (`TempDir::new`). Everything a worker must not see is in
//! a [`TempDir::hidden`]: the operator's home and the work root.

mod support;

use std::path::{Path, PathBuf};

use hunter::backends::omp_scavenge::harness;
use hunter::child::Leash;
use hunter::config::Config;
use hunter::types::RunResult;
use hunter::workspace::Workspace;
use support::{FakeBins, TempDir};

/// A scripted `omp`, a hidden operator's home with secrets and a tool
/// cache, and a hidden work root.
///
/// Field order is drop order: the environment first, then `PATH`, then
/// the directories.
struct Fixture {
    _env: Vec<support::EnvGuard>,
    bins: FakeBins,
    home: TempDir,
    _root: TempDir,
    cfg: Config,
}

impl Fixture {
    fn new(label: &str) -> Self {
        let bins = FakeBins::acquire(label);
        let home = TempDir::hidden(&format!("{label}-home"));
        let root = TempDir::hidden(&format!("{label}-root"));
        for (file, text) in [
            (".ssh/id_ed25519", "PRIVATE KEY\n"),
            (".cargo/credentials.toml", "token = \"secret\"\n"),
            (".cargo/registry/cached.crate", "crate\n"),
        ] {
            let path = home.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        let env = vec![
            bins.env("HOME", home.path()),
            bins.env("SSH_AUTH_SOCK", &home.join("agent.sock")),
            bins.env("XDG_RUNTIME_DIR", &home.join("run")),
        ];
        let mut cfg = support::load_config(root.path());
        cfg.poll_s = 0.02;
        Self {
            _env: env,
            bins,
            home,
            _root: root,
            cfg,
        }
    }

    /// Chain `chain`'s workspace in the clone `repos/repo-<repo>`, a
    /// plain directory: its tree made, nothing else.
    fn ws(&self, repo: i64, chain: i64) -> Workspace {
        let clone = self.clone_dir(repo);
        std::fs::create_dir_all(&clone).unwrap();
        let ws = Workspace::for_chain(&self.cfg.work_root, &clone, chain).of_repo(repo);
        std::fs::create_dir_all(&ws.tree).unwrap();
        ws
    }

    fn clone_dir(&self, repo: i64) -> PathBuf {
        self.cfg
            .work_root
            .join("repos")
            .join(format!("repo-{repo}"))
    }

    /// Run `body` as the worker in `ws`; it starts in the tree.
    fn run(&self, ws: &Workspace, body: &str) -> RunResult {
        self.bins.script("omp", body);
        harness::run_worker(
            &self.cfg,
            ws,
            "prompt",
            Some(1_000_000),
            30,
            None,
            None,
            None,
            &Leash::default(),
        )
    }
}

/// What the worker wrote to `report` in its tree.
fn report(ws: &Workspace) -> String {
    std::fs::read_to_string(ws.tree.join("report")).unwrap_or_else(|e| {
        panic!("no report in {}: {e}", ws.tree.display());
    })
}

/// Everything of the operator's that a worker must not reach, each probe
/// printing a name only when it reached it. The tool cache it should see
/// is probed the other way round.
#[test]
fn a_worker_sees_its_job_and_nothing_of_the_operators() {
    let fx = Fixture::new("sandbox-sees");
    let ws = fx.ws(1, 1);
    let other = fx.ws(2, 2);
    std::fs::write(other.tree.join("theirs"), "other chain\n").unwrap();
    let elsewhere = TempDir::hidden("sandbox-sees-elsewhere");
    std::fs::write(elsewhere.join("notes"), "operator's\n").unwrap();
    let body = format!(
        r#"{{
test -e "$HOME/.ssh/id_ed25519" && echo home-ssh
test -e "$HOME/.cargo/credentials.toml" && echo cargo-credentials
test -e "$HOME/.cargo/registry/cached.crate" || echo no-tool-cache
test -e '{elsewhere}' && echo operator-files
test -e '{other}' && echo other-chain
ls -A /run/user 2>/dev/null | grep -q . && echo run-user
test -e /sys/fs/cgroup/cgroup.procs && echo cgroups
ls '/proc/{pid}/root/' >/dev/null 2>&1 && echo daemon-root
cat '/proc/{pid}/environ' >/dev/null 2>&1 && echo daemon-environ
test -n "$SSH_AUTH_SOCK" && echo agent
test -n "$XDG_RUNTIME_DIR" && echo runtime-dir
test "$TMPDIR" = /tmp || echo tmpdir
test "$GIT_NO_REPLACE_OBJECTS" = 1 || echo replace-objects
echo job > /tmp/written
test "$(cat '{tmp}/written')" = job || echo not-the-jobs-tmp
}} > report"#,
        elsewhere = elsewhere.join("notes").display(),
        other = other.tree.join("theirs").display(),
        pid = std::process::id(),
        tmp = hunter::sandbox::scratch_dir(&ws.root).display(),
    );

    let res = fx.run(&ws, &body);

    assert_eq!(report(&ws), "", "reached: {}", res.stdout_tail);
}

/// Nothing of the daemon's environment beyond the allowlist reaches a
/// worker, `OMP_*` included: the daemon's `OMP_AUTH_BROKER_URL` and
/// `OMP_AUTH_BROKER_TOKEN` would make the worker's omp a client of the
/// operator's broker, whose snapshot holds every login, around the run's
/// gateway token.
#[test]
fn no_daemon_variable_outside_the_allowlist_reaches_a_worker() {
    let fx = Fixture::new("sandbox-env");
    let _env = [
        fx.bins
            .env("OMP_AUTH_BROKER_URL", Path::new("http://127.0.0.1:8765")),
        fx.bins
            .env("OMP_AUTH_BROKER_TOKEN", Path::new("operators-broker-token")),
        fx.bins
            .env("PI_AUTH_BROKER_URL", Path::new("http://127.0.0.1:8765")),
        fx.bins.env("OMP_FOO", Path::new("bar")),
        fx.bins.env("HUNTER_TEST_SECRET", Path::new("daemon only")),
    ];
    let ws = fx.ws(1, 1);

    let res = fx.run(&ws, "env > report");

    let env = report(&ws);
    let names: Vec<&str> = env
        .lines()
        .filter_map(|line| line.split_once('=').map(|(k, _)| k))
        .collect();
    assert!(
        names.iter().all(|k| !k.starts_with("OMP_")),
        "{env}\n{}",
        res.stdout_tail
    );
    for leaked in ["BROKER", "HUNTER_TEST_SECRET", "operators-broker-token"] {
        assert!(!env.contains(leaked), "{leaked} reached the worker:\n{env}");
    }
}

/// The home layer is the repo's: kept for its next worker, unseen by
/// another repo's, and never the operator's home. A tool cache's changes,
/// a deletion included, stay in the layer; the real cache is untouched.
#[test]
fn a_workers_home_persists_for_its_repo_only() {
    let fx = Fixture::new("sandbox-home");
    let first = fx.ws(1, 1);
    fx.run(
        &first,
        "echo kept > \"$HOME/state\"\n\
         echo added > \"$HOME/.cargo/registry/added\"\n\
         rm \"$HOME/.cargo/registry/cached.crate\"\n",
    );
    assert!(!fx.home.join("state").exists(), "not the operator's home");
    assert!(!fx.home.join(".cargo/registry/added").exists());
    assert!(
        fx.home.join(".cargo/registry/cached.crate").exists(),
        "the real cache keeps what the worker deleted"
    );

    let probe = "{ cat \"$HOME/state\"; cat \"$HOME/.cargo/registry/added\"; \
                 test -e \"$HOME/.cargo/registry/cached.crate\" && echo cached; } > report 2>/dev/null";
    let next = fx.ws(1, 2);
    fx.run(&next, probe);
    assert_eq!(report(&next), "kept\nadded\n", "the repo's next worker");

    let elsewhere = fx.ws(2, 3);
    fx.run(&elsewhere, probe);
    assert_eq!(report(&elsewhere), "cached\n", "another repo's worker");
}

/// A worker commits as the operator, whatever the operator's own git
/// config does around that: the identity comes from an `[include]` here,
/// next to commit signing, a credential helper and a URL rewrite. The
/// worker gets the resolved identity and signing off, and nothing else
/// of that config: its commit works unsigned, under the operator's name.
#[test]
fn a_worker_commits_as_the_operator_with_none_of_their_other_git_settings() {
    let fx = Fixture::new("sandbox-git");
    let clone = fx.clone_dir(1);
    std::fs::create_dir_all(&clone).unwrap();
    support::git(&clone, &["init", "-q"]);
    support::git(&clone, &["commit", "-q", "--allow-empty", "-m", "seed"]);
    let ws = Workspace::for_chain(&fx.cfg.work_root, &clone, 1).of_repo(1);
    std::fs::create_dir_all(&ws.root).unwrap();
    support::git(
        &ws.root,
        &[
            "clone",
            "-q",
            "--shared",
            clone.to_str().unwrap(),
            ws.tree.to_str().unwrap(),
        ],
    );
    std::fs::write(
        fx.home.join("ident"),
        "[user]\n\tname = \"Ada Operator; of #ops\"\n\temail = ada@operator.invalid\n",
    )
    .unwrap();
    std::fs::write(
        fx.home.join(".gitconfig"),
        "[include]\n\tpath = ident\n[commit]\n\tgpgsign = true\n[tag]\n\tgpgsign = true\n\
         [credential]\n\thelper = store\n[url \"git@example.invalid:\"]\n\
         \tinsteadOf = https://example.invalid/\n",
    )
    .unwrap();

    let res = fx.run(
        &ws,
        r"{
git commit -q --allow-empty -m sandboxed && echo committed
git config --get credential.helper && echo helper
git config --get-regexp '^url\.' && echo rewrite
git config --get include.path && echo include
} > report 2>&1",
    );

    assert_eq!(report(&ws), "committed\n", "{}", res.stdout_tail);
    assert_eq!(
        support::git(&ws.tree, &["log", "-1", "--format=%an <%ae>|%s|%G?"]),
        "Ada Operator; of #ops <ada@operator.invalid>|sandboxed|N\n"
    );
}

/// An operator whose git config names no identity: the worker commits as
/// hunter's neutral one.
#[test]
fn a_worker_without_an_operator_identity_commits_as_hunter() {
    let fx = Fixture::new("sandbox-git-neutral");
    let _global = fx.bins.env("GIT_CONFIG_GLOBAL", Path::new("/dev/null"));
    let _system = fx.bins.env("GIT_CONFIG_SYSTEM", Path::new("/dev/null"));
    let ws = fx.ws(1, 1);

    fx.run(&ws, "cat \"$HOME/.gitconfig\" > report\n");

    let (name, email) = hunter::sandbox::NEUTRAL_IDENTITY;
    assert!(
        report(&ws).contains(&format!("name = \"{name}\"\n\temail = \"{email}\"")),
        "{}",
        report(&ws)
    );
}

/// A work root reached through a symlink (`hunter/data -> /mnt/big/data`,
/// a symlinked home): the job's paths are mounted where they resolve to
/// and the given paths lead to them, and the job repo's alternates, which
/// name the clone's objects where git resolves them, reach them there.
/// git works in the worker, `status` and `commit`, and the startup probe
/// passes.
#[test]
fn git_works_in_a_worker_under_a_symlinked_work_root() {
    let mut fx = Fixture::new("sandbox-linked-root");
    let links = TempDir::hidden("sandbox-linked-root-links");
    std::fs::create_dir_all(&fx.cfg.work_root).unwrap();
    std::os::unix::fs::symlink(&fx.cfg.work_root, links.join("data")).unwrap();
    fx.cfg.work_root = links.join("data");
    let clone = fx.clone_dir(1);
    std::fs::create_dir_all(&clone).unwrap();
    support::git(&clone, &["init", "-q"]);
    support::git(&clone, &["commit", "-q", "--allow-empty", "-m", "seed"]);
    let ws = Workspace::for_chain(&fx.cfg.work_root, &clone, 1).of_repo(1);
    std::fs::create_dir_all(&ws.root).unwrap();
    support::git(
        &ws.root,
        &[
            "clone",
            "-q",
            "--shared",
            clone.to_str().unwrap(),
            ws.tree.to_str().unwrap(),
        ],
    );
    // The clone's objects as the daemon names them in a job repo's
    // alternates (`CloneHold::make_job_repo`).
    std::fs::write(
        ws.tree.join(".git/objects/info/alternates"),
        format!("{}\n", hunter::clones::objects_of(&clone).display()),
    )
    .unwrap();

    let res = fx.run(
        &ws,
        "{ git status --porcelain -uno && echo status; echo new > new; git add new \
         && git commit -q -m sandboxed && echo committed; } > report 2>&1\n",
    );

    assert_eq!(report(&ws), "status\ncommitted\n", "{}", res.stdout_tail);
    assert_eq!(
        support::git(&ws.tree, &["log", "-1", "--format=%s"]),
        "sandboxed\n"
    );
    hunter::sandbox::check(&fx.cfg.root, &fx.cfg.work_root, &[], "omp", &[]).unwrap();
}

/// Chain `chain`'s workspace, its tree a job repo of `clone`, borrowing
/// the clone's objects as the daemon names them in a job repo's
/// alternates (`CloneHold::make_job_repo`).
fn job_repo_of(fx: &Fixture, clone: &Path, chain: i64) -> Workspace {
    let ws = Workspace::for_chain(&fx.cfg.work_root, clone, chain).of_repo(1);
    std::fs::create_dir_all(&ws.root).unwrap();
    support::git(
        &ws.root,
        &[
            "clone",
            "-q",
            "--shared",
            clone.to_str().unwrap(),
            ws.tree.to_str().unwrap(),
        ],
    );
    std::fs::write(
        ws.tree.join(".git/objects/info/alternates"),
        format!("{}\n", hunter::clones::objects_of(clone).display()),
    )
    .unwrap();
    ws
}

/// A worker of an earlier version, which saw its clone's `.git`, could
/// plant there what git reads paths from: an alternates file. Nothing it
/// names is mounted for a worker now, which sees the clone's objects
/// alone, at the daemon's path (its git may fail on the broken clone; it
/// does not reach the directory).
#[test]
fn paths_planted_in_the_clones_git_show_a_worker_nothing() {
    let fx = Fixture::new("sandbox-planted-paths");
    let secret = TempDir::hidden("sandbox-planted-paths-secret");
    std::fs::write(secret.join("token"), "secret\n").unwrap();
    std::fs::create_dir_all(secret.join("info")).unwrap();
    let clone = fx.clone_dir(1);
    std::fs::create_dir_all(&clone).unwrap();
    support::git(&clone, &["init", "-q"]);
    support::git(&clone, &["commit", "-q", "--allow-empty", "-m", "seed"]);
    let ws = job_repo_of(&fx, &clone, 1);
    let s = secret.path().display();
    std::fs::write(clone.join(".git/objects/info/alternates"), format!("{s}\n")).unwrap();

    fx.run(
        &ws,
        &format!("{{ cat '{s}/token' || echo unseen; }} > report 2>/dev/null\n"),
    );

    assert_eq!(report(&ws), "unseen\n");
}

/// The clone's `objects` made a symlink (as a worker of an earlier
/// version, which saw the clone's `.git`, could have left it) is not
/// mounted: bwrap would mount what the link names. The worker sees
/// nothing there.
#[test]
fn a_symlinked_object_store_of_the_clone_is_never_mounted() {
    let fx = Fixture::new("sandbox-objects-link");
    let secret = TempDir::hidden("sandbox-objects-link-secret");
    std::fs::write(secret.join("token"), "secret\n").unwrap();
    let clone = fx.clone_dir(1);
    std::fs::create_dir_all(&clone).unwrap();
    support::git(&clone, &["init", "-q"]);
    support::git(&clone, &["commit", "-q", "--allow-empty", "-m", "seed"]);
    let ws = job_repo_of(&fx, &clone, 1);
    let objects = hunter::clones::objects_of(&clone);
    std::fs::rename(&objects, clone.join(".git/objects-moved")).unwrap();
    std::os::unix::fs::symlink(secret.path(), &objects).unwrap();

    fx.run(
        &ws,
        &format!(
            "{{ cat '{}/token' || echo unseen; }} > report 2>/dev/null\n",
            objects.display()
        ),
    );

    assert_eq!(report(&ws), "unseen\n");
}

/// A worker program that is a shim dispatching on the name it is run by
/// (mise's `shims/omp` and Volta's `bin/omp` link to one binary) runs as
/// `omp`: the sandbox runs the path it was found at, not the file it
/// resolves to, which only has to be shown too.
#[test]
fn a_shim_worker_program_runs_by_its_own_name() {
    let mut fx = Fixture::new("sandbox-shim");
    let mise = TempDir::hidden("sandbox-shim-mise");
    script(
        &mise.join("bin/mise"),
        "case \"$(basename \"$0\")\" in omp) echo omp > report;; *) echo \"mise $*\" > report;; esac",
    );
    std::fs::create_dir_all(mise.join("shims")).unwrap();
    std::os::unix::fs::symlink(mise.join("bin/mise"), mise.join("shims/omp")).unwrap();
    let _path = path_first(&fx, &mise.join("bin"));
    fx.cfg.omp_bin = mise.join("shims/omp").to_string_lossy().into_owned();
    let ws = fx.ws(1, 1);

    hunter::sandbox::check(&fx.cfg.root, &fx.cfg.work_root, &[], &fx.cfg.omp_bin, &[]).unwrap();
    let res = run_program(&fx, &ws);

    assert_eq!(report(&ws), "omp\n", "{}", res.stdout_tail);
}

/// A worker commits in its own repository, reading the history it
/// borrows from the clone's object store, and reaches nothing else of the
/// clone's `.git`: not its objects to write, nor its refs, config or
/// hooks, which the daemon's own git in the clone obeys.
#[test]
fn a_worker_commits_in_its_repo_and_cannot_touch_the_clones_git() {
    let fx = Fixture::new("sandbox-git");
    let clone = fx.clone_dir(1);
    std::fs::create_dir_all(&clone).unwrap();
    support::git(&clone, &["init", "-q"]);
    support::git(&clone, &["commit", "-q", "--allow-empty", "-m", "seed"]);
    let ws = Workspace::for_chain(&fx.cfg.work_root, &clone, 1).of_repo(1);
    std::fs::create_dir_all(&ws.root).unwrap();
    support::git(
        &ws.root,
        &[
            "clone",
            "-q",
            "--shared",
            clone.to_str().unwrap(),
            ws.tree.to_str().unwrap(),
        ],
    );
    let config = std::fs::read_to_string(clone.join(".git/config")).unwrap();
    let body = format!(
        r"{{
git -c user.name=w -c user.email=w@w.invalid commit -q --allow-empty -m sandboxed && echo committed
git log -1 --format=%s HEAD~1 | grep -q seed && echo reads-history
printf '[core]\n\tfsmonitor = touch /tmp/owned\n' >> '{git}/config' 2>/dev/null && echo config
touch '{git}/hooks/post-checkout' 2>/dev/null && echo hook
touch '{git}/refs/heads/planted' 2>/dev/null && echo ref
touch '{git}/objects/planted' 2>/dev/null && echo objects
test -e '{git}/HEAD' && echo clone-head
}} > report",
        git = clone.join(".git").display(),
    );

    let res = fx.run(&ws, &body);

    assert_eq!(
        report(&ws),
        "committed\nreads-history\n",
        "{}",
        res.stdout_tail
    );
    assert_eq!(
        support::git(&ws.tree, &["log", "-1", "--format=%s"]),
        "sandboxed\n"
    );
    assert_eq!(
        std::fs::read_to_string(clone.join(".git/config")).unwrap(),
        config
    );
    assert!(!clone.join(".git/hooks/post-checkout").exists());
    assert!(!clone.join(".git/refs/heads/planted").exists());
    assert!(!clone.join(".git/objects/planted").exists());
}

/// A worker can leave its chain's `tmp/` or `out/` a symlink to a
/// directory of the operator's; the next run's sandbox binds neither
/// through it: the link is replaced by a directory of the chain's own,
/// bound by its descriptor, so the run writes there and the directory
/// the link named gets nothing.
#[test]
fn a_symlinked_tmp_or_stage_is_never_bound() {
    let fx = Fixture::new("sandbox-links");
    let elsewhere = TempDir::hidden("sandbox-links-elsewhere");
    for (chain, dir) in [(1, "tmp"), (2, "out")] {
        let mut ws = fx.ws(1, chain);
        let output = fx.cfg.work_root.join("out").join("job2.findings.json");
        if dir == "out" {
            ws = ws.writing(output.clone());
        }
        std::os::unix::fs::symlink(elsewhere.path(), ws.root.join(dir)).unwrap();

        let res = fx.run(
            &ws,
            &format!(
                "echo x > /tmp/written; echo x > '{}'; echo ran > report",
                output.display()
            ),
        );

        assert_eq!(res.exit_code, Some(0), "{dir}: {}", res.stdout_tail);
        assert_eq!(report(&ws), "ran\n", "{dir}");
        assert_eq!(
            std::fs::read_dir(elsewhere.path()).unwrap().count(),
            0,
            "{dir}"
        );
        if dir == "out" {
            assert!(output.is_file(), "the output came back from the stage");
        }
    }
}

/// Of the shared output directory a worker sees its own files only: it
/// reads what an earlier attempt left there, replaces it (by rename, as an
/// editor does), and the daemon finds the new one where it looks. Another
/// job's file there is neither seen nor changed.
#[test]
fn a_worker_writes_its_own_outputs_and_sees_no_other() {
    let fx = Fixture::new("sandbox-out");
    let out = fx.cfg.work_root.join("out");
    std::fs::create_dir_all(&out).unwrap();
    let own = out.join("job7.findings.json");
    std::fs::write(&own, "old\n").unwrap();
    let theirs = out.join("job8.findings.json");
    std::fs::write(&theirs, "theirs\n").unwrap();
    let ws = fx.ws(1, 7).writing(own.clone());

    let body = format!(
        "cat '{own}' > seen\nls -A '{out}' > listing\n\
         echo new > '{own}.tmp' && mv '{own}.tmp' '{own}'\n\
         echo forged > '{theirs}'\n",
        own = own.display(),
        out = out.display(),
        theirs = theirs.display(),
    );
    fx.run(&ws, &body);

    assert_eq!(
        std::fs::read_to_string(ws.tree.join("seen")).unwrap(),
        "old\n"
    );
    assert_eq!(
        std::fs::read_to_string(ws.tree.join("listing")).unwrap(),
        "job7.findings.json\n"
    );
    assert_eq!(std::fs::read_to_string(&own).unwrap(), "new\n");
    assert_eq!(std::fs::read_to_string(&theirs).unwrap(), "theirs\n");

    // A symlink under the output's name is not taken for the output.
    fx.run(
        &ws,
        &format!(
            "rm '{own}' && ln -s /etc/hostname '{own}'\n",
            own = own.display()
        ),
    );
    assert!(
        std::fs::symlink_metadata(&own).is_err(),
        "a symlink is not put back"
    );
}

/// Outputs on another filesystem than the work root's `jobs/` (here
/// `/dev/shm`, its own tmpfs) are moved by copy both ways, and the copy
/// into the stage replaces a symlink a worker left there rather than
/// writing through it into the operator's file.
#[test]
fn outputs_on_another_filesystem_move_without_following_a_workers_symlink() {
    use std::os::unix::fs::MetadataExt;
    let fx = Fixture::new("sandbox-out-xdev");
    let elsewhere = TempDir::hidden_in(Path::new("/dev/shm"), "sandbox-out-xdev");
    let operators = TempDir::hidden("sandbox-out-xdev-operator");
    let secret = operators.join("secret");
    std::fs::write(&secret, "secret\n").unwrap();
    let own = elsewhere.join("job7.findings.json");
    std::fs::write(&own, "old\n").unwrap();
    let ws = fx.ws(1, 7).writing(own.clone());
    std::fs::create_dir_all(&ws.root).unwrap();
    assert_ne!(
        std::fs::metadata(elsewhere.path()).unwrap().dev(),
        std::fs::metadata(&ws.root).unwrap().dev(),
        "the test needs /dev/shm on a filesystem of its own"
    );

    fx.run(
        &ws,
        &format!(
            "cat '{own}' > seen && rm '{own}' && ln -s '{secret}' '{own}'\n",
            own = own.display(),
            secret = secret.display()
        ),
    );
    assert_eq!(
        std::fs::read_to_string(ws.tree.join("seen")).unwrap(),
        "old\n"
    );
    assert!(
        std::fs::symlink_metadata(&own).is_err(),
        "a symlink is not put back"
    );

    std::fs::write(&own, "second\n").unwrap();
    fx.run(
        &ws,
        &format!(
            "cat '{own}' > seen && echo third > '{own}'\n",
            own = own.display()
        ),
    );
    assert_eq!(
        std::fs::read_to_string(ws.tree.join("seen")).unwrap(),
        "second\n"
    );
    assert_eq!(std::fs::read_to_string(&own).unwrap(), "third\n");
    assert_eq!(std::fs::read_to_string(&secret).unwrap(), "secret\n");
    let left: Vec<_> = std::fs::read_dir(ws.root.join("out"))
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert!(left.is_empty(), "nothing left in the stage: {left:?}");
}

/// A worker that replaced the output stage (`jobs/<origin>/out`) with a
/// symlink to a directory of the operator's gets neither that directory
/// nor its output moved into it on the next run: the symlink is removed
/// and a real stage made.
#[test]
fn a_stage_replaced_by_a_symlink_is_not_followed() {
    let fx = Fixture::new("sandbox-stage-link");
    let operators = TempDir::hidden("sandbox-stage-link-operator");
    std::fs::write(operators.join("secret"), "secret\n").unwrap();
    let out = fx.cfg.work_root.join("out");
    std::fs::create_dir_all(&out).unwrap();
    let own = out.join("job7.findings.json");
    std::fs::write(&own, "old\n").unwrap();
    let ws = fx.ws(1, 7).writing(own.clone());
    let stage = ws.root.join("out");
    fx.run(
        &ws,
        &format!(
            "rm -rf '{stage}' && ln -s '{operators}' '{stage}'\n",
            stage = stage.display(),
            operators = operators.path().display()
        ),
    );
    std::fs::write(&own, "again\n").unwrap();

    fx.run(
        &ws,
        &format!("ls -A '{out}' > listing\n", out = out.display()),
    );

    assert_eq!(
        std::fs::read_to_string(ws.tree.join("listing")).unwrap(),
        "job7.findings.json\n"
    );
    assert_eq!(std::fs::read_to_string(&own).unwrap(), "again\n");
    let left: Vec<_> = std::fs::read_dir(operators.path())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(
        left,
        ["secret"],
        "nothing moved into the operator's directory"
    );
}

/// A worker's git runs ssh with no config (`-F /dev/null`): in the user
/// namespace root's system config reads as nobody's, which ssh refuses.
/// Once the repo's home layer has a `~/.ssh/config`, that one.
#[test]
fn a_workers_ssh_reads_its_homes_config_or_none() {
    let fx = Fixture::new("sandbox-ssh");
    let first = fx.ws(1, 1);
    fx.run(
        &first,
        "printf '%s' \"$GIT_SSH_COMMAND\" > report\n\
         mkdir -p \"$HOME/.ssh\" && echo 'Host *' > \"$HOME/.ssh/config\"\n",
    );
    assert_eq!(report(&first), "ssh -F /dev/null");

    let next = fx.ws(1, 2);
    fx.run(&next, "printf '%s' \"$GIT_SSH_COMMAND\" > report\n");
    assert_eq!(
        report(&next),
        format!("ssh -F '{}'", fx.home.join(".ssh/config").display())
    );
}

/// The shell that names the worker's own cgroup, as hunter's own
/// `child::own_cgroup` and `scripts/in-delegated-cgroup.sh` find it.
const OWN_CGROUP_SH: &str = "own=\"/sys/fs/cgroup$(sed -n 's/^0:://p' /proc/self/cgroup)\"\n";

/// A worker sees its own cgroup, writable at its own path, and nothing
/// above or beside it: it makes a cgroup below and moves a process of its
/// own there, as hunter's own test suite does, but no other unit's, the
/// daemon's or the claim's cgroup is there to reach.
#[test]
fn a_worker_manages_cgroups_below_its_own_and_reaches_no_other() {
    let fx = Fixture::new("sandbox-cgroup");
    let ws = fx.ws(1, 1);
    let res = fx.run(
        &ws,
        &format!(
            "{OWN_CGROUP_SH}{{\n\
             [ -w \"$own\" ] && [ -w \"$own/cgroup.procs\" ] && echo writable\n\
             mkdir \"$own/sub\" && echo made\n\
             sh -c 'echo 0 > \"$1/sub/cgroup.procs\" && grep -q \"^0::.*/sub$\" /proc/self/cgroup && echo moved' _ \"$own\"\n\
             parent=$(dirname \"$own\")\n\
             test -e \"$parent/cgroup.procs\" && echo parent\n\
             ls -A \"$parent\" | grep -vx \"$(basename \"$own\")\" | grep -q . && echo siblings\n\
             test -e /sys/fs/cgroup/cgroup.procs && echo root\n\
             }} > report\n"
        ),
    );

    assert_eq!(
        report(&ws),
        "writable\nmade\nmoved\n",
        "{}",
        res.stdout_tail
    );
}

/// Hunter's own test suite runs inside a hunter worker: the script its
/// gates run through finds the worker's cgroup writable and runs the
/// suite there, in place, rather than asking a systemd the sandbox has
/// no bus to.
#[test]
fn hunters_own_tests_run_in_place_inside_a_worker() {
    let fx = Fixture::new("sandbox-selfhost");
    let scripts = TempDir::new("sandbox-selfhost-scripts");
    let script = scripts.join("in-delegated-cgroup.sh");
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/in-delegated-cgroup.sh"),
        &script,
    )
    .unwrap();
    let ws = fx.ws(1, 1);
    let res = fx.run(
        &ws,
        &format!(
            "{OWN_CGROUP_SH}sh '{script}' sh -c 'test \"/sys/fs/cgroup$(sed -n \"s/^0:://p\" /proc/self/cgroup)\" = \"$1\" && echo in-place' _ \"$own\" > report 2>&1\n",
            script = script.display()
        ),
    );

    assert_eq!(report(&ws), "in-place\n", "{}", res.stdout_tail);
}

/// Whether any process on the host has `marker` in its command line.
fn host_process_with(marker: &str) -> bool {
    std::fs::read_dir("/proc").unwrap().flatten().any(|entry| {
        std::fs::read(entry.path().join("cmdline"))
            .is_ok_and(|cmdline| String::from_utf8_lossy(&cmdline).contains(marker))
    })
}

/// A worker ended by the run's end (here the wall clock) gets its
/// SIGTERM and its trap runs; what it started, moved into a cgroup below
/// its own, is gone with it: nothing survives the run.
#[test]
fn the_runs_end_terms_the_worker_and_leaves_nothing() {
    let fx = Fixture::new("sandbox-cgroup-end");
    let ws = fx.ws(1, 1);
    let marker = format!("1000.{}1", std::process::id());
    fx.bins.script(
        "omp",
        &format!(
            "{OWN_CGROUP_SH}mkdir \"$own/sub\"\n\
             sh -c 'echo 0 > \"$1/sub/cgroup.procs\"; exec sleep {marker}' _ \"$own\" &\n\
             trap 'touch termed; exit 0' TERM\n\
             while :; do sleep 0.05; done\n"
        ),
    );

    let res = harness::run_worker(
        &fx.cfg,
        &ws,
        "prompt",
        Some(1_000_000),
        1,
        None,
        None,
        None,
        &Leash::default(),
    );

    assert_eq!(
        res.killed_reason.as_deref(),
        Some("wallclock"),
        "{}",
        res.stdout_tail
    );
    assert!(ws.tree.join("termed").exists(), "the worker's trap ran");
    assert!(
        !host_process_with(&marker),
        "what it started outlived the run"
    );
}

/// What a worker leaves running when it exits is gone the moment it has
/// exited (its PID namespace ends with it: SIGKILL, no grace), wherever
/// in its cgroup it is.
#[test]
fn what_a_worker_leaves_is_gone_when_it_exits() {
    let fx = Fixture::new("sandbox-leftover");
    let ws = fx.ws(1, 1);
    let marker = format!("1000.{}2", std::process::id());

    let res = fx.run(
        &ws,
        &format!(
            "{OWN_CGROUP_SH}mkdir \"$own/sub\"\n\
             sh -c 'echo 0 > \"$1/sub/cgroup.procs\"; exec sleep {marker}' _ \"$own\" &\n\
             echo left > report\nexit 0\n"
        ),
    );

    assert_eq!(res.exit_code, Some(0), "{}", res.stdout_tail);
    assert_eq!(report(&ws), "left\n");
    assert!(!host_process_with(&marker), "what it left outlived the run");
}

/// A worker's `cgroup.kill` ends the worker and nothing else: a process
/// in another cgroup of the same unit runs on.
#[test]
fn a_workers_cgroup_kill_ends_only_itself() {
    let fx = Fixture::new("sandbox-cgroup-kill");
    let mut beside = hunter::child::command("sleep");
    beside.arg("30");
    let mut beside = beside.spawn().unwrap();
    let ws = fx.ws(1, 1);

    let res = fx.run(
        &ws,
        &format!("{OWN_CGROUP_SH}echo 1 > \"$own/cgroup.kill\"\nsleep 5\necho survived > report\n"),
    );

    assert!(!ws.tree.join("report").exists(), "{}", res.stdout_tail);
    assert!(
        matches!(beside.try_wait(), Ok(None)),
        "the process beside it was ended too"
    );
    beside.kill_tree();
}

/// No sandbox, no start: a bwrap that cannot make its namespaces (here,
/// as an `AppArmor` userns restriction answers) fails the startup probe with
/// what bwrap said.
#[test]
fn startup_refuses_a_bwrap_that_cannot_make_a_sandbox() {
    let bins = FakeBins::acquire("sandbox-broken");
    bins.fail("bwrap", 1, "bwrap: setting up uid map: Permission denied");
    let root = TempDir::new("sandbox-broken-root");

    let err = format!(
        "{:#}",
        hunter::sandbox::check(root.path(), root.path(), &[], "sh", &[]).unwrap_err()
    );

    assert!(
        err.contains("setting up uid map: Permission denied"),
        "{err}"
    );
    assert!(err.contains("unprivileged user namespaces"), "{err}");
    assert!(
        !root.join("homes/.probe").exists(),
        "the probe leaves nothing"
    );
}

/// No bwrap at all: refused, saying so.
#[test]
fn startup_refuses_without_bwrap() {
    let bins = FakeBins::acquire("sandbox-missing");
    bins.isolate();
    let root = TempDir::new("sandbox-missing-root");

    let err = format!(
        "{:#}",
        hunter::sandbox::check(root.path(), root.path(), &[], "sh", &[]).unwrap_err()
    );

    assert!(
        err.contains("bwrap (bubblewrap) not found on PATH"),
        "{err}"
    );
}

/// The real bwrap here passes the probe, overlay and all, and the probe
/// cleans up after itself.
#[test]
fn startup_accepts_a_working_bwrap() {
    let _bins = FakeBins::acquire("sandbox-works");
    let root = TempDir::new("sandbox-works-root");

    hunter::sandbox::check(root.path(), root.path(), &[], "sh", &[]).unwrap();

    assert!(!root.join("homes/.probe").exists());
}

/// A git on `PATH` that resolves into a `sandbox.extraPaths` directory
/// runs in the git jail, as every jail after startup shows it: the
/// startup's jail probe runs it, and startup is accepted.
#[test]
fn startup_accepts_a_git_resolving_into_extra_paths() {
    git_in_extra_paths("sandbox-jail-extra", false);
}

/// The same with the `extraPaths` entry a symlink (`~/tools ->
/// ~/real-tools`): git's file is matched against where the entry
/// resolves, and the entry is shown and linked as for a worker.
#[test]
fn startup_accepts_a_git_resolving_into_a_linked_extra_path() {
    git_in_extra_paths("sandbox-jail-extra-linked", true);
}

fn git_in_extra_paths(label: &str, linked: bool) {
    let bins = FakeBins::acquire(label);
    let root = TempDir::new(&format!("{label}-root"));
    let home = TempDir::hidden(&format!("{label}-home"));
    let (bin, tools) = (home.join("bin"), home.join("tools"));
    std::fs::create_dir_all(&bin).unwrap();
    if linked {
        let real = home.join("real-tools");
        std::fs::create_dir_all(&real).unwrap();
        std::os::unix::fs::symlink(&real, &tools).unwrap();
    } else {
        std::fs::create_dir_all(&tools).unwrap();
    }
    std::fs::copy(support::real_git(), tools.join("git")).unwrap();
    std::os::unix::fs::symlink(tools.join("git"), bin.join("git")).unwrap();
    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let _home = bins.env("HOME", home.path());
    let _path = bins.env("PATH", Path::new(&path));

    hunter::sandbox::check(root.path(), root.path(), &[], "sh", &[tools]).unwrap();
}

/// No worker program, no start: the probe looks for the program workers
/// run, as they would.
#[test]
fn startup_refuses_a_worker_program_it_cannot_find() {
    let _bins = FakeBins::acquire("sandbox-no-program");
    let root = TempDir::new("sandbox-no-program-root");

    let err = format!(
        "{:#}",
        hunter::sandbox::check(root.path(), root.path(), &[], "hunter-no-such-omp", &[])
            .unwrap_err()
    );

    assert!(err.contains("ompBin hunter-no-such-omp"), "{err}");
}

/// A host that lets a worker's sandbox start but forbids a namespace only
/// the git jail makes (here a bwrap that fails on `--unshare-all` alone,
/// as systemd's `RestrictNamespaces=` without `net` answers): refused at
/// startup, naming the namespaces, rather than starting a daemon whose
/// every git in a job repo fails.
#[test]
fn startup_refuses_a_host_that_cannot_make_a_git_jail() {
    let real = std::process::Command::new("sh")
        .args(["-c", "command -v bwrap"])
        .output()
        .unwrap();
    let real = String::from_utf8(real.stdout).unwrap().trim().to_owned();
    let bins = FakeBins::acquire("sandbox-no-jail");
    bins.script(
        "bwrap",
        &format!(
            "case \" $* \" in *\" --unshare-all \"*) \
             echo 'bwrap: unshare failed: Operation not permitted' >&2; exit 1;; esac\n\
             exec '{real}' \"$@\""
        ),
    );
    let root = TempDir::new("sandbox-no-jail-root");

    let err = format!(
        "{:#}",
        hunter::sandbox::check(root.path(), root.path(), &[], "sh", &[]).unwrap_err()
    );

    assert!(err.contains("cannot start a git jail"), "{err}");
    assert!(err.contains("unshare failed"), "{err}");
    assert!(err.contains("network"), "{err}");
    assert!(
        !root.join("homes/.probe").exists(),
        "the probe leaves nothing"
    );
}

/// A second worker of a repo whose home layer is mounted is refused, not
/// started on the same overlay: two mounts of one upper directory would
/// corrupt it.
#[test]
fn a_repos_home_layer_is_mounted_by_one_worker_at_a_time() {
    let fx = Fixture::new("sandbox-claim");
    let ws = fx.ws(1, 1);
    let build = ws.build_cache();
    // The scripted `omp` on `PATH`, as every worker here runs: never a
    // real one the host may not have.
    fx.bins.script("omp", "exit 0");
    let held =
        hunter::sandbox::Sandbox::for_worker(&fx.cfg.work_root, &[], &ws, &build, &[], "omp")
            .unwrap();

    let res = fx.run(&fx.ws(1, 2), "exit 0");
    assert_eq!(res.exit_code, Some(127));
    assert!(
        res.stdout_tail.contains("mounted by another worker"),
        "{}",
        res.stdout_tail
    );

    drop(held);
    let res = fx.run(&fx.ws(1, 3), "echo ran > report");
    assert_eq!(res.exit_code, Some(0), "{}", res.stdout_tail);
}

/// The home layer is the repo's, keyed by its id and not by its clone's
/// path: two repos whose checkouts share a directory name (operators'
/// own checkouts, say) never share a layer.
#[test]
fn repos_whose_checkouts_share_a_name_get_their_own_layers() {
    let fx = Fixture::new("sandbox-layer-key");
    let elsewhere = TempDir::new("sandbox-layer-key-checkouts");
    let ws = |repo: i64, chain: i64| {
        let clone = elsewhere.join(format!("{repo}/widget"));
        std::fs::create_dir_all(&clone).unwrap();
        let ws = Workspace::for_chain(&fx.cfg.work_root, &clone, chain).of_repo(repo);
        std::fs::create_dir_all(&ws.tree).unwrap();
        ws
    };
    let (first, second) = (ws(1, 1), ws(2, 2));

    fx.run(&first, "echo mine > \"$HOME/state\"\n");
    fx.run(&second, "cat \"$HOME/state\" > report 2>/dev/null; true\n");

    assert_eq!(report(&second), "", "repo 2 saw repo 1's home");
    assert_eq!(
        hunter::sandbox::home_layer(&fx.cfg.work_root, 1),
        fx.cfg.work_root.join("homes/repo-1")
    );
    assert!(fx.cfg.work_root.join("homes/repo-1/home/state").exists());
}

/// Make `clone` a repository whose `origin` is `url`.
fn with_remote(clone: &Path, url: &str) {
    support::git(clone, &["init", "-q"]);
    support::git(clone, &["remote", "add", "origin", url]);
}

/// The worker's identity is the one the operator's git config gives the
/// repository it works on: read in the daemon's clone, whose real remote
/// a `hasconfig:remote.*.url:` condition matches.
#[test]
fn a_worker_commits_with_the_identity_its_repos_remote_selects() {
    let fx = Fixture::new("sandbox-git-conditional");
    let (work, own) = (fx.ws(1, 1), fx.ws(2, 2));
    with_remote(&fx.clone_dir(1), "https://example.invalid/work/widget.git");
    with_remote(&fx.clone_dir(2), "https://example.invalid/home/widget.git");
    std::fs::write(
        fx.home.join("work-ident"),
        "[user]\n\temail = ada@work.invalid\n",
    )
    .unwrap();
    std::fs::write(
        fx.home.join(".gitconfig"),
        "[user]\n\tname = Ada\n\temail = ada@home.invalid\n\
         [includeIf \"hasconfig:remote.*.url:https://example.invalid/work/**\"]\n\
         \tpath = work-ident\n",
    )
    .unwrap();
    let probe = "git config --get user.email > report\n";

    fx.run(&work, probe);
    fx.run(&own, probe);

    assert_eq!(report(&work), "ada@work.invalid\n");
    assert_eq!(report(&own), "ada@home.invalid\n");
}

/// `/tmp` is per-run scratch: what a worker leaves there, a directory it
/// locked and a symlink out of it included, is gone before the chain's
/// next run, and the symlink's target is untouched.
#[test]
fn a_runs_tmp_is_gone_before_the_next_run_and_follows_no_symlink() {
    let fx = Fixture::new("sandbox-tmp");
    let outside = TempDir::new("sandbox-tmp-outside");
    std::fs::write(outside.join("keep"), "operator's\n").unwrap();
    let ws = fx.ws(1, 1);

    fx.run(
        &ws,
        &format!(
            "echo left > /tmp/left\nln -s '{}' /tmp/link\n\
             mkdir -p /tmp/locked/in && chmod 000 /tmp/locked\n",
            outside.path().display()
        ),
    );

    assert!(
        !hunter::sandbox::scratch_dir(&ws.root).exists(),
        "cleared when the run ended"
    );
    assert_eq!(
        std::fs::read_to_string(outside.join("keep")).unwrap(),
        "operator's\n",
        "the symlink's target is untouched"
    );
    // By name: where the tests' own directories live under /tmp, their
    // mount points show in a worker's /tmp too.
    fx.run(
        &ws,
        "for f in left link locked; do { test -e /tmp/$f || test -L /tmp/$f; } && echo $f; done \
         > report; true\n",
    );
    assert_eq!(
        report(&ws),
        "",
        "the next run starts without the last one's files"
    );
}

/// `dir` first on the daemon's `PATH`, for as long as the guard lives.
fn path_first(fx: &Fixture, dir: &Path) -> support::EnvGuard {
    let path = std::env::join_paths(
        std::iter::once(dir.to_owned())
            .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    fx.bins.env("PATH", Path::new(&path))
}

/// Write an executable `sh` script `body` at `path`.
fn script(path: &Path, body: &str) {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// A toolchain on the daemon's `PATH` under the operator's home, outside
/// every cache, is there for the worker copy-on-write: its tools run, and
/// what a worker installs there (`pip install --user`, `uv tool install`)
/// stays in the repo's layer for its next worker, never in the real
/// directory.
#[test]
fn a_path_directory_under_home_is_shown_copy_on_write() {
    let fx = Fixture::new("sandbox-path");
    let bin = fx.home.join(".local/bin");
    script(&bin.join("hunter-tool"), "echo tool ran");
    let _path = path_first(&fx, &bin);
    let (first, next) = (fx.ws(1, 1), fx.ws(1, 2));

    fx.run(
        &first,
        &format!(
            "{{ hunter-tool; printf '#!/bin/sh\\necho installed\\n' > '{bin}/installed' && \
             chmod +x '{bin}/installed' && echo wrote; }} > report 2>&1\n",
            bin = bin.display()
        ),
    );
    fx.run(&next, "installed > report 2>&1\n");

    assert_eq!(report(&first), "tool ran\nwrote\n");
    assert_eq!(
        report(&next),
        "installed\n",
        "kept for the repo's next worker"
    );
    assert!(
        !bin.join("installed").exists(),
        "the real directory changed"
    );
}

/// nvm's layout under `prefix`: `bin/npm` links to
/// `../lib/node_modules/npm/bin/npm-cli.js`, which loads a file beside
/// it. Returns the resolved `npm-cli.js`.
fn nvm_like(prefix: &Path) -> PathBuf {
    let cli = prefix.join("lib/node_modules/npm/bin/npm-cli.js");
    // As node does for npm-cli.js: the script's own path, resolved.
    script(
        &cli,
        "cat \"$(dirname \"$(readlink -f \"$0\")\")/../package.json\"",
    );
    std::fs::write(prefix.join("lib/node_modules/npm/package.json"), "npm 11\n").unwrap();
    std::fs::create_dir_all(prefix.join("bin")).unwrap();
    std::os::unix::fs::symlink(
        "../lib/node_modules/npm/bin/npm-cli.js",
        prefix.join("bin/npm"),
    )
    .unwrap();
    cli.canonicalize().unwrap()
}

/// Outside the home a `PATH` directory is shown as that directory only,
/// never its install prefix: `<dir>/cargo/bin` runs its tools while
/// `<dir>/cargo/credentials.toml` beside it is not there.
#[test]
fn a_path_directory_outside_home_shows_nothing_beside_it() {
    let fx = Fixture::new("sandbox-cargo-elsewhere");
    let data = TempDir::hidden("sandbox-cargo-elsewhere-data");
    let cargo = data.join("cargo");
    script(&cargo.join("bin/tool"), "echo tool");
    std::fs::write(cargo.join("credentials.toml"), "token = \"secret\"\n").unwrap();
    let _path = path_first(&fx, &cargo.join("bin"));
    let ws = fx.ws(1, 1);

    let res = fx.run(
        &ws,
        &format!(
            "{{ tool; test -e '{}' && echo credentials; }} > report 2>&1\n",
            cargo.join("credentials.toml").display()
        ),
    );

    assert_eq!(report(&ws), "tool\n", "{}", res.stdout_tail);
}

/// Outside the home, too, an install prefix is shown only once named:
/// nvm's `bin` on `PATH` is that directory alone, so its `npm` link into
/// `../lib` dangles until the prefix is in `sandbox.extraPaths`, which
/// shows it copy-on-write at its own path: `npm` runs, and a write there
/// stays in the repo's layer.
#[test]
fn an_nvm_like_install_outside_home_runs_once_named() {
    let mut fx = Fixture::new("sandbox-nvm");
    let opt = TempDir::hidden("sandbox-nvm-opt");
    let prefix = opt.join("node/v22");
    nvm_like(&prefix);
    let _path = path_first(&fx, &prefix.join("bin"));
    let (first, next) = (fx.ws(1, 1), fx.ws(1, 2));

    fx.run(&first, "npm > report 2>&1 || echo failed >> report\n");
    fx.cfg.sandbox_extra_paths = vec![prefix.clone()];
    let res = fx.run(
        &next,
        &format!(
            "{{ npm; echo new > '{}/new' && echo wrote; }} > report 2>&1\n",
            prefix.display()
        ),
    );

    assert!(report(&first).ends_with("failed\n"), "{}", report(&first));
    assert_eq!(report(&next), "npm 11\nwrote\n", "{}", res.stdout_tail);
    assert!(!prefix.join("new").exists(), "a write reached the host");
}

/// Under the home only what is named is shown: nvm's `bin` on `PATH` is
/// that directory alone, its `npm` link into `../lib` is not followed and
/// is warned about, naming what to add; once `~/.nvm` is in
/// `sandbox.extraPaths`, `npm` runs.
#[test]
fn an_nvm_like_install_under_home_runs_once_named() {
    let mut fx = Fixture::new("sandbox-nvm-home");
    let prefix = fx.home.join(".nvm/versions/node/v22");
    let cli = nvm_like(&prefix);
    let _path = path_first(&fx, &prefix.join("bin"));
    let (first, next) = (fx.ws(1, 1), fx.ws(1, 2));

    let unshown = hunter::sandbox::unshown_path_executables(&fx.cfg.work_root, &[], &[]);
    fx.run(&first, "npm > report 2>&1 || echo failed >> report\n");
    fx.cfg.sandbox_extra_paths = vec![fx.home.join(".nvm")];
    let res = fx.run(&next, "npm > report 2>&1\n");

    assert!(
        unshown
            .iter()
            .any(|(exe, to, add)| *exe == prefix.join("bin/npm")
                && *to == cli
                && add.as_deref() == Some(cli.parent().unwrap().parent().unwrap())),
        "{unshown:?}"
    );
    assert!(report(&first).ends_with("failed\n"), "{}", report(&first));
    assert_eq!(report(&next), "npm 11\n", "{}", res.stdout_tail);
}

/// An executable that is a symlink into another install prefix, outside
/// the operator's home (linuxbrew's, a package's own `bin`), is not
/// followed: it is warned about, naming the prefix to add, and runs once
/// that is in `sandbox.extraPaths`.
#[test]
fn an_executable_linked_into_another_prefix_runs_once_named() {
    let mut fx = Fixture::new("sandbox-linked");
    let (path_dir, elsewhere) = (
        TempDir::hidden("sandbox-linked-bin"),
        TempDir::hidden("sandbox-linked-pkg"),
    );
    let pkg = elsewhere.join("pkg");
    script(
        &pkg.join("bin/tool"),
        "cat \"$(dirname \"$(readlink -f \"$0\")\")/../share/data\"",
    );
    std::fs::create_dir_all(pkg.join("share")).unwrap();
    std::fs::write(pkg.join("share/data"), "from the prefix\n").unwrap();
    std::os::unix::fs::symlink(pkg.join("bin/tool"), path_dir.join("tool")).unwrap();
    let _path = path_first(&fx, path_dir.path());
    let (first, next) = (fx.ws(1, 1), fx.ws(1, 2));

    let unshown = hunter::sandbox::unshown_path_executables(&fx.cfg.work_root, &[], &[]);
    fx.run(&first, "tool > report 2>&1 || echo failed >> report\n");
    fx.cfg.sandbox_extra_paths = vec![pkg.clone()];
    let res = fx.run(&next, "tool > report 2>&1\n");

    assert!(
        unshown
            .iter()
            .any(|(exe, to, add)| *exe == path_dir.join("tool")
                && *to == pkg.join("bin/tool").canonicalize().unwrap()
                && add.as_deref() == Some(pkg.canonicalize().unwrap().as_path())),
        "{unshown:?}"
    );
    assert!(report(&first).ends_with("failed\n"), "{}", report(&first));
    assert_eq!(report(&next), "from the prefix\n", "{}", res.stdout_tail);
}

/// The worker's program reached through a symlink (an npm-global `omp`
/// linking into its package) is refused, at startup and at a run, until
/// its package is named in `sandbox.extraPaths`: shown alone it would not
/// run, and the package is not shown unasked. Then it starts with its
/// whole package.
#[test]
fn a_program_reached_through_a_symlink_starts_once_its_package_is_named() {
    let mut fx = Fixture::new("sandbox-omp-link");
    let (bin, packages) = (
        TempDir::hidden("sandbox-omp-link-bin"),
        TempDir::hidden("sandbox-omp-link-lib"),
    );
    let package = packages.join("node_modules/omp");
    script(
        &package.join("bin/omp.js"),
        // As node does for its main script: from the path it resolves to.
        ". \"$(dirname \"$(readlink -f \"$0\")\")/../dist/helper.sh\"\necho started > report",
    );
    std::fs::create_dir_all(package.join("dist")).unwrap();
    std::fs::write(package.join("dist/helper.sh"), "true\n").unwrap();
    std::os::unix::fs::symlink(package.join("bin/omp.js"), bin.join("omp")).unwrap();
    fx.cfg.omp_bin = bin.join("omp").to_string_lossy().into_owned();
    let (first, next) = (fx.ws(1, 1), fx.ws(1, 2));
    let add = format!(
        "add {} to sandbox.extraPaths",
        package.canonicalize().unwrap().display()
    );

    let refused =
        hunter::sandbox::check(&fx.cfg.root, &fx.cfg.work_root, &[], &fx.cfg.omp_bin, &[])
            .unwrap_err()
            .to_string();
    let res = run_program(&fx, &first);
    assert!(refused.contains(&add), "{refused}");
    assert_eq!(res.exit_code, Some(127), "{}", res.stdout_tail);
    assert!(res.stdout_tail.contains(&add), "{}", res.stdout_tail);

    fx.cfg.sandbox_extra_paths = vec![package.clone()];
    let res = run_program(&fx, &next);

    assert_eq!(report(&next), "started\n", "{}", res.stdout_tail);
}

/// An executable on `PATH` linking to a link in a directory workers do
/// not see, which links on into a shown package: the file is shown, the
/// hop is not, so it is warned about naming that hop, and runs once the
/// directory the hint names is added.
#[test]
fn a_path_executable_through_an_unseen_link_is_warned_about_by_that_hop() {
    let mut fx = Fixture::new("sandbox-hops");
    let (path_dir, links, pkg) = (
        TempDir::hidden("sandbox-hops-bin"),
        TempDir::hidden("sandbox-hops-links"),
        TempDir::hidden("sandbox-hops-pkg"),
    );
    script(&pkg.join("bin/tool"), "echo from the package");
    std::os::unix::fs::symlink(pkg.join("bin/tool"), links.join("tool")).unwrap();
    std::os::unix::fs::symlink(links.join("tool"), path_dir.join("tool")).unwrap();
    let _path = path_first(&fx, path_dir.path());
    let (first, next) = (fx.ws(1, 1), fx.ws(1, 2));
    fx.cfg.sandbox_extra_paths = vec![pkg.path().to_owned()];

    let unshown = hunter::sandbox::unshown_path_executables(
        &fx.cfg.work_root,
        &[],
        &fx.cfg.sandbox_extra_paths,
    );
    fx.run(&first, "tool > report 2>&1 || echo failed >> report\n");
    let (_, _, add) = unshown
        .iter()
        .find(|(exe, to, _)| *exe == path_dir.join("tool") && *to == links.join("tool"))
        .unwrap_or_else(|| panic!("{unshown:?}"));
    fx.cfg.sandbox_extra_paths.push(add.clone().unwrap());
    let res = fx.run(&next, "tool > report 2>&1\n");

    assert_eq!(add.as_deref(), Some(links.path()));
    assert!(report(&first).ends_with("failed\n"), "{}", report(&first));
    assert_eq!(report(&next), "from the package\n", "{}", res.stdout_tail);
    assert!(
        hunter::sandbox::unshown_path_executables(
            &fx.cfg.work_root,
            &[],
            &fx.cfg.sandbox_extra_paths
        )
        .iter()
        .all(|(exe, _, _)| *exe != path_dir.join("tool")),
        "nothing left to warn about"
    );
}

/// The worker's program reached through a link in a directory workers do
/// not see is refused at startup naming that hop, though its package is
/// shown; following the hint, it starts.
#[test]
fn a_program_through_an_unseen_link_is_refused_by_that_hop() {
    let mut fx = Fixture::new("sandbox-omp-hops");
    let (bin, links, packages) = (
        TempDir::hidden("sandbox-omp-hops-bin"),
        TempDir::hidden("sandbox-omp-hops-links"),
        TempDir::hidden("sandbox-omp-hops-lib"),
    );
    let package = packages.join("node_modules/omp");
    script(&package.join("bin/omp.js"), "echo started > report");
    std::os::unix::fs::symlink(package.join("bin/omp.js"), links.join("omp")).unwrap();
    std::os::unix::fs::symlink(links.join("omp"), bin.join("omp")).unwrap();
    fx.cfg.omp_bin = bin.join("omp").to_string_lossy().into_owned();
    fx.cfg.sandbox_extra_paths = vec![package.clone()];
    let add = format!("add {} to sandbox.extraPaths", links.path().display());

    let refused = hunter::sandbox::check(
        &fx.cfg.root,
        &fx.cfg.work_root,
        &[],
        &fx.cfg.omp_bin,
        &fx.cfg.sandbox_extra_paths,
    )
    .unwrap_err()
    .to_string();
    assert!(refused.contains(&add), "{refused}");

    fx.cfg.sandbox_extra_paths.push(links.path().to_owned());
    let ws = fx.ws(1, 1);
    let res = run_program(&fx, &ws);
    assert_eq!(report(&ws), "started\n", "{}", res.stdout_tail);
}

/// An executable on `PATH` whose target the sandbox may not show (it lies
/// in a credential path) is named among those the daemon warns about.
#[test]
fn a_path_executable_resolving_into_a_hidden_path_is_warned_about() {
    let fx = Fixture::new("sandbox-link-secret");
    let path_dir = TempDir::hidden("sandbox-link-secret-bin");
    let target = fx.home.join(".ssh/tool");
    script(&target, "true");
    std::os::unix::fs::symlink(&target, path_dir.join("tool")).unwrap();
    let _path = path_first(&fx, path_dir.path());

    let unshown = hunter::sandbox::unshown_path_executables(&fx.cfg.work_root, &[], &[]);

    assert!(
        unshown
            .iter()
            .any(|(exe, to, add)| *exe == path_dir.join("tool") && *to == target && add.is_none()),
        "{unshown:?}"
    );
}

/// A `PATH` entry inside a credential path stays hidden, and is named
/// among those the daemon warns about at startup.
#[test]
fn a_path_directory_inside_a_credential_path_stays_hidden_and_is_warned_about() {
    let fx = Fixture::new("sandbox-path-secret");
    let bin = fx.home.join(".ssh/bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::write(bin.join("tool"), "#!/bin/sh\n").unwrap();
    let path = std::env::join_paths(
        std::iter::once(bin.clone())
            .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let _path = fx.bins.env("PATH", Path::new(&path));
    let ws = fx.ws(1, 1);

    fx.run(
        &ws,
        &format!(
            "test -e '{}/tool' && echo seen > report; true\n",
            bin.display()
        ),
    );

    assert!(
        !ws.tree.join("report").exists(),
        "the worker saw ~/.ssh/bin"
    );
    let unshown = hunter::sandbox::unshown_path_entries(&fx.cfg.work_root, &[]);
    assert!(
        unshown
            .iter()
            .any(|(dir, why)| *dir == bin && why.contains("credentials")),
        "{unshown:?}"
    );
}

/// A `sandbox.extraPaths` directory is shown copy-on-write: the worker
/// reads it and writes to it, its writes stay in the repo's layer for the
/// repo's next worker, and the real directory never changes.
#[test]
fn an_extra_path_is_shown_copy_on_write() {
    let mut fx = Fixture::new("sandbox-extra");
    let uv = fx.home.join(".local/share/uv");
    std::fs::create_dir_all(uv.join("python")).unwrap();
    std::fs::write(uv.join("python/version"), "3.14\n").unwrap();
    fx.cfg.sandbox_extra_paths = vec![uv.clone()];
    let first = fx.ws(1, 1);

    fx.run(
        &first,
        &format!(
            "cat '{uv}/python/version' > report\necho added > '{uv}/python/added'\n",
            uv = uv.display()
        ),
    );
    let next = fx.ws(1, 2);
    fx.run(
        &next,
        &format!("cat '{}/python/added' > report\n", uv.display()),
    );

    assert_eq!(report(&first), "3.14\n");
    assert_eq!(report(&next), "added\n", "kept in the repo's layer");
    assert!(
        !uv.join("python/added").exists(),
        "the real directory changed"
    );
}

/// A `sandbox.extraPaths` entry inside, or holding, a credential path is
/// refused when the config loads.
#[test]
fn the_config_refuses_an_extra_path_overlapping_a_credential_path() {
    let fx = Fixture::new("sandbox-extra-secret");
    for entry in ["~/.ssh/keys", "~/.config", "~"] {
        let root = TempDir::new("sandbox-extra-secret-root");
        std::fs::write(
            root.join("config.json"),
            format!(
                r#"{{"models": {{"default": "test-model"}}, "sandbox": {{"extraPaths": ["{entry}"]}}}}"#
            ),
        )
        .unwrap();

        let err = format!(
            "{:#}",
            hunter::config::Config::load(root.path()).unwrap_err()
        );

        assert!(
            err.contains("credentials no worker may see"),
            "{entry}: {err}"
        );
    }
    let _ = fx;
}

/// A `sandbox.extraPaths` entry in the work root, or in hunter's project
/// root or the database's directory, is refused when the config loads: no
/// worker may see them. One merely holding them is accepted: the sandbox
/// covers them in it.
#[test]
fn the_config_refuses_an_extra_path_in_hunters_own_directories() {
    let root = TempDir::new("sandbox-extra-work-root");
    let work_root = root.subdir("data");
    let elsewhere = TempDir::hidden("sandbox-extra-work-root-db");
    let config = |entry: &Path| {
        std::fs::write(
            root.join("config.json"),
            format!(
                r#"{{"models": {{"default": "test-model"}}, "dbPath": "{}",
                    "sandbox": {{"extraPaths": ["{}"]}}}}"#,
                elsewhere.join("hunter.db").display(),
                entry.display()
            ),
        )
        .unwrap();
        hunter::config::Config::load(root.path())
    };
    for (entry, why) in [
        (work_root.join("repos"), "lies in the work root"),
        (work_root.clone(), "lies in the work root"),
        (root.path().to_owned(), "hunter's own"),
        (root.join("ui"), "hunter's own"),
        (elsewhere.join("hunter.db"), "hunter's own"),
    ] {
        let err = format!("{:#}", config(&entry).unwrap_err());

        assert!(err.contains(why), "{}: {err}", entry.display());
    }
    // Holding them (the project root, the database), not in them.
    for holding in [root.path().parent().unwrap(), elsewhere.path()] {
        let cfg = config(holding).unwrap();
        assert_eq!(cfg.sandbox_extra_paths, [holding]);
    }
}

/// A mise-like version manager: `shims/node` links to the manager's own
/// binary (`~/.local/bin/mise`, on `PATH`), which runs the tool from
/// `installs/` beside `shims`. The home is private unless named: with
/// only the `PATH` directories shown the installs are not there; once
/// the manager's root is in `sandbox.extraPaths` they are.
#[test]
fn a_version_managers_installs_are_there_once_named() {
    let mut fx = Fixture::new("sandbox-shims");
    let root = fx.home.join(".local/share/mise");
    script(&root.join("installs/node/22/bin/node"), "echo node 22");
    script(
        &fx.home.join(".local/bin/mise"),
        "exec \"$HOME/.local/share/mise/installs/node/22/bin/$(basename \"$0\")\"",
    );
    std::fs::create_dir_all(root.join("shims")).unwrap();
    std::os::unix::fs::symlink(fx.home.join(".local/bin/mise"), root.join("shims/node")).unwrap();
    let _bin = path_first(&fx, &fx.home.join(".local/bin"));
    let _shims = path_first(&fx, &root.join("shims"));
    let (first, next) = (fx.ws(1, 1), fx.ws(1, 2));

    fx.run(&first, "node > report 2>&1 || echo failed >> report\n");
    fx.cfg.sandbox_extra_paths = vec![root.clone()];
    let res = fx.run(&next, "node > report 2>&1\n");

    assert!(report(&first).ends_with("failed\n"), "{}", report(&first));
    assert_eq!(report(&next), "node 22\n", "{}", res.stdout_tail);
}

/// A work root inside a tool cache (`~/go/hunter`): the cache is shown,
/// the work root in it covered, so no other job's files are; the worker
/// runs in its own, and nothing is warned about.
#[test]
fn a_cache_holding_the_work_root_is_shown_but_for_it() {
    let mut fx = Fixture::new("sandbox-cache-root");
    let go = fx.home.join("go");
    std::fs::create_dir_all(go.join("pkg")).unwrap();
    std::fs::write(go.join("pkg/mod"), "module\n").unwrap();
    fx.cfg.work_root = go.join("hunter");
    std::fs::create_dir_all(fx.cfg.work_root.join("jobs/99")).unwrap();
    std::fs::write(fx.cfg.work_root.join("jobs/99/theirs"), "other job\n").unwrap();
    let ws = fx.ws(1, 1);

    let res = fx.run(
        &ws,
        &format!(
            "{{ test -e '{go}/pkg/mod' && echo cache; test -e '{root}/jobs/99/theirs' && echo other-job; \
             echo ran; }} > report\n",
            go = go.display(),
            root = fx.cfg.work_root.display()
        ),
    );

    assert_eq!(report(&ws), "cache\nran\n", "{}", res.stdout_tail);
    // What the daemon warns about at startup.
    let unshown = hunter::sandbox::unshown_caches(&fx.cfg.work_root, &[], &[]);
    assert!(unshown.is_empty(), "{unshown:?}");
}

/// hunter's project root (its `config.json`, which holds tokens) and its
/// database in a tool cache (a checkout under `~/go/src`), the work root
/// elsewhere: the cache is shown, both covered in it.
#[test]
fn hunters_own_directories_in_a_cache_are_covered() {
    let mut fx = Fixture::new("sandbox-own-in-cache");
    let go = fx.home.join("go");
    std::fs::create_dir_all(go.join("pkg")).unwrap();
    std::fs::write(go.join("pkg/mod"), "module\n").unwrap();
    let root = go.join("src/hunter");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("config.json"), "{\"token\":\"SECRET\"}\n").unwrap();
    // The database elsewhere in the cache: the file is covered, not the
    // directory holding it.
    let db = go.join("var/hunter.db");
    std::fs::create_dir_all(db.parent().unwrap()).unwrap();
    std::fs::write(&db, "database\n").unwrap();
    std::fs::write(go.join("var/beside"), "beside\n").unwrap();
    fx.cfg.root.clone_from(&root);
    fx.cfg.db_path.clone_from(&db);
    let ws = fx.ws(1, 1);

    let res = fx.run(
        &ws,
        &format!(
            "{{ test -e '{go}/pkg/mod' && echo cache; cat '{root}/config.json' '{db}' '{go}/var/beside'; \
             echo ran; }} > report 2>/dev/null\n",
            go = go.display(),
            root = root.display(),
            db = db.display()
        ),
    );

    assert_eq!(report(&ws), "cache\nbeside\nran\n", "{}", res.stdout_tail);
    let unshown = hunter::sandbox::unshown_caches(&fx.cfg.work_root, &fx.cfg.private_paths(), &[]);
    assert!(unshown.is_empty(), "{unshown:?}");
}

/// An operator identity that is set but empty counts as unset: the
/// worker commits as hunter, never with an empty name.
#[test]
fn an_empty_operator_identity_is_no_identity() {
    let fx = Fixture::new("sandbox-git-empty");
    std::fs::write(fx.home.join(".gitconfig"), "[user]\n\tname =\n\temail =\n").unwrap();
    let _system = fx.bins.env("GIT_CONFIG_SYSTEM", Path::new("/dev/null"));
    let ws = fx.ws(1, 1);

    fx.run(&ws, "cat \"$HOME/.gitconfig\" > report\n");

    let (name, email) = hunter::sandbox::NEUTRAL_IDENTITY;
    assert!(
        report(&ws).contains(&format!("name = \"{name}\"\n\temail = \"{email}\"")),
        "{}",
        report(&ws)
    );
}

/// A run's outputs all live in one directory, bound for the run: one
/// elsewhere is refused before anything is moved, not staged under the
/// first one's directory.
#[test]
fn outputs_in_two_directories_are_refused() {
    let fx = Fixture::new("sandbox-out-two");
    let (a, b) = (
        fx.cfg.work_root.join("out/job7.findings.json"),
        fx.cfg.work_root.join("other/job7.reconfirmed.json"),
    );
    for output in [&a, &b] {
        std::fs::create_dir_all(output.parent().unwrap()).unwrap();
        std::fs::write(output, "old\n").unwrap();
    }
    let ws = fx.ws(1, 7).writing(a.clone()).writing(b.clone());

    let res = fx.run(&ws, "echo ran > report\n");

    assert_eq!(res.exit_code, Some(127), "{}", res.stdout_tail);
    assert!(res.stdout_tail.contains("is not in"), "{}", res.stdout_tail);
    assert_eq!(std::fs::read_to_string(&b).unwrap(), "old\n");
    assert!(!fx.cfg.work_root.join("out/job7.reconfirmed.json").exists());
}

/// An `extraPaths` directory inside a read-only `PATH` directory (here
/// `/opt/tool`, itself on `PATH`) is still copy-on-write: mounted over
/// the directory, not taken as shown by it.
#[test]
fn an_extra_path_inside_a_read_only_path_directory_stays_copy_on_write() {
    let mut fx = Fixture::new("sandbox-nested-extra");
    let opt = TempDir::hidden("sandbox-nested-extra-opt");
    script(&opt.join("tool/tool"), "echo tool");
    std::fs::create_dir_all(opt.join("tool/data")).unwrap();
    let _path = path_first(&fx, &opt.join("tool"));
    fx.cfg.sandbox_extra_paths = vec![opt.join("tool/data")];
    let ws = fx.ws(1, 1);

    let res = fx.run(
        &ws,
        &format!(
            "{{ tool; echo new > '{data}/new' && cat '{data}/new'; }} > report 2>&1\n",
            data = opt.join("tool/data").display()
        ),
    );

    assert_eq!(report(&ws), "tool\nnew\n", "{}", res.stdout_tail);
    assert!(
        !opt.join("tool/data/new").exists(),
        "a write reached the host"
    );
}

/// Run the worker program as the config names it (`ompBin`), not the
/// scripted `omp` [`Fixture::run`] writes.
fn run_program(fx: &Fixture, ws: &Workspace) -> RunResult {
    harness::run_worker(
        &fx.cfg,
        ws,
        "prompt",
        Some(1_000_000),
        30,
        None,
        None,
        None,
        &Leash::default(),
    )
}

/// omp in a tool cache that is a symlink (`~/.bun -> /data/bun`): the
/// cache is mounted where it resolves to, which is the file the sandbox
/// runs, and its given path leads there; still copy-on-write. The startup
/// probe passes for it, as it runs the same file.
#[test]
fn omp_in_a_symlinked_cache_starts() {
    let fx = Fixture::new("sandbox-cache-link");
    let data = TempDir::hidden("sandbox-cache-link-data");
    script(
        &data.join("bun/bin/omp"),
        "echo started > report\n\
         test -x \"$HOME/.bun/bin/omp\" && echo given >> report\n\
         echo new > \"$HOME/.bun/new\"",
    );
    std::os::unix::fs::symlink(data.join("bun"), fx.home.join(".bun")).unwrap();
    let _path = path_first(&fx, &fx.home.join(".bun/bin"));
    let ws = fx.ws(1, 1);

    hunter::sandbox::check(&fx.cfg.root, &fx.cfg.work_root, &[], "omp", &[]).unwrap();
    let res = run_program(&fx, &ws);

    assert_eq!(report(&ws), "started\ngiven\n", "{}", res.stdout_tail);
    assert!(
        !data.join("bun/new").exists(),
        "a write reached the real cache"
    );
}

/// omp in a `PATH` directory that is a symlink (`~/.local/bin ->
/// ~/dotfiles/bin`) starts, and keeps starting whatever a worker leaves
/// in the link's place in the repo's home layer: a directory there, or a
/// symlink above it to a directory of the operator's, which is left as
/// it is. A real directory above it, with what a worker kept there, stays.
#[test]
fn omp_in_a_symlinked_path_directory_keeps_starting() {
    let mut fx = Fixture::new("sandbox-path-link");
    script(&fx.home.join("dotfiles/bin/omp"), ". ./step.sh");
    std::fs::create_dir_all(fx.home.join(".local")).unwrap();
    std::os::unix::fs::symlink(fx.home.join("dotfiles/bin"), fx.home.join(".local/bin")).unwrap();
    let operators = TempDir::hidden("sandbox-path-link-operator");
    std::fs::create_dir_all(operators.join("bin")).unwrap();
    std::fs::write(operators.join("bin/precious"), "precious\n").unwrap();
    let _path = path_first(&fx, &fx.home.join(".local/bin"));
    fx.cfg.omp_bin = "omp".to_owned();
    let run = |chain: i64, step: &str| {
        let ws = fx.ws(1, chain);
        std::fs::write(ws.tree.join("step.sh"), step).unwrap();
        let res = run_program(&fx, &ws);
        (report(&ws), res.stdout_tail)
    };

    let (said, tail) = run(
        1,
        "echo started > report\necho kept > \"$HOME/.local/kept\"\n\
         rm \"$HOME/.local/bin\" && mkdir \"$HOME/.local/bin\"\n",
    );
    assert_eq!(said, "started\n", "{tail}");

    let (said, tail) = run(
        2,
        &format!(
            "cat \"$HOME/.local/kept\" > report\n\
             mv \"$HOME/.local\" \"$HOME/.local-old\" && ln -s '{}' \"$HOME/.local\"\n",
            operators.path().display()
        ),
    );
    assert_eq!(said, "kept\n", "{tail}");

    let (said, tail) = run(3, "echo started > report\n");
    assert_eq!(said, "started\n", "{tail}");
    assert_eq!(
        std::fs::read_to_string(operators.join("bin/precious")).unwrap(),
        "precious\n"
    );
    assert!(
        fx.home.join(".local/bin").is_symlink(),
        "the host's link stays"
    );
}

/// A program in no directory that may be shown (here in the work root)
/// is refused, at startup and at a run, saying why: shown alone it might
/// not run, and nothing names what to show.
#[test]
fn a_program_in_no_directory_that_may_be_shown_is_refused() {
    let mut fx = Fixture::new("sandbox-program-alone");
    let program = fx.cfg.work_root.join("tools/omp");
    script(&program, "echo started > report");
    fx.cfg.omp_bin = program.to_string_lossy().into_owned();
    let ws = fx.ws(1, 1);

    let refused =
        hunter::sandbox::check(&fx.cfg.root, &fx.cfg.work_root, &[], &fx.cfg.omp_bin, &[])
            .unwrap_err()
            .to_string();
    let res = run_program(&fx, &ws);

    assert!(refused.contains("lies in the work root"), "{refused}");
    assert_eq!(res.exit_code, Some(127), "{}", res.stdout_tail);
    assert!(
        res.stdout_tail.contains("lies in the work root"),
        "{}",
        res.stdout_tail
    );
    assert!(!ws.tree.join("report").exists());
}

/// A file on `PATH` under the program's name that is not executable is
/// passed over, as a spawn passes it over: the next one runs.
#[test]
fn a_non_executable_file_on_path_is_not_taken_for_the_program() {
    use std::os::unix::fs::PermissionsExt as _;
    let fx = Fixture::new("sandbox-not-exec");
    let first = TempDir::new("sandbox-not-exec-first");
    std::fs::write(first.join("omp"), "#!/bin/sh\necho wrong > report\n").unwrap();
    std::fs::set_permissions(first.join("omp"), std::fs::Permissions::from_mode(0o644)).unwrap();
    let _path = path_first(&fx, first.path());
    let ws = fx.ws(1, 1);

    let res = fx.run(&ws, "echo started > report");

    assert_eq!(report(&ws), "started\n", "{}", res.stdout_tail);
}

/// Each copy-on-write directory has its own writable layer in the repo's
/// `overlays/`, named by its path under the home: what a worker writes in
/// one cache is in that cache's layer and in no other cache.
#[test]
fn each_cache_has_its_own_layer() {
    let fx = Fixture::new("sandbox-own-layers");
    std::fs::create_dir_all(fx.home.join(".npm")).unwrap();
    let ws = fx.ws(1, 1);

    let res = fx.run(
        &ws,
        "echo new > \"$HOME/.cargo/registry/new\"\n\
         test -e \"$HOME/.npm/new\" && echo leaked > report; true\n",
    );

    assert!(!ws.tree.join("report").exists(), "{}", res.stdout_tail);
    assert!(
        fx.cfg
            .work_root
            .join("homes/repo-1/overlays/.cargo+registry/upper/new")
            .exists()
    );
}

/// A `PATH` entry that is a symlink into a directory the sandbox shows
/// anyway (`~/sysusr -> /usr`) is there by its own path too. (Not
/// `/usr/bin`: a host with omp there would run it for the scripted one.)
#[test]
fn a_path_entry_linking_into_a_system_directory_is_there_by_its_path() {
    let fx = Fixture::new("sandbox-system-link");
    std::os::unix::fs::symlink("/usr", fx.home.join("sysusr")).unwrap();
    let _path = path_first(&fx, &fx.home.join("sysusr"));
    let ws = fx.ws(1, 1);

    let res = fx.run(
        &ws,
        "test -x \"$HOME/sysusr/bin/env\" && echo linked > report\n",
    );

    assert_eq!(report(&ws), "linked\n", "{}", res.stdout_tail);
}

/// A credential path that is a symlink out of the home (`~/.ssh ->
/// /data/ssh`) is a credential path where it leads too: a `PATH` entry
/// beside it (`/data/bin`) is shown without the prefix that holds the
/// keys.
#[test]
fn a_symlinked_credential_path_keeps_its_target_hidden() {
    let fx = Fixture::new("sandbox-cred-link");
    let data = TempDir::hidden("sandbox-cred-link-data");
    std::fs::remove_dir_all(fx.home.join(".ssh")).unwrap();
    std::fs::create_dir_all(data.join("ssh")).unwrap();
    std::fs::write(data.join("ssh/id_ed25519"), "PRIVATE KEY\n").unwrap();
    script(&data.join("bin/tool"), "echo tool");
    std::os::unix::fs::symlink(data.join("ssh"), fx.home.join(".ssh")).unwrap();
    let _path = path_first(&fx, &data.join("bin"));
    let ws = fx.ws(1, 1);

    let res = fx.run(
        &ws,
        &format!(
            "{{ tool; test -e '{}/ssh/id_ed25519' && echo key; \
             test -e \"$HOME/.ssh/id_ed25519\" && echo home-key; }} > report 2>&1\n",
            data.path().display()
        ),
    );

    assert_eq!(report(&ws), "tool\n", "{}", res.stdout_tail);
}

/// Whatever a worker leaves in the home layer where a later sandbox
/// mounts something (`~/.cargo`, holding the `~/.cargo/registry` cache,
/// renamed away and replaced by a dangling symlink, then by a file) does
/// not stop the repo's next worker from starting.
#[test]
fn a_mount_point_a_worker_replaced_does_not_stop_the_next_worker() {
    let fx = Fixture::new("sandbox-mount-way");
    let run = |chain: i64, body: &str| {
        let ws = fx.ws(1, chain);
        let res = fx.run(&ws, body);
        (report(&ws), res.stdout_tail)
    };

    let (said, tail) = run(
        1,
        "mv \"$HOME/.cargo\" \"$HOME/.cargo-old\" && ln -s /nonexistent \"$HOME/.cargo\" \
         && echo replaced > report\n",
    );
    assert_eq!(said, "replaced\n", "{tail}");
    let (said, tail) = run(
        2,
        "test -e \"$HOME/.cargo/registry/cached.crate\" && echo cache > report\n\
         mv \"$HOME/.cargo\" \"$HOME/.cargo-2\" && echo file > \"$HOME/.cargo\"\n",
    );
    assert_eq!(said, "cache\n", "{tail}");
    let (said, tail) = run(
        3,
        "test -e \"$HOME/.cargo/registry/cached.crate\" && echo cache > report\n",
    );
    assert_eq!(said, "cache\n", "{tail}");
}

/// A directory a worker took its own permissions off, wherever the next
/// sandbox mounts something or the next worker works (its home, a
/// directory holding a cache, a cache, the build cache, its chain's
/// workspace), is usable again: the repo's next worker, in another chain or
/// the same, starts, sees the cache and writes in all of them.
#[test]
fn a_directory_a_worker_closed_does_not_stop_the_next_worker() {
    let fx = Fixture::new("sandbox-closed");
    let closed = [
        "$HOME",
        "$HOME/.cargo",
        "$HOME/.cargo/registry",
        "$CARGO_TARGET_DIR",
        "$PWD/..",
    ];
    let cases = closed.iter().flat_map(|dir| [("555", dir), ("000", dir)]);
    for (repo, (mode, dir)) in (1..).zip(cases) {
        let run = |chain: i64, body: &str| {
            let ws = fx.ws(repo, chain);
            let _ = std::fs::remove_file(ws.tree.join("report"));
            let res = fx.run(&ws, body);
            (report(&ws), res.stdout_tail)
        };
        let case = format!("chmod {mode} {dir}");
        let (first, second) = (repo * 100, repo * 100 + 1);

        let (said, tail) = run(
            first,
            &format!("echo closing > report\nchmod {mode} \"{dir}\"\n"),
        );
        assert_eq!(said, "closing\n", "{case}: {tail}");

        for chain in [second, first] {
            let (said, tail) = run(
                chain,
                "test -e \"$HOME/.cargo/registry/cached.crate\" && echo cache > report\n\
                 for dir in \"$HOME\" \"$HOME/.cargo\" \"$HOME/.cargo/registry\" \
                 \"$CARGO_TARGET_DIR\" \"$PWD/..\"; do echo new > \"$dir/new\" || echo no; done\n",
            );
            assert_eq!(said, "cache\n", "{case}: chain {chain}: {tail}");
            assert_eq!(tail, "", "{case}: chain {chain}");
        }
    }
}

/// A worker that closes the directory its outputs are in still delivers
/// them: they are moved out of it once it has ended.
#[test]
fn an_output_in_a_directory_its_worker_closed_arrives() {
    let fx = Fixture::new("sandbox-closed-out");
    let own = fx.cfg.work_root.join("out/job7.findings.json");
    for mode in ["555", "000"] {
        let ws = fx.ws(1, 7).writing(own.clone());
        let res = fx.run(
            &ws,
            &format!(
                "echo {mode} > '{}'\nchmod {mode} '{}'\n",
                own.display(),
                own.parent().unwrap().display()
            ),
        );
        assert_eq!(
            std::fs::read_to_string(&own).unwrap(),
            format!("{mode}\n"),
            "{}",
            res.stdout_tail
        );
    }
}

/// Whether nothing on the way from `root` to `dest`, `dest` included, is
/// a symlink.
fn no_symlink_on_the_way(root: &Path, dest: &Path) -> bool {
    let mut at = root.to_owned();
    std::iter::once(None)
        .chain(dest.strip_prefix(root).unwrap().components().map(Some))
        .all(|part| {
            if let Some(part) = part {
                at.push(part);
            }
            !std::fs::symlink_metadata(&at).unwrap().is_symlink()
        })
}

/// A mount point in a directory a worker writes is made ready on the host
/// without following a symlink, whatever bwrap's version: a symlink at
/// the destination itself (to the host through bwrap's `/oldroot`, or
/// straight to it) is replaced by an empty file, so bwrap creates
/// nothing; missing directories on the way are made real; a symlink on
/// the way is refused and left, as is a worker's file where a directory
/// is mounted; a file of the right kind is kept. Nothing appears outside.
#[test]
fn a_mount_point_in_a_workers_files_follows_no_symlink() {
    use hunter::sandbox::{MountKind, mount_point};
    let dir = TempDir::new("mount-point");
    let outside = TempDir::hidden("mount-point-outside");
    let repo = dir.subdir("tree");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    let via_oldroot = Path::new("/oldroot")
        .join(outside.path().strip_prefix("/").unwrap())
        .join("planted.lock");
    std::os::unix::fs::symlink(&via_oldroot, repo.join(".git/config")).unwrap();
    std::os::unix::fs::symlink(outside.join("straight.lock"), repo.join("models.yml")).unwrap();
    std::os::unix::fs::symlink(outside.path(), repo.join("linked")).unwrap();
    std::fs::write(repo.join("mine"), "worker's\n").unwrap();
    std::fs::write(repo.join("kept"), "kept\n").unwrap();

    for dest in [repo.join(".git/config"), repo.join("models.yml")] {
        mount_point(&repo, &dest, MountKind::File).unwrap();
        assert!(no_symlink_on_the_way(&repo, &dest), "{}", dest.display());
        assert_eq!(std::fs::read(&dest).unwrap(), b"");
    }
    let made = repo.join("agent-1/session/models.yml");
    mount_point(&repo, &made, MountKind::File).unwrap();
    assert!(no_symlink_on_the_way(&repo, &made));
    assert!(std::fs::symlink_metadata(&made).unwrap().is_file());
    mount_point(&repo, &repo.join("kept"), MountKind::File).unwrap();
    assert_eq!(
        std::fs::read_to_string(repo.join("kept")).unwrap(),
        "kept\n"
    );

    let through = mount_point(&repo, &repo.join("linked/config"), MountKind::File).unwrap_err();
    assert!(through.to_string().contains("a symlink"), "{through}");
    assert!(
        std::fs::symlink_metadata(repo.join("linked"))
            .unwrap()
            .is_symlink()
    );
    let over = mount_point(&repo, &repo.join("mine"), MountKind::Dir).unwrap_err();
    assert!(over.to_string().contains("a regular file"), "{over}");
    assert_eq!(
        std::fs::read_to_string(repo.join("mine")).unwrap(),
        "worker's\n"
    );
    std::fs::create_dir_all(repo.join("dir")).unwrap();
    std::fs::write(repo.join("dir/inside"), "worker's\n").unwrap();
    mount_point(&repo, &repo.join("dir"), MountKind::Dir).unwrap();
    assert_eq!(
        std::fs::read_to_string(repo.join("dir/inside")).unwrap(),
        "worker's\n",
        "a directory where one is mounted stays as it is"
    );
    let file_over_dir = mount_point(&repo, &repo.join("dir"), MountKind::File).unwrap_err();
    assert!(
        file_over_dir.to_string().contains("a directory"),
        "{file_over_dir}"
    );
    assert!(repo.join("dir/inside").is_file());
    assert_eq!(
        std::fs::read_dir(outside.path()).unwrap().count(),
        0,
        "something was made outside"
    );
}

/// A run's output directory inside its workspace, which a worker writes,
/// replaced there by a symlink to a directory elsewhere: the sandbox
/// makes the mount point a real directory before bwrap starts
/// ([`hunter::sandbox::mount_point`] over every destination), so the
/// worker's output lands there, and nothing in the directory the symlink
/// named.
#[test]
fn an_output_directory_a_worker_replaced_by_a_symlink_is_made_real() {
    let fx = Fixture::new("sandbox-out-in-root");
    let elsewhere = TempDir::hidden("sandbox-out-in-root-elsewhere");
    let ws = fx.ws(1, 7);
    let dir = ws.root.join("review");
    let ws = ws.writing(dir.join("verdict.json"));
    std::os::unix::fs::symlink(elsewhere.path(), &dir).unwrap();

    let res = fx.run(
        &ws,
        &format!(
            "echo verdict > '{}' && echo wrote > report\n",
            dir.join("verdict.json").display()
        ),
    );

    assert_eq!(report(&ws), "wrote\n", "{}", res.stdout_tail);
    assert!(
        std::fs::symlink_metadata(&dir).unwrap().is_dir(),
        "the mount point is a real directory"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("verdict.json")).unwrap(),
        "verdict\n"
    );
    assert_eq!(std::fs::read_dir(elsewhere.path()).unwrap().count(), 0);
}

/// A `PATH` directory outside every home is shown read-only: a worker
/// cannot write there, not even into a layer of its own.
#[test]
fn a_path_directory_outside_the_home_is_read_only() {
    let fx = Fixture::new("sandbox-path-ro");
    let bin = TempDir::hidden("sandbox-path-ro-bin");
    script(&bin.join("tool"), "echo tool");
    let _path = path_first(&fx, bin.path());
    let ws = fx.ws(1, 1);

    let res = fx.run(
        &ws,
        &format!(
            "{{ tool; touch '{}/new' 2>/dev/null && echo wrote || echo read-only; }} > report\n",
            bin.path().display()
        ),
    );

    assert_eq!(report(&ws), "tool\nread-only\n", "{}", res.stdout_tail);
    assert!(!bin.join("new").exists());
}

/// A `PATH` directory in the home is shown as that directory only, never
/// its parent: `~/.fly/bin` on `PATH` runs `fly`, while `~/.fly`'s
/// `config.yml` (a token) is not there.
#[test]
fn a_path_directory_in_home_shows_nothing_beside_it() {
    let fx = Fixture::new("sandbox-fly");
    script(&fx.home.join(".fly/bin/fly"), "echo fly");
    std::fs::write(fx.home.join(".fly/config.yml"), "access_token: secret\n").unwrap();
    let _path = path_first(&fx, &fx.home.join(".fly/bin"));
    let ws = fx.ws(1, 1);

    let res = fx.run(
        &ws,
        "{ fly; test -e \"$HOME/.fly/config.yml\" && echo config; } > report 2>&1\n",
    );

    assert_eq!(report(&ws), "fly\n", "{}", res.stdout_tail);
}

/// A link in a home `PATH` directory into the rest of the home
/// (`~/.local/bin/tool -> ~/.local/share/tool/bin/tool`) is not followed:
/// the tool does not run, and the daemon warns about it, naming what to
/// add. Once that is in `sandbox.extraPaths` it runs; nothing else of
/// `~/.local/share` is there either way.
#[test]
fn a_link_into_the_home_runs_only_once_its_target_is_named() {
    let mut fx = Fixture::new("sandbox-local-link");
    let tool = fx.home.join(".local/share/tool");
    script(&tool.join("bin/tool"), "echo tool");
    std::fs::create_dir_all(fx.home.join(".local/bin")).unwrap();
    std::os::unix::fs::symlink(tool.join("bin/tool"), fx.home.join(".local/bin/tool")).unwrap();
    std::fs::create_dir_all(fx.home.join(".local/share/x")).unwrap();
    std::fs::write(fx.home.join(".local/share/x/history"), "secret\n").unwrap();
    let _path = path_first(&fx, &fx.home.join(".local/bin"));
    let (first, next) = (fx.ws(1, 1), fx.ws(1, 2));
    let body = "{ tool 2>/dev/null || echo failed; \
                test -e \"$HOME/.local/share/x/history\" && echo x; } > report\n";

    let unshown = hunter::sandbox::unshown_path_executables(&fx.cfg.work_root, &[], &[]);
    fx.run(&first, body);
    fx.cfg.sandbox_extra_paths = vec![tool.clone()];
    let res = fx.run(&next, body);

    assert!(
        unshown.iter().any(|(exe, _, add)| {
            *exe == fx.home.join(".local/bin/tool") && add.as_deref() == Some(tool.as_path())
        }),
        "{unshown:?}"
    );
    assert_eq!(report(&first), "failed\n");
    assert_eq!(report(&next), "tool\n", "{}", res.stdout_tail);
}

/// A worker program installed in the home (an npm-global `omp` linking
/// into its package) is refused at startup, naming the package to add to
/// `sandbox.extraPaths`, rather than shown alone or by widening; named,
/// it starts.
#[test]
fn a_program_in_the_home_is_refused_until_named() {
    let mut fx = Fixture::new("sandbox-omp-home");
    let package = fx.home.join(".npm-global/lib/node_modules/omp");
    script(
        &package.join("bin/omp.js"),
        ". \"$(dirname \"$(readlink -f \"$0\")\")/../dist/helper.sh\"\necho started > report",
    );
    std::fs::create_dir_all(package.join("dist")).unwrap();
    std::fs::write(package.join("dist/helper.sh"), "true\n").unwrap();
    std::fs::create_dir_all(fx.home.join(".npm-global/bin")).unwrap();
    std::os::unix::fs::symlink(
        "../lib/node_modules/omp/bin/omp.js",
        fx.home.join(".npm-global/bin/omp"),
    )
    .unwrap();
    let _path = path_first(&fx, &fx.home.join(".npm-global/bin"));

    let err = format!(
        "{:#}",
        hunter::sandbox::check(&fx.cfg.root, &fx.cfg.work_root, &[], "omp", &[]).unwrap_err()
    );
    assert!(
        err.contains(&format!("add {} to sandbox.extraPaths", package.display())),
        "{err}"
    );
    let refused = run_program(&fx, &fx.ws(1, 1));
    assert_eq!(refused.exit_code, Some(127), "{}", refused.stdout_tail);

    fx.cfg.sandbox_extra_paths = vec![package.clone()];
    hunter::sandbox::check(
        &fx.cfg.root,
        &fx.cfg.work_root,
        &[],
        "omp",
        &fx.cfg.sandbox_extra_paths,
    )
    .unwrap();
    let ws = fx.ws(1, 2);
    let res = run_program(&fx, &ws);
    assert_eq!(report(&ws), "started\n", "{}", res.stdout_tail);
}

/// A worker cannot connect to an abstract unix socket made outside its
/// sandbox (an X server's, an abstract D-Bus bus), though it shares the
/// host's network namespace, where those live.
#[test]
fn a_worker_cannot_reach_a_host_abstract_socket() {
    use std::os::linux::net::SocketAddrExt as _;
    let fx = Fixture::new("sandbox-abstract");
    let name = format!("hunter-test-abstract-{}", std::process::id());
    let addr = std::os::unix::net::SocketAddr::from_abstract_name(&name).unwrap();
    let _listener = std::os::unix::net::UnixListener::bind_addr(&addr).unwrap();
    let ws = fx.ws(1, 1);

    let res = fx.run(
        &ws,
        &format!(
            "python3 -c 'import socket; s = socket.socket(socket.AF_UNIX); \
             s.connect(\"\\0{name}\")' 2>/dev/null && echo connected > report \
             || echo refused > report\n"
        ),
    );

    assert_eq!(report(&ws), "refused\n", "{}", res.stdout_tail);
}

/// Field `field` (1-based, after the command name) of `/proc/<pid>/stat`.
fn stat_field(pid: u32, field: usize) -> String {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    let after = &stat[stat.rfind(')').unwrap() + 2..];
    after.split(' ').nth(field - 3).unwrap().to_owned()
}

/// The `Cpus_allowed_list` of process `pid`.
fn cpus_allowed(pid: u32) -> String {
    std::fs::read_to_string(format!("/proc/{pid}/status"))
        .unwrap()
        .lines()
        .find_map(|line| line.strip_prefix("Cpus_allowed_list:"))
        .unwrap()
        .trim()
        .to_owned()
}

/// A worker cannot see, signal, renice, re-pin or re-prioritize a process
/// of the operator's, though it runs as the same uid (the kernel checks
/// only that for these): in its own PID namespace the host's processes
/// are not there. The daemon still ends a worker by SIGTERM
/// (`the_runs_end_terms_the_worker_and_leaves_nothing`).
#[test]
fn a_worker_cannot_see_or_touch_the_operators_processes() {
    let fx = Fixture::new("sandbox-host-procs");
    let mut host = std::process::Command::new("sleep")
        .arg("30")
        .spawn()
        .unwrap();
    let pid = host.id();
    let (nice, cpus) = (stat_field(pid, 19), cpus_allowed(pid));
    let ws = fx.ws(1, 1);

    let res = fx.run(
        &ws,
        &format!(
            "{{ test -e /proc/{pid} && echo seen\n\
             kill -0 {pid} 2>/dev/null && echo signalled\n\
             renice -n 19 -p {pid} >/dev/null 2>&1 && echo reniced\n\
             taskset -p 1 {pid} >/dev/null 2>&1 && echo pinned\n\
             ionice -c 3 -p {pid} >/dev/null 2>&1 && echo ioniced\n\
             echo done; }} > report\n"
        ),
    );

    let after = (stat_field(pid, 19), cpus_allowed(pid));
    let _ = host.kill();
    let _ = host.wait();
    assert_eq!(report(&ws), "done\n", "{}", res.stdout_tail);
    assert_eq!(after, (nice, cpus), "the host process was changed");
}

/// No Landlock scopes, no start: a kernel whose Landlock predates ABI 6,
/// or has none, fails the startup check, saying what is needed.
#[test]
fn startup_refuses_without_landlocks_scopes() {
    let bins = FakeBins::acquire("sandbox-no-landlock");
    let root = TempDir::new("sandbox-no-landlock-root");

    let old = bins.env(hunter::landlock::TEST_ABI_ENV, Path::new("5"));
    let err = format!(
        "{:#}",
        hunter::sandbox::check(root.path(), root.path(), &[], "sh", &[]).unwrap_err()
    );
    assert!(
        err.contains("Landlock is ABI 5") && err.contains("6.12"),
        "{err}"
    );
    drop(old);

    let _none = bins.env(hunter::landlock::TEST_ABI_ENV, Path::new("none"));
    let err = format!(
        "{:#}",
        hunter::sandbox::check(root.path(), root.path(), &[], "sh", &[]).unwrap_err()
    );
    assert!(err.contains("Landlock is not available"), "{err}");
}

/// A scratch directory in the account's home (the user database's, not
/// `HOME`), removed when dropped.
struct AccountHomeDir(PathBuf);

impl AccountHomeDir {
    fn new(label: &str) -> Self {
        let account = nix::unistd::User::from_uid(nix::unistd::getuid())
            .unwrap()
            .unwrap()
            .dir;
        let dir = account.join(format!(".hunter-test-{label}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for AccountHomeDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The account's home is as private as `HOME`, should `HOME` name
/// another: a `PATH` directory in it is shown as that directory only, so
/// `.fly/bin` there runs `fly` while `.fly/config.yml` is not there.
#[test]
fn a_path_directory_in_the_accounts_home_shows_nothing_beside_it() {
    let fx = Fixture::new("sandbox-account-home");
    let dir = AccountHomeDir::new("account-home");
    let fly = dir.0.join(".fly");
    script(&fly.join("bin/fly"), "echo fly");
    std::fs::write(fly.join("config.yml"), "access_token: secret\n").unwrap();
    let _path = path_first(&fx, &fly.join("bin"));
    let ws = fx.ws(1, 1);

    let res = fx.run(
        &ws,
        &format!(
            "{{ fly; test -e '{}' && echo config; }} > report 2>&1\n",
            fly.join("config.yml").display()
        ),
    );

    assert_eq!(report(&ws), "fly\n", "{}", res.stdout_tail);
}

/// A `PATH` directory outside the home that resolves into it
/// (`/tmp/tools/bin -> ~/.fly/bin`) is the home's like one given in it:
/// shown as that directory only, so `fly` runs while `~/.fly/config.yml`
/// is not there, and copy-on-write, so a worker's write there stays in
/// the repo's home layer.
#[test]
fn a_path_directory_linking_into_the_home_is_the_homes() {
    let fx = Fixture::new("sandbox-path-into-home");
    let fly = fx.home.join(".fly");
    script(&fly.join("bin/fly"), "echo fly");
    std::fs::write(fly.join("config.yml"), "access_token: secret\n").unwrap();
    let tools = TempDir::hidden("sandbox-path-into-home-tools");
    std::os::unix::fs::symlink(fly.join("bin"), tools.join("bin")).unwrap();
    let _path = path_first(&fx, &tools.join("bin"));
    let ws = fx.ws(1, 1);

    let res = fx.run(
        &ws,
        &format!(
            "{{ fly; test -e '{}' && echo config; \
             echo new > '{}' && echo wrote; }} > report 2>&1\n",
            fly.join("config.yml").display(),
            tools.join("bin/new").display()
        ),
    );

    assert_eq!(report(&ws), "fly\nwrote\n", "{}", res.stdout_tail);
    assert!(
        !fly.join("bin/new").exists(),
        "a write reached the host's home"
    );
}

/// `keyctl(cmd, a, b)`, raw.
fn keyctl(cmd: libc::c_long, a: libc::c_long, b: libc::c_long) -> libc::c_long {
    // SAFETY: integer arguments only.
    #[allow(unsafe_code)]
    unsafe {
        libc::syscall(libc::SYS_keyctl, cmd, a, b)
    }
}

/// `add_key(kind, description, payload, ring)`, raw: the new key's serial.
fn add_key(kind: &std::ffi::CStr, description: &std::ffi::CStr, payload: &[u8], ring: i64) -> i64 {
    // SAFETY: NUL-terminated strings and a payload of the length given.
    #[allow(unsafe_code)]
    let serial = unsafe {
        libc::syscall(
            libc::SYS_add_key,
            kind.as_ptr(),
            description.as_ptr(),
            if payload.is_empty() {
                std::ptr::null()
            } else {
                payload.as_ptr()
            },
            payload.len(),
            ring,
        )
    };
    assert!(serial > 0, "add_key: {}", std::io::Error::last_os_error());
    serial
}

/// What a worker gets at the operator's keyring as `/proc/keys` lists it
/// (by description, `argv[1]`): linking it into its own session keyring,
/// then reading the key in it (`argv[2]`) through that link, then adding
/// a key of its own; each the payload, `ok` or `errno <n>`. Before that,
/// whether `/proc/keys` lists the key `argv[3]`, which only a process
/// possessing it (through its session keyring) may view.
const KEYRING_PROBE: &str = r"import ctypes, os, sys
nr, add_nr = {'x86_64': (250, 248), 'aarch64': (219, 217)}[os.uname().machine]
k = ctypes.CDLL(None, use_errno=True).syscall
k.restype = ctypes.c_long
L = ctypes.c_long
def serial(name):
    for line in open('/proc/keys'):
        if (' ' + name + ':') in line:
            return int(line.split()[0], 16)
ring, secret = serial(sys.argv[1]), serial(sys.argv[2])
out = ['listed' if ring and secret else 'not listed']
out.append('possessed' if serial(sys.argv[3]) else 'not possessed')
def call(*args):
    r = k(*(L(a) if isinstance(a, int) else a for a in args))
    return 'ok' if r >= 0 else 'errno %d' % ctypes.get_errno()
out.append('link ' + call(nr, 8, ring or 0, -3))
buf = ctypes.create_string_buffer(256)
r = k(nr, L(11), L(secret or 0), buf, L(256))
out.append('read ' + (buf.value.decode() if r >= 0 else 'errno %d' % ctypes.get_errno()))
out.append('add ' + call(add_nr, b'user', b'hunter-test-probe', b'x', 1, -3))
print('\n'.join(out))
";

/// A worker reaches no key of the operator's: not through its session
/// keyring, which is its own (a key in the daemon's that only its
/// possessor may view is not in the worker's `/proc/keys`), and not by
/// linking the operator's user keyring (`_uid.<uid>`, which lets its
/// owner link it, permission `0x1f3f0000`, and is listed in
/// `/proc/keys`) into its own: the keyring's system calls fail with
/// `ENOSYS` in a worker.
///
/// Where this test itself runs under that filter (hunter's own suite in a
/// hunter worker), it can make no keyring to probe: the worker's own
/// calls failing with `ENOSYS` is then the whole property, and asserted.
#[test]
fn a_worker_reaches_no_key_of_the_operators_keyrings() {
    let fx = Fixture::new("sandbox-keyring");
    let listed = if keyctl(1, c"hunter-test-session".as_ptr() as libc::c_long, 0) > 0 {
        let possessed = add_key(c"user", c"hunter-test-possessed", b"p", -3);
        assert_eq!(keyctl(5, possessed, 0x3f00_0000), 0, "setperm");
        let ring = add_key(c"keyring", c"hunter-test-user", &[], -3);
        assert_eq!(keyctl(5, ring, 0x1f3f_0000), 0, "setperm");
        add_key(c"user", c"hunter-test-secret", b"s3cret", ring);
        "listed"
    } else {
        let e = std::io::Error::last_os_error();
        assert_eq!(e.raw_os_error(), Some(libc::ENOSYS), "join: {e}");
        "not listed"
    };
    let ws = fx.ws(1, 1);
    std::fs::write(ws.tree.join("probe.py"), KEYRING_PROBE).unwrap();

    let res = fx.run(
        &ws,
        "python3 probe.py hunter-test-user hunter-test-secret hunter-test-possessed \
         > report 2>&1\n",
    );

    assert_eq!(
        report(&ws),
        format!(
            "{listed}\nnot possessed\nlink errno {e}\nread errno {e}\nadd errno {e}\n",
            e = libc::ENOSYS
        ),
        "{}",
        res.stdout_tail
    );
}

/// Hunter's own suite in a hunter worker: a daemon already under the
/// worker's keyring filter still starts workers, its child's
/// session-keyring join failing with `ENOSYS` like a kernel's without
/// keys.
#[test]
fn a_worker_starts_where_the_keyring_calls_are_refused_already() {
    let fx = Fixture::new("sandbox-filtered");
    let ws = fx.ws(1, 1);
    nix::sys::prctl::set_no_new_privs().unwrap();
    hunter::seccomp::KeyringFilter::new().install().unwrap();
    assert_eq!(keyctl(0, -3, 0), -1, "the filter is installed");

    let res = fx.run(&ws, "echo started > report\n");

    assert_eq!(report(&ws), "started\n", "{}", res.stdout_tail);
}

/// A static i386 program (no section headers) that calls
/// `keyctl(KEYCTL_GET_KEYRING_ID, @s)` through `int 0x80` and exits with
/// the errno it got (or the serial's low byte, negated): written by hand,
/// so the test needs no 32-bit toolchain.
#[cfg(target_arch = "x86_64")]
fn i386_keyctl_program() -> Vec<u8> {
    let code: &[u8] = &[
        0xb8, 0x20, 0x01, 0x00, 0x00, // mov eax, 288 (keyctl)
        0x31, 0xdb, // xor ebx, ebx (KEYCTL_GET_KEYRING_ID)
        0xb9, 0xfd, 0xff, 0xff, 0xff, // mov ecx, -3 (@s)
        0x31, 0xd2, // xor edx, edx (create: no)
        0xcd, 0x80, // int 0x80
        0xf7, 0xd8, // neg eax
        0x89, 0xc3, // mov ebx, eax
        0xb8, 0x01, 0x00, 0x00, 0x00, // mov eax, 1 (exit)
        0xcd, 0x80, // int 0x80
    ];
    let base: u32 = 0x0804_8000;
    let headers: u32 = 52 + 32;
    let size = headers + u32::try_from(code.len()).unwrap();
    let mut elf = b"\x7fELF\x01\x01\x01\x00\0\0\0\0\0\0\0\0".to_vec();
    for half in [2u16, 3] {
        elf.extend(half.to_le_bytes()); // ET_EXEC, EM_386
    }
    for word in [1, base + headers, 52, 0, 0] {
        elf.extend(word.to_le_bytes()); // version, entry, phoff, shoff, flags
    }
    for half in [52u16, 32, 1, 0, 0, 0] {
        elf.extend(half.to_le_bytes()); // ehsize, phentsize, phnum, sh*
    }
    for word in [1, 0, base, base, size, size, 5, 0x1000] {
        elf.extend(word.to_le_bytes()); // PT_LOAD, offset, vaddr, paddr, filesz, memsz, R+X, align
    }
    elf.extend(code);
    elf
}

/// A 32-bit x86 program runs in a worker, its keyring calls failing with
/// `ENOSYS` like a 64-bit one's: the filter knows i386's numbers rather
/// than killing every 32-bit program (`-m32` builds, Wine).
#[cfg(target_arch = "x86_64")]
#[test]
fn a_32_bit_program_runs_in_a_worker_without_keys() {
    use std::os::unix::fs::PermissionsExt as _;
    let fx = Fixture::new("sandbox-i386");
    let ws = fx.ws(1, 1);
    let program = ws.tree.join("keyctl32");
    std::fs::write(&program, i386_keyctl_program()).unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    // The host runs it (IA-32 emulation on): the serial's low byte.
    let host = std::process::Command::new(&program).status().unwrap();
    assert!(
        host.code().is_some(),
        "the host ran no i386 program: {host}"
    );

    let res = fx.run(&ws, "./keyctl32; echo $? > report\n");

    assert_eq!(
        report(&ws),
        format!("{}\n", libc::ENOSYS),
        "{}",
        res.stdout_tail
    );
}

/// A `PATH` executable reached through as many links as the kernel
/// follows (40), all in a shown directory, into a file workers do not
/// see: the walk follows every link, so the file is named.
#[test]
fn a_path_executable_through_forty_links_is_walked_to_its_end() {
    let fx = Fixture::new("sandbox-forty-links");
    let (path_dir, hidden) = (
        TempDir::hidden("sandbox-forty-links-bin"),
        TempDir::hidden("sandbox-forty-links-hidden"),
    );
    let target = hidden.join("tool");
    script(&target, "true");
    let link = |n: usize| {
        path_dir.join(if n == 0 {
            "tool".to_owned()
        } else {
            format!("l{n}")
        })
    };
    for n in 0..40 {
        let to = if n == 39 { target.clone() } else { link(n + 1) };
        std::os::unix::fs::symlink(to, link(n)).unwrap();
    }
    let _path = path_first(&fx, path_dir.path());
    assert!(
        path_dir.join("tool").canonicalize().is_ok(),
        "the kernel follows 40"
    );

    let unshown = hunter::sandbox::unshown_path_executables(&fx.cfg.work_root, &[], &[]);

    assert!(
        unshown
            .iter()
            .any(|(exe, to, _)| *exe == path_dir.join("tool") && *to == target),
        "{unshown:?}"
    );
}

/// A work root in a directory the sandbox shows whole and read-only, as
/// it does `/opt` (here a test directory shown so,
/// `TEST_SYSTEM_DIRS_ENV`): the startup probe passes, the worker runs in
/// its job, and sees nothing else of the work root or of hunter's: no
/// other job's files, no database, no `config.json`, no other repo's home
/// layer.
#[test]
fn a_work_root_in_a_directory_shown_whole_shows_the_worker_its_job_only() {
    let fx = Fixture::new("sandbox-opt");
    let _system = fx
        .bins
        .env(hunter::sandbox::TEST_SYSTEM_DIRS_ENV, &fx.cfg.root);
    let ws = fx.ws(1, 1);
    let other = fx.ws(2, 2);
    std::fs::write(other.tree.join("theirs"), "other chain\n").unwrap();
    std::fs::write(&fx.cfg.db_path, "database\n").unwrap();
    let layer = fx.cfg.work_root.join("homes/repo-2");
    std::fs::create_dir_all(&layer).unwrap();
    std::fs::write(layer.join("theirs"), "other repo's home\n").unwrap();
    // The probe needs the program it starts workers with: the scripted
    // one, never a host's.
    fx.bins.script("omp", "exit 0");
    hunter::sandbox::check(
        &fx.cfg.root,
        &fx.cfg.work_root,
        &fx.cfg.private_paths(),
        &fx.cfg.omp_bin,
        &[],
    )
    .unwrap();
    let body = format!(
        r"{{
test -e '{other}' && echo other-chain
test -e '{db}' && echo database
test -e '{config}' && echo config-json
test -e '{layer}' && echo other-home
ls -A '{root}' | grep -x -e hunter.db -e homes
ls -A '{root}/jobs' | grep -v -x 1
echo mine > written
}} > report",
        other = other.tree.join("theirs").display(),
        db = fx.cfg.db_path.display(),
        config = fx.cfg.root.join("config.json").display(),
        layer = layer.join("theirs").display(),
        root = fx.cfg.work_root.display(),
    );

    let res = fx.run(&ws, &body);

    assert_eq!(report(&ws), "", "reached: {}", res.stdout_tail);
    assert_eq!(
        std::fs::read_to_string(ws.tree.join("written")).unwrap(),
        "mine\n",
        "the worker writes its own tree"
    );
}

/// A clone moved to another disk (`repos/repo-<id>` a link) under a work
/// root hidden that way: the build cache the worker is named by its
/// given path (`CARGO_TARGET_DIR`) leads to the clone's real one.
#[test]
fn a_linked_clone_under_a_hidden_work_root_builds_into_its_own_cache() {
    let fx = Fixture::new("sandbox-opt-link");
    let _system = fx
        .bins
        .env(hunter::sandbox::TEST_SYSTEM_DIRS_ENV, &fx.cfg.root);
    let disk = TempDir::hidden("sandbox-opt-link-disk");
    let moved = disk.join("repo-1");
    std::fs::create_dir_all(&moved).unwrap();
    let clone = fx.clone_dir(1);
    std::fs::create_dir_all(clone.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(&moved, &clone).unwrap();
    let ws = fx.ws(1, 1);

    let res = fx.run(
        &ws,
        "echo built > \"$CARGO_TARGET_DIR/artifact\" && echo ok > report",
    );

    assert_eq!(report(&ws), "ok\n", "{}", res.stdout_tail);
    assert_eq!(
        std::fs::read_to_string(moved.join("target/artifact")).unwrap(),
        "built\n"
    );
}

/// The operator's home in a directory the sandbox shows whole, as a
/// service user's `/opt/hunter` (here a test directory shown so,
/// `TEST_SYSTEM_DIRS_ENV`), for as long as this lives.
struct SystemHome {
    _env: Vec<support::EnvGuard>,
    home: PathBuf,
    _system: TempDir,
}

fn system_home(fx: &Fixture, label: &str) -> SystemHome {
    let system = TempDir::hidden(&format!("{label}-system"));
    let home = system.join("hunter");
    std::fs::create_dir_all(&home).unwrap();
    let env = vec![
        fx.bins.env("HOME", &home),
        fx.bins
            .env(hunter::sandbox::TEST_SYSTEM_DIRS_ENV, system.path()),
    ];
    SystemHome {
        _env: env,
        home,
        _system: system,
    }
}

/// With the home under a directory shown whole, a tool in its
/// `~/.local/bin` on `PATH` runs (the home's `PATH` directories are shown
/// over the repo's layer, as anywhere), and nothing is warned about.
#[test]
fn a_path_tool_in_a_home_under_a_system_directory_runs() {
    let fx = Fixture::new("sandbox-system-home-tool");
    let sh = system_home(&fx, "sandbox-system-home-tool");
    let bin = sh.home.join(".local/bin");
    script(&bin.join("hunter-tool"), "echo tool ran");
    let _path = path_first(&fx, &bin);
    let ws = fx.ws(1, 1);

    let res = fx.run(&ws, "hunter-tool > report");

    assert_eq!(report(&ws), "tool ran\n", "{}", res.stdout_tail);
    assert!(
        hunter::sandbox::unshown_path_entries(&fx.cfg.work_root, &[])
            .iter()
            .all(|(dir, _)| *dir != bin)
    );
}

/// With the home under a directory shown whole, omp in `~/.local/bin`
/// passes the startup probe and starts.
#[test]
fn omp_in_a_home_under_a_system_directory_starts() {
    let fx = Fixture::new("sandbox-system-home-omp");
    let sh = system_home(&fx, "sandbox-system-home-omp");
    let bin = sh.home.join(".local/bin");
    script(&bin.join("omp"), "echo started > report");
    let _path = path_first(&fx, &bin);
    let ws = fx.ws(1, 1);

    hunter::sandbox::check(&fx.cfg.root, &fx.cfg.work_root, &[], "omp", &[]).unwrap();
    let res = run_program(&fx, &ws);

    assert_eq!(report(&ws), "started\n", "{}", res.stdout_tail);
}

/// With the home under a directory shown whole, a symlinked tool cache
/// (`~/.bun -> /data/bun`) leads where it resolves to: omp in it passes
/// the probe and starts by its given path.
#[test]
fn omp_in_a_symlinked_cache_of_a_home_under_a_system_directory_starts() {
    let fx = Fixture::new("sandbox-system-home-bun");
    let sh = system_home(&fx, "sandbox-system-home-bun");
    let data = TempDir::hidden("sandbox-system-home-bun-data");
    script(
        &data.join("bun/bin/omp"),
        "echo started > report\n\
         test -x \"$HOME/.bun/bin/omp\" && echo given >> report",
    );
    std::os::unix::fs::symlink(data.join("bun"), sh.home.join(".bun")).unwrap();
    let _path = path_first(&fx, &sh.home.join(".bun/bin"));
    let ws = fx.ws(1, 1);

    hunter::sandbox::check(&fx.cfg.root, &fx.cfg.work_root, &[], "omp", &[]).unwrap();
    let res = run_program(&fx, &ws);

    assert_eq!(report(&ws), "started\ngiven\n", "{}", res.stdout_tail);
}

/// With the home under a directory shown whole, a `PATH` executable that
/// links into the home outside everything shown (`~/.local/bin/tool ->
/// ~/tools/bin/tool`) is warned about at startup, with the directory to
/// name: the home is covered, not shown as the host has it.
#[test]
fn a_link_into_a_home_under_a_system_directory_is_warned_about() {
    let fx = Fixture::new("sandbox-system-home-warn");
    let sh = system_home(&fx, "sandbox-system-home-warn");
    let bin = sh.home.join(".local/bin");
    std::fs::create_dir_all(&bin).unwrap();
    let tool = sh.home.join("tools/bin/tool");
    script(&tool, "echo tool");
    std::os::unix::fs::symlink(&tool, bin.join("tool")).unwrap();
    let _path = path_first(&fx, &bin);

    let unshown = hunter::sandbox::unshown_path_executables(&fx.cfg.work_root, &[], &[]);

    assert!(
        unshown
            .iter()
            .any(|(exe, target, _)| *exe == bin.join("tool") && *target == tool),
        "{unshown:?}"
    );
}

/// A `HOME` given as a link in a directory the sandbox shows whole (an
/// `/opt/hunter` leading to `/data/hunter`; here a test directory shown so,
/// `TEST_SYSTEM_DIRS_ENV`), or as a directory under such a link, stops the
/// daemon's start before the probe: bwrap mounts no worker's home there.
/// The refusal names `HOME` and the real path to set it to, which passes.
#[test]
fn a_home_linked_from_a_directory_shown_whole_is_refused_by_name() {
    let fx = Fixture::new("sandbox-home-link");
    fx.bins.script("omp", "exit 0");
    let shown = TempDir::hidden("sandbox-home-link-opt");
    let _system = fx
        .bins
        .env(hunter::sandbox::TEST_SYSTEM_DIRS_ENV, shown.path());
    std::fs::create_dir_all(fx.home.join("operator")).unwrap();
    std::os::unix::fs::symlink(fx.home.path(), shown.join("hunter")).unwrap();
    let check = || {
        hunter::sandbox::check(
            &fx.cfg.root,
            &fx.cfg.work_root,
            &fx.cfg.private_paths(),
            &fx.cfg.omp_bin,
            &[],
        )
    };
    for (given, real) in [
        (shown.join("hunter"), fx.home.path().to_owned()),
        (shown.join("hunter/operator"), fx.home.join("operator")),
    ] {
        let _home = fx.bins.env("HOME", &given);

        let refused = check().unwrap_err().to_string();

        let named = format!(
            "HOME is {}, which runs through {}, a symlink",
            given.display(),
            shown.join("hunter").display()
        );
        assert!(refused.starts_with(&named), "{refused}");
        let set = format!(": set HOME to {}", real.display());
        assert!(refused.ends_with(&set), "{refused}");
        assert!(
            !fx.cfg.work_root.join("homes").exists(),
            "refused before the probe"
        );
    }
    let real = fx.home.path().canonicalize().unwrap();
    let _home = fx.bins.env("HOME", &real);
    check().unwrap();
}

/// A home given as a link outside the directories the sandbox shows whole
/// (`/home/op` with `/home -> /var/home`), wherever it leads, into one of
/// them included: the probe passes, and a worker has its layer, not the
/// operator's home, at the given path.
#[test]
fn a_home_linked_from_elsewhere_is_the_layer_at_its_given_path() {
    for into_shown in [false, true] {
        let fx = Fixture::new(&format!("sandbox-home-elsewhere-{into_shown}"));
        let real = TempDir::hidden("sandbox-home-elsewhere-real");
        let links = TempDir::hidden("sandbox-home-elsewhere-links");
        let _system = into_shown.then(|| {
            fx.bins
                .env(hunter::sandbox::TEST_SYSTEM_DIRS_ENV, real.path())
        });
        std::fs::create_dir_all(real.join("op/.ssh")).unwrap();
        std::fs::write(real.join("op/.ssh/id_ed25519"), "PRIVATE KEY\n").unwrap();
        std::os::unix::fs::symlink(real.path(), links.join("home")).unwrap();
        let given = links.join("home/op");
        let _home = fx.bins.env("HOME", &given);
        fx.bins.script("omp", "exit 0");
        hunter::sandbox::check(
            &fx.cfg.root,
            &fx.cfg.work_root,
            &fx.cfg.private_paths(),
            &fx.cfg.omp_bin,
            &[],
        )
        .unwrap_or_else(|e| panic!("into a shown one: {into_shown}: {e}"));
        let ws = fx.ws(1, 1);

        let res = fx.run(
            &ws,
            &format!(
                r#"{{
test "$HOME" = '{given}' || echo "home=$HOME"
test -e "$HOME/.ssh/id_ed25519" && echo home-ssh
test -e '{real}/op/.ssh/id_ed25519' && echo real-ssh
echo layer > "$HOME/written"
}} > report"#,
                given = given.display(),
                real = real.path().display(),
            ),
        );

        assert_eq!(report(&ws), "", "{into_shown}: {}", res.stdout_tail);
        assert_eq!(
            std::fs::read_to_string(fx.cfg.work_root.join("homes/repo-1/home/written")).unwrap(),
            "layer\n",
            "{into_shown}: written to the layer"
        );
    }
}

/// A cache of the operator's that lies in the work root is not shown, and
/// the startup warning names it.
#[test]
fn a_cache_in_the_work_root_is_named_unshown() {
    let fx = Fixture::new("sandbox-unshown-cache");
    let inside = fx.cfg.work_root.join("operator-go");
    std::fs::create_dir_all(&inside).unwrap();
    std::os::unix::fs::symlink(&inside, fx.home.join("go")).unwrap();

    let unshown = hunter::sandbox::unshown_caches(&fx.cfg.work_root, &fx.cfg.private_paths(), &[]);

    assert_eq!(unshown.len(), 1, "{unshown:?}");
    assert!(format!("{unshown:?}").contains("work root"), "{unshown:?}");
}

/// The daemon starts with `fx`'s paths, and a worker does everything it
/// mounts by them: it runs in its job, reached by its given path, its
/// output arrives in `<work_root>/out`, and it has the ssh wrapper.
fn starts_and_delivers(fx: &Fixture, layout: &str) {
    fx.bins.script("ssh", "exit 0");
    fx.bins.script("omp", "exit 0");
    std::fs::create_dir_all(&fx.cfg.work_root).unwrap();
    hunter::child::install_ssh_wrapper(&fx.cfg.work_root);
    hunter::sandbox::check(
        &fx.cfg.root,
        &fx.cfg.work_root,
        &fx.cfg.private_paths(),
        &fx.cfg.omp_bin,
        &fx.cfg.sandbox_extra_paths,
    )
    .unwrap_or_else(|e| panic!("{layout}: {e}"));
    let output = fx.cfg.work_root.join("out/job1.findings.json");
    let ws = fx.ws(1, 1).writing(output.clone());

    let res = fx.run(
        &ws,
        &format!(
            "echo found > '{}'\ntest -x '{}' || echo 'no ssh wrapper'\n\
             cd '{}' && pwd -P > report\n",
            output.display(),
            fx.cfg.work_root.join("bin/ssh").display(),
            ws.tree.display()
        ),
    );

    assert_eq!(
        report(&ws).trim(),
        ws.tree.canonicalize().unwrap().display().to_string(),
        "{layout}: {}",
        res.stdout_tail
    );
    assert!(
        !res.stdout_tail.contains("no ssh wrapper"),
        "{layout}: {}",
        res.stdout_tail
    );
    assert_eq!(
        std::fs::read_to_string(&output).unwrap(),
        "found\n",
        "{layout}: {}",
        res.stdout_tail
    );
}

/// A work root given through a symlinked directory (`~/src -> ~/real-src`,
/// inside the home and outside it): the startup probe passes and a worker
/// runs in its job, reached by its given path, with its output and the ssh
/// wrapper ([`starts_and_delivers`]).
#[test]
fn a_work_root_under_a_symlinked_directory_passes_the_probe_and_runs() {
    let outside = TempDir::hidden("sandbox-linked-root-outside");
    for in_home in [true, false] {
        let mut fx = Fixture::new(&format!("sandbox-linked-root-{in_home}"));
        let base = if in_home {
            fx.home.path().to_owned()
        } else {
            outside.path().to_owned()
        };
        let real = base.join("real-src");
        std::fs::create_dir_all(&real).unwrap();
        std::os::unix::fs::symlink(&real, base.join("src")).unwrap();
        fx.cfg.work_root = base.join("src").join("data");
        starts_and_delivers(&fx, &format!("in home: {in_home}"));
    }
}

/// Roots in what workers see, with no link they see on the way, work: a
/// checkout under a directory shown whole (`/opt`; here a test directory
/// shown so), that directory being a link itself (`/opt -> /var/opt`), the
/// project root given relative to another directory (`--root ../hunter`),
/// `data` a link out of the project root, which the sandbox covers, and a
/// checkout in a tool cache (`~/go`).
#[test]
fn a_root_with_no_link_workers_see_on_its_way_starts() {
    for layout in ["opt", "opt-is-a-link", "dotdot", "data-is-a-link", "cache"] {
        let mut fx = Fixture::new(&format!("sandbox-plain-root-{layout}"));
        let opt = TempDir::hidden(&format!("sandbox-plain-root-{layout}-opt"));
        let elsewhere = TempDir::hidden(&format!("sandbox-plain-root-{layout}-elsewhere"));
        let mut shown = opt.path().to_owned();
        if layout == "opt-is-a-link" {
            shown = elsewhere.join("opt");
            std::os::unix::fs::symlink(opt.path(), &shown).unwrap();
        }
        let _system = fx.bins.env(hunter::sandbox::TEST_SYSTEM_DIRS_ENV, &shown);
        let checkout = if layout == "cache" {
            fx.home.join("go/src/flourish")
        } else {
            shown.join("flourish")
        };
        std::fs::create_dir_all(checkout.join("hunter")).unwrap();
        std::fs::create_dir_all(checkout.join("hunter-rs")).unwrap();
        fx.cfg.root = if layout == "dotdot" {
            checkout.join("hunter-rs/../hunter")
        } else {
            checkout.join("hunter")
        };
        fx.cfg.work_root = fx.cfg.root.join("data");
        if layout == "data-is-a-link" {
            std::os::unix::fs::symlink(elsewhere.path(), &fx.cfg.work_root).unwrap();
        }
        starts_and_delivers(&fx, layout);
    }
}

/// A project root or work root that runs through a symlink a worker's
/// sandbox has too stops the daemon's start before the probe, whatever
/// bwrap's version: a link in a directory shown whole (`/opt/hunter ->
/// /srv/hunter`), in a tool cache, or one the sandbox makes for a cache's
/// given path (`~/go -> /data/go`, or `~/go` under a linked home). The
/// refusal names the setting, the link and the real path; set to that, the
/// daemon starts and workers deliver.
#[test]
fn a_root_through_a_link_workers_see_is_refused_by_name() {
    let link = |to: &Path, at: &Path| std::os::unix::fs::symlink(to, at).unwrap();
    for layout in [
        "project-root",
        "work-root",
        "cache-link",
        "in-a-cache",
        "linked-home",
    ] {
        let mut fx = Fixture::new(&format!("sandbox-shown-link-{layout}"));
        let opt = TempDir::hidden(&format!("sandbox-shown-link-{layout}-opt"));
        let elsewhere = TempDir::hidden(&format!("sandbox-shown-link-{layout}-elsewhere"));
        let disk = elsewhere.path().canonicalize().unwrap();
        let _system = fx
            .bins
            .env(hunter::sandbox::TEST_SYSTEM_DIRS_ENV, opt.path());
        let mut _home = None;
        let real = disk.join("src/hunter");
        std::fs::create_dir_all(&real).unwrap();
        let (given, link) = match layout {
            "project-root" => {
                link(&real, &opt.join("hunter"));
                (opt.join("hunter"), opt.join("hunter"))
            }
            "work-root" => {
                link(&real, &opt.join("hunter-data"));
                (opt.join("hunter-data"), opt.join("hunter-data"))
            }
            "cache-link" => {
                link(&disk, &fx.home.join("go"));
                (fx.home.join("go/src/hunter"), fx.home.join("go"))
            }
            "in-a-cache" => {
                std::fs::create_dir_all(fx.home.join("go/src")).unwrap();
                link(&real, &fx.home.join("go/src/hunter"));
                (fx.home.join("go/src/hunter"), fx.home.join("go/src/hunter"))
            }
            _ => {
                // `/home -> /var/home`, with a plain `~/go`.
                let homes = TempDir::hidden("sandbox-shown-link-homes");
                let home = homes.join("home");
                std::fs::create_dir_all(disk.join("op/go/src/hunter")).unwrap();
                link(&disk, &home);
                _home = Some((fx.bins.env("HOME", &home.join("op")), homes));
                (home.join("op/go/src/hunter"), home.join("op/go"))
            }
        };
        let real = given.canonicalize().unwrap();
        let remedy = if layout == "work-root" {
            fx.cfg.work_root.clone_from(&given);
            "set workRoot in config.json to"
        } else {
            fx.cfg.root.clone_from(&given);
            fx.cfg.work_root = given.join("data");
            "start hunter with --root"
        };
        fx.bins.script("omp", "exit 0");

        let refused = hunter::sandbox::check(
            &fx.cfg.root,
            &fx.cfg.work_root,
            &fx.cfg.private_paths(),
            &fx.cfg.omp_bin,
            &[],
        )
        .unwrap_err()
        .to_string();

        let through = format!(
            " is {}, which runs through {}, a symlink",
            given.display(),
            link.display()
        );
        assert!(refused.contains(&through), "{layout}: {refused}");
        let set = format!(": {remedy} {}", real.display());
        assert!(refused.ends_with(&set), "{layout}: {refused}");
        assert!(!real.join("homes").exists(), "{layout}: before the probe");
        if layout == "work-root" {
            fx.cfg.work_root = real;
        } else {
            fx.cfg.work_root = real.join("data");
            fx.cfg.root = real;
        }
        starts_and_delivers(&fx, layout);
    }
}

/// A tool directory given in `sandbox.extraPaths` as a link in a directory
/// the sandbox shows whole (here a test directory shown so, as `/opt` is):
/// the host's own link there leads to the mount, and the sandbox makes no
/// link of its own over it (bwrap refuses one where a link to elsewhere
/// is: here the host's leads there over another link beside it).
#[test]
fn an_extra_path_linked_from_a_directory_shown_whole_is_reached_by_its_link() {
    let mut fx = Fixture::new("sandbox-extra-link");
    let shown = TempDir::hidden("sandbox-extra-link-opt");
    let _system = fx
        .bins
        .env(hunter::sandbox::TEST_SYSTEM_DIRS_ENV, shown.path());
    let real = TempDir::hidden("sandbox-extra-link-real");
    std::fs::write(real.join("tool-data"), "data\n").unwrap();
    std::os::unix::fs::symlink(real.path(), shown.join("tools-1.2")).unwrap();
    let given = shown.join("tools");
    std::os::unix::fs::symlink("tools-1.2", &given).unwrap();
    fx.cfg.sandbox_extra_paths = vec![given.clone()];
    let ws = fx.ws(1, 1);

    let res = fx.run(
        &ws,
        &format!("cat '{}/tool-data' > report\n", given.display()),
    );

    assert_eq!(report(&ws), "data\n", "{}", res.stdout_tail);
}

/// An operator home inside hunter's project root, which no worker may see:
/// the root is covered before the repo's home layer is mounted there, so
/// the worker's `$HOME` is its layer, writable and kept, and nothing else
/// of the root is there.
#[test]
fn a_home_inside_the_project_root_is_the_layer_over_its_cover() {
    let fx = Fixture::new("sandbox-home-in-root");
    let _system = fx
        .bins
        .env(hunter::sandbox::TEST_SYSTEM_DIRS_ENV, &fx.cfg.root);
    let home = fx.cfg.root.join("operator-home");
    std::fs::create_dir_all(home.join(".ssh")).unwrap();
    std::fs::write(home.join(".ssh/id_ed25519"), "PRIVATE KEY\n").unwrap();
    let _home = fx.bins.env("HOME", &home);
    let ws = fx.ws(1, 1);

    let res = fx.run(
        &ws,
        "{ test -e \"$HOME/.ssh/id_ed25519\" && echo home-ssh; echo kept > \"$HOME/written\"; } > report\n",
    );

    assert_eq!(report(&ws), "", "{}", res.stdout_tail);
    assert_eq!(
        std::fs::read_to_string(fx.cfg.work_root.join("homes/repo-1/home/written")).unwrap(),
        "kept\n",
        "the write landed in the repo's layer"
    );
}
