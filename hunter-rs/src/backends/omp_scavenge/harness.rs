//! Worker runner — spawns headless omp, meters its ledger, kills at cap.
//!
//! Port of `hunter/backends/omp_scavenge/harness.py`. The cap design (exp1b):
//! never trust harness cooperation. The worker's session JSONL is written
//! live under its chain's session directory; we watch it and stop the
//! worker's whole process tree at the token threshold (`Child::kill_tree`:
//! SIGTERM, then SIGKILL). The worker runs in a cgroup of its own
//! (`crate::child`), so nothing it starts outlives the kill.
//!
//! Every run is handed an explicit `--session-dir`: its chain's
//! `session/` (see `crate::workspace`), which the caller owns and which is
//! empty for a cold run. That is not tidiness: omp's `autoResume` setting
//! (global config, on by default for this operator) makes a bare `omp -p`
//! continue the newest session for the same cwd whenever no session flag
//! or session directory is passed. A worker that resumes re-caches the
//! whole prior transcript on its first call — the observed cost was
//! 508 709 `cacheWrite` tokens on call #1 for a repo whose session had
//! accumulated 290 calls since 2026-09-06, which trips any cap before the
//! worker does a single useful thing. Passing an explicit, empty session
//! directory is what makes each job start cold.
//!
//! The exception is a deliberate continuation: `run_worker` can be handed
//! the session file of a job that ran out of window headroom mid-flight
//! and continue *that* transcript by naming its path. That is a different
//! mechanism from `autoResume` and the two must not be confused — see the
//! `--resume` argument in `run_worker` for what was measured.

use std::fs;
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::Context as _;
use serde::Deserialize;

use crate::child::Leash;
use crate::config::Config;
use crate::types::RunResult;
use crate::workspace::Workspace;

// ---------------------------------------------------------------------------
// Ledger metering (`harness.ledger_usage`, `harness._ledger_dir_usage`)
// ---------------------------------------------------------------------------

/// One line of omp's session JSONL, as far as metering reads it.
///
/// Typed so that a change to omp's schema is an error rather than a
/// silent zero: a meter that reads a renamed or restringified usage
/// field as 0 keeps counting calls at no cost, which disarms the cap and
/// records the run as free. Unknown fields are ignored; records with
/// neither a `message` nor a `usage` (session headers, model changes, …)
/// are not calls.
///
/// A call is one of two records. The conversation's own turns are
/// assistant `message`s with their `usage`. omp's side calls -- the
/// effort judgment of `auto` thinking (`purpose: "auto-thinking"`), the
/// title fork, a remote compaction, a cache warm, a task's completion
/// probe, a judge batch, and so on -- write no message but a
/// `{"type":"model_usage","purpose":…,"usage":{…}}` record with the same
/// usage fields at the top level, and they are spend like any turn
/// (measured: 9 464 such records in the operator's omp 18-19
/// transcripts, subagents' included, every one with `input`, `output`
/// and `cacheWrite`; no other record carries usage outside a message).
#[derive(Deserialize)]
struct LedgerRecord {
    #[serde(default)]
    message: Option<LedgerMessage>,
    #[serde(default)]
    usage: Option<LedgerUsage>,
}

/// Only an assistant message is a call; every other role is skipped
/// without looking at its body.
#[derive(Deserialize)]
#[serde(tag = "role")]
enum LedgerMessage {
    #[serde(rename = "assistant")]
    Assistant {
        #[serde(default)]
        usage: Option<LedgerUsage>,
    },
    #[serde(other)]
    Other,
}

/// The "new" token counts of one call. All required: a record that
/// lacks one is unmeterable, not free.
#[derive(Deserialize)]
struct LedgerUsage {
    input: i64,
    output: i64,
    #[serde(rename = "cacheWrite")]
    cache_write: i64,
}

/// What a ledger records: its calls and the "new" tokens they spent
/// (input + output + cacheWrite), and of those tokens what the
/// conversation's own turns spent (`worked`: assistant messages; the rest
/// is omp's side calls, `model_usage`). Spend is everything; work is
/// what tells a run that did something from one that was refused before
/// its first answer, though the effort judgment of `auto` thinking had
/// already been paid for (`RunResult::tokens_worked`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Spend {
    pub tokens: i64,
    pub calls: i64,
    pub worked: i64,
}

impl Spend {
    fn add(self, other: Spend) -> Spend {
        Spend {
            tokens: self.tokens + other.tokens,
            calls: self.calls + other.calls,
            worked: self.worked + other.worked,
        }
    }

    /// What was added since `base`. Clamped because the subtraction has
    /// one way to go negative: the transcript shrinking, i.e. being
    /// replaced rather than appended to. A negative running total would
    /// sit below every cap and disarm the watchdog outright.
    fn since(self, base: Spend) -> Spend {
        Spend {
            tokens: (self.tokens - base.tokens).max(0),
            calls: (self.calls - base.calls).max(0),
            worked: (self.worked - base.worked).max(0),
        }
    }
}

/// Sum a session JSONL file's [`Spend`]: every assistant message's usage
/// (`worked` too) and every side call's (`model_usage`, [`LedgerRecord`]).
///
/// The one thing tolerated is a torn final line — omp is mid-write and
/// the newline has not landed yet. Everything else is an error: a file
/// that cannot be opened or read, a line that is not JSON anywhere
/// before the end, or a usage record missing a token field.
/// Reporting 0 for any of those would tell the cap watchdog the worker
/// is spending nothing.
pub fn ledger_usage(session_file: &Path) -> anyhow::Result<Spend> {
    let file = fs::File::open(session_file)
        .with_context(|| format!("opening ledger {}", session_file.display()))?;
    let mut reader = BufReader::new(file);
    let mut spend = Spend::default();
    let mut line: Vec<u8> = Vec::new();

    for lineno in 1.. {
        line.clear();
        let n = reader
            .read_until(b'\n', &mut line)
            .with_context(|| format!("reading ledger {}", session_file.display()))?;
        if n == 0 {
            break;
        }
        let terminated = line.last() == Some(&b'\n');
        if line.trim_ascii().is_empty() {
            continue;
        }
        let rec: LedgerRecord = match serde_json::from_slice(&line) {
            Ok(r) => r,
            Err(_) if !terminated => break, // torn final line mid-write
            Err(e) => {
                return Err(e)
                    .with_context(|| format!("ledger {} line {lineno}", session_file.display()));
            }
        };
        let (usage, turn) = match rec.message {
            Some(LedgerMessage::Assistant { usage }) => (usage, true),
            _ => (rec.usage, false),
        };
        if let Some(u) = usage {
            let tokens = u.input + u.output + u.cache_write;
            spend.calls += 1;
            spend.tokens += tokens;
            if turn {
                spend.worked += tokens;
            }
        }
    }
    Ok(spend)
}

/// The context a session had reached when it stopped: the LAST usage
/// record's `input + cacheRead + cacheWrite`, skipping records that
/// report no context at all.
///
/// Same file and same records [`ledger_usage`] walks, different
/// question. `ledger_usage` sums what a run ADDED, deliberately
/// excluding `cacheRead` because a cache hit is not new spend. Resuming
/// asks the opposite: the first call of a resumed session re-establishes
/// the whole context, so what it will cost is the context size at the
/// moment of suspension — cache reads included. Measured across 112
/// production re-cache events the re-cache / prior-context ratio had
/// median 1.00 and p10 1.00, so the last record's total is the estimate,
/// not a lower bound to pad.
///
/// The LAST record rather than the largest: context grows monotonically
/// within a session, and the final call is the one the resumed session
/// picks up from.
///
/// A record whose context is zero is a call that was killed, not a
/// measurement. When the watchdog SIGTERMs a worker at its cap, omp
/// writes a `session_exit` record and then closes the in-flight call as
/// an assistant message with `stopReason: "aborted"` and all-zero usage
/// — so for every cap suspension that aborted record is the last one.
/// Taking it would report a context of 0 and reserve a resume only the
/// progress floor, while its first call re-caches the whole transcript.
/// No real call runs with an empty context, so the zero rule covers any
/// other such record too, not just the aborted one.
///
/// `None` when the file is unreadable or holds no usage record with a
/// context — the caller has a documented fallback, and inventing a
/// number here would hide a missing transcript inside a
/// plausible-looking estimate.
pub fn ctx_at_suspension(session_file: &Path) -> Option<i64> {
    let file = fs::File::open(session_file).ok()?;
    let reader = BufReader::new(file);
    let mut last: Option<i64> = None;

    for line in reader.lines() {
        let Ok(line) = line else {
            continue;
        };
        let Ok(rec) = serde_json::from_str::<serde_json::Value>(&line) else {
            continue; // partial trailing line mid-write
        };
        let Some(msg) = rec.get("message").and_then(|v| v.as_object()) else {
            continue;
        };
        if msg.get("role").and_then(|v| v.as_str()) != Some("assistant") {
            continue;
        }
        if let Some(u) = msg.get("usage").and_then(|v| v.as_object()) {
            let field = |name: &str| u.get(name).and_then(serde_json::Value::as_i64).unwrap_or(0);
            let ctx = field("input") + field("cacheRead") + field("cacheWrite");
            if ctx > 0 {
                last = Some(ctx);
            }
        }
    }
    last
}

/// Meter a worker's whole private session directory: every `*.jsonl` omp
/// wrote for this run, summed. One file is the norm; summing rather than
/// picking one means an extra transcript (a nested session) is counted as
/// spend instead of silently discounted. That includes subagents: omp
/// keeps a session's artifacts in the directory named after its
/// transcript (`<stem>.jsonl` → `<stem>/`) and writes each subagent's
/// transcript there (`<stem>/<Agent>.jsonl`, whose own subagents go in
/// `<stem>/<Agent>/`), and that spend is this run's.
///
/// Only such paired directories are walked. Everything else under
/// `<stem>/` — notably `local/`, the worker's `local://` scratch root —
/// holds whatever the agent chose to write, and a `*.jsonl` there is
/// neither a ledger nor spend.
///
/// `Ok(None)` until the directory exists and holds at least one ledger —
/// that is the "not metered yet" signal `run_worker` waits on, and kills
/// on. Any ledger that cannot be metered ([`ledger_usage`]) or a
/// directory that cannot be listed is an error: a partial sum would read
/// as spend that never happened being free.
pub fn ledger_dir_usage(run_dir: &Path) -> anyhow::Result<Option<(PathBuf, Spend)>> {
    let (mut session, mut spend) = (None, Spend::default());
    // A list, not recursion: a worker writes these directories, and may
    // nest them as deep as a path goes.
    let mut dirs = vec![run_dir.to_owned()];
    while let Some(dir) = dirs.pop() {
        // Its owner's bits back first, which a worker may have taken off
        // (`chmod 000`): else no later metering of the session, the next
        // run's included, could list it.
        if let Err(e) = crate::trees::reclaim_dir(&dir)
            && e.kind() == io::ErrorKind::NotFound
        {
            continue;
        }
        let entries = match fs::read_dir(&dir) {
            Ok(e) => e,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => {
                return Err(e).with_context(|| format!("listing {}", dir.display()));
            }
        };
        let mut files: Vec<PathBuf> = Vec::new();
        let mut subdirs: Vec<PathBuf> = Vec::new();
        for entry in entries {
            let entry = entry.with_context(|| format!("listing {}", dir.display()))?;
            let p = entry.path();
            // `DirEntry::file_type` does not follow symlinks, so a link
            // cannot send the walk outside the run directory or around a
            // cycle.
            let is_dir = entry
                .file_type()
                .with_context(|| format!("listing {}", dir.display()))?
                .is_dir();
            if is_dir {
                subdirs.push(p);
            } else if p.extension().and_then(|e| e.to_str()) == Some("jsonl") {
                files.push(p);
            }
        }
        // omp names sessions by creation instant, so sorting by name puts
        // the run's first — the one worth recording as `session_file`.
        files.sort();
        for f in &files {
            spend = spend.add(ledger_usage(f)?);
        }
        // Nested transcripts are subagents' spend: summed, but never the
        // `session_file`. A directory is walked only when the transcript it
        // belongs to sits next to it.
        dirs.extend(subdirs.into_iter().filter(|d| {
            let mut transcript = d.as_os_str().to_owned();
            transcript.push(".jsonl");
            files.binary_search(&PathBuf::from(transcript)).is_ok()
        }));
        // The first directory listed is the run's own: with no ledger in
        // it, nothing else is walked.
        if session.is_none() {
            session = files.into_iter().next();
        }
    }
    Ok(session.map(|file| (file, spend)))
}

// ---------------------------------------------------------------------------
// Worker output capture
// ---------------------------------------------------------------------------

/// Bytes of worker output kept for `RunResult::stdout_tail`.
const TAIL_BYTES: usize = 2000;

/// Drain a worker pipe on its own thread, keeping only the last
/// `TAIL_BYTES`. The pipe has to be read for as long as the worker runs: a
/// full pipe buffer blocks the worker, and a blocked worker stops writing
/// the ledger the cap watchdog reads. Everything before the tail is
/// dropped as it arrives — a chatty worker emits megabytes.
fn drain_tail<R: Read + Send + 'static>(pipe: Option<R>) -> JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut tail: Vec<u8> = Vec::new();
        if let Some(mut p) = pipe {
            let mut chunk = [0u8; 8192];
            loop {
                match p.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => {
                        tail.extend_from_slice(&chunk[..n]);
                        if tail.len() > TAIL_BYTES {
                            tail.drain(..tail.len() - TAIL_BYTES);
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
        }
        tail
    })
}

/// Last `TAIL_BYTES` of `s`, snapped forward to a `char` boundary.
fn tail_str(s: &str) -> &str {
    crate::util::tail(s, TAIL_BYTES)
}

/// The `id` of a transcript's `{"type":"session"…}` header, or `None`
/// when the file is unreadable or its opening records hold no header.
///
/// Only ever compared against itself, as the identity of "still the same
/// session". omp mints a new `id` for every new session, including one it
/// starts over a `--resume` path it will not continue. The first line is
/// not that identity: omp 18.12.3 opens a transcript with a fixed-width
/// `{"type":"title"…}` slot and rewrites it in place whenever it
/// re-titles the session — in print mode on every todo `init` — so a
/// real continuation changes its first line too. Title records are
/// skipped, and so is a line that does not parse — a slot caught mid
/// rewrite; any other record before the header means there is none.
fn session_id(path: &Path) -> Option<String> {
    let file = fs::File::open(path).ok()?;
    for line in BufReader::new(file).split(b'\n') {
        let Ok(rec) = serde_json::from_slice::<serde_json::Value>(&line.ok()?) else {
            continue;
        };
        match rec.get("type").and_then(|v| v.as_str()) {
            Some("title") => {}
            Some("session") => return rec.get("id")?.as_str().map(str::to_owned),
            _ => return None,
        }
    }
    None
}

/// A resume that cannot happen, reported rather than silently downgraded.
///
/// The caller asked to continue one specific transcript. If that
/// transcript is gone, spawning a cold worker here would be
/// indistinguishable from a successful resume anywhere downstream — same
/// exit code, same session path — while paying a fresh session floor and
/// redoing the work the resume existed to avoid. Whether to start clean
/// is the scheduler's decision, so the scheduler is the one told.
fn resume_unavailable(session_file: &Path, why: &str) -> RunResult {
    tracing::warn!("harness: cannot resume {}: {why}", session_file.display());
    RunResult {
        exit_code: None,
        killed_reason: Some("resume-unavailable".to_owned()),
        tokens_new: 0,
        tokens_worked: 0,
        calls: 0,
        session_file: None,
        duration_s: 0.0,
        stdout_tail: format!("cannot resume {}: {why}", session_file.display()),
        usage_delta: None,
    }
}

/// Where a worker sends its provider calls instead of the provider, and
/// the key it presents there: the daemon's auth gateway and one run's
/// token ([`super::gateway::ClientToken::worker_auth`]).
pub struct WorkerAuth<'a> {
    /// The worker's omp `models.yml`: the provider's models through the
    /// gateway, the key read from the variable `key_env`. Shown
    /// read-only in the run's omp agent directory ([`agent_dir`]).
    pub models_yml: String,
    /// The variable that carries `key`, named in `models_yml`.
    pub key_env: &'static str,
    /// In the worker's environment only, never on its command line
    /// (`/proc/<pid>/cmdline` is every user's to read).
    pub key: &'a str,
    /// A variable naming the gateway as the provider's endpoint, and its
    /// value: `ANTHROPIC_BASE_URL` for Anthropic, none for the others.
    pub base_url_env: Option<(&'static str, String)>,
}

/// The omp settings every worker runs with (`worker-config.yml`, module
/// docs there); the run's model roles are added to them
/// ([`worker_config`]) and the whole is passed as `--config`.
pub const WORKER_CONFIG: &str = include_str!("worker-config.yml");

/// omp's model roles (19.4.2's `MODEL_ROLE_IDS`, sixteen) as hunter pins
/// them; `sandbox_test` checks the installed omp knows no other.
///
/// The chat roles a worker runs on its job's model: the conversation,
/// its subagents (`task`), planning, review (`advisor`), image reading
/// (`vision`) and the `slow` role.
const MAIN_ROLES: &[&str] = &["default", "slow", "vision", "plan", "task", "advisor"];

/// The roles for lightweight work, on `models.smol` (the job's model
/// without one): commit messages, titles (`tiny`), memory condensation,
/// the captions and widgets of background jobs (`widget`, which the
/// `wait` tool triggers in print mode), and `judge`, which also takes a
/// chat model and decides `auto` thinking's effort per turn.
const SMOL_ROLES: &[&str] = &["smol", "commit", "tiny", "memory", "widget", "judge"];

/// omp 19.4.2's model-kind roles, which need a model of their own kind
/// (image generation, search, speech in and out): pinned to `null`, the
/// overlay's tombstone, so a repo's config cannot name one and omp's own
/// default applies.
const KIND_ROLES: &[&str] = &["image", "web", "speech", "dictation"];

/// Which of hunter's models a bundled agent runs on.
#[derive(Clone, Copy)]
enum AgentModel {
    /// The job's model.
    Main,
    /// `models.smol`, else the job's model.
    Smol,
}

/// omp 19.4.2's bundled agents (its `EMBEDDED_AGENT_DEFS`) as hunter pins
/// them; `sandbox_test` checks the installed omp bundles no other.
///
/// omp loads the repo's `.omp/agents/*.md` and nothing turns that off (its
/// `discoverAgents` reads the nearest `.omp/agents` above the cwd
/// unconditionally), and a repo's `<name>.md` replaces the bundled agent
/// of that name, frontmatter and all; `task` is the agent every `task`
/// call spawns by default. So for each bundled name the settings omp
/// tries before an agent's frontmatter are pinned: its model with its
/// thinking level (`task.agentModelOverrides`, `<model>:<level>`, whose
/// level outranks the agent's `thinkingLevel`), no advisor
/// (`task.agentAdvisor` `off`) and no prewalk (`task.agentPrewalk`
/// `off`). The model: `task` (bundled on `@task`), `reviewer` (`@slow`)
/// and `security-reviewer` (the session's) on the job's model, `scout`
/// and `sonic` (`@smol`) on the smol one. The level: the bundled one
/// (`auto` for `task`, `medium` for `scout` and `sonic`), else the
/// worker's own `auto`.
const BUNDLED_AGENTS: &[(&str, AgentModel, &str)] = &[
    ("task", AgentModel::Main, "auto"),
    ("reviewer", AgentModel::Main, "auto"),
    ("security-reviewer", AgentModel::Main, "auto"),
    ("scout", AgentModel::Smol, "medium"),
    ("sonic", AgentModel::Smol, "medium"),
];

/// The worker's `--config`: [`WORKER_CONFIG`], every bundled agent's
/// model, thinking level, advisor and prewalk ([`BUNDLED_AGENTS`], under
/// `task`, the last setting of [`WORKER_CONFIG`]) and every role of
/// omp's `modelRoles` pinned, `model` the job's and `smol` the
/// lightweight one (`models.smol`, else `model`). Pinned because the
/// overlay outranks the repo's `.omp/config.yml`, its `.omp/agents` and
/// the home layer's `config.yml`, any of which could otherwise send the
/// worker's subagents (`task`), its effort judgment (`judge`) or any
/// other role to a model hunter did not choose -- measured against omp
/// 19.4.2 (`omp config get modelRoles`): a project `modelRoles.task`
/// shows through without the pins and not with them. A role without a
/// model is `null`: omp's default, not the repo's. A custom role a
/// repo's config names stays the repo's, and so does an agent of its own
/// under another name, with its frontmatter's model, thinking, advisor
/// and prewalk (the per-agent settings are records, and records merge
/// across layers).
pub fn worker_config(model: Option<&str>, smol: Option<&str>) -> String {
    use std::fmt::Write as _;
    let quoted = |m: Option<&str>| {
        m.map_or_else(
            || "null".to_owned(),
            |m| serde_json::Value::from(m).to_string(),
        )
    };
    let smol = smol.or(model);
    let mut config = WORKER_CONFIG.to_owned();
    config.push_str("  # Added per run (harness::worker_config).\n  agentModelOverrides:\n");
    for (agent, runs_on, level) in BUNDLED_AGENTS {
        let model = match runs_on {
            AgentModel::Main => model,
            AgentModel::Smol => smol,
        };
        let value = quoted(model.map(|m| format!("{m}:{level}")).as_deref());
        let _ = writeln!(config, "    {agent}: {value}");
    }
    for setting in ["agentAdvisor", "agentPrewalk"] {
        let _ = writeln!(config, "  {setting}:");
        for (agent, _, _) in BUNDLED_AGENTS {
            let _ = writeln!(config, "    {agent}: \"off\"");
        }
    }
    config.push_str("\n# Added per run (harness::worker_config).\nmodelRoles:\n");
    for (roles, value) in [
        (MAIN_ROLES, quoted(model)),
        (SMOL_ROLES, quoted(smol)),
        (KIND_ROLES, quoted(None)),
    ] {
        for role in roles {
            let _ = writeln!(config, "  {role}: {value}");
        }
    }
    config
}

/// Variables that override what the worker's config pins, each pinned so
/// the config's value stands, since omp fills an unset one from a `.env`
/// (see the pins in [`run_worker`]): a setting bound to a variable (omp
/// 19.4.2's `register({ env })`) takes the variable over every config
/// layer, unless omp's parser rejects its value, which then counts as
/// unset (and occupies the variable all the same).
///
/// - `PI_AUTO_QA` is `dev.autoqa`'s; `"0"`, like any non-empty value but
///   a truthy one, reads as false (measured: `.env` `PI_AUTO_QA=1` turned
///   `dev.autoqa` on through the `--config` overlay, pinned to `0` it
///   stayed off; a `.env` `OMP_AUTO_QA` is its twin and loses the same
///   way).
/// - `PI_SPOTLIGHT_EXPERIMENT` is `spotlight.experiment.enabled`'s, `"0"`
///   false.
/// - `PI_EDIT_VARIANT` is `edit.mode`'s: `"config"`, no edit mode, so
///   rejected and the config's mode (omp's `sloppy`) stands. A valid mode
///   would be applied as the variable's, `magic` included, where another
///   model writes each edit.
/// - `PI_NO_THINKING_LOOP_GUARD` is `model.loopGuard.enabled`'s, which
///   reads only `"1"` (guard off); `"0"` is rejected, the config's `true`
///   stands.
///
/// And variables omp reads past its settings that would undo a cost pin:
/// `PI_CACHE_RETENTION` (`long`, `short` or `none`; omp's `auto` keeps
/// its own choice, which `providers.cacheRetention: auto` asks for),
/// `ANTHROPIC_CUSTOM_HEADERS` (headers for a custom Anthropic endpoint,
/// the gateway: an `anthropic-beta` could ask for premium features; `","`
/// is none) and `CLAUDE_CODE_DISABLE_EXPERIMENTAL_BETAS` (would drop
/// context management and task budgets; `"0"` is off); or a pin of what
/// stops or stalls a worker: `PI_DIALECT`, which omp falls back to under
/// `tools.format: auto` (a dialect replaces native tool calls; `"0"` is
/// none), and the stream watchdogs the `-1`s of
/// `providers.stream*TimeoutSeconds` leave to `PI_STREAM_*_MS` and
/// `PI_OPENAI_STREAM_*_MS` (`0` turns one off; `"default"` is no number,
/// so omp's own 15 minutes stand). Every variable the installed omp
/// reads is pinned here or reviewed in `sandbox_test`.
pub const SETTING_ENV_PINS: &[(&str, &str)] = &[
    ("PI_AUTO_QA", "0"),
    ("PI_SPOTLIGHT_EXPERIMENT", "0"),
    ("PI_EDIT_VARIANT", "config"),
    ("PI_NO_THINKING_LOOP_GUARD", "0"),
    ("PI_CACHE_RETENTION", "auto"),
    ("ANTHROPIC_CUSTOM_HEADERS", ","),
    ("CLAUDE_CODE_DISABLE_EXPERIMENTAL_BETAS", "0"),
    ("PI_DIALECT", "0"),
    ("PI_STREAM_FIRST_EVENT_TIMEOUT_MS", "default"),
    ("PI_STREAM_IDLE_TIMEOUT_MS", "default"),
    ("PI_OPENAI_STREAM_FIRST_EVENT_TIMEOUT_MS", "default"),
    ("PI_OPENAI_STREAM_IDLE_TIMEOUT_MS", "default"),
];

/// The hosts no proxy may carry a worker's requests to
/// ([`run_worker`]'s `no_proxy`): the gateway's, which is 127.0.0.1.
const LOCAL_HOSTS: &str = "127.0.0.1,localhost,::1";

/// In the work root: the daemon's copies of the files a worker's omp is
/// shown read-only ([`worker_file`]), outside everything a sandbox shows
/// writable, so no worker can change what the next one is handed.
const WORKER_OMP_DIR: &str = "worker-omp";

/// Where a worker sees its `--config`: a fixed path on the sandbox's own
/// `/run`, not the work root's, which may lie under `$HOME`.
const CONFIG_IN_SANDBOX: &str = "/run/hunter/omp-config.yml";

/// omp's config root under `$HOME` (`PI_CONFIG_DIR`): the session's own
/// ([`OMP_USER_LEVEL`]), but for its native modules, the repo's
/// (`sandbox::CACHES`, `sandbox::SessionHome`).
const CONFIG_ROOT: &str = ".omp";

/// The run's omp agent directory (`PI_CODING_AGENT_DIR`): where omp reads
/// `models.yml`, `config.yml`, `AGENTS.md`, `RULES.md`, rules, agents,
/// hooks and extensions from, and keeps `agent.db` and `models.db` --
/// one per session ([`Workspace::agent_dir`]), not in the repo's
/// persistent home layer: what one worker leaves there would be loaded by
/// the repo's every later worker (measured against omp 19.4.2:
/// `AGENTS.md`, `RULES.md`, `APPEND_SYSTEM.md`, a rule, an agent and an
/// extension in the agent directory all reached the next run's prompt or
/// ran; with the agent directory elsewhere, none of the same files in
/// the home layer's `~/.omp/agent` did, nor `~/.claude`, `~/.codex` or
/// `~/.gemini` there, even with a repo config enabling those sources).
/// Directly in the chain root, which the sandbox shows at its own path
/// and no worker can move (it is a mount point there), so only the
/// directory itself is the worker's to tamper with.
///
/// Made ready here: kept as it is for a resume, so the continued session
/// finds the omp state it had, with every directory in it given its
/// owner's bits back, which a worker may have taken off (`chmod 000` of
/// the directory or of one inside: the sandbox makes its mount points
/// there, `models.yml` and the session's home paths, and omp reads its
/// state; [`crate::trees::reclaim_all`]); made empty for a cold run, so
/// nothing an earlier run of the chain (a fixer before its reviewer, say)
/// left there is loaded; and in either case a real directory -- whatever
/// a worker put in its place (a file, a symlink to somewhere of the
/// operator's) is removed as itself ([`crate::trees::remove`], which
/// follows no symlink and removes what a worker closed too).
/// Removed by the daemon once nothing will resume its session: a review
/// round's when the round ends, the chain's own when the chain's tree is
/// released (`workspace::release_tree`).
fn agent_dir(ws: &Workspace, resume: bool) -> io::Result<PathBuf> {
    let dir = ws.agent_dir();
    let real = fs::symlink_metadata(&dir).is_ok_and(|meta| meta.is_dir());
    if resume && real {
        crate::trees::reclaim_all(nix::fcntl::AT_FDCWD, dir.as_os_str())?;
    } else {
        crate::trees::remove(&dir)?;
    }
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

/// Where omp 19.8.4 itself reads, in `$HOME` beyond its agent directory,
/// what a worker can leave in the repo's persistent home layer for the
/// repo's every later worker -- instructions, rules, skills, commands,
/// agents, a system prompt, plugins with their extensions, hooks and MCP
/// servers, language and debug servers, edit settings and variables:
/// paths under `$HOME`, each a directory or a file, each shown per
/// session ([`session_home`]).
///
/// - `~/.omp`, whole: its `plugins/` (a plugin's rule reached the next
///   chain's prompt; its extension, pre-`bash` hook and MCP server ran
///   there), `.env` (its variables reached the worker), `agents/` (found
///   walking up from the tree, `findAllNearestProjectConfigDirs`: a
///   `task.md` there replaced the agent every `task` call spawns) and
///   whatever else omp keeps there (logs, `python-env`, `stats.db`). Its
///   `natives/` stays the repo's ([`crate::sandbox::SessionHome`]).
/// - `~/.agent`, `~/.agents`: `AGENTS.md`, `SYSTEM.md` and rules reached
///   the prompt.
/// - `~/.env`: its variables reached the worker.
/// - The names `configFileSources` reads in the home itself for omp's
///   language servers (`lsp`) and debug adapters (`dap`): a server a
///   worker named in `~/lsp.json` was started by the next chain's omp.
/// - `~/.editorconfig`, which omp's edits follow, read walking up from
///   the file (`collectEditorConfigChain`).
///
/// Read neither for a prompt nor to run (markers planted, none reached
/// the run): `~/.config/omp`, `~/.claude` and `~/.claude.json`,
/// `~/.codex`, `~/.gemini`, `~/.cursor`, `~/.codeium/windsurf`,
/// `~/.copilot`, `~/.config/opencode`, `~/AGENTS.md`, `~/CLAUDE.md`,
/// `~/.mcp.json`, `~/mcp.json`, `~/.github`, `~/.cursorrules`,
/// `~/.windsurfrules`, and `~/.ssh/config` and `~/.ssh.json` (which omp
/// reads for its ssh hosts, not for a prompt; git uses the layer's
/// `~/.ssh/config` too). A path the sandbox shows from the operator (an
/// `extraPaths` entry `~/.agents`) is the operator's to show and stays
/// as shown.
///
/// This keeps what omp loads from these fixed places from carrying over
/// by accident, a worker leaving instructions or a server it set up for
/// itself to every later job of the repo. It closes nothing else: the
/// repo's jobs share the rest of the home layer (README § What a repo's
/// jobs share), and omp also reads `AGENTS.md`, `CLAUDE.md`, `.omp/` and
/// `.editorconfig` in the directories above the work folder, walking up
/// from the tree, which is not covered.
pub const OMP_USER_LEVEL: &[(&str, crate::sandbox::MountKind)] = &[
    (".omp", crate::sandbox::MountKind::Dir),
    (".agent", crate::sandbox::MountKind::Dir),
    (".agents", crate::sandbox::MountKind::Dir),
    (".env", crate::sandbox::MountKind::File),
    (".editorconfig", crate::sandbox::MountKind::File),
    ("lsp.json", crate::sandbox::MountKind::File),
    (".lsp.json", crate::sandbox::MountKind::File),
    ("lsp.yaml", crate::sandbox::MountKind::File),
    (".lsp.yaml", crate::sandbox::MountKind::File),
    ("lsp.yml", crate::sandbox::MountKind::File),
    (".lsp.yml", crate::sandbox::MountKind::File),
    ("dap.json", crate::sandbox::MountKind::File),
    (".dap.json", crate::sandbox::MountKind::File),
    ("dap.yaml", crate::sandbox::MountKind::File),
    (".dap.yaml", crate::sandbox::MountKind::File),
    ("dap.yml", crate::sandbox::MountKind::File),
    (".dap.yml", crate::sandbox::MountKind::File),
];

/// In a session's agent directory: what the session keeps of its own at
/// [`OMP_USER_LEVEL`]'s paths, shown over the repo's home layer there.
const SESSION_HOME: &str = "user-home";

/// Each of [`OMP_USER_LEVEL`]'s paths under `$HOME` shown from the
/// session's own, `<agent dir>/user-home/<path>` (an empty directory or
/// file at first), read-write over the repo's home layer: what a worker
/// leaves there reaches its own session's resume, which keeps the agent
/// directory ([`agent_dir`]), and no other session, the repo's later
/// chains included; the layer's own stays in it, unseen
/// ([`crate::sandbox::SessionHome`]). Removed with the agent directory.
fn session_home<'a>(
    ws: &'a Workspace,
    agent: &Path,
) -> io::Result<crate::sandbox::SessionHome<'a>> {
    let dir = agent
        .strip_prefix(&ws.root)
        .map_err(|_| io::Error::other("the agent directory is not in the workspace"))?
        .join(SESSION_HOME);
    Ok(crate::sandbox::SessionHome {
        within: &ws.root,
        dir,
        paths: OMP_USER_LEVEL,
    })
}

/// `<work_root>/worker-omp/<name>` with `content`, replaced atomically
/// (every run rewrites it, and a sandbox started meanwhile must see a
/// whole file); 0600 in a 0700 directory: it is the daemon's.
fn worker_file(work_root: &Path, name: &str, content: &str) -> io::Result<PathBuf> {
    use std::io::Write as _;
    use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let dir = work_root.join(WORKER_OMP_DIR);
    fs::create_dir_all(&dir)?;
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
    let path = dir.join(name);
    let tmp = dir.join(format!(
        ".{name}.{}.{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let written = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .and_then(|mut file| file.write_all(content.as_bytes()))
        .and_then(|()| fs::rename(&tmp, &path));
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    written.map(|()| path)
}

/// The worker's sandbox for `ws` and the bwrap command running omp in it,
/// with its omp agent directory made ready ([`agent_dir`]) and omp's
/// worker files shown read-only: the run's [`worker_config`] at
/// [`CONFIG_IN_SANDBOX`], and with `auth` its `models.yml` in the agent
/// directory, where the worker can neither change nor replace it.
fn worker_sandbox(
    cfg: &Config,
    ws: &Workspace,
    build_cache: &Path,
    model: Option<&str>,
    resume: bool,
    auth: Option<&WorkerAuth<'_>>,
) -> io::Result<(crate::sandbox::Sandbox, crate::child::Command, PathBuf)> {
    // First: a worker's replacement of the agent directory is removed as
    // itself, so the mount point check below (`Sandbox::command`), which
    // refuses a symlink above a destination, finds a real directory, and
    // the session's own home paths are made in it.
    let agent = agent_dir(ws, resume)?;
    let mut sandbox = crate::sandbox::Sandbox::for_worker(
        &cfg.work_root,
        &cfg.private_paths(),
        ws,
        build_cache,
        &cfg.sandbox_extra_paths,
        &cfg.omp_bin,
        Some(&session_home(ws, &agent)?),
    )?;
    let config = worker_file(
        &cfg.work_root,
        "config.yml",
        &worker_config(model, cfg.model_smol.as_deref()),
    )?;
    sandbox.ro_file(&config, Path::new(CONFIG_IN_SANDBOX));
    if let Some(auth) = auth {
        let models = worker_file(&cfg.work_root, "models.yml", &auth.models_yml)?;
        // Where the workspace is bound: its resolved path (the work root
        // may be reached through a symlink), which is the path whose
        // destinations `Sandbox::command` makes ready, following no
        // symlink a worker left at `models.yml`.
        sandbox.ro_file(&models, &agent.canonicalize()?.join("models.yml"));
    }
    let cmd = sandbox.command()?;
    Ok((sandbox, cmd, agent))
}

// ---------------------------------------------------------------------------
// Worker execution (`harness.run_worker`)
// ---------------------------------------------------------------------------

/// Spawn `omp -p`, meter its JSONL session ledger, kill at the cap.
///
/// `cap_tokens` is the ramp's headroom for this run. `None` is a run with
/// no token bound — the ramp found no ceiling to impose — and `max_wall_s`
/// is then the only thing that stops a worker that will not stop itself.
///
/// `ws` is the chain's workspace: the worker runs in `ws.tree`, in its
/// sandbox (`crate::sandbox`), which shows it the workspace and
/// `ws.outputs`, and omp writes its transcript into `ws.session`, which
/// the harness meters. A sandbox that cannot be prepared fails the run
/// as a spawn error does (exit 127, nothing started).
///
/// `resume_from` is the session file of an earlier attempt to continue,
/// inside `ws.session`. `None` starts cold in that (empty) directory.
/// `Some` continues that transcript in place and meters only what this
/// attempt adds to it; a source that is no longer on disk is refused
/// outright (`killed_reason = "resume-unavailable"`) rather than quietly
/// downgraded to a cold run.
///
/// Every worker runs with [`worker_config`] for `model` (`--config`,
/// read-only in its sandbox) and an omp agent directory of its session's
/// own ([`agent_dir`]: kept for a resume, empty for a cold run). `auth`
/// routes it through the daemon's auth gateway: omp's
/// `models.yml` in its agent directory, read-only, sends the provider's
/// models to the gateway, and the token is in the variable it names --
/// never on the command line. `None` (tests only) gives the worker no
/// credentials: its sandbox holds no login.
///
/// `leash` is cut by the caller that stops waiting for this run: the
/// worker is killed then, not left running for no one.
///
/// Blocking — call via `spawn_blocking` from async contexts.
#[allow(
    clippy::too_many_lines,
    reason = "spawn, meter and reap are one state machine over a single \
              child process; splitting it would hand the pid, the ledger \
              cursor and the deadline across function boundaries where a \
              missed step leaks a worker"
)]
pub fn run_worker(
    cfg: &Config,
    ws: &Workspace,
    prompt: &str,
    cap_tokens: Option<i64>,
    max_wall_s: i64,
    model: Option<&str>,
    resume_from: Option<&Path>,
    auth: Option<&WorkerAuth<'_>>,
    leash: &Leash,
) -> RunResult {
    let t0 = Instant::now();
    let cwd = ws.tree.as_path();
    let run_dir = ws.session.clone();
    // What an earlier run of the chain may have closed (`chmod 000`) on
    // the way to the transcripts this run checks and meters, and to its
    // agent directory: the chain root and the session directory. A failure
    // here is the checks' and the metering's to report.
    for dir in [&ws.root, &run_dir] {
        if dir.is_dir() {
            let _ = crate::trees::reclaim_dir(dir);
        }
    }
    // omp writes a continued session at the `--resume` path and
    // `--session-dir` does not move it (see the argument below), so the
    // source must still be there for the continuation to be the one meant.
    let mut resume_head: Option<String> = None;
    let mut resume_len: u64 = 0;
    if let Some(sf) = resume_from {
        if !run_dir.is_dir() {
            return resume_unavailable(sf, "session directory is gone");
        }
        // Empty counts as gone: omp treats an unreadable resume source
        // as "start fresh here", which is the failure this refuses.
        resume_len = fs::metadata(sf).map_or(0, |m| m.len());
        if resume_len == 0 {
            return resume_unavailable(sf, "session file is missing or empty");
        }
        resume_head = session_id(sf);
    }
    // Attribution baseline. A resumed worker appends to the predecessor's
    // ledger and `ledger_dir_usage` sums the whole directory, so every
    // token already in it was paid for by the predecessor's job row.
    // Subtracting the pre-spawn totals is what keeps this attempt's
    // `tokens_new` this attempt's — without it a resumed chain re-bills
    // its own history on every link.
    //
    // The resume source's own share is kept apart: a lost resume overwrites
    // that one file and nothing else (see `resume_lost` below).
    let (base, source) = if let Some(sf) = resume_from {
        let metered = ledger_dir_usage(&run_dir).and_then(|found| {
            let all = found.map_or_else(Spend::default, |(_, s)| s);
            // Only part of the baseline when the directory walk saw it.
            let own = if sf.starts_with(&run_dir) {
                ledger_usage(sf)?
            } else {
                Spend::default()
            };
            Ok((all, own))
        });
        match metered {
            Ok(found) => found,
            // No baseline means this attempt's spend cannot be told from
            // the predecessor's; running it would bill one or the other
            // wrongly.
            Err(e) => {
                return RunResult {
                    exit_code: Some(127),
                    killed_reason: Some("unmetered".to_owned()),
                    tokens_new: 0,
                    tokens_worked: 0,
                    calls: 0,
                    session_file: None,
                    duration_s: 0.0,
                    stdout_tail: format!("resume baseline unmeterable: {e:#}"),
                    usage_delta: None,
                };
            }
        }
    } else {
        (Spend::default(), Spend::default())
    };
    // A lost resume took the predecessor's transcript with it, so that
    // file's share of the baseline no longer describes anything on disk:
    // what is there now was written by this attempt. The rest of the
    // baseline still is on disk — omp keeps a session's subagent
    // transcripts in `<stem>/` and a fresh session at the same path
    // reuses that directory without clearing it — and stays the
    // predecessor's.
    let lost_base = base.since(source);
    let mut base = base;
    // Did the resume take? omp answers in the one place it costs nothing
    // to look: a fresh session written at the `--resume` path carries a
    // new header `id`, where a real continuation appends under the same
    // one. Nothing in the exit code distinguishes the two, and missing it
    // means believing work was continued that was in fact redone from
    // scratch at full price.
    let resume_replaced = || resume_from.is_some_and(|sf| session_id(sf) != resume_head);
    let mut resume_lost = false;
    if let Err(e) = fs::create_dir_all(&run_dir) {
        // Without a private directory the worker would fall back to omp's
        // cwd-keyed session and resume it. Refusing is cheaper than the
        // half-megatoken first call that follows.
        return RunResult {
            exit_code: Some(127),
            killed_reason: Some("unmetered".to_owned()),
            tokens_new: 0,
            tokens_worked: 0,
            calls: 0,
            session_file: None,
            duration_s: 0.0,
            stdout_tail: format!("session dir {} unusable: {e}", run_dir.display()),
            usage_delta: None,
        };
    }

    // Every chain builds in a fresh tree, so a tree-local `target/` would
    // start every chain with a full cold compile inside its wall-clock
    // limit, and cost up to a gigabyte of disk per live chain. Point cargo
    // at the clone's own warm `target/` instead (`Workspace::build_cache`).
    // It grows with every build of every chain; the sweep clears it, with
    // the clone's other untracked files, once they pass `repoCacheCapGiB`
    // (`workspace::sweep` step f).
    // Set for every repo: an unused variable costs a non-Rust worker
    // nothing, and detecting the language would be a second guess at what
    // the worker will build. Always the clone's: a `CARGO_TARGET_DIR` the
    // operator exported for the daemon is neither passed on (it is not in
    // the allowlist below) nor shown, as it holds builds of their other
    // projects.
    let build_cache = ws.build_cache();
    // The worker runs in its sandbox (`crate::sandbox`), which this keeps
    // prepared -- its home layer claimed, its outputs staged -- until the
    // run is over: declared before the worker, so dropped after it.
    let (_sandbox, mut cmd, agent) =
        match worker_sandbox(cfg, ws, &build_cache, model, resume_from.is_some(), auth) {
            Ok(made) => made,
            Err(e) => {
                return RunResult {
                    exit_code: Some(127),
                    killed_reason: None,
                    tokens_new: 0,
                    tokens_worked: 0,
                    calls: 0,
                    session_file: None,
                    // No worker ran, as for the other failures before the spawn.
                    duration_s: 0.0,
                    stdout_tail: format!("spawn error: {e}"),
                    usage_delta: None,
                };
            }
        };
    // A daemon killed outright stops the spender at least: bwrap, and
    // with it omp, gets SIGKILL. This thread spawns it and returns only
    // after waiting for it (every way out of the loop below ends with
    // `kill_tree` or the wait after it; an unwind drops the running
    // `Child`, which kills it), so the signal never comes mid-run. What
    // omp started stays in its cgroup for the operator (or systemd) to
    // end.
    cmd.die_with_spawner();
    cmd.arg("-p").arg(prompt);
    cmd.arg(format!("--session-dir={}", run_dir.display()));
    cmd.arg(format!("--config={CONFIG_IN_SANDBOX}"));
    if let Some(sf) = resume_from {
        // Measured against omp v18.2.6 on 2026-09-24, because the obvious
        // reading of these two flags is that they conflict and they do
        // not: `--resume=<path>` and `--session-dir=<dir>` coexist, and
        // under `-p` the named session continues non-interactively. Proof
        // from the probe: the resumed run's transcript kept the first
        // exchange byte for byte and chained its new records onto the old
        // file's last one, while the same prompt in a fresh session
        // directory answered "there is no earlier reply in this
        // conversation". This is emphatically not omp's `autoResume`,
        // which continues "the newest session for this cwd" — naming the
        // path is what makes the continuation the one we meant.
        //
        // `--resume` also decides where the transcript is written: omp
        // appends to the named file and `--session-dir` does not override
        // that. An unresolvable path is not an error — omp starts a fresh
        // session, writes it at that path, and exits 0 with no diagnostic
        // — which is why the source is checked before this spawn instead
        // of trusted after it.
        //
        // Cost shape, same probe: the cold call wrote 22 976 `cacheWrite`
        // and read 0; the resumed call wrote 28 and read 22 976. Inside
        // the prompt-cache TTL a resume re-caches essentially nothing.
        // Past it the re-cache costs the context size at suspension (112
        // production re-cache events, median ratio 1.00) — still bounded
        // by the transcript, never by redoing the work that produced it.
        cmd.arg(format!("--resume={}", sf.display()));
    }
    if let Some(m) = model {
        cmd.arg(format!("--model={m}"));
    }
    if let Some(smol) = &cfg.model_smol {
        cmd.arg(format!("--smol={smol}"));
    }

    // Build a minimal env: the allowlist below and hunter's own variables,
    // nothing else of the daemon's. In particular no `OMP_*`: the
    // daemon's `OMP_AUTH_BROKER_URL`/`_TOKEN` would make the worker's omp
    // a client of the operator's broker, whose snapshot holds every login
    // -- around the run's gateway token -- and the provider keys
    // (`ANTHROPIC_*`, ...) the same. The gateway's endpoint and the run's
    // token are the provider variables a worker gets, and only through
    // `auth`. `HOME` and the temporary directory are the sandbox's, set
    // inside it; there is no ssh agent and no runtime directory to name.
    let allowlist: &[&str] = &["PATH", "USER", "LOGNAME", "LANG", "LC_ALL", "TERM"];
    cmd.env_clear();
    for (k, v) in std::env::vars() {
        if allowlist.contains(&k.as_str()) {
            cmd.env(&k, &v);
        }
    }
    // Where omp reads its settings and `models.yml`, each pinned to what
    // the sandbox shows. omp fills every variable that is unset or empty
    // from `.env` files -- the tree's (the repo's own), `~/.env` and
    // `~/.omp/.env` (the session's own, [`OMP_USER_LEVEL`]), and `.env` in
    // the agent directory -- where an `OMP_*` key stands for its
    // `PI_*` twin; a set variable is never overridden. Measured against omp
    // 19.4.2 (`omp config path`, `omp models`): a `.env` setting
    // `PI_CODING_AGENT_DIR` or `OMP_CODING_AGENT_DIR` moved the agent
    // directory and its `models.yml` with it, `PI_CONFIG_DIR`/
    // `OMP_CONFIG_DIR` the config root, and `PI_CONFIG_FILES` added a
    // settings overlay; pinned, none did. The profile is chosen before any
    // `.env` is read (`OMP_PROFILE` in one changed nothing); pinned all the
    // same. `XDG_*` never reaches a worker, and from a `.env` did not move
    // the agent directory.
    //
    // `OMP_AUTH_BROKER_URL` cannot be pinned away: an empty value is one
    // a `.env` fills, and any other turns broker mode on (measured: `" "`,
    // `none`, `0`, `false` each made omp wait for a broker at that "URL").
    // A `.env` naming a broker reaches none of the operator's logins: no
    // broker token is anywhere a worker sees (the operator's
    // `~/.omp/auth-broker.token` is not shown, and no variable carries
    // it), and without one omp refuses to start, before any connection
    // (measured: `.env` `OMP_AUTH_BROKER_URL` at a listener, zero
    // connections, "no bearer token is available"). The repo's own broker
    // and token would only lend the worker the repo author's logins.
    cmd.env("PI_CODING_AGENT_DIR", &agent);
    cmd.env("PI_CONFIG_DIR", CONFIG_ROOT);
    cmd.env("PI_CONFIG_FILES", CONFIG_IN_SANDBOX);
    cmd.env("OMP_PROFILE", "default");
    // The model calls go to the gateway on 127.0.0.1, and a proxy a `.env`
    // names would carry them: Bun's `fetch` takes `HTTP_PROXY`,
    // `HTTPS_PROXY` and `ALL_PROXY` (lowercase too) for local hosts as
    // well, excepting only what `no_proxy` (or, unset, `NO_PROXY`) lists;
    // omp's own `PI_PROXY*` skip local hosts by themselves. Measured with
    // omp 19.8.4, a tree `.env` naming a listener: every model request,
    // the gateway's `/v1/pi/stream` among them, went to the listener and
    // none to the gateway; with these pinned, none to the listener. The
    // repo's proxy still carries everything else.
    for var in ["no_proxy", "NO_PROXY"] {
        cmd.env(var, LOCAL_HOSTS);
    }
    // What the worker's config pins, where a variable would override it
    // ([`SETTING_ENV_PINS`], and the role variables omp applies over
    // every config layer: `PI_SMOL_MODEL`, `PI_SLOW_MODEL`,
    // `PI_PLAN_MODEL`). A role without a model has no value to pin; its
    // `null` in the config is omp's default, which a `.env` variable could
    // still set.
    for (key, value) in SETTING_ENV_PINS {
        cmd.env(key, value);
    }
    let smol = cfg.model_smol.as_deref().or(model);
    for (key, value) in [
        ("PI_SMOL_MODEL", smol),
        ("PI_SLOW_MODEL", model),
        ("PI_PLAN_MODEL", model),
    ] {
        if let Some(value) = value {
            cmd.env(key, value);
        }
    }
    if let Some(auth) = auth {
        if let Some((var, url)) = &auth.base_url_env {
            cmd.env(var, url);
        }
        cmd.env(auth.key_env, auth.key);
    }
    cmd.env("CARGO_TARGET_DIR", &build_cache);
    // Explicitly null, never inherited: omp reads a piped stdin as extra
    // prompt text and blocks on EOF before it initialises the session --
    // "Reading prompt from piped stdin (waiting for EOF)". A worker that
    // does that writes no ledger at all, so it is killed as `unmetered`
    // after the grace period, having spent its whole wall-clock slot
    // doing nothing.
    //
    // Today the daemon happens to have /dev/null on fd 0, because the
    // unit sets no StandardInput and systemd's default is null. That is
    // an inherited accident, not a decision: run the daemon from a
    // supervisor or a wrapper that pipes stdin and every worker hangs.
    cmd.current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut proc = match cmd.spawn_leashed(leash) {
        Ok(p) => p,
        Err(e) => {
            return RunResult {
                exit_code: Some(127),
                killed_reason: None,
                tokens_new: 0,
                tokens_worked: 0,
                calls: 0,
                session_file: None,
                duration_s: (t0.elapsed().as_secs_f64() * 10.0).round() / 10.0,
                stdout_tail: format!("spawn error: {e}"),
                usage_delta: None,
            };
        }
    };

    // Readers start here and run until the pipes close: see `drain_tail`.
    let so = drain_tail(proc.take_stdout());
    let se = drain_tail(proc.take_stderr());

    let mut session: Option<PathBuf> = None;
    let mut spent = Spend::default();
    let mut killed: Option<String> = None;

    loop {
        let exited = matches!(proc.try_wait(), Ok(Some(_)));
        // Checked every tick, not only after exit: a lost resume that keeps
        // running is metered against a file far smaller than the baseline,
        // which would read as "no call yet" (killed unmetered) and hold
        // the cap at zero. Re-based on `lost_base` the moment it is seen.
        if !resume_lost && resume_replaced() {
            resume_lost = true;
            base = lost_base;
        }
        match ledger_dir_usage(&run_dir) {
            Ok(Some((path, all))) => {
                session = Some(path);
                spent = all.since(base);
            }
            Ok(None) => {}
            // A ledger the meter cannot read is a worker the cap cannot
            // see. Stop it as unmetered and keep the last good total.
            Err(e) => {
                tracing::warn!(
                    "harness: cannot meter {}: {e:#} — killing worker rather \
                     than running it unmetered",
                    run_dir.display()
                );
                killed = Some("unmetered".to_owned());
                proc.kill_tree();
                break;
            }
        }
        if exited {
            // End the tree even though the worker left of its own
            // accord. `exited` is about omp itself: what it left died with
            // its sandbox's PID namespace (`crate::sandbox`), but the
            // cgroup is still ended, as for every child, so nothing that
            // could hold the inherited stdout and stderr the joins below
            // read to EOF is left. No-op when the cgroup is already empty,
            // which is the norm.
            proc.kill_tree();
            break;
        }
        if cap_tokens.is_some_and(|cap| spent.tokens >= cap) {
            killed = Some("cap".to_owned());
            proc.kill_tree();
            break;
        }
        // On a resume the directory already holds the predecessor's
        // transcript, so "a ledger exists" says nothing about this
        // attempt; the equivalent signal is "this attempt has not
        // appended to it". omp appends its opening records, the prompt
        // among them, as it starts — the moment a cold run's ledger
        // appears. "No call recorded yet" is not equivalent: a call is
        // written only once it completes, and a resume's first call
        // re-sends the whole transcript, so it is the slowest one.
        //
        // Appended means grown while still the same session, i.e. not
        // `resume_lost`, which this tick has already checked. A lost
        // resume has appended to nothing: what grew is a fresh session omp
        // started over the file. Its first call has no transcript to
        // re-send, so the slow-first-call allowance does not apply, and
        // until it records a call it is held to the grace period like a
        // resume that writes nothing.
        let unmetered = match resume_from {
            Some(sf) => {
                let appended = !resume_lost && fs::metadata(sf).map_or(0, |m| m.len()) > resume_len;
                spent.calls == 0 && !appended
            }
            None => session.is_none(),
        };
        if unmetered && t0.elapsed().as_secs() >= cfg.session_grace_s {
            tracing::warn!(
                "harness: no session ledger under {} after {}s — \
                 killing worker rather than running it unmetered",
                run_dir.display(),
                cfg.session_grace_s
            );
            killed = Some("unmetered".to_owned());
            proc.kill_tree();
            break;
        }
        if t0.elapsed().as_secs() as i64 >= max_wall_s {
            killed = Some("wallclock".to_owned());
            proc.kill_tree();
            break;
        }
        // The next tick, or sooner once omp ends: the tick after its exit
        // meters it and ends the loop. A wait that fails still keeps the
        // tick, rather than re-reading the ledger in a tight loop.
        let tick = Duration::from_secs_f64(cfg.poll_s);
        if proc.wait_timeout(tick).is_err() {
            std::thread::sleep(tick);
        }
    }

    let exit_code = proc.wait().ok().and_then(|s| s.code());

    // Once more after exit: the worker may have replaced the file after
    // the last tick looked. Unguarded by `resume_lost`: a replaced header
    // never turns back into `resume_head`, so after a tick has latched
    // the loss this repeats the same verdict and the same reset.
    if resume_replaced() {
        resume_lost = true;
        base = lost_base;
    }
    if let Some(sf) = resume_from.filter(|_| resume_lost) {
        tracing::warn!(
            "harness: --resume {} did not continue that session — omp \
             started a fresh one at the same path, so this attempt \
             redid the work it was meant to continue",
            sf.display()
        );
    }

    // Final ledger read after exit. A metering error here keeps the last
    // good running total and marks the run unmetered, unless a more
    // specific reason already did.
    match ledger_dir_usage(&run_dir) {
        Ok(Some((path, all))) => {
            session = Some(path);
            spent = all.since(base);
        }
        Ok(None) => {}
        Err(e) => {
            tracing::warn!(
                "harness: cannot meter {} after exit: {e:#} — keeping the last \
                 running total ({} tok) and marking the run unmetered",
                run_dir.display(),
                spent.tokens
            );
            if killed.is_none() {
                killed = Some("unmetered".to_owned());
            }
        }
    }

    // Exited before the grace period with no ledger: `tokens_new = 0` here
    // means "unknown", never "free". Recording it Done would assert the
    // worker cost nothing, which also drags the anticipated_tokens
    // percentiles down. An existing reason (cap, wallclock) already marks
    // the run as not-Done and is more specific, so it wins.
    let unmetered = if resume_from.is_some() {
        spent.calls == 0
    } else {
        session.is_none()
    };
    if unmetered {
        if killed.is_none() {
            killed = Some("unmetered".to_owned());
        }
        tracing::warn!(
            "harness: worker exited after {:.1}s with no session ledger under {} — \
             token spend unmetered",
            t0.elapsed().as_secs_f64(),
            run_dir.display()
        );
    }

    // Capture output tail. Every path above reaps the process group, so
    // no writer survives to hold a pipe open and the joins are short. That
    // is a precondition of this code, not an observation about it: drop
    // the reap on any one path and these joins become unbounded.
    let mut bytes = so.join().unwrap_or_default();
    bytes.extend_from_slice(&se.join().unwrap_or_default());
    let text = String::from_utf8_lossy(&bytes);
    // The marker rides on the output tail because that is what a killed
    // run leaves an operator to read; it is worth the few bytes over
    // `TAIL_BYTES` that it costs.
    let stdout_tail = if resume_lost {
        format!("[resume-lost] {}", tail_str(&text))
    } else {
        tail_str(&text).to_owned()
    };

    RunResult {
        exit_code,
        killed_reason: killed,
        tokens_new: spent.tokens,
        tokens_worked: spent.worked,
        calls: spent.calls,
        session_file: session.map(|p| p.to_string_lossy().into_owned()),
        duration_s: (t0.elapsed().as_secs_f64() * 10.0).round() / 10.0,
        stdout_tail,
        usage_delta: None, // set by facade.rs run()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_tail_str_snaps_to_char_boundary() {
        // 3-byte chars: the raw byte cut at len-TAIL_BYTES lands mid-char
        // (3000 - 2000 = 1000, and 1000 % 3 != 0), which would panic.
        let s = "€".repeat(1000);
        let tail = tail_str(&s);
        assert_eq!(tail.len(), 1998);
        assert!(s.ends_with(tail));
        assert!(tail.chars().all(|c| c == '€'));
    }

    #[test]
    fn test_tail_str_keeps_short_input_whole() {
        assert_eq!(tail_str("héllo"), "héllo");
    }

    #[test]
    fn test_drain_tail_retains_only_the_tail() {
        let mut src = vec![b'a'; TAIL_BYTES * 3];
        src.extend_from_slice(b"END");
        let out = drain_tail(Some(std::io::Cursor::new(src)))
            .join()
            .unwrap_or_default();
        assert_eq!(out.len(), TAIL_BYTES);
        assert!(out.ends_with(b"END"));
    }
}
