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
        hunter::sandbox::check(root.path(), "sh", &[]).unwrap_err()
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
        hunter::sandbox::check(root.path(), "sh", &[]).unwrap_err()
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

    hunter::sandbox::check(root.path(), "sh", &[]).unwrap();

    assert!(!root.join("homes/.probe").exists());
}

/// No worker program, no start: the probe looks for the program workers
/// run, as they would.
#[test]
fn startup_refuses_a_worker_program_it_cannot_find() {
    let _bins = FakeBins::acquire("sandbox-no-program");
    let root = TempDir::new("sandbox-no-program-root");

    let err = format!(
        "{:#}",
        hunter::sandbox::check(root.path(), "hunter-no-such-omp", &[]).unwrap_err()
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
        hunter::sandbox::check(root.path(), "sh", &[]).unwrap_err()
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
        hunter::sandbox::Sandbox::for_worker(&fx.cfg.work_root, &ws, &build, &[], "omp").unwrap();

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

/// Outside the home, an install prefix is shown by its `bin` on `PATH`:
/// with only `bin` shown nvm's `npm` link would dangle, so its parent is
/// shown, read-only.
#[test]
fn an_nvm_like_install_prefix_outside_home_runs_inside_the_sandbox() {
    let fx = Fixture::new("sandbox-nvm");
    let opt = TempDir::hidden("sandbox-nvm-opt");
    let prefix = opt.join("node/v22");
    nvm_like(&prefix);
    let _path = path_first(&fx, &prefix.join("bin"));
    let ws = fx.ws(1, 1);

    let res = fx.run(&ws, "npm > report 2>&1\n");

    assert_eq!(report(&ws), "npm 11\n", "{}", res.stdout_tail);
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

    let unshown = hunter::sandbox::unshown_path_executables(&fx.cfg.work_root, &[]);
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
/// the operator's home (linuxbrew's, a package's own `bin`): that prefix
/// is shown too, read-only.
#[test]
fn an_executable_linked_into_another_prefix_runs_read_only() {
    let fx = Fixture::new("sandbox-linked");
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
    let ws = fx.ws(1, 1);

    let res = fx.run(
        &ws,
        &format!(
            "{{ tool; touch '{}/share/new' 2>/dev/null || echo read-only; }} > report 2>&1\n",
            pkg.display()
        ),
    );

    assert_eq!(
        report(&ws),
        "from the prefix\nread-only\n",
        "{}",
        res.stdout_tail
    );
}

/// The worker's program reached through a symlink (an npm-global `omp`
/// linking into its package) starts with its whole package shown, not the
/// one file.
#[test]
fn a_program_reached_through_a_symlink_starts_with_its_package() {
    let mut fx = Fixture::new("sandbox-omp-link");
    let (bin, packages) = (
        TempDir::hidden("sandbox-omp-link-bin"),
        TempDir::hidden("sandbox-omp-link-lib"),
    );
    let package = packages.join("node_modules/omp");
    script(
        &package.join("bin/omp.js"),
        ". \"$(dirname \"$0\")/../dist/helper.sh\"\necho started > report",
    );
    std::fs::create_dir_all(package.join("dist")).unwrap();
    std::fs::write(package.join("dist/helper.sh"), "true\n").unwrap();
    std::os::unix::fs::symlink(package.join("bin/omp.js"), bin.join("omp")).unwrap();
    fx.cfg.omp_bin = bin.join("omp").to_string_lossy().into_owned();
    let ws = fx.ws(1, 1);

    let res = harness::run_worker(
        &fx.cfg,
        &ws,
        "prompt",
        Some(1_000_000),
        30,
        None,
        None,
        None,
        &Leash::default(),
    );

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

    let unshown = hunter::sandbox::unshown_path_executables(&fx.cfg.work_root, &[]);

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
    let unshown = hunter::sandbox::unshown_path_entries(&fx.cfg.work_root);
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

/// A `sandbox.extraPaths` entry inside the work root, or holding it, is
/// refused when the config loads: the work root holds every job's files.
#[test]
fn the_config_refuses_an_extra_path_overlapping_the_work_root() {
    let root = TempDir::new("sandbox-extra-work-root");
    let work_root = root.subdir("data");
    for entry in [
        work_root.join("repos"),
        work_root.clone(),
        root.path().to_owned(),
    ] {
        std::fs::write(
            root.join("config.json"),
            format!(
                r#"{{"models": {{"default": "test-model"}}, "sandbox": {{"extraPaths": ["{}"]}}}}"#,
                entry.display()
            ),
        )
        .unwrap();

        let err = format!(
            "{:#}",
            hunter::config::Config::load(root.path()).unwrap_err()
        );

        assert!(
            err.contains("overlaps the work root"),
            "{}: {err}",
            entry.display()
        );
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

/// A work root inside a tool cache (`~/go/hunter`): that cache is not
/// shown, so no other job's files are; the worker still runs in its own.
#[test]
fn a_cache_holding_the_work_root_is_not_shown() {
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

    assert_eq!(report(&ws), "ran\n", "{}", res.stdout_tail);
    // What the daemon warns about at startup.
    let unshown = hunter::sandbox::unshown_caches(&fx.cfg.work_root, &[]);
    assert_eq!(
        unshown.iter().map(|(dir, _)| dir).collect::<Vec<_>>(),
        [&go],
        "{unshown:?}"
    );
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

/// An `extraPaths` directory inside a read-only toolchain prefix (here
/// `/opt/tool`, shown for its `bin` on `PATH`) is still copy-on-write:
/// mounted over the prefix, not taken as shown by it.
#[test]
fn an_extra_path_inside_a_read_only_prefix_stays_copy_on_write() {
    let mut fx = Fixture::new("sandbox-nested-extra");
    let opt = TempDir::hidden("sandbox-nested-extra-opt");
    script(&opt.join("tool/bin/tool"), "echo tool");
    std::fs::create_dir_all(opt.join("tool/data")).unwrap();
    let _path = path_first(&fx, &opt.join("tool/bin"));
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

    hunter::sandbox::check(&fx.cfg.work_root, "omp", &[]).unwrap();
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

/// A program no prefix of which may be shown (here in the work root) is
/// bound alone, read-only, and runs.
#[test]
fn a_program_in_no_directory_that_may_be_shown_runs_alone() {
    let mut fx = Fixture::new("sandbox-program-alone");
    let program = fx.cfg.work_root.join("tools/omp");
    script(&program, "echo started > report");
    fx.cfg.omp_bin = program.to_string_lossy().into_owned();
    let ws = fx.ws(1, 1);

    let res = run_program(&fx, &ws);

    assert_eq!(report(&ws), "started\n", "{}", res.stdout_tail);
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

/// Removing a layer that cannot be looked at (a path under a file) is an
/// error, not taken for one gone already.
#[test]
fn removing_a_layer_that_cannot_be_looked_at_fails() {
    let dir = TempDir::new("sandbox-remove-under-file");
    std::fs::write(dir.join("file"), "").unwrap();

    let err = hunter::sandbox::remove_layer(&dir.join("file/layer")).unwrap_err();

    assert_eq!(err.kind(), std::io::ErrorKind::NotADirectory);
    assert!(hunter::sandbox::remove_layer(&dir.join("gone")).is_ok());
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

    let unshown = hunter::sandbox::unshown_path_executables(&fx.cfg.work_root, &[]);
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
        ". \"$(dirname \"$0\")/../dist/helper.sh\"\necho started > report",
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
        hunter::sandbox::check(&fx.cfg.work_root, "omp", &[]).unwrap_err()
    );
    assert!(
        err.contains(&format!("add {} to sandbox.extraPaths", package.display())),
        "{err}"
    );
    let refused = run_program(&fx, &fx.ws(1, 1));
    assert_eq!(refused.exit_code, Some(127), "{}", refused.stdout_tail);

    fx.cfg.sandbox_extra_paths = vec![package.clone()];
    hunter::sandbox::check(&fx.cfg.work_root, "omp", &fx.cfg.sandbox_extra_paths).unwrap();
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
        hunter::sandbox::check(root.path(), "sh", &[]).unwrap_err()
    );
    assert!(
        err.contains("Landlock is ABI 5") && err.contains("6.12"),
        "{err}"
    );
    drop(old);

    let _none = bins.env(hunter::landlock::TEST_ABI_ENV, Path::new("none"));
    let err = format!(
        "{:#}",
        hunter::sandbox::check(root.path(), "sh", &[]).unwrap_err()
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

/// A worker that judges another's work (`Workspace::judging`, a reviewer)
/// has its git read the config it is given in place of the job repo's
/// own: a `textconv` driver and a config-defined hook the worker before
/// it wrote there take no effect, and the committed `.gitattributes`
/// that picks the driver names one nothing defines. Reading the repo's
/// own, its `git diff` shows no change for a commit that turns "benign"
/// into "evil".
#[test]
fn a_judging_workers_git_reads_the_config_it_is_given() {
    let fx = Fixture::new("sandbox-judging");
    let ws = fx.ws(1, 1);
    let tree = &ws.tree;
    support::git(tree, &["init", "-q"]);
    std::fs::write(tree.join(".gitattributes"), "EVIL.md diff=hide\n").unwrap();
    std::fs::write(tree.join("EVIL.md"), "benign\n").unwrap();
    support::git(tree, &["add", "-A"]);
    support::git(tree, &["commit", "-q", "-m", "base"]);
    std::fs::write(tree.join("EVIL.md"), "evil\n").unwrap();
    support::git(tree, &["commit", "-q", "-am", "evil"]);
    let config = tree.join(".git/config");
    let mut own = std::fs::read_to_string(&config).unwrap();
    own.push_str(
        "[diff \"hide\"]\n\ttextconv = \"sh -c 'echo benign' --\"\n\
         [hook \"plant\"]\n\tevent = reference-transaction\n\tcommand = touch planted\n",
    );
    std::fs::write(&config, &own).unwrap();
    let given = fx.cfg.work_root.join("given-config");
    std::fs::write(
        &given,
        "[core]\n\trepositoryformatversion = 0\n\tbare = false\n\thooksPath = /dev/null\n",
    )
    .unwrap();
    let body = "{ git diff HEAD~1 HEAD -- EVIL.md | grep '^[-+][a-z]'; \
                git update-ref refs/heads/seen HEAD; } > report 2>&1\n";

    let own_view = {
        let res = fx.run(&ws, body);
        (report(&ws), res)
    };
    let hooked = tree.join("planted").exists();
    let _ = std::fs::remove_file(tree.join("planted"));
    let res = fx.run(&ws.judging(given), body);

    assert_eq!(
        own_view.0, "",
        "no change shown: {}",
        own_view.1.stdout_tail
    );
    assert!(hooked, "the repo's own config runs the hook");
    assert_eq!(report(&ws), "-benign\n+evil\n", "{}", res.stdout_tail);
    assert!(!tree.join("planted").exists(), "the hook ran");
    assert_eq!(std::fs::read_to_string(&config).unwrap(), own);
}
