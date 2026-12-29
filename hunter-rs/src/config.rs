//! Config loading — reads hunter/config.json (API-CONTRACT.md §12).
//! `root` is the hunter/ project dir (contains config.json, ui/, data/);
//! relative paths resolve against it.

use std::path::{Path, PathBuf};

use crate::backends::omp_scavenge::LlmProvider;
use crate::domain::RepoJobKind;
use crate::forge::ReviewBots;
use anyhow::Context;
use serde::Deserialize;

const MS_PER_DAY: i64 = 86_400_000;

/// Free space `work_root` must have for the scheduler to start a job.
///
/// Below it the cycle is denied before anything is picked. The clones,
/// every job's tree, the per-repo cargo caches and the database all live
/// under `work_root` by default, and running out mid-job fails in ways
/// that outlast the shortage: on 2026-09-29 a full disk failed every
/// checkout and a restart during one left a locked worktree that wedged
/// the fix queue.
pub const MIN_FREE_DISK_BYTES: u64 = 1 << 30;

/// On-disk shape of config.json — only the keys the serve path needs
/// (API-CONTRACT.md §12). Unknown keys are ignored (serde default).
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawConfig {
    #[serde(rename = "workRoot")]
    work_root: Option<String>,
    #[serde(rename = "dbPath")]
    db_path: Option<String>,
    #[serde(rename = "ompBin")]
    omp_bin: Option<String>,
    #[serde(rename = "pollS")]
    poll_s: Option<f64>,
    #[serde(rename = "sessionGraceS")]
    session_grace_s: Option<u64>,
    #[serde(rename = "repoCacheCapGiB")]
    repo_cache_cap_gib: Option<f64>,
    serve: RawServe,
    budget: RawBudget,
    models: RawModels,
    backend: RawBackend,
    hunt: RawCaps,
    fix: RawCaps,
    review: RawReview,
    /// Retired `scan.intervalDays`, read only to warn that it is ignored.
    scan: RawScan,
    #[serde(rename = "testGap")]
    test_gap: RawScan,
    #[serde(rename = "depUpdate")]
    dep_update: RawScan,
    refactor: RawScan,
    modernization: RawScan,
    standards: RawScan,
    simplification: RawScan,
    renovate: RawRenovate,
    feedback: RawFeedback,
    network: RawNetwork,
    #[serde(rename = "authGateway")]
    auth_gateway: RawAuthGateway,
    sandbox: RawSandbox,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawSandbox {
    #[serde(rename = "extraPaths")]
    extra_paths: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawServe {
    port: Option<u16>,
    host: Option<String>,
    #[serde(rename = "allowedHosts")]
    allowed_hosts: Option<Vec<String>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawBudget {
    #[serde(rename = "staleAfterS")]
    stale_after_s: Option<f64>,
    #[serde(rename = "cacheTtlS")]
    cache_ttl_s: Option<f64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawModels {
    default: Option<String>,
    smol: Option<String>,
    hunt: Option<String>,
    fix: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawBackend {
    #[serde(rename = "type")]
    kind: Option<String>,
    #[serde(rename = "llmProvider")]
    llm_provider: Option<String>,
    #[serde(rename = "providerHosts")]
    provider_hosts: Option<Vec<String>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawCaps {
    #[serde(rename = "maxWallS")]
    max_wall_s: Option<i64>,
    #[serde(rename = "maxFindings")]
    max_findings: Option<i64>,
    #[serde(rename = "rehuntDays")]
    rehunt_days: Option<i64>,
    #[serde(rename = "intervalDays")]
    interval_days: Option<f64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawReview {
    #[serde(rename = "maxRounds")]
    max_rounds: Option<u32>,
    curate: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawScan {
    #[serde(rename = "intervalDays")]
    interval_days: Option<f64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawRenovate {
    #[serde(rename = "githubToken")]
    github_token: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawFeedback {
    bots: Option<Vec<String>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawNetwork {
    gate: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawAuthGateway {
    #[serde(rename = "brokerPort")]
    broker_port: Option<u16>,
    #[serde(rename = "gatewayPort")]
    gateway_port: Option<u16>,
}

/// `authGateway` — the loopback ports of the `omp auth-broker` and `omp
/// auth-gateway` the daemon runs as its children when workers reach their
/// provider through a per-run gateway token
/// (`crate::backends::omp_scavenge::gateway`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuthGatewayConfig {
    /// `authGateway.brokerPort`, default 8765.
    pub broker_port: u16,
    /// `authGateway.gatewayPort`, default 4000.
    pub gateway_port: u16,
}

impl Default for AuthGatewayConfig {
    fn default() -> Self {
        Self {
            broker_port: 8765,
            gateway_port: 4000,
        }
    }
}

/// How long the rotation waits, after a repo's scan of a kind last
/// succeeded, before it offers that kind for the repo again
/// (`<kind>.intervalDays`: `hunt`, `testGap`, `depUpdate`, `refactor`,
/// `modernization`, `standards`, `simplification`), in milliseconds.
/// `dep_update`'s also paces the admin lane's Renovate pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScanIntervals {
    pub hunt: i64,
    pub test_gap: i64,
    pub dep_update: i64,
    pub refactor: i64,
    pub modernization: i64,
    pub standards: i64,
    pub simplification: i64,
}

impl ScanIntervals {
    /// `kind`'s interval in milliseconds.
    pub const fn ms(&self, kind: RepoJobKind) -> i64 {
        match kind {
            RepoJobKind::Hunt => self.hunt,
            RepoJobKind::TestGap => self.test_gap,
            RepoJobKind::DepUpdate => self.dep_update,
            RepoJobKind::Refactor => self.refactor,
            RepoJobKind::Modernization => self.modernization,
            RepoJobKind::Standards => self.standards,
            RepoJobKind::Simplification => self.simplification,
        }
    }
}

/// Hunts and dependency scans daily, test-gap and refactor scans weekly,
/// the modernization, standards and simplification audits monthly.
impl Default for ScanIntervals {
    fn default() -> Self {
        Self {
            hunt: MS_PER_DAY,
            test_gap: 7 * MS_PER_DAY,
            dep_update: MS_PER_DAY,
            refactor: 7 * MS_PER_DAY,
            modernization: 30 * MS_PER_DAY,
            standards: 30 * MS_PER_DAY,
            simplification: 30 * MS_PER_DAY,
        }
    }
}

/// A credential read from config.json. `Debug` prints a placeholder, so
/// logging the `Config` never logs the value.
#[derive(Clone)]
pub struct Secret(String);

impl Secret {
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secret(***)")
    }
}

/// Which `Host` header names the HTTP server answers to.
///
/// The check exists for DNS rebinding: a page the operator visits can point
/// its own hostname at this machine and talk to the port same-origin, and
/// the one thing that still gives it away is the attacker's name in `Host`.
/// Loopback names are always accepted -- no attacker's hostname is
/// `localhost` -- so a list only ever *adds* names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostAllowList {
    /// Loopback names plus these (lowercased; `Host` names are
    /// case-insensitive).
    Names(Vec<String>),
    /// `serve.allowedHosts: ["*"]` -- any `Host`. Rebinding protection is
    /// off; only for a listener on a network the operator trusts entirely.
    Any,
}

impl Default for HostAllowList {
    fn default() -> Self {
        Self::Names(Vec::new())
    }
}

impl HostAllowList {
    /// Whether a `Host` name (port already stripped) is accepted.
    pub fn allows(&self, name: &str) -> bool {
        let name = name.to_ascii_lowercase();
        matches!(name.as_str(), "localhost" | "127.0.0.1" | "::1")
            || match self {
                Self::Any => true,
                Self::Names(names) => names.contains(&name),
            }
    }
}

#[derive(Debug, Clone)]
pub struct Config {
    /// The hunter/ project root this daemon reads from.
    pub root: PathBuf,
    pub work_root: PathBuf,
    pub db_path: PathBuf,
    pub serve_port: u16,
    /// Address the HTTP server binds (`serve.host`). Loopback unless the
    /// operator opts in, e.g. `0.0.0.0` for every IPv4 interface.
    pub serve_host: std::net::IpAddr,
    /// `Host` names accepted beyond loopback (`serve.allowedHosts`).
    pub allowed_hosts: HostAllowList,
    /// root/ui — index.html + compiled app.js.
    pub ui_dir: PathBuf,
    // -- backend inputs (BACKEND-CONTRACT.md §3; `types.Config`) ----------
    pub omp_bin: String,
    /// budget.staleAfterS — `keep_fresh` gate + status stale tone. Prod
    /// default 300 (the Python test harness overrides to 1800).
    pub stale_after_s: f64,
    /// budget.cacheTtlS — `anticipated_tokens` warm/cold split.
    pub cache_ttl_s: f64,
    /// pollS — how often the harness re-reads a running worker's ledger.
    pub poll_s: f64,
    /// How long a worker may run before its session ledger must have
    /// appeared, after which the run is killed as unmetered. Injectable
    /// only so the accounting path is testable without a 2-minute test —
    /// `maxWallS` next to it in the same loop is a parameter for the same
    /// reason.
    pub session_grace_s: u64,
    /// Free bytes `work_root` needs before a job starts. Always
    /// [`MIN_FREE_DISK_BYTES`]; a field only so the gate is testable
    /// without filling a disk.
    pub min_free_disk_bytes: u64,
    /// repoCacheCapGiB — how much a repo clone's untracked files (its
    /// build caches: cargo's `target/`, Gradle's `build/`, …) may take on
    /// disk before the sweep clears them all (`workspace::sweep` step f).
    pub repo_cache_cap_bytes: u64,
    pub model_default: Option<String>,
    pub model_smol: Option<String>,
    pub model_hunt: Option<String>,
    pub model_fix: Option<String>,
    /// backend.type discriminator; only "omp-scavenge" exists.
    pub backend_type: String,
    pub llm_provider: LlmProvider,
    /// backend.providerHosts — the hosts a worker needs, each `host` or
    /// `host:port`, in place of the provider's own
    /// (`LlmProvider::api_hosts`). `None` = the provider's.
    pub provider_hosts: Option<Vec<String>>,
    /// network.gate — whether a cycle probes the hosts its candidate
    /// needs before dispatching it (`scheduler::network_gate`). Off for a
    /// machine that reaches them only through a proxy, where a direct
    /// connection never succeeds.
    pub network_gate: bool,
    /// authGateway — where the daemon's auth broker and gateway listen.
    /// Used only for a provider whose workers go through the gateway
    /// (`backends::omp_scavenge::gateway`).
    pub auth_gateway: AuthGatewayConfig,
    /// sandbox.extraPaths — directories of tool data outside the sandbox's
    /// own cache list a worker sees copy-on-write, as it sees those
    /// (`crate::sandbox`): absolute, `~` resolved against `HOME` at load.
    pub sandbox_extra_paths: Vec<PathBuf>,

    pub hunt_max_wall_s: i64,
    pub hunt_max_findings: i64,
    pub hunt_rehunt_days: i64,
    pub fix_max_wall_s: i64,
    /// review.maxRounds — how many times a finished fix is reviewed by a
    /// fresh reviewer before it ships (`scheduler::review_fix`); the
    /// fixer answers every round but the last, whose issues hold the fix
    /// for the operator. 0 ships unreviewed: a review already under way
    /// runs no more reviewer, but an answer it owes is still had first.
    pub review_max_rounds: u32,
    /// review.curate — once a review ends in a ship with more than one
    /// commit, the fixer rewrites them into a few logical ones of the same
    /// tree before the push (`scheduler::review`). Default on.
    pub review_curate: bool,
    /// `<kind>.intervalDays` — per-repo cadence gate of each rotation
    /// scan kind.
    pub scan_intervals: ScanIntervals,
    /// renovate.githubToken — the token Renovate's github.com lookups use
    /// for GitHub-hosted repos, in place of the operator's `gh` login
    /// (see `dep_scan::github_token`).
    pub renovate_github_token: Option<Secret>,
    /// feedback.bots — review bots whose PR comments engage and harvest
    /// read, besides those of people who can push to the repo. Everyone
    /// else's are dropped (`forge::screen_feedback`).
    pub review_bots: ReviewBots,
}

impl Config {
    /// hunter's own paths besides the work root, which no worker may see
    /// ([`private_paths`]).
    pub fn private_paths(&self) -> Vec<PathBuf> {
        private_paths(&self.root, &self.db_path)
    }

    /// (`model_hunt` if kind == "hunt" else `model_fix`) or `model_default`
    /// (`types.Config.model_for`).
    pub fn model_for(&self, kind: &str) -> Option<&str> {
        let specific = if kind == "hunt" {
            self.model_hunt.as_deref()
        } else {
            self.model_fix.as_deref()
        };
        specific.or(self.model_default.as_deref())
    }

    /// The configured models that look like short names (no digit in the
    /// id after the provider: `anthropic/opus`), which a sandboxed omp
    /// resolves without the operator's omp state and so may resolve to an
    /// older model than the operator's own omp does. Only a hint for a
    /// startup warning: ids are not validated.
    pub fn short_model_names(&self) -> Vec<&str> {
        [
            &self.model_default,
            &self.model_smol,
            &self.model_hunt,
            &self.model_fix,
        ]
        .into_iter()
        .flatten()
        .map(String::as_str)
        .filter(|m| {
            !m.rsplit('/')
                .next()
                .is_some_and(|id| id.contains(|c: char| c.is_ascii_digit()))
        })
        .collect()
    }
}

/// hunter's own paths besides the work root, which no worker may see
/// (`crate::sandbox`, which covers each as given and as resolved): the
/// project `root`, and its `config.json`, which holds tokens, on its own
/// so a link to a file elsewhere is covered there too; and the database
/// at `db` with its journal files (the file, not its directory, which may
/// hold anything). SQLite puts the journals beside the database file it
/// resolved `db` to, so they are named from there.
fn private_paths(root: &Path, db: &Path) -> Vec<PathBuf> {
    let mut paths = vec![root.to_owned(), root.join("config.json"), db.to_owned()];
    let resolved = db.canonicalize().unwrap_or_else(|_| db.to_owned());
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut journal = resolved.as_os_str().to_owned();
        journal.push(suffix);
        paths.push(PathBuf::from(journal));
    }
    paths
}

impl Config {
    /// Load <root>/config.json (missing file = all defaults, like Python).
    /// Keys: workRoot (default "data"), dbPath (default "data/hunter.db"),
    /// serve.port (default 8377). Relative paths resolve against `root`.
    #[allow(
        clippy::too_many_lines,
        reason = "one linear validation pass per config key; each `ensure!` \
                  carries the prose explaining its bound, and splitting it \
                  into per-section helpers would scatter that reasoning \
                  across functions that are each called exactly once"
    )]
    pub fn load(root: &Path) -> anyhow::Result<Self> {
        // Git resolves worktree destinations from its clone, while workers
        // resolve their cwd from the daemon. Both must receive absolute paths.
        let root = std::path::absolute(root)
            .with_context(|| format!("resolving hunter root {}", root.display()))?;
        let cfg_path = root.join("config.json");
        let raw = match std::fs::read_to_string(&cfg_path) {
            Ok(text) => serde_json::from_str::<RawConfig>(&text)
                .with_context(|| format!("parsing {}", cfg_path.display()))?,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => RawConfig::default(),
            Err(err) => {
                return Err(
                    anyhow::Error::new(err).context(format!("reading {}", cfg_path.display()))
                );
            }
        };
        let resolve = |p: &str| -> PathBuf {
            let p = Path::new(p);
            if p.is_absolute() {
                p.to_owned()
            } else {
                root.join(p)
            }
        };
        // pollS drives the harness meter tick (harness.rs); zero busy-loops
        // the poll and negative/NaN panics Duration::from_secs_f64.
        let poll_s = raw.poll_s.unwrap_or(2.0);
        anyhow::ensure!(
            poll_s.is_finite() && poll_s > 0.0,
            "{}: pollS must be a finite number greater than 0 (got {poll_s})",
            cfg_path.display()
        );
        let session_grace_s = raw.session_grace_s.unwrap_or(120);
        anyhow::ensure!(
            session_grace_s > 0,
            "{}: sessionGraceS must be greater than 0",
            cfg_path.display()
        );
        let repo_cache_cap_gib = raw.repo_cache_cap_gib.unwrap_or(10.0);
        anyhow::ensure!(
            repo_cache_cap_gib.is_finite() && repo_cache_cap_gib > 0.0,
            "{}: repoCacheCapGiB must be a finite number greater than 0 (got {repo_cache_cap_gib})",
            cfg_path.display()
        );
        // Saturates: a cap past u64::MAX bytes is no cap.
        let repo_cache_cap_bytes = (repo_cache_cap_gib * f64::from(1u32 << 30)) as u64;
        // A zero or negative wall-clock limit trips `elapsed >= max_wall_s`
        // on the worker's first meter tick, so the run is killed before it
        // does anything. Zero is not a way to disable the limit, it is the
        // tightest possible one.
        let limit = |field: &str, value: i64| -> anyhow::Result<i64> {
            anyhow::ensure!(
                value > 0,
                "{}: {field} must be greater than 0 (got {value})",
                cfg_path.display()
            );
            Ok(value)
        };
        let hunt_max_wall_s = limit("hunt.maxWallS", raw.hunt.max_wall_s.unwrap_or(1800))?;
        let fix_max_wall_s = limit("fix.maxWallS", raw.fix.max_wall_s.unwrap_or(2700))?;
        // staleAfterS is compared as `age_s <= stale_after_s`, so 0 has a
        // defined meaning (only a just-recorded window counts as fresh).
        // A negative makes every window permanently stale, which makes
        // `keep_fresh` probe on every call.
        let stale_after_s = raw.budget.stale_after_s.unwrap_or(300.0);
        anyhow::ensure!(
            stale_after_s.is_finite() && stale_after_s >= 0.0,
            "{}: budget.staleAfterS must be a finite number greater than or equal to 0 (got {stale_after_s})",
            cfg_path.display()
        );
        // Cadences are validated at the precision the scheduler uses: it
        // compares elapsed milliseconds against them, so a value that
        // rounds to no interval makes its job eligible on every single
        // cycle rather than "never" or "rarely", which is the opposite of
        // what an operator typing a small number intends. A huge value
        // saturates at `i64::MAX` ms: once run, the kind is never due again.
        let interval =
            |field: &str, raw_days: Option<f64>, default_ms: i64| -> anyhow::Result<i64> {
                let Some(days) = raw_days else {
                    return Ok(default_ms);
                };
                #[allow(clippy::cast_precision_loss)]
                let ms = days * MS_PER_DAY as f64;
                anyhow::ensure!(
                    ms >= 1.0,
                    "{}: {field} must be greater than 0, and at least a millisecond (got {days})",
                    cfg_path.display()
                );
                #[allow(clippy::cast_possible_truncation)]
                Ok(ms as i64)
            };
        let default_intervals = ScanIntervals::default();
        let scan_intervals = ScanIntervals {
            hunt: interval(
                "hunt.intervalDays",
                raw.hunt.interval_days,
                default_intervals.hunt,
            )?,
            test_gap: interval(
                "testGap.intervalDays",
                raw.test_gap.interval_days,
                default_intervals.test_gap,
            )?,
            dep_update: interval(
                "depUpdate.intervalDays",
                raw.dep_update.interval_days,
                default_intervals.dep_update,
            )?,
            refactor: interval(
                "refactor.intervalDays",
                raw.refactor.interval_days,
                default_intervals.refactor,
            )?,
            modernization: interval(
                "modernization.intervalDays",
                raw.modernization.interval_days,
                default_intervals.modernization,
            )?,
            standards: interval(
                "standards.intervalDays",
                raw.standards.interval_days,
                default_intervals.standards,
            )?,
            simplification: interval(
                "simplification.intervalDays",
                raw.simplification.interval_days,
                default_intervals.simplification,
            )?,
        };
        // Its intervals moved to the kinds' own keys. Dropping it changes
        // how often the rotation scans, so ignoring it is said, not silent.
        if let Some(days) = raw.scan.interval_days {
            tracing::warn!(
                "{}: scan.intervalDays ({days}) is retired and ignored; set \
                 hunt.intervalDays, testGap.intervalDays, depUpdate.intervalDays \
                 and refactor.intervalDays instead",
                cfg_path.display()
            );
        }
        // An empty token would win over the `gh` login and then fail every
        // lookup, which is worse than not setting it.
        let renovate_github_token = match raw.renovate.github_token {
            Some(t) if t.trim().is_empty() => anyhow::bail!(
                "{}: renovate.githubToken must not be empty (omit it to use the gh login)",
                cfg_path.display()
            ),
            t => t.map(Secret),
        };
        let llm_provider = match raw.backend.llm_provider.as_deref() {
            None => LlmProvider::Anthropic,
            Some(name) => LlmProvider::parse(name).ok_or_else(|| {
                anyhow::anyhow!(
                    "{}: backend.llmProvider must be {} (got {name:?})",
                    cfg_path.display(),
                    LlmProvider::expected_names()
                )
            })?,
        };
        // A blank entry matches no login and reads as a typo for one; a
        // login never contains whitespace or a slash.
        let raw_bots = raw.feedback.bots.unwrap_or_default();
        anyhow::ensure!(
            raw_bots.iter().all(|b| {
                let b = b.trim();
                !b.is_empty() && !b.contains(|c: char| c.is_whitespace() || c == '/')
            }),
            "{}: feedback.bots entries must be account logins such as \"coderabbitai\" (got {raw_bots:?})",
            cfg_path.display()
        );
        let review_bots = ReviewBots::new(&raw_bots);
        // An entry is handed to a TCP connect as `host[:port]`, so a URL
        // or a blank would probe nothing and deny every cycle.
        if let Some(hosts) = &raw.backend.provider_hosts {
            anyhow::ensure!(
                hosts.iter().all(|h| {
                    !h.is_empty() && !h.contains(|c: char| c.is_whitespace() || c == '/')
                }),
                "{}: backend.providerHosts entries must be host names such as \
                 \"api.anthropic.com\", optionally with a :port (got {hosts:?})",
                cfg_path.display()
            );
        }
        let defaults = AuthGatewayConfig::default();
        let auth_gateway = AuthGatewayConfig {
            broker_port: raw.auth_gateway.broker_port.unwrap_or(defaults.broker_port),
            gateway_port: raw
                .auth_gateway
                .gateway_port
                .unwrap_or(defaults.gateway_port),
        };
        // Port 0 binds anywhere, and the daemon must know where to reach
        // both; one port for both cannot bind twice.
        anyhow::ensure!(
            auth_gateway.broker_port != 0
                && auth_gateway.gateway_port != 0
                && auth_gateway.broker_port != auth_gateway.gateway_port,
            "{}: authGateway.brokerPort and authGateway.gatewayPort must be two different \
             non-zero ports (got {} and {})",
            cfg_path.display(),
            auth_gateway.broker_port,
            auth_gateway.gateway_port
        );
        // Anthropic workers reach their provider through the auth gateway
        // with `--api-key`, and omp (18.12.3) refuses `--api-key` unless it
        // is also told the model with `--model`: without one every worker
        // exits at once, a resume always (omp takes no model from its
        // settings when resuming). Each job class therefore needs a model.
        let models = &raw.models;
        let has_model = |class: &Option<String>| class.is_some() || models.default.is_some();
        anyhow::ensure!(
            llm_provider != LlmProvider::Anthropic
                || has_model(&models.hunt) && has_model(&models.fix),
            "{}: models.default (or both models.hunt and models.fix) must name a model when \
             backend.llmProvider is anthropic: workers reach it through the auth gateway with \
             --api-key, which omp accepts only together with --model",
            cfg_path.display()
        );

        let serve_host = match raw.serve.host.as_deref() {
            None => std::net::IpAddr::from(std::net::Ipv4Addr::LOCALHOST),
            Some(h) => h.parse().map_err(|_| {
                anyhow::anyhow!(
                    "{}: serve.host must be an IP address such as 127.0.0.1 or 0.0.0.0 (got {h:?})",
                    cfg_path.display()
                )
            })?,
        };
        let allowed_hosts = match raw.serve.allowed_hosts {
            None => HostAllowList::default(),
            Some(raw_names) => {
                // Normalised before any check, so " * " is the wildcard and
                // not a name that slips past the combination rule below.
                let names: Vec<String> = raw_names
                    .iter()
                    .map(|n| n.trim().to_ascii_lowercase())
                    .collect();
                if names.iter().any(|n| n == "*") {
                    // "*" means all; next to other names it reads as a
                    // mistake, and guessing which one was meant is how a
                    // guard ends up wider than the operator intended.
                    anyhow::ensure!(
                        names.len() == 1,
                        "{}: serve.allowedHosts: \"*\" allows every host and cannot be combined with names",
                        cfg_path.display()
                    );
                    HostAllowList::Any
                } else {
                    anyhow::ensure!(
                        names.iter().all(|n| {
                            !n.is_empty()
                                && (!n.contains(':') || n.parse::<std::net::Ipv6Addr>().is_ok())
                        }),
                        "{}: serve.allowedHosts entries must be host names or IP addresses, without a port (got {raw_names:?})",
                        cfg_path.display()
                    );
                    // IPv6 in canonical (RFC 5952) form, which is what a
                    // browser puts in `Host`: `fe80:0:0:0:0:0:0:1` must
                    // still match `[fe80::1]`.
                    HostAllowList::Names(
                        names
                            .into_iter()
                            .map(|n| n.parse::<std::net::Ipv6Addr>().map_or(n, |a| a.to_string()))
                            .collect(),
                    )
                }
            }
        };
        let work_root = resolve(raw.work_root.as_deref().unwrap_or("data"));
        let db_path = resolve(raw.db_path.as_deref().unwrap_or("data/hunter.db"));
        let private = private_paths(&root, &db_path);
        let sandbox_extra_paths = raw
            .sandbox
            .extra_paths
            .iter()
            .map(|raw_path| {
                let path = crate::sandbox::expand_home(raw_path).ok_or_else(|| {
                    anyhow::anyhow!(
                        "{}: sandbox.extraPaths entry {raw_path:?} must be an absolute path \
                         or start with ~/ (with HOME set)",
                        cfg_path.display()
                    )
                })?;
                if let Some(secret) = crate::sandbox::credential_overlap(&path) {
                    anyhow::bail!(
                        "{}: sandbox.extraPaths entry {raw_path:?} overlaps {}, which holds \
                         credentials no worker may see",
                        cfg_path.display(),
                        secret.display()
                    );
                }
                // One merely holding them is shown but for them (an empty
                // tmpfs over each, `crate::sandbox`).
                if let Some(why) = crate::sandbox::own_overlap(&path, &work_root, &private) {
                    anyhow::bail!(
                        "{}: sandbox.extraPaths entry {raw_path:?} {why}: no worker may see it",
                        cfg_path.display(),
                    );
                }
                Ok(path)
            })
            .collect::<anyhow::Result<Vec<_>>>()?;

        Ok(Self {
            work_root,
            db_path,
            serve_port: raw.serve.port.unwrap_or(8377),
            serve_host,
            allowed_hosts,
            ui_dir: root.join("ui"),
            root,
            omp_bin: raw.omp_bin.unwrap_or_else(|| "omp".to_owned()),
            stale_after_s,
            cache_ttl_s: raw.budget.cache_ttl_s.unwrap_or(3600.0),
            poll_s,
            session_grace_s,
            min_free_disk_bytes: MIN_FREE_DISK_BYTES,
            repo_cache_cap_bytes,
            model_default: raw.models.default,
            model_smol: raw.models.smol,
            model_hunt: raw.models.hunt,
            model_fix: raw.models.fix,
            backend_type: raw
                .backend
                .kind
                .unwrap_or_else(|| "omp-scavenge".to_owned()),
            llm_provider,
            provider_hosts: raw.backend.provider_hosts,
            network_gate: raw.network.gate.unwrap_or(true),
            auth_gateway,
            sandbox_extra_paths,
            hunt_max_wall_s,
            hunt_max_findings: raw.hunt.max_findings.unwrap_or(8),
            hunt_rehunt_days: raw.hunt.rehunt_days.unwrap_or(90),
            fix_max_wall_s,
            review_max_rounds: raw.review.max_rounds.unwrap_or(7),
            review_curate: raw.review.curate.unwrap_or(true),
            scan_intervals,
            renovate_github_token,
            review_bots,
        })
    }
}
