//! Shared test support.
//!
//! Integration tests in `tests/` are separate crates, so each one `mod
//! support;`s this file. Everything here exists because it was being
//! reinvented per file, or because a behaviour we shipped a bug in was
//! untestable without it.
//!
//! The four pieces:
//! - [`TempDir`] — scratch directory that cleans up on drop, *including*
//!   when a test panics. The hand-rolled `let _ = fs::remove_dir_all(..)`
//!   at the end of a test body leaks on every failure.
//! - [`fresh_store`] / [`fresh_pool`] — a writable database from the
//!   schema-only `dev.db` that `build.rs` generates.
//! - [`FakeBins`] — scripted `gh` / `glab` / any binary on `PATH`, with an
//!   invocation log. The forge is constructed internally by the runners
//!   (`forge::forge_for(repo.forge)`), so there is no trait seam to inject:
//!   intercepting the subprocess is how you control forge behaviour, and it
//!   has the side benefit of exercising the real argv construction.
//! - [`ScriptedBackend`] — a `Backend` whose `run()` is a closure over the
//!   worktree, so a test can simulate exactly what a worker leaves behind
//!   (a `WITHDRAW.md`, a `findings.json`, nothing at all).
#![allow(unsafe_code)] // env::set_var for PATH interception; tests only
#![allow(dead_code)] // each test crate uses a different subset
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

use hunter::backend::JobClass;
use hunter::backend::{Backend, Outlook, Verdict};
use hunter::store::Store;
use hunter::types::RunResult;
use sqlx::SqlitePool;
use sqlx::sqlite::SqliteConnectOptions;

// ---------------------------------------------------------------------------
// Scratch directories
// ---------------------------------------------------------------------------

/// A scratch directory removed on drop, panic or not.
///
/// Shown read-write to every sandboxed worker started from now on, in
/// this process or a daemon it starts ([`hunter::sandbox::TEST_BINDS_ENV`]):
/// the tests' scripted programs log and read their fixtures here. A test
/// of what a worker must NOT see makes its directories
/// [`TempDir::hidden`].
pub struct TempDir {
    path: PathBuf,
}

impl TempDir {
    pub fn new(label: &str) -> Self {
        let dir = Self::hidden(label);
        let mut shown: Vec<PathBuf> = std::env::var_os(hunter::sandbox::TEST_BINDS_ENV)
            .map_or_else(Vec::new, |v| std::env::split_paths(&v).collect());
        shown.push(dir.path.clone());
        let joined = std::env::join_paths(shown).expect("join sandbox binds");
        // SAFETY: the suite runs one test per process (nextest only, see
        // `require_process_isolation`); a test makes its directories
        // before it starts anything that reads the environment.
        unsafe { std::env::set_var(hunter::sandbox::TEST_BINDS_ENV, joined) };
        dir
    }

    /// A scratch directory no sandboxed worker sees.
    pub fn hidden(label: &str) -> Self {
        Self::hidden_in(&std::env::temp_dir(), label)
    }

    /// [`Self::hidden`] in `base`, on another filesystem, say.
    pub fn hidden_in(base: &Path, label: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let path = base.join(format!(
            "hunter-test-{label}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn join(&self, rel: impl AsRef<Path>) -> PathBuf {
        self.path.join(rel)
    }

    /// Create a subdirectory and return it.
    pub fn subdir(&self, rel: impl AsRef<Path>) -> PathBuf {
        let p = self.join(rel);
        std::fs::create_dir_all(&p).expect("create subdir");
        p
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        // A sandboxed worker's home layer holds overlay work directories
        // mode 000, which a plain `remove_dir_all` cannot enter.
        let _ = hunter::trees::remove(&self.path);
    }
}

// ---------------------------------------------------------------------------
// Databases
// ---------------------------------------------------------------------------

/// `Config::load` over `root`, with the network gate and the pre-PR
/// review off.
///
/// No test may reach the network, and the gate would probe the forge of
/// any repo a cycle picks: the fixtures' `https://github.com/acme/widget`
/// included. A test of the gate itself turns it back on.
///
/// A scripted worker answers every run a job makes, so with the review on
/// a fix test's worker would be asked to review its own fix too. A test of
/// the review turns it back on.
pub fn load_config(root: &Path) -> hunter::config::Config {
    // A root without a config file gets one naming a worker model, which
    // an anthropic config needs (`Config::load`), and nothing else: every
    // other setting is the default.
    let file = root.join("config.json");
    if !file.exists() {
        std::fs::write(&file, TEST_MODELS_CONFIG).expect("write config.json");
    }
    let mut cfg = hunter::config::Config::load(root).expect("load config");
    cfg.network_gate = false;
    cfg.review_max_rounds = 0;
    cfg
}

/// A config file naming only the worker model.
pub const TEST_MODELS_CONFIG: &str = r#"{"models": {"default": "test-model"}}"#;

/// A literal `Config` rooted at `root`, for tests that build one without
/// a config file: data, database and UI under `root`, port 0, the network
/// gate and the pre-PR review off (as in [`load_config`]). `Config` has
/// no `Default` in production; a test that needs other values overrides
/// them with struct-update syntax (`Config { x, ..test_config(root) }`).
pub fn test_config(root: &Path) -> hunter::config::Config {
    hunter::config::Config {
        root: root.to_path_buf(),
        work_root: root.join("data"),
        db_path: root.join("hunter.db"),
        serve_port: 0,
        serve_host: std::net::IpAddr::from(std::net::Ipv4Addr::LOCALHOST),
        allowed_hosts: hunter::config::HostAllowList::default(),
        ui_dir: root.join("ui"),
        omp_bin: "omp".to_owned(),
        stale_after_s: 300.0,
        cache_ttl_s: 3600.0,
        poll_s: 2.0,
        session_grace_s: 120,
        min_free_disk_bytes: 0,
        repo_cache_cap_bytes: 10 << 30,
        model_default: None,
        model_smol: None,
        model_hunt: None,
        model_fix: None,
        backend_type: "omp-scavenge".to_owned(),
        llm_provider: hunter::backends::omp_scavenge::LlmProvider::Anthropic,
        provider_hosts: None,
        network_gate: false,
        auth_gateway: hunter::config::AuthGatewayConfig::default(),
        sandbox_extra_paths: Vec::new(),
        hunt_max_wall_s: 1800,
        hunt_max_findings: 8,
        hunt_rehunt_days: 90,
        fix_max_wall_s: 2700,
        review_max_rounds: 0,
        review_curate: false,
        scan_intervals: hunter::config::ScanIntervals::default(),
        renovate_github_token: None,
        review_bots: hunter::forge::ReviewBots::default(),
    }
}

/// Path to the schema-only `dev.db` that `build.rs` regenerates from
/// `migrations/`. Never opened directly — always copied first.
fn dev_db() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("dev.db")
}

/// A writable copy of `dev.db` (schema complete, zero rows).
pub fn db_copy(dir: &TempDir, name: &str) -> PathBuf {
    let dst = dir.join(format!("{name}.db"));
    std::fs::copy(dev_db(), &dst).expect("copy dev.db — run `just dev-db` if missing");
    dst
}

/// Raw writable pool over the existing database at `db`, for fixtures
/// that seed rows, install triggers, or age timestamps the `Store` API
/// does not reach.
pub async fn open_pool(db: impl AsRef<Path>) -> SqlitePool {
    SqlitePool::connect_with(SqliteConnectOptions::new().filename(db))
        .await
        .expect("open pool")
}

/// Raw pool over a fresh database copy, for seeding fixtures.
pub async fn fresh_pool(dir: &TempDir, name: &str) -> (PathBuf, SqlitePool) {
    let path = db_copy(dir, name);
    let pool = open_pool(&path).await;
    (path, pool)
}

/// The read-write `Store` the daemon uses, over a fresh database copy.
pub async fn fresh_store(dir: &TempDir, name: &str) -> (PathBuf, Store) {
    let path = db_copy(dir, name);
    let store = Store::connect(&path).await.expect("connect store");
    (path, store)
}

/// Put finding `id` at `status` with a raw UPDATE on the database at
/// `db`, for fixtures that need any status -- `fixing` included, which
/// `Store::set_finding_status` refuses because only an owning
/// `CycleScope::claim_fix` may take that claim. The status triggers fire
/// as for any write.
pub async fn seed_status(db: &Path, id: i64, status: hunter::domain::FindingStatus) {
    let pool = open_pool(db).await;
    sqlx::query("UPDATE findings SET status = ?1 WHERE id = ?2")
        .bind(status.as_str())
        .bind(id)
        .execute(&pool)
        .await
        .expect("seed status");
    pool.close().await;
}

/// `store`'s proof of recovery, spending its startup token as "nothing
/// to reconcile" the first time: a fixture's store was made by the test,
/// so no dead process left anything in it. A test of the startup
/// reconcile takes the token itself instead
/// ([`Store::take_unreconciled`]).
pub fn recovered(store: &Store) -> hunter::recovery::Recovered {
    store.recovered().unwrap_or_else(|| {
        store
            .take_unreconciled()
            .expect("the store is mid-reconcile")
            .assume_clean()
    })
}

/// `store`'s job lane authority ([`hunter::recovery::JobAuthority`]), for
/// a test that runs cycles. A fresh one each call: the one-per-daemon rule
/// is the daemon's, not a fixture's.
pub fn jobs(store: &Store) -> hunter::recovery::JobAuthority {
    recovered(store).into_lanes().0
}

/// `store`'s admin lane authority ([`hunter::recovery::AdminAuthority`]).
pub fn admin(store: &Store) -> hunter::recovery::AdminAuthority {
    recovered(store).into_lanes().1
}

/// `store`'s PR sync pass ([`hunter::store::PrSyncPass`]), for a test that
/// syncs or records an observation. Only one is live at a time: a test
/// drops it before the next sync begins its own.
pub fn pr_sync(store: &Store) -> hunter::store::PrSyncPass {
    admin(store)
        .begin_pr_sync()
        .expect("another PR sync pass of this store is still live")
}

/// The GitHub PR at `url`, as the daemon names one
/// ([`hunter::transition::PrRef::parse`]).
pub fn pr_ref(url: &str) -> hunter::transition::PrRef {
    hunter::transition::PrRef::parse(&hunter::forge::GitHubForge, url)
        .unwrap_or_else(|| panic!("not a GitHub PR URL: {url}"))
}

/// The authority for jobs a test creates or runners it calls directly
/// ([`hunter::recovery::CycleScope`]). What the runner abandons is owed
/// to the store's ledger and settled only by a cycle, so a test asserts
/// what the runner itself left. A fixture job that stands for one a live
/// owner still runs is kept out of the ledger with
/// [`hunter::recovery::RunningJob::disown`] ([`live_job`]).
pub fn scope(store: &Store) -> hunter::recovery::CycleScope<'static> {
    jobs(store).into_test_scope()
}

/// The id of a fixture job left `running` for a live owner: created, and
/// disowned so no settle takes it.
pub fn live_job(created: hunter::recovery::CreatedJob) -> i64 {
    created.job.disown()
}

/// Wait until `n` lanes wait for repo `repo_id`'s clone
/// (`Store::clone_waiters`). Polled, not slept: the count says a lane is
/// blocked on the lock, which elapsed time alone cannot. Fails after 10 s
/// instead of hanging.
pub async fn until_waiting(store: &Store, repo_id: i64, n: usize) {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while store.clone_waiters(repo_id) < n {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{n} lane(s) never waited for repo {repo_id}'s clone"));
}

// ---------------------------------------------------------------------------
// Fake executables on PATH
// ---------------------------------------------------------------------------

/// Fail loudly if this suite is run without per-test process isolation.
///
/// `FakeBins` mutates `PATH` and the environment, which are process-global.
/// Under `cargo nextest run` each test is its own process, so that is
/// private and needs no coordination. Under plain `cargo test` the tests
/// are threads in one process and would silently race — one test's `PATH`
/// landing in another's subprocess, intermittently, usually on CI.
///
/// This crate is nextest-only precisely so that the coordination can be
/// deleted rather than maintained. Asserting on the execution mode rather
/// than merely on `NEXTEST` checks the guarantee we actually depend on.
fn require_process_isolation() {
    assert_eq!(
        std::env::var("NEXTEST_EXECUTION_MODE").ok().as_deref(),
        Some("process-per-test"),
        "these tests mutate PATH and the environment and require per-test \
         process isolation; run them with `cargo nextest run` (plain \
         `cargo test` would race silently)"
    );
}

/// Scripted executables shadowing the real ones for the duration of a test.
///
/// The original `PATH` is appended, so binaries you do *not* script
/// (notably `git`) still resolve normally.
pub struct FakeBins {
    dir: TempDir,
    log: PathBuf,
    original_path: String,
}

impl FakeBins {
    pub fn acquire(label: &str) -> Self {
        require_process_isolation();
        let dir = TempDir::new(&format!("bin-{label}"));
        let log = dir.join("invocations.log");
        std::fs::write(&log, "").expect("create invocation log");
        let original_path = std::env::var("PATH").unwrap_or_default();
        let combined = format!("{}:{original_path}", dir.path().display());
        // SAFETY: this process runs exactly one test (asserted above), so
        // nothing else here reads or writes the environment. Restored in
        // `Drop` regardless, so the assertion is not load-bearing for
        // correctness within the test itself.
        unsafe { std::env::set_var("PATH", &combined) };
        Self {
            dir,
            log,
            original_path,
        }
    }

    /// Scope an environment variable for the lifetime of the returned
    /// guard.
    ///
    /// Hangs off `FakeBins` so the process-isolation assertion in
    /// `acquire` covers environment mutation too, not just `PATH`.
    ///
    /// Needed because some seams are only reachable through the
    /// environment — a worker that ignored `--session-dir` would fall
    /// back to `$OMP_HOME`, and redirecting that at a `TempDir` has no
    /// other route than the process environment; without it such a
    /// worker writes into the real `~/.omp/agent/sessions` that a live
    /// daemon is using.
    #[allow(
        clippy::unused_self,
        reason = "the receiver is the point: taking `&FakeBins` forces the \
                  caller through `acquire`, whose process-isolation \
                  assertion is what makes mutating the process environment \
                  safe. An associated function would let a test skip it"
    )]
    pub fn env(&self, key: &'static str, value: &Path) -> EnvGuard {
        let previous = std::env::var(key).ok();
        // SAFETY: one test per process; restored on drop.
        unsafe { std::env::set_var(key, value) };
        EnvGuard { key, previous }
    }

    /// Remove an environment variable for the lifetime of the returned
    /// guard: for tests about what the daemon does when the operator did
    /// NOT export something that the test runner itself may have.
    #[allow(
        clippy::unused_self,
        reason = "same as `env`: the receiver forces the caller through \
                  `acquire` and its process-isolation assertion"
    )]
    pub fn unset_env(&self, key: &'static str) -> EnvGuard {
        let previous = std::env::var(key).ok();
        // SAFETY: one test per process; restored on drop.
        unsafe { std::env::remove_var(key) };
        EnvGuard { key, previous }
    }

    /// Drop the real `PATH`, leaving only the scripted directory.
    ///
    /// `acquire` appends the original `PATH` so unscripted binaries (git)
    /// still resolve. Use this when the point of the test is that a binary
    /// is ABSENT — otherwise a developer's real `npx`/`gh` answers instead.
    pub fn isolate(&self) {
        // SAFETY: one test per process; restored in `Drop`.
        unsafe { std::env::set_var("PATH", self.dir.path()) };
    }

    /// Install `name` as an executable running `body` (POSIX sh). The script
    /// appends its argv to the invocation log before running `body`, one
    /// line per call with tab-separated arguments. Backslashes, tabs and
    /// newlines inside an argument are escaped (`\\`, `\t`, `\n`) and
    /// [`Self::calls`] undoes that, so a multi-line `--body` is recorded
    /// as the one argument it was, not split into bogus calls.
    pub fn script(&self, name: &str, body: &str) {
        let path = self.dir.join(name);
        // `x` survives command substitution's trailing-newline strip.
        let escape = r#"e=$(printf '%sx' "$a" | sed -e ':a' -e '$!N' -e '$!ba' -e 's/\\/\\\\/g' -e 's/\t/\\t/g' -e 's/\n/\\n/g')"#;
        let contents = format!(
            "#!/bin/sh\nprintf '%s' \"{name}\" >> '{log}'\nfor a in \"$@\"; do {escape}; printf '\\t%s' \"${{e%x}}\" >> '{log}'; done\nprintf '\\n' >> '{log}'\n{body}\n",
            name = name,
            log = self.log.display(),
        );
        std::fs::write(&path, contents).expect("write fake binary");
        set_executable(&path);
    }

    /// Succeed, printing `stdout`.
    pub fn ok(&self, name: &str, stdout: &str) {
        self.script(
            name,
            &format!("cat <<'__FAKE_EOF__'\n{stdout}\n__FAKE_EOF__\nexit 0"),
        );
    }

    /// Fail with `code`, printing `stderr` on fd 2.
    pub fn fail(&self, name: &str, code: i32, stderr: &str) {
        self.script(
            name,
            &format!("cat >&2 <<'__FAKE_EOF__'\n{stderr}\n__FAKE_EOF__\nexit {code}"),
        );
    }

    /// Succeed for every invocation except the one whose leading arguments
    /// are `action`, which fails.
    ///
    /// Matches on the subcommand, not "any argument contains", because
    /// `gh pr view --json title,body,comments,...` contains the word
    /// "comment" in its field list and a substring match fails the wrong
    /// call.
    pub fn ok_unless_action(&self, name: &str, action: &str, stdout: &str) {
        let words: Vec<&str> = action.split_whitespace().collect();
        let n = words.len();
        let joined = words.join(" ");
        self.script(
            name,
            &format!(
                "got=\"\"\nfor a in \"$@\"; do case \"$a\" in -*) break;; esac; got=\"${{got:+$got }}$a\"; n=$(echo \"$got\" | wc -w); [ \"$n\" -ge {n} ] && break; done\nif [ \"$got\" = \"{joined}\" ]; then echo \"fake {name}: refusing {joined}\" >&2; exit 1; fi\ncat <<'__FAKE_EOF__'\n{stdout}\n__FAKE_EOF__\nexit 0"
            ),
        );
    }

    /// Every recorded invocation, as argv vectors (`[name, arg, arg, ...]`).
    pub fn calls(&self) -> Vec<Vec<String>> {
        std::fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .filter(|l| !l.is_empty())
            .map(|l| l.split('\t').map(unescape_arg).collect())
            .collect()
    }

    /// Invocations of `name` only.
    pub fn calls_to(&self, name: &str) -> Vec<Vec<String>> {
        self.calls()
            .into_iter()
            .filter(|c| c.first().is_some_and(|n| n == name))
            .collect()
    }

    /// Whether any invocation of `name` contained `arg`.
    pub fn called_with(&self, name: &str, arg: &str) -> bool {
        self.calls_to(name)
            .iter()
            .any(|c| c.iter().any(|a| a == arg))
    }

    /// Install `omp` running `body`, except as the daemon's auth broker
    /// and gateway (`omp auth-broker serve`, `omp auth-gateway serve`),
    /// which stay up as children do until the daemon stops them. Pair with
    /// [`healthy_auth`], which answers their ports.
    pub fn omp(&self, body: &str) {
        self.script(
            "omp",
            &format!("case \"$1\" in auth-broker|auth-gateway) exec sleep 600 ;; esac\n{body}"),
        );
    }
}

/// Undo the fake binaries' argument escaping (see [`FakeBins::script`]).
fn unescape_arg(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some(other) => out.push(other),
            None => out.push('\\'),
        }
    }
    out
}

impl Drop for FakeBins {
    fn drop(&mut self) {
        // SAFETY: one test per process.
        unsafe { std::env::set_var("PATH", &self.original_path) };
    }
}

#[cfg(unix)]
fn set_executable(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let mut perms = std::fs::metadata(path)
        .expect("stat fake binary")
        .permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(path, perms).expect("chmod fake binary");
}

#[cfg(not(unix))]
fn set_executable(_path: &Path) {}

// ---------------------------------------------------------------------------
// What parent-death signal a fake program was started with
// ---------------------------------------------------------------------------

/// A `sh` body for a fake program that reports the parent-death signal
/// it was started with (`PR_GET_PDEATHSIG`; `/proc` does not show it):
/// the number, 0 for none, written to `<dir>/<its pid>`. Then it exits
/// 0, or with `stays_up` sleeps until it is ended.
///
/// python3 `exec`ed by the script, so it is the very process the spawn
/// set up (a fork clears the setting): a re-executed test binary would
/// read it on libtest's test thread, where it is never set, and
/// `prctl` reports the calling thread's.
pub fn parent_death_signal_reporter(dir: &Path, stays_up: bool) -> String {
    let then = if stays_up { "time.sleep(600)" } else { "pass" };
    format!(
        "exec python3 -c '\nimport ctypes, os, time\nsig = ctypes.c_int()\n\
         assert ctypes.CDLL(None).prctl(2, ctypes.byref(sig)) == 0\n\
         out = os.path.join(\"{dir}\", str(os.getpid()))\n\
         open(out + \".new\", \"w\").write(str(sig.value))\n\
         os.replace(out + \".new\", out)\n{then}\n'",
        dir = dir.display(),
    )
}

/// What each [`parent_death_signal_reporter`] that has run so far wrote
/// to `dir`, by pid.
pub fn parent_death_signals(dir: &Path) -> std::collections::BTreeMap<u32, String> {
    std::fs::read_dir(dir).map_or_else(
        |_| std::collections::BTreeMap::new(),
        |entries| {
            entries
                .flatten()
                .filter_map(|e| {
                    let pid = e.file_name().to_str()?.parse().ok()?;
                    Some((pid, std::fs::read_to_string(e.path()).ok()?))
                })
                .collect()
        },
    )
}

// ---------------------------------------------------------------------------
// A healthy auth broker and gateway
// ---------------------------------------------------------------------------

/// Serve loopback HTTP on a free port, answering each request with the
/// status `answer(path, bearer)` gives. Runs until the test process ends.
pub fn serve(answer: impl Fn(&str, Option<&str>) -> u16 + Send + 'static) -> u16 {
    use std::io::{BufRead, BufReader, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request = String::new();
            let _ = reader.read_line(&mut request);
            let path = request.split_whitespace().nth(1).unwrap_or("").to_owned();
            let mut bearer = None;
            loop {
                let mut header = String::new();
                if reader.read_line(&mut header).unwrap_or(0) == 0 || header.trim().is_empty() {
                    break;
                }
                if let Some((name, value)) = header.split_once(':')
                    && name.eq_ignore_ascii_case("authorization")
                {
                    bearer = value.trim().strip_prefix("Bearer ").map(str::to_owned);
                }
            }
            let status = answer(&path, bearer.as_deref());
            let _ = write!(
                stream,
                "HTTP/1.1 {status} X\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
        }
    });
    port
}

/// `token`'s SHA-256 as the gateway's clients file lists it.
pub fn sha_hex(token: &str) -> String {
    use sha2::{Digest, Sha256};
    use std::fmt::Write as _;
    Sha256::digest(token.as_bytes())
        .iter()
        .fold(String::new(), |mut s, b| {
            let _ = write!(s, "{b:02x}");
            s
        })
}

/// Every `tokenSha256` the clients file at `path` lists; none while it
/// does not exist.
pub fn listed(path: &Path) -> Vec<String> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let clients: serde_json::Map<String, serde_json::Value> = serde_json::from_str(&text).unwrap();
    clients
        .values()
        .map(|c| c["tokenSha256"].as_str().unwrap().to_owned())
        .collect()
}

/// An auth broker that is up: its health check answers.
pub fn fake_broker() -> u16 {
    serve(|path, _| if path == "/v1/healthz" { 200 } else { 404 })
}

/// An auth gateway that is up and admits the tokens the clients file at
/// `clients` lists, as the real one does once it has read the file.
pub fn fake_gateway(clients: PathBuf) -> u16 {
    serve(move |path, bearer| match path {
        "/healthz" => 200,
        "/v1/models" => match bearer {
            Some(token) if listed(&clients).contains(&sha_hex(token)) => 200,
            _ => 401,
        },
        _ => 404,
    })
}

/// A healthy auth broker and gateway for a daemon under test
/// (`run_daemon`): the daemon's own children run (the fake `omp` from
/// [`FakeBins::omp`] stays up as `auth-broker serve` and `auth-gateway
/// serve`), and their ports are answered by [`fake_broker`] and
/// [`fake_gateway`] on free ports, which `cfg` is pointed at. Without it
/// the daemon holds every job, as it should for a gateway that is down.
pub fn healthy_auth(cfg: &mut hunter::config::Config) {
    let clients =
        hunter::backends::omp_scavenge::gateway::AuthGateway::clients_file(&cfg.work_root);
    cfg.auth_gateway.broker_port = fake_broker();
    cfg.auth_gateway.gateway_port = fake_gateway(clients);
}

// ---------------------------------------------------------------------------
// A backend that simulates a worker
// ---------------------------------------------------------------------------

type RunFn = Box<dyn Fn(&Run) -> RunResult + Send + Sync>;
type DecideHook = Box<dyn Fn() -> std::pin::Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

/// What one `run()` of a [`ScriptedBackend`] was handed.
#[derive(Debug, Clone)]
pub struct Run {
    pub tree: PathBuf,
    /// The session directory the run was handed (`Workspace::session`).
    pub session: PathBuf,
    pub prompt: String,
    /// The token bound the run was handed.
    pub cap_tokens: Option<i64>,
    /// The wall-clock bound the run was handed, in seconds.
    pub max_wall_s: i64,
    pub resume_from: Option<PathBuf>,
}

/// A `Backend` whose `run()` is a closure over the chain's worktree
/// (`Workspace::tree`) it is handed.
///
/// Use it to stage exactly what a worker would leave behind. `decide()`
/// always grants, so a test never has to satisfy the budget gate. The
/// headroom it grants is `None` — no token bound — unless
/// [`ScriptedBackend::granting`] says otherwise, or a window too small for
/// large reservations ([`ScriptedBackend::denying_above`]). It reports no
/// worker hosts unless [`ScriptedBackend::needing`] names some, and it
/// answers the reachability probe itself, without a socket: every host is
/// reachable unless [`ScriptedBackend::offline`] marks it down. Every run is
/// recorded ([`ScriptedBackend::runs`]), so a test can assert on the prompt
/// and the transcript a worker was given.
pub struct ScriptedBackend {
    run: RunFn,
    cap_tokens: Option<i64>,
    deny_above: Option<i64>,
    /// `run` returns `Err` instead of a result: the harness itself failed
    /// (a panicked blocking task), not the worker.
    fails: bool,
    hosts: Vec<String>,
    /// The hosts the reachability probe reports unreachable.
    offline: Vec<String>,
    /// The hosts it reports unreachable once a runner asked for its
    /// budget ([`ScriptedBackend::offline_once_dispatched`]).
    offline_dispatched: Vec<String>,
    /// Whether a runner asked for its budget yet.
    dispatched: std::sync::atomic::AtomicBool,
    /// Every list of hosts the reachability probe was asked about.
    probes: Mutex<Vec<Vec<String>>>,
    runs: Mutex<Vec<Run>>,
    /// Awaited at the start of every `decide()`: whatever a test needs to
    /// happen while a runner stands at its budget gate.
    on_decide: Option<DecideHook>,
    /// The `usage_delta` every run reports ([`ScriptedBackend::using`]).
    usage_delta: Option<f64>,
    /// Why workers get no credentials (`Backend::auth_unavailable`),
    /// [`ScriptedBackend::auth_down`].
    auth_down: Option<String>,
    /// Run the scripted `omp` on `PATH` in the real worker sandbox under
    /// this config ([`ScriptedBackend::in_sandbox`]) before the closure.
    sandbox: Option<hunter::config::Config>,
}

impl ScriptedBackend {
    /// Run the given closure against the worktree.
    pub fn new(run: impl Fn(&Path) -> RunResult + Send + Sync + 'static) -> Self {
        Self::staged(move |tree, _| run(tree))
    }

    /// Run the given closure against the worktree and the transcript the
    /// run was asked to continue, if any.
    pub fn staged(run: impl Fn(&Path, Option<&Path>) -> RunResult + Send + Sync + 'static) -> Self {
        Self::seeing(move |r| run(&r.tree, r.resume_from.as_deref()))
    }

    /// Run the given closure against everything the run was handed: its
    /// tree, session directory, prompt, cap and transcript to continue.
    pub fn seeing(run: impl Fn(&Run) -> RunResult + Send + Sync + 'static) -> Self {
        Self {
            run: Box::new(run),
            cap_tokens: None,
            deny_above: None,
            fails: false,
            hosts: Vec::new(),
            offline: Vec::new(),
            offline_dispatched: Vec::new(),
            dispatched: std::sync::atomic::AtomicBool::new(false),
            probes: Mutex::new(Vec::new()),
            runs: Mutex::new(Vec::new()),
            on_decide: None,
            usage_delta: None,
            auth_down: None,
            sandbox: None,
        }
    }

    /// Deny every reservation above `tokens`: a window with room for some
    /// jobs and not others.
    #[must_use]
    pub fn denying_above(mut self, tokens: i64) -> Self {
        self.deny_above = Some(tokens);
        self
    }

    /// First run the scripted `omp` (on `PATH`, [`FakeBins::omp`]) as the
    /// worker, in the real sandbox under `cfg` (`harness::run_worker`), so
    /// what it writes reaches the daemon only as the sandbox lets it; then
    /// the closure, whose result is the run's when the worker exited 0
    /// (the scripted worker writes no ledger: metering is not under test
    /// here). Otherwise the worker's own result.
    #[must_use]
    pub fn in_sandbox(mut self, cfg: hunter::config::Config) -> Self {
        self.sandbox = Some(cfg);
        self
    }

    /// Answer the credentials check with `why`
    /// (`Backend::auth_unavailable`): the auth gateway is down.
    #[must_use]
    pub fn auth_down(mut self, why: &str) -> Self {
        self.auth_down = Some(why.to_owned());
        self
    }

    /// Report `delta` of the window used by every run (`usage_delta`).
    #[must_use]
    pub fn using(mut self, delta: f64) -> Self {
        self.usage_delta = Some(delta);
        self
    }

    /// Grant `cap_tokens` as the backend's headroom for every verdict.
    #[must_use]
    pub fn granting(mut self, cap_tokens: Option<i64>) -> Self {
        self.cap_tokens = cap_tokens;
        self
    }

    /// Report `hosts` as the hosts a worker needs (`Backend::worker_hosts`).
    #[must_use]
    pub fn needing(mut self, hosts: &[&str]) -> Self {
        self.hosts = hosts.iter().map(|&h| h.to_owned()).collect();
        self
    }

    /// Answer the reachability probe with `hosts` down
    /// (`Backend::first_unreachable`): the machine is offline for them.
    #[must_use]
    pub fn offline(mut self, hosts: &[&str]) -> Self {
        self.offline = hosts.iter().map(|&h| h.to_owned()).collect();
        self
    }

    /// Answer the reachability probe with `hosts` up until a runner asks
    /// for its budget (`Backend::decide`), and down from then on: the
    /// network gate before dispatch passes, and the machine goes offline
    /// while the runner works.
    #[must_use]
    pub fn offline_once_dispatched(mut self, hosts: &[&str]) -> Self {
        self.offline_dispatched = hosts.iter().map(|&h| h.to_owned()).collect();
        self
    }

    /// Await `hook` at the start of every `decide()`, before the verdict:
    /// what runs beside a runner standing at its budget gate -- between
    /// an engage's outcome being recorded and the harvest it continues
    /// into being created, for one.
    #[must_use]
    pub fn on_decide<F, Fut>(mut self, hook: F) -> Self
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        self.on_decide = Some(Box::new(move || Box::pin(hook())));
        self
    }

    /// A worker that writes `contents` to `name` in the worktree and exits 0.
    pub fn writing(name: &'static str, contents: &'static str) -> Self {
        Self::new(move |cwd| {
            std::fs::write(cwd.join(name), contents).expect("stage worker output");
            done()
        })
    }

    /// A worker that does nothing and exits 0.
    pub fn noop() -> Self {
        Self::new(|_| done())
    }

    /// A backend whose `run` fails outright: no worker, no transcript.
    pub fn failing() -> Self {
        Self {
            fails: true,
            ..Self::noop()
        }
    }

    /// Every run so far, oldest first.
    pub fn runs(&self) -> Vec<Run> {
        self.runs.lock().unwrap().clone()
    }

    /// Every list of hosts probed so far (`Backend::first_unreachable`),
    /// oldest first.
    pub fn probes(&self) -> Vec<Vec<String>> {
        self.probes.lock().unwrap().clone()
    }
}

/// A successful, cheap `RunResult`.
pub fn done() -> RunResult {
    RunResult {
        exit_code: Some(0),
        killed_reason: None,
        tokens_new: 1_000,
        tokens_worked: 1_000,
        calls: 1,
        session_file: None,
        duration_s: 0.1,
        stdout_tail: String::new(),
        usage_delta: None,
    }
}

/// A worker in `tree` that finished, leaving a one-record transcript in its
/// workspace's `session/`: an attempt that can be continued.
pub fn done_with_transcript(tree: &Path) -> RunResult {
    let session = tree.parent().unwrap().join("session/session.jsonl");
    std::fs::write(
        &session,
        "{\"message\":{\"role\":\"assistant\",\"usage\":{\"input\":1000,\"output\":100,\"cacheWrite\":0}}}\n",
    )
    .unwrap();
    RunResult {
        session_file: Some(session.to_string_lossy().into_owned()),
        ..done()
    }
}

#[async_trait::async_trait]
impl Backend for ScriptedBackend {
    async fn decide(&self, anticipated_tokens: i64) -> anyhow::Result<Outlook> {
        if let Some(hook) = &self.on_decide {
            hook().await;
        }
        self.dispatched
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let verdict = if self
            .deny_above
            .is_some_and(|limit| anticipated_tokens > limit)
        {
            Verdict::Denied {
                reason: format!("test: {anticipated_tokens} tok does not fit"),
                retry_at: None,
            }
        } else {
            Verdict::Granted {
                cap_tokens: self.cap_tokens,
                reason: "test: always granted".to_owned(),
            }
        };
        Ok(Outlook {
            normal: verdict.clone(),
            prioritized: verdict,
        })
    }

    async fn keep_fresh(&self) -> anyhow::Result<bool> {
        Ok(false)
    }

    async fn status_html(&self) -> anyhow::Result<String> {
        Ok(String::new())
    }

    fn worker_hosts(&self) -> Vec<String> {
        self.hosts.clone()
    }

    /// No socket: the first of `hosts` marked [`ScriptedBackend::offline`],
    /// or [`ScriptedBackend::offline_once_dispatched`] once a runner asked
    /// for its budget.
    async fn first_unreachable(&self, hosts: &[String]) -> Option<String> {
        self.probes.lock().unwrap().push(hosts.to_vec());
        let dispatched = self.dispatched.load(std::sync::atomic::Ordering::SeqCst);
        hosts
            .iter()
            .find(|h| self.offline.contains(h) || dispatched && self.offline_dispatched.contains(h))
            .cloned()
    }

    async fn auth_unavailable(&self) -> Option<String> {
        self.auth_down.clone()
    }

    async fn run(
        &self,
        ws: &hunter::workspace::Workspace,
        prompt: &str,
        cap_tokens: Option<i64>,
        max_wall_s: i64,
        _job_class: JobClass,
        resume_from: Option<&Path>,
    ) -> anyhow::Result<RunResult> {
        let run = Run {
            tree: ws.tree.clone(),
            session: ws.session.clone(),
            prompt: prompt.to_owned(),
            cap_tokens,
            max_wall_s,
            resume_from: resume_from.map(Path::to_path_buf),
        };
        self.runs.lock().unwrap().push(run.clone());
        if self.fails {
            // With a cause under it, so a test can see whether the whole
            // chain reaches the operator or only the outermost message.
            return Err(anyhow::anyhow!("test: the blocking task panicked")
                .context("test: the backend failed before the worker ran"));
        }
        if let Some(cfg) = &self.sandbox {
            let worker = hunter::backends::omp_scavenge::harness::run_worker(
                cfg,
                ws,
                prompt,
                cap_tokens,
                max_wall_s,
                None,
                resume_from,
                None,
                &hunter::child::Leash::default(),
            );
            if worker.exit_code != Some(0) {
                return Ok(worker);
            }
        }
        let mut result = (self.run)(&run);
        if self.usage_delta.is_some() {
            result.usage_delta = self.usage_delta;
        }
        Ok(result)
    }
}

// ---------------------------------------------------------------------------
// Git fixtures
// ---------------------------------------------------------------------------

/// A working repo with a bare `origin` it can fetch from, plus one feature
/// branch published on that origin.
///
/// The runners all start with `git fetch origin <head_ref>` followed by
/// `git worktree add`, so a bare origin is the minimum that lets them run
/// at all. Uses `-c` overrides rather than touching global git config.
pub struct GitRepo {
    pub origin: PathBuf,
    pub work: PathBuf,
    pub default_branch: String,
}

impl GitRepo {
    /// Build `origin` (bare) and `work` (a clone) under `dir`, with an
    /// initial commit on `main` and `branch` pushed to origin.
    pub fn with_branch(dir: &TempDir, branch: &str) -> Self {
        let origin = dir.join("origin.git");
        let work = dir.join("work");
        git(
            dir.path(),
            &[
                "init",
                "--bare",
                "-b",
                "main",
                origin.to_string_lossy().as_ref(),
            ],
        );
        git(
            dir.path(),
            &[
                "clone",
                origin.to_string_lossy().as_ref(),
                work.to_string_lossy().as_ref(),
            ],
        );
        std::fs::write(work.join("README.md"), "seed\n").expect("seed file");
        git(&work, &["add", "-A"]);
        git(&work, &["commit", "-m", "seed"]);
        git(&work, &["push", "origin", "main"]);
        git(&work, &["checkout", "-b", branch]);
        std::fs::write(work.join("CHANGE.md"), "change\n").expect("branch file");
        git(&work, &["add", "-A"]);
        git(&work, &["commit", "-m", "change"]);
        git(&work, &["push", "origin", branch]);
        git(&work, &["checkout", "main"]);
        Self {
            origin,
            work,
            default_branch: "main".to_owned(),
        }
    }
}

/// Run git in `cwd` with identity and hook config forced, so the fixture
/// does not depend on (or disturb) the developer's global git setup.
pub fn git(cwd: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .args([
            "-c",
            "user.email=test@hunter.invalid",
            "-c",
            "user.name=hunter test",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "init.defaultBranch=main",
            "-c",
            "core.hooksPath=/dev/null",
        ])
        .args(args)
        .current_dir(cwd)
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {args:?} failed in {}: {}{}",
        cwd.display(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// Restores (or removes) an environment variable when dropped.
pub struct EnvGuard {
    key: &'static str,
    previous: Option<String>,
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        // SAFETY: one test per process.
        match &self.previous {
            Some(v) => unsafe { std::env::set_var(self.key, v) },
            None => unsafe { std::env::remove_var(self.key) },
        }
    }
}

// ---------------------------------------------------------------------------
// Domain fixtures
// ---------------------------------------------------------------------------

/// A `Repo` with every field populated, for tests that need one but do
/// not care what is in it. `Repo` has no `Default` in production and
/// should not grow one just for tests.
pub fn sample_repo() -> hunter::types::Repo {
    hunter::types::Repo {
        id: 1,
        name: "widget".to_owned(),
        url: "https://github.com/acme/widget".to_owned(),
        path: "/tmp/widget".to_owned(),
        forge: hunter::domain::ForgeName::Github,
        default_branch: "main".to_owned(),
        last_hunt_sha: Some("abc1234".to_owned()),
        last_hunt_at: Some(1),
        enabled: 1,
        added_at: 0,
        last_full_hunt_at: None,
        last_test_gap_at: None,
        last_dep_update_at: None,
        last_refactor_at: None,
        last_modernization_at: None,
        last_standards_at: None,
        last_simplification_at: None,
        full_hunt_requested_at: None,
        full_hunt_request_attempted: None,
    }
}

/// A `Finding` of the given type with every optional field populated.
///
/// Populated rather than `None`-filled on purpose: a prompt builder that
/// reads a field only when it is `Some` would otherwise never exercise
/// that path, and the slot it fills would go unrendered.
pub fn sample_finding(kind: hunter::domain::FindingType) -> hunter::types::Finding {
    hunter::types::Finding {
        id: 42,
        kind,
        repo_id: 1,
        fingerprint: "fp-sample".to_owned(),
        file: Some("src/lib.rs".to_owned()),
        symbol: Some("do_thing".to_owned()),
        line: Some(17),
        severity: hunter::domain::Severity::Medium,
        confidence: 0.8,
        summary: "a summary".to_owned(),
        detail: Some("a detail".to_owned()),
        status: hunter::domain::FindingStatus::New,
        pr_url: Some("https://github.com/acme/widget/pull/7".to_owned()),
        created_at: 0,
        updated_at: 0,
        bug_class: Some(hunter::domain::BugClass::Logic),
        evidence_plan: Some("a plan".to_owned()),
        introduced_by: Some("deadbeef".to_owned()),
        rung_achieved: Some(2),
        verdict_reason: Some("a reason".to_owned()),
        budget_override: None,
        ecosystem: Some("npm".to_owned()),
        package: Some("left-pad".to_owned()),
        current_version: Some("1.2.0".to_owned()),
        latest_version: Some("1.3.0".to_owned()),
        update_type: Some("minor".to_owned()),
        security_advisory: Some("CVE-0000-0000".to_owned()),
        missing_tests: Some("[\"case a\"]".to_owned()),
        test_file: Some("tests/lib_test.rs".to_owned()),
        smell_type: Some("duplication".to_owned()),
        suggested_refactor: Some("extract a helper".to_owned()),
        modernization_class: Some("deprecated-api".to_owned()),
        current_approach: Some("the old way".to_owned()),
        proposed_approach: Some("the new way".to_owned()),
        standard_section: Some("Type safety / Domain types over primitives".to_owned()),
    }
}

// ---------------------------------------------------------------------------
// Logged-in requests
// ---------------------------------------------------------------------------

/// A `Cookie` header value carrying a live session for the test account
/// `tester`, created on first use. Every `/api` route but `/api/login`
/// needs one.
///
/// The account's password hash is a placeholder: nothing here logs in
/// through `/api/login`, and hashing for real would cost each test an
/// argon2 run.
pub async fn auth_cookie(store: &Store) -> String {
    let user = if let Some((user, _)) = store.login_candidate("tester").await.unwrap() {
        user
    } else {
        let id = store.create_user("tester", "unused").await.unwrap();
        hunter::auth::CurrentUser {
            id,
            username: "tester".to_owned(),
        }
    };
    let token = hunter::auth::new_session_token().unwrap();
    store
        .create_session(
            &user,
            &hunter::auth::token_hash(&token),
            hunter::util::now_ms() + hunter::auth::SESSION_TTL_MS,
        )
        .await
        .unwrap();
    format!("{}={token}", hunter::auth::SESSION_COOKIE)
}

/// Session token [`seed_session`] stores; [`TEST_COOKIE`] carries it.
const TEST_TOKEN: &str = "test-session";

/// `Cookie` header value for the session [`seed_session`] creates, for
/// tests whose `Store` is read-only and so cannot use [`auth_cookie`].
pub const TEST_COOKIE: &str = "hunter_session=test-session";

/// Insert the `tester` account and the session [`TEST_COOKIE`] names,
/// through a writable pool on a database a test later opens read-only.
pub async fn seed_session(pool: &SqlitePool) {
    sqlx::query(
        "INSERT INTO users (id, username, password_hash, created_at) \
         VALUES (1000, 'tester', 'unused', 0)",
    )
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO sessions (token_hash, user_id, created_at, expires_at) \
         VALUES (?1, 1000, 0, ?2)",
    )
    .bind(hunter::auth::token_hash(TEST_TOKEN))
    .bind(i64::MAX)
    .execute(pool)
    .await
    .unwrap();
}

/// Make job `job` the checkpoint of finding `fid`'s `kind` work item, as a
/// finding job that ended paused does (`Store::complete_job`). For tests
/// that seed suspended job rows by hand: a finding's work continues from
/// this pointer, not from whichever row reads `suspended`.
pub async fn point_checkpoint(pool: &SqlitePool, fid: i64, kind: &str, job: i64) {
    sqlx::query(
        "INSERT INTO finding_work (finding_id, kind, checkpoint_job_id) VALUES (?1, ?2, ?3) \
         ON CONFLICT (finding_id, kind) DO UPDATE SET checkpoint_job_id = excluded.checkpoint_job_id",
    )
    .bind(fid)
    .bind(kind)
    .bind(job)
    .execute(pool)
    .await
    .unwrap();
}

/// Make job `job` the checkpoint of repo `repo`'s `kind` work item, as a
/// repo-level job that ended paused does (`Store::complete_job`); `None`
/// drops it. For tests that seed suspended hunt or scan rows by hand.
pub async fn point_repo_checkpoint(pool: &SqlitePool, repo: i64, kind: &str, job: Option<i64>) {
    sqlx::query(
        "INSERT INTO repo_work (repo_id, kind, checkpoint_job_id) VALUES (?1, ?2, ?3) \
         ON CONFLICT (repo_id, kind) DO UPDATE SET checkpoint_job_id = excluded.checkpoint_job_id",
    )
    .bind(repo)
    .bind(kind)
    .bind(job)
    .execute(pool)
    .await
    .unwrap();
}

/// The operator account `tester`, created on first use: who releases a
/// hold in a test.
pub async fn operator(store: &Store) -> hunter::auth::CurrentUser {
    if let Some((user, _)) = store.login_candidate("tester").await.unwrap() {
        return user;
    }
    let id = store.create_user("tester", "unused").await.unwrap();
    hunter::auth::CurrentUser {
        id,
        username: "tester".to_owned(),
    }
}

/// The active hold on finding `fid`'s `kind` work, if any.
pub async fn hold_of(
    store: &Store,
    fid: i64,
    kind: hunter::domain::FindingJobKind,
) -> Option<hunter::store::WorkHold> {
    store
        .active_holds()
        .await
        .unwrap()
        .into_iter()
        .find(|h| h.finding_id == fid && h.kind == kind)
}

/// Release finding `fid`'s `kind` hold with `action`, as `tester`.
pub async fn release(
    store: &Store,
    fid: i64,
    kind: hunter::domain::FindingJobKind,
    action: hunter::domain::ReleaseAction,
) {
    let by = operator(store).await;
    store
        .release_hold(
            fid,
            kind,
            &hunter::store::HoldRelease {
                action,
                reason: None,
                classification: None,
                by: &by,
            },
        )
        .await
        .unwrap();
}

/// The forge a test repo is on, as the reachability probe sees it: a name,
/// never a host the test reaches (`ScriptedBackend::offline` marks it down).
pub const FORGE_HOST: &str = "forge.example";

/// The provider a test backend's worker talks to (`ScriptedBackend::needing`).
pub const PROVIDER_HOST: &str = "provider.example";

// ---------------------------------------------------------------------------
// Processes
// ---------------------------------------------------------------------------

/// How many live processes work in `dir` (their working directory is in
/// it): a test's children and whatever they left, found without knowing
/// their pids. A zombie has no working directory left and does not count.
pub fn processes_in(dir: &Path) -> usize {
    let dir = dir.canonicalize().expect("canonicalize the directory");
    std::fs::read_dir("/proc")
        .expect("list /proc")
        .flatten()
        .filter(|p| std::fs::read_link(p.path().join("cwd")).is_ok_and(|cwd| cwd.starts_with(&dir)))
        .count()
}

/// Poll `done` every 20 ms until it holds or `within` has passed; whether
/// it held.
pub fn eventually(within: std::time::Duration, mut done: impl FnMut() -> bool) -> bool {
    let deadline = std::time::Instant::now() + within;
    loop {
        if done() {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// Move this test's process into a cgroup of its own, below the one it
/// runs in, and return that cgroup. For a test that runs the daemon:
/// `hunter::child::start` claims the cgroup its process runs in, and
/// refuses one where another process's children run, as they do in the
/// cgroup nextest's processes share.
pub fn private_cgroup(label: &str) -> PathBuf {
    require_process_isolation();
    let own = hunter::child::own_cgroup().expect("a cgroup v2 hierarchy");
    let dir = own.join(format!("test-{label}-{}", std::process::id()));
    std::fs::create_dir(&dir).expect("make a cgroup: run the tests in a delegated one");
    std::fs::write(dir.join("cgroup.procs"), "0").expect("move into the test's cgroup");
    dir
}

/// The real git on the `PATH`, as the file it resolves to, for a fake
/// one that records and runs it: a path a git jail shows (the system's),
/// not a link elsewhere to it (`scripts/without-omp.sh` links every entry
/// of `/usr/bin` from under `/tmp`, which no jail shows).
pub fn real_git() -> String {
    let found = std::process::Command::new("sh")
        .args(["-c", "command -v git"])
        .output()
        .unwrap();
    let found = String::from_utf8(found.stdout).unwrap();
    std::fs::canonicalize(found.trim())
        .unwrap()
        .to_string_lossy()
        .into_owned()
}

/// The real bwrap on the `PATH`, for a stand-in that fails some of the
/// jail's commands and runs everything else with it.
pub fn real_bwrap() -> String {
    let found = std::process::Command::new("sh")
        .args(["-c", "command -v bwrap"])
        .output()
        .unwrap();
    String::from_utf8(found.stdout).unwrap().trim().to_owned()
}

/// A bwrap stand-in for `bins` that fails, as bwrap itself does when it
/// cannot start (exit 1, saying so), the `n`th jailed `symbolic-ref` for
/// each `n` in `failing` (counted in `counter`), and runs every other
/// command with the real bwrap (`real`, found before the stand-in was on
/// the `PATH`).
pub fn bwrap_failing_branch_reads(bins: &FakeBins, real: &str, counter: &Path, failing: &[u32]) {
    let failing: Vec<String> = failing.iter().map(u32::to_string).collect();
    bins.script(
        "bwrap",
        &format!(
            "case \" $* \" in *\" symbolic-ref \"*) n=$(cat '{c}' 2>/dev/null || echo 0); \
             n=$((n + 1)); echo $n > '{c}'; case \" {f} \" in *\" $n \"*) echo 'bwrap: \
             Creating new namespace failed: Resource temporarily unavailable' >&2; exit 1;; \
             esac;; esac\nexec '{real}' \"$@\"",
            c = counter.display(),
            f = failing.join(" "),
        ),
    );
}

/// Make the default branch `branch` of `clone`'s origin use Git LFS: a
/// `.gitattributes` assigning `filter=lfs`, committed in a throwaway tree
/// of the clone, pushed through the clone's own remote (its URL rewrites
/// included), and fetched back.
pub fn push_lfs_to_origin(clone: &Path, branch: &str) {
    let author = clone.with_extension("lfs-author");
    let a = author.to_string_lossy().into_owned();
    git(
        clone,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            &a,
            &format!("origin/{branch}"),
        ],
    );
    std::fs::write(
        author.join(".gitattributes"),
        "*.psd filter=lfs diff=lfs merge=lfs -text\n",
    )
    .expect("write .gitattributes");
    git(&author, &["add", ".gitattributes"]);
    git(
        &author,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.invalid",
            "commit",
            "-q",
            "-m",
            "lfs",
        ],
    );
    git(
        &author,
        &["push", "-q", "origin", &format!("HEAD:refs/heads/{branch}")],
    );
    git(clone, &["worktree", "remove", "--force", &a]);
    git(clone, &["fetch", "-q", "origin"]);
}

/// The clone of the repo `finding_id` belongs to, as its row names it.
pub async fn clone_of_finding(store: &hunter::store::Store, finding_id: i64) -> PathBuf {
    let finding = store.get_finding(finding_id).await.unwrap().unwrap();
    let repo = store
        .get_repo_by_id(finding.repo_id)
        .await
        .unwrap()
        .unwrap();
    PathBuf::from(repo.path)
}

/// Make `clone`, cloned from a local origin, hunter's own clone of the repo
/// at `url`, a forge no test reaches: its configured origin is `url`, as
/// `git clone -- <url>` records it and the daemon checks before any job
/// works in it, while git itself goes on using the local one. `git config
/// --get` answers with the last of several `remote.origin.url`, and a fetch
/// uses the first; a rewrite of `url` (`insteadOf`) would send a push to
/// `url` there too, which a test routes, or lets fail, on its own.
/// Run again after the repo's URL changed.
pub fn record_origin(clone: &Path, url: &str) {
    let local = local_origin(clone);
    git(
        clone,
        &["config", "--replace-all", "remote.origin.url", &local],
    );
    git(clone, &["config", "--add", "remote.origin.url", url]);
    git(clone, &["config", "remote.origin.pushurl", &local]);
}

/// The origin git fetches `clone` from ([`record_origin`]).
pub fn local_origin(clone: &Path) -> String {
    git(clone, &["config", "--get-all", "remote.origin.url"])
        .lines()
        .next()
        .expect("a clone has an origin")
        .to_owned()
}

/// Point repo `repo_id`'s row, in the database at `db`, at a checkout
/// elsewhere, as an older database might name the operator's own: a copy
/// of `clone` beside its `repos/` directory, whose git state (`HEAD`,
/// `config`, `FETCH_HEAD`, `packed-refs`, every ref, the worktree
/// registry) is kept beside it for [`assert_elsewhere_untouched`]. hunter
/// works in its own clone and never looks there. Returns the copy.
pub async fn point_row_elsewhere(db: &Path, repo_id: i64, clone: &Path) -> PathBuf {
    let elsewhere = clone
        .parent()
        .and_then(Path::parent)
        .expect("a clone under repos/")
        .join(format!("elsewhere-repo-{repo_id}"));
    let copied = std::process::Command::new("cp")
        .arg("-a")
        .arg(clone)
        .arg(&elsewhere)
        .status()
        .expect("cp");
    assert!(copied.success(), "copying {} failed", clone.display());
    std::fs::write(
        elsewhere.with_extension("state"),
        format!("{:?}", git_state(&elsewhere)),
    )
    .expect("write the checkout's state");
    sqlx::query("UPDATE repos SET path = ?1 WHERE id = ?2")
        .bind(elsewhere.to_string_lossy().to_string())
        .bind(repo_id)
        .execute(&open_pool(db).await)
        .await
        .expect("point the row elsewhere");
    elsewhere
}

/// Assert the checkout [`point_row_elsewhere`] made is byte for byte as it
/// was: hunter ran no git there.
pub fn assert_elsewhere_untouched(elsewhere: &Path) {
    let before =
        std::fs::read_to_string(elsewhere.with_extension("state")).expect("the checkout's state");
    assert_eq!(
        format!("{:?}", git_state(elsewhere)),
        before,
        "{} was changed",
        elsewhere.display()
    );
}

/// `dir`'s git state as files: `HEAD`, `config`, `FETCH_HEAD`,
/// `packed-refs`, `index`, and everything under `refs/`, `worktrees/` and
/// `logs/`, by path, in order.
fn git_state(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    fn walk(at: &Path, base: &Path, out: &mut Vec<(PathBuf, Vec<u8>)>) {
        let Ok(meta) = std::fs::symlink_metadata(at) else {
            return;
        };
        if meta.is_dir() {
            let mut entries: Vec<_> = std::fs::read_dir(at)
                .expect("read dir")
                .map(|e| e.expect("entry").path())
                .collect();
            entries.sort();
            for entry in entries {
                walk(&entry, base, out);
            }
        } else {
            let rel = at.strip_prefix(base).expect("under base").to_owned();
            out.push((rel, std::fs::read(at).unwrap_or_default()));
        }
    }
    let git = dir.join(".git");
    let mut out = Vec::new();
    for part in [
        "HEAD",
        "config",
        "FETCH_HEAD",
        "packed-refs",
        "index",
        "refs",
        "worktrees",
        "logs",
    ] {
        walk(&git.join(part), &git, &mut out);
    }
    out
}

/// Where [`point_row_elsewhere`] put repo `repo_id`'s checkout elsewhere,
/// from the repo's own clone `clone`.
pub fn elsewhere_of(clone: &Path, repo_id: i64) -> PathBuf {
    clone
        .parent()
        .and_then(Path::parent)
        .expect("a clone under repos/")
        .join(format!("elsewhere-repo-{repo_id}"))
}

/// [`assert_elsewhere_untouched`] for repo `repo_id`, its row pointed
/// elsewhere by its fixture.
pub fn assert_repo_elsewhere_untouched(store: &Store, repo_id: i64) {
    assert_elsewhere_untouched(&elsewhere_of(&store.clone_dir(repo_id), repo_id));
}

impl FakeBins {
    /// Remove hunter's own clone of `repo_id` (`Store::clone_dir`), as
    /// after an upgrade whose row named a checkout elsewhere: whichever
    /// job of the repo runs next has to make it. The fixtures' repo URLs
    /// name forges no test reaches, so for this process the repo's URL
    /// leads to the removed clone's origin (`url.<origin>.insteadOf`,
    /// through `GIT_CONFIG_*`), which the new clone is made from; the
    /// clone keeps the row's URL as its origin, as a real one does.
    pub async fn remove_clone(&self, store: &Store, repo_id: i64) -> [EnvGuard; 3] {
        let clone = store.clone_dir(repo_id);
        let origin = local_origin(&clone);
        let url = store.get_repo_by_id(repo_id).await.unwrap().unwrap().url;
        std::fs::remove_dir_all(&clone).unwrap();
        self.route(&url, Path::new(&origin))
    }
}

/// A job made the clone [`FakeBins::remove_clone`] removed, where
/// hunter's own is.
pub fn assert_cloned(store: &Store, repo_id: i64) {
    let clone = store.clone_dir(repo_id);
    assert!(
        clone.join(".git").is_dir(),
        "{} was cloned by the job",
        clone.display()
    );
}

// ---------------------------------------------------------------------------
// N cycles make progress
// ---------------------------------------------------------------------------

/// How many job-lane cycles each step of [`assert_progress`] runs: more
/// than any streak holds at, so work that is retried at once, uncounted,
/// shows as more attempts than that.
pub const CYCLES: usize = 10;

/// Longer than any pause a repo's failures make it wait
/// (`scheduler::stopped_repos`).
pub const PAST_ANY_PAUSE_MS: i64 = 7 * 86_400_000;

/// A repo no job of which can work in its clone until [`Self::mend`].
pub struct BrokenClone {
    pub repo_id: i64,
    /// The failure its `sync` counts.
    key: &'static str,
    how: Broken,
}

enum Broken {
    /// Gone, and not to be made again ([`FakeBins::break_clone`]).
    Unmade {
        url: String,
        /// The origin the clone was made from, which mending leads the URL
        /// back to.
        origin: String,
        route: Option<[EnvGuard; 3]>,
    },
    /// Another repository's ([`misplace_clone`]).
    Foreign {
        config: PathBuf,
        /// The clone's own configuration, which mending puts back.
        was: String,
    },
    /// Its git directory one the daemon cannot reset
    /// ([`FakeBins::unreset_clone`], [`FakeBins::gut_clone`]).
    Unreset {
        /// What mending does to the clone: make its `.git` writable again,
        /// or remove what is there, which the next job clones afresh.
        fix: Mend,
        url: String,
        /// The origin the clone was made from, which mending leads the URL
        /// to: the reset leaves the clone the repo's URL alone as its
        /// origin ([`record_origin`]'s local one goes).
        origin: String,
        route: Option<[EnvGuard; 3]>,
    },
}

/// How [`Broken::Unreset`] is mended.
enum Mend {
    /// `.git` writable again.
    Writable(PathBuf),
    /// The directory removed.
    Removed(PathBuf),
}

impl BrokenClone {
    /// Let the repo's jobs work again: its clone can be made from the
    /// origin it was cloned from, or is the repo's again.
    pub fn mend(&mut self, bins: &FakeBins) {
        match &mut self.how {
            Broken::Unmade { url, origin, route } => {
                // The old guards first: each restores what it found, and
                // the new ones must find the environment as it was before
                // the break.
                drop(route.take());
                *route = Some(bins.route(url, Path::new(origin)));
            }
            Broken::Foreign { config, was } => std::fs::write(config, was).unwrap(),
            Broken::Unreset {
                fix,
                url,
                origin,
                route,
            } => {
                match fix {
                    Mend::Writable(git_dir) => {
                        use std::os::unix::fs::PermissionsExt;
                        let mode = std::fs::Permissions::from_mode(0o755);
                        std::fs::set_permissions(git_dir, mode).unwrap();
                    }
                    Mend::Removed(dir) => std::fs::remove_dir_all(dir).unwrap(),
                }
                drop(route.take());
                *route = Some(bins.route(url, Path::new(origin)));
            }
        }
    }
}

/// Make hunter's clone of `repo_id` one of another repository, as a
/// directory a failed reclamation left behind is: its origin is another
/// one, which can be fetched and has every branch the repo's own has, so
/// only the origin's name tells a job that it is in the wrong clone.
pub fn misplace_clone(store: &Store, repo_id: i64) -> BrokenClone {
    let clone = store.clone_dir(repo_id);
    let other = clone.with_file_name("somebody-elses.git");
    let copied = std::process::Command::new("cp")
        .arg("-a")
        .arg(local_origin(&clone))
        .arg(&other)
        .status()
        .expect("cp");
    assert!(copied.success(), "copying the origin failed");
    let config = clone.join(".git/config");
    let was = std::fs::read_to_string(&config).unwrap();
    git(
        &clone,
        &[
            "config",
            "--replace-all",
            "remote.origin.url",
            &other.to_string_lossy(),
        ],
    );
    BrokenClone {
        repo_id,
        key: "origin mismatch",
        how: Broken::Foreign { config, was },
    }
}

impl FakeBins {
    /// For this process, repo URL `url` leads to `to`
    /// (`url.<to>.insteadOf`, through `GIT_CONFIG_*`).
    pub fn route(&self, url: &str, to: &Path) -> [EnvGuard; 3] {
        let rule = format!("url.{}.insteadOf", to.display());
        [
            self.env("GIT_CONFIG_COUNT", Path::new("1")),
            self.env("GIT_CONFIG_KEY_0", Path::new(&rule)),
            self.env("GIT_CONFIG_VALUE_0", Path::new(url)),
        ]
    }

    /// Make hunter's clone of `repo_id` one whose git directory the daemon
    /// cannot reset (its `.git` is not writable), as startup finds it
    /// (`workspace::quiet_clones`): every job of the repo is refused until
    /// a reset succeeds.
    pub async fn unreset_clone(&self, store: &Store, repo_id: i64) -> BrokenClone {
        use std::os::unix::fs::PermissionsExt;
        let clone = store.clone_dir(repo_id);
        let origin = local_origin(&clone);
        let url = store.get_repo_by_id(repo_id).await.unwrap().unwrap().url;
        let git_dir = clone.join(".git");
        let mode = std::fs::Permissions::from_mode(0o555);
        std::fs::set_permissions(&git_dir, mode).unwrap();
        hunter::workspace::quiet_clones(store.test_lane())
            .await
            .unwrap();
        BrokenClone {
            repo_id,
            key: "clone not reset",
            how: Broken::Unreset {
                fix: Mend::Writable(git_dir),
                url,
                origin,
                route: None,
            },
        }
    }

    /// Make hunter's clone of `repo_id` a directory without a `.git`, its
    /// files left: nothing git would read as the clone's, so every job of
    /// the repo is refused as for a clone not reset.
    pub async fn gut_clone(&self, store: &Store, repo_id: i64) -> BrokenClone {
        let clone = store.clone_dir(repo_id);
        let origin = local_origin(&clone);
        let url = store.get_repo_by_id(repo_id).await.unwrap().unwrap().url;
        std::fs::remove_dir_all(clone.join(".git")).unwrap();
        BrokenClone {
            repo_id,
            key: "clone not reset",
            how: Broken::Unreset {
                fix: Mend::Removed(clone),
                url,
                origin,
                route: None,
            },
        }
    }

    /// Remove hunter's own clone of `repo_id`, and lead its URL nowhere,
    /// so every job of the repo fails making it again, at once and
    /// without a network, as against a forge that does not answer.
    pub async fn break_clone(&self, store: &Store, repo_id: i64) -> BrokenClone {
        let clone = store.clone_dir(repo_id);
        let origin = local_origin(&clone);
        let url = store.get_repo_by_id(repo_id).await.unwrap().unwrap().url;
        std::fs::remove_dir_all(&clone).unwrap();
        let nowhere = clone.with_file_name("no-such-remote.git");
        BrokenClone {
            repo_id,
            key: "clone failed",
            how: Broken::Unmade {
                route: Some(self.route(&url, &nowhere)),
                url,
                origin,
            },
        }
    }
}

/// Add repo `good`, never hunted, whose local origin works, with a stub
/// playbook for each scan the rotation offers it: the work
/// [`assert_progress`] expects to run while another repo is stuck. Its id.
pub async fn add_good_repo(store: &Store, cfg: &hunter::config::Config) -> i64 {
    let root = cfg.work_root.join("good-repo");
    let origin = root.join("origin.git");
    let seed = root.join("seed");
    std::fs::create_dir_all(&root).unwrap();
    git(
        &root,
        &[
            "init",
            "-q",
            "--bare",
            "-b",
            "main",
            &origin.to_string_lossy(),
        ],
    );
    git(
        &root,
        &[
            "clone",
            "-q",
            &origin.to_string_lossy(),
            &seed.to_string_lossy(),
        ],
    );
    std::fs::write(seed.join("README.md"), "good\n").unwrap();
    git(&seed, &["add", "-A"]);
    git(&seed, &["commit", "-qm", "seed"]);
    git(&seed, &["push", "-q", "origin", "HEAD:main"]);
    let playbooks = hunter::playbooks::playbook_dir(&cfg.root);
    std::fs::create_dir_all(&playbooks).unwrap();
    for kind in [
        "hunt",
        "test_gap",
        "refactor",
        "modernization",
        "standards",
        "simplification",
    ] {
        let path = playbooks.join(format!("{kind}.md"));
        if !path.exists() {
            std::fs::write(path, format!("{kind}\n")).unwrap();
        }
    }
    let repos = store.clone_dir(0);
    store
        .add_repo(
            "good",
            &origin.to_string_lossy(),
            repos.parent().unwrap(),
            "main",
            hunter::domain::ForgeName::Github,
        )
        .await
        .unwrap()
}

/// One line per cycle of `summaries`: its work, how it ended, and the head
/// of its error or skip, for an assertion's message.
pub fn brief(summaries: &[hunter::scheduler::CycleSummary]) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    for s in summaries {
        let why = s.error.as_deref().or(s.skipped.as_deref()).unwrap_or("");
        let why: String = why.chars().take(80).collect();
        let _ = write!(
            out,
            "\n  {:?} {:?} {:?} {:?} {:?} {why}",
            s.repo,
            s.kind,
            s.state,
            s.outcome,
            s.idle.as_deref().or(s.denied.as_deref()),
        );
    }
    out
}

/// Run [`CYCLES`] job-lane cycles on `jobs`; their summaries.
pub async fn run_cycles(
    jobs: &mut hunter::recovery::JobAuthority,
    cfg: &hunter::config::Config,
    backend: &dyn Backend,
) -> Vec<hunter::scheduler::CycleSummary> {
    let mut summaries = Vec::with_capacity(CYCLES);
    for _ in 0..CYCLES {
        summaries.push(hunter::scheduler::run_cycle(jobs, cfg, backend, None).await);
    }
    summaries
}

/// Repo `repo_id`'s `sync` streak: with nothing else counted on it, how
/// many times its clone would not do since it last succeeded or was
/// restarted.
pub async fn sync_streak(store: &Store, repo_id: i64) -> i64 {
    store
        .repo_work_streak(repo_id, hunter::domain::RepoWorkKind::Sync)
        .await
        .unwrap()
        .streak
}

/// The active hold on repo `repo_id`'s `sync`, if any.
pub async fn sync_hold(store: &Store, repo_id: i64) -> Option<hunter::store::RepoHold> {
    store
        .active_repo_holds()
        .await
        .unwrap()
        .into_iter()
        .find(|h| h.repo_id == repo_id && h.kind == hunter::domain::RepoWorkKind::Sync)
}

/// How many jobs repo `repo_id` has had.
pub async fn jobs_of(store: &Store, repo_id: i64) -> usize {
    job_states(store, repo_id).await.len()
}

/// How each job repo `repo_id` has had ended, or is.
async fn job_states(store: &Store, repo_id: i64) -> Vec<hunter::domain::JobState> {
    store
        .list_jobs(i64::MAX)
        .await
        .unwrap()
        .iter()
        .filter(|j| j.job.repo_id == repo_id)
        .map(|j| j.job.state)
        .collect()
}

/// "N cycles make progress": the job lane, cycle after cycle, with repo
/// `broken`'s clone broken ([`FakeBins::break_clone`], [`misplace_clone`])
/// and its work the first the lane would pick, and repo `good`
/// ([`add_good_repo`]) with work that can run.
///
/// - [`CYCLES`] cycles try the clone once: the repo waits out a pause
///   after each failure instead of being picked again at once, and the
///   other repo's work runs meanwhile.
/// - Each pause passed, the next [`CYCLES`] try it once more, and the
///   third failure holds the repo's `sync` (`<key>: ...`).
/// - Held, nothing of the repo starts, pause or not. Until here, every job
///   of the repo that was made failed.
/// - Mended and restarted, the repo's work has its clone and runs.
pub async fn assert_progress(
    store: &Store,
    cfg: &hunter::config::Config,
    backend: &dyn Backend,
    bins: &FakeBins,
    mut broken: BrokenClone,
    good: i64,
) {
    let stuck = broken.repo_id;
    let mut jobs = jobs(store);
    let unfailed = async || {
        let states = job_states(store, stuck).await;
        let failed = |s: &&_| **s != hunter::domain::JobState::Failed;
        states.iter().filter(failed).count()
    };
    let before = unfailed().await;

    let first = run_cycles(&mut jobs, cfg, backend).await;
    assert_eq!(
        sync_streak(store, stuck).await,
        1,
        "one attempt: {}",
        brief(&first)
    );
    assert!(
        jobs_of(store, good).await > 0,
        "the other repo's work ran: {}",
        brief(&first)
    );
    assert_cloned(store, good);
    assert!(sync_hold(store, stuck).await.is_none(), "not held yet");
    // The cycle it stopped says whose work it was.
    let (tried, name) = (&first[0], store.get_repo_by_id(stuck).await.unwrap());
    let place = tried
        .kind
        .map(|kind| hunter::store::JobPlace::of(kind, stuck, tried.finding_id));
    assert_eq!(place, tried.place, "{tried:?}");
    assert_eq!(tried.repo, name.map(|repo| repo.name), "{tried:?}");

    let age = async || {
        store
            .age_repo_failures(stuck, PAST_ANY_PAUSE_MS)
            .await
            .unwrap();
    };
    age().await;
    let second = run_cycles(&mut jobs, cfg, backend).await;
    assert_eq!(sync_streak(store, stuck).await, 2, "{}", brief(&second));
    assert!(sync_hold(store, stuck).await.is_none(), "not held yet");
    age().await;
    let third = run_cycles(&mut jobs, cfg, backend).await;
    let held = sync_hold(store, stuck).await;
    let held = held.unwrap_or_else(|| panic!("held at the third: {}", brief(&third)));
    let named = format!("{}: ", broken.key);
    assert!(held.detail.starts_with(&named), "{held:?}");

    let (started, streak) = (jobs_of(store, stuck).await, sync_streak(store, stuck).await);
    age().await;
    let after = run_cycles(&mut jobs, cfg, backend).await;
    assert_eq!(
        jobs_of(store, stuck).await,
        started,
        "held: {}",
        brief(&after)
    );
    assert_eq!(sync_streak(store, stuck).await, streak, "{}", brief(&after));
    assert!(sync_hold(store, stuck).await.is_some());
    assert_eq!(unfailed().await, before, "no job worked in the clone");

    broken.mend(bins);
    let by = operator(store).await;
    store
        .release_repo_hold(
            stuck,
            hunter::domain::RepoWorkKind::Sync,
            hunter::domain::ReleaseAction::Restart,
            &by,
        )
        .await
        .unwrap();
    let restarted = run_cycles(&mut jobs, cfg, backend).await;
    assert_cloned(store, stuck);
    assert!(
        jobs_of(store, stuck).await > started,
        "the repo works again: {}",
        brief(&restarted)
    );
}

/// Refuse every count of a failure on repo `repo_id`'s work in the database
/// at `db`, as a write that keeps failing would: a finding's or the repo's
/// streak, and a PR review's round.
pub async fn refuse_counts(db: &Path, repo_id: i64) {
    let streaks = |table: &str, event: &str, of: &str| {
        format!(
            "CREATE TRIGGER refuse_{table}_{event} BEFORE {event} ON {table} \
             WHEN NEW.streak > 0 AND {of} = {repo_id} \
             BEGIN SELECT RAISE(ABORT, 'refused'); END"
        )
    };
    let finding = "(SELECT repo_id FROM findings WHERE id = NEW.finding_id)";
    let mut triggers = vec![format!(
        "CREATE TRIGGER refuse_rounds BEFORE INSERT ON review_rounds \
         WHEN (SELECT p.repo_id FROM reviews v JOIN pr_reviews p ON p.id = v.pr_review_id \
               WHERE v.id = NEW.review_id) = {repo_id} \
         BEGIN SELECT RAISE(ABORT, 'refused'); END"
    )];
    for event in ["INSERT", "UPDATE"] {
        triggers.push(streaks("finding_work", event, finding));
        triggers.push(streaks("repo_work", event, "NEW.repo_id"));
    }
    let pool = open_pool(db).await;
    for trigger in triggers {
        sqlx::query(sqlx::AssertSqlSafe(trigger))
            .execute(&pool)
            .await
            .unwrap();
    }
}

/// How a job's attempt fails in the [`assert_loop_passed_over`] tests: its
/// worker exits 1 (`errs` false), or the backend cannot run one, which the
/// runner returns as its error.
pub fn failing_worker(errs: bool) -> ScriptedBackend {
    if errs {
        return ScriptedBackend::failing();
    }
    ScriptedBackend::new(|_| RunResult {
        exit_code: Some(1),
        ..done()
    })
}

/// The errors the job lane's loop guard logged.
pub async fn guard_events(store: &Store) -> Vec<String> {
    store
        .recent_events(1000)
        .await
        .unwrap()
        .into_iter()
        .filter(|e| e.kind == "error" && e.message.contains("left its work as it was"))
        .map(|e| e.message)
        .collect()
}

/// The job lane's last line against a loop, over [`CYCLES`] real cycles:
/// work at `stuck`, the first the lane picks, whose every attempt fails with
/// the failure counted nowhere ([`refuse_counts`]), is passed over after
/// the fourth, and repo `other`'s work runs.
pub async fn assert_loop_passed_over(
    store: &Store,
    cfg: &hunter::config::Config,
    backend: &dyn Backend,
    stuck: hunter::store::JobPlace,
    other: i64,
) {
    let ran = run_cycles(&mut jobs(store), cfg, backend).await;

    let on_stuck: Vec<bool> = ran.iter().map(|s| s.place == Some(stuck)).collect();
    let expected: Vec<bool> = (0..CYCLES).map(|n| n < 4).collect();
    assert_eq!(on_stuck, expected, "{}", brief(&ran));
    assert!(jobs_of(store, other).await > 0, "{}", brief(&ran));
    let tripped = guard_events(store).await;
    assert_eq!(tripped.len(), 1, "{tripped:?}");
}
