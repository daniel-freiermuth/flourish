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

/// omp 19.4.2's model roles (its `MODEL_ROLE_IDS`), as hunter pins them:
/// chat roles on the job's model, the lightweight ones on `models.smol`,
/// the model-kind ones `null`.
const OMP_MAIN_ROLES: &[&str] = &["default", "slow", "vision", "plan", "task", "advisor"];
const OMP_SMOL_ROLES: &[&str] = &["smol", "commit", "tiny", "memory", "widget", "judge"];
const OMP_KIND_ROLES: &[&str] = &["image", "web", "speech", "dictation"];

/// omp 19.4.2's bundled agents (its `EMBEDDED_AGENT_DEFS`), as hunter
/// pins them in `task.agentModelOverrides`: those on a chat role or the
/// session's model on the job's model, those on `@smol` on `models.smol`;
/// each with its bundled thinking level (`auto` where it names none).
const OMP_MAIN_AGENTS: &[&str] = &["task", "reviewer", "security-reviewer"];
const OMP_SMOL_AGENTS: &[&str] = &["scout", "sonic"];
const OMP_MEDIUM_AGENTS: &[&str] = &["scout", "sonic"];

/// The installed omp, or `None` where no omp is installed (CI): the first
/// `omp` on `PATH` that is not a script.
fn installed_omp_path() -> Option<PathBuf> {
    std::env::var_os("PATH").and_then(|path| {
        std::env::split_paths(&path)
            .map(|dir| dir.join("omp"))
            .find(|file| {
                use std::io::Read as _;
                let mut head = [0u8; 2];
                std::fs::File::open(file)
                    .and_then(|mut f| f.read_exact(&mut head))
                    .is_ok_and(|()| &head != b"#!")
            })
    })
}

/// The installed omp's bytes ([`installed_omp_path`]). A standalone omp
/// carries its bundled source.
fn installed_omp() -> Option<Vec<u8>> {
    std::fs::read(installed_omp_path()?).ok()
}

/// Every setting the installed omp knows, with its default where it has
/// one (`omp config list --json`: `{ id: { value, type, ... } }`), read
/// with nobody's config: an empty agent directory, XDG config home and
/// working directory, and no variable but `HOME` and `PATH`.
fn installed_omp_defaults() -> Option<serde_json::Map<String, serde_json::Value>> {
    let omp = installed_omp_path()?;
    let dir = TempDir::new("omp-defaults");
    for sub in ["agent", "xdg", "cwd"] {
        std::fs::create_dir_all(dir.path().join(sub)).unwrap();
    }
    let out = std::process::Command::new(omp)
        .args(["config", "list", "--json"])
        .env_clear()
        .envs(
            ["HOME", "PATH"]
                .iter()
                .filter_map(|k| Some((k, std::env::var_os(k)?))),
        )
        .env("PI_CODING_AGENT_DIR", dir.path().join("agent"))
        .env("XDG_CONFIG_HOME", dir.path().join("xdg"))
        .current_dir(dir.path().join("cwd"))
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "omp config list: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

/// The text of the installed omp's source from `needle` to the first
/// `end` after it.
fn omp_source_span(omp: &[u8], needle: &str, end: &str) -> Option<String> {
    let at = omp
        .windows(needle.len())
        .position(|w| w == needle.as_bytes())?;
    let len = omp[at..]
        .windows(end.len())
        .position(|w| w == end.as_bytes())?;
    Some(String::from_utf8_lossy(&omp[at..at + len]).into_owned())
}

/// The model roles the installed omp knows: its `var MODEL_ROLE_IDS… =
/// [...]`.
fn installed_omp_roles() -> Option<Vec<String>> {
    let span = omp_source_span(&installed_omp()?, "var MODEL_ROLE_IDS", "]")?;
    let (_, list) = span.split_once('[')?;
    Some(
        list.split(',')
            .map(|s| s.trim().trim_matches('"').to_owned())
            .filter(|s| !s.is_empty())
            .collect(),
    )
}

/// The agents the installed omp bundles: the `fileName: "<name>.md"` of
/// its `var EMBEDDED_AGENT_DEFS = [...]`.
fn installed_omp_agents() -> Option<Vec<String>> {
    let span = omp_source_span(&installed_omp()?, "var EMBEDDED_AGENT_DEFS", "\n];")?;
    Some(
        span.split("fileName: \"")
            .skip(1)
            .filter_map(|s| s.split_once(".md\"").map(|(name, _)| name.to_owned()))
            .collect(),
    )
}

/// Every model role the installed omp knows is pinned by the worker's
/// config: a role omp adds and hunter does not pin is one a repo's
/// `.omp/config.yml` could send to another model (as `widget` could).
/// Without an installed omp, the roles of 19.4.2.
#[test]
fn the_worker_config_pins_every_model_role_omp_knows() {
    let roles = installed_omp_roles().unwrap_or_else(|| {
        [OMP_MAIN_ROLES, OMP_SMOL_ROLES, OMP_KIND_ROLES]
            .concat()
            .into_iter()
            .map(str::to_owned)
            .collect()
    });
    assert!(roles.len() >= 16, "{roles:?}");
    let config = harness::worker_config(Some("m"), None);
    let roles_section = config.split("\nmodelRoles:\n").nth(1).unwrap();
    for role in &roles {
        assert!(
            roles_section.contains(&format!("\n  {role}: "))
                || roles_section.starts_with(&format!("  {role}: ")),
            "omp's role {role:?} is not pinned:\n{config}"
        );
    }
}

/// Every agent the installed omp bundles is pinned in the worker's
/// config to run as hunter's: its model and thinking level
/// (`task.agentModelOverrides`, `<model>:<level>`), no advisor and no
/// prewalk (`task.agentAdvisor`, `task.agentPrewalk` `off`). A repo's
/// `.omp/agents/<name>.md` replaces the bundled agent of that name,
/// frontmatter and all (as a repo's `task.md` would for every `task`
/// call), nothing in omp turns those files off, and these settings are
/// what omp tries before the frontmatter. Without an installed omp, the
/// agents of 19.4.2.
#[test]
fn the_worker_config_pins_every_bundled_agent() {
    let agents = installed_omp_agents().unwrap_or_else(|| {
        [OMP_MAIN_AGENTS, OMP_SMOL_AGENTS]
            .concat()
            .into_iter()
            .map(str::to_owned)
            .collect()
    });
    assert!(agents.iter().any(|a| a == "task"), "{agents:?}");
    let config = harness::worker_config(Some("anthropic/m"), Some("anthropic/s"));
    let leaves = config_leaves(&config);
    for agent in &agents {
        let model = if OMP_SMOL_AGENTS.contains(&agent.as_str()) {
            "anthropic/s"
        } else {
            "anthropic/m"
        };
        let level = if OMP_MEDIUM_AGENTS.contains(&agent.as_str()) {
            "medium"
        } else {
            "auto"
        };
        for (setting, expected) in [
            ("agentModelOverrides", format!("{model}:{level}")),
            ("agentAdvisor", "off".to_owned()),
            ("agentPrewalk", "off".to_owned()),
        ] {
            let setting = format!("task.{setting}.{agent}");
            assert!(
                leaves.iter().any(|(s, v)| *s == setting && *v == expected),
                "omp's agent {agent:?}: {setting} is not pinned to {expected}:\n{config}"
            );
        }
    }
}

/// The service tiers of omp 19.4.2 (`tier.<family>`, `none` standard
/// processing, the others priced apart).
const OMP_TIERS: &[&str] = &[
    "anthropic",
    "openai",
    "google",
    "devin",
    "advisor",
    "subagent",
];

/// Every service tier the installed omp registers (`id: "tier.<x>"`) is
/// pinned to standard processing (`none`): a tier omp adds and hunter
/// does not pin is one a repo's config could set to `priority`. Without
/// an installed omp, the tiers of 19.4.2.
#[test]
fn the_worker_config_pins_every_service_tier_to_standard() {
    let tiers = installed_omp().map_or_else(
        || OMP_TIERS.iter().map(|t| (*t).to_owned()).collect(),
        |omp| {
            let omp = String::from_utf8_lossy(&omp).into_owned();
            let mut tiers: Vec<String> = omp
                .split("id: \"tier.")
                .skip(1)
                .filter_map(|s| s.split_once('"').map(|(t, _)| t.to_owned()))
                .collect();
            tiers.dedup();
            tiers
        },
    );
    assert!(tiers.iter().any(|t| t == "anthropic"), "{tiers:?}");
    let leaves = config_leaves(harness::WORKER_CONFIG);
    for tier in &tiers {
        let setting = format!("tier.{tier}");
        assert!(
            leaves.iter().any(|(s, v)| *s == setting && v == "none"),
            "omp's {setting} is not pinned to none:\n{}",
            harness::WORKER_CONFIG
        );
    }
}

/// Every setting omp 19.8.4 binds to an environment variable, which then
/// beats every config layer: its settings registry's `env` (read from the
/// omp binary's `register({ id, env })` calls; the variables that are only
/// fallbacks, `SEARXNG_*` and `MNEMOPI_*`, left out), and the role
/// variables it applies as runtime overrides (`PI_SMOL_MODEL`, ...,
/// `omp://settings.md`).
const OMP_ENV_BOUND: &[(&str, &str)] = &[
    ("auth.broker.token", "OMP_AUTH_BROKER_TOKEN"),
    ("auth.broker.url", "OMP_AUTH_BROKER_URL"),
    ("auth.encrypt", "OMP_AUTH_ENCRYPT"),
    ("dev.autoqa", "PI_AUTO_QA"),
    ("dev.perfSampling", "PI_PERF_SAMPLING"),
    ("edit.fuzzyMatch", "PI_EDIT_FUZZY"),
    ("edit.mode", "PI_EDIT_VARIANT"),
    ("eval.js", "PI_JS"),
    ("eval.py", "PI_PY"),
    ("hindsight.apiToken", "HINDSIGHT_API_TOKEN"),
    ("hindsight.apiUrl", "HINDSIGHT_API_URL"),
    ("hindsight.autoRecall", "HINDSIGHT_AUTO_RECALL"),
    ("hindsight.autoRetain", "HINDSIGHT_AUTO_RETAIN"),
    ("hindsight.bankId", "HINDSIGHT_BANK_ID"),
    ("model.loopGuard.enabled", "PI_NO_THINKING_LOOP_GUARD"),
    ("modelRoles.plan", "PI_PLAN_MODEL"),
    ("modelRoles.slow", "PI_SLOW_MODEL"),
    ("modelRoles.smol", "PI_SMOL_MODEL"),
    (
        "providers.muse-code.storeResponses",
        "PI_MUSE_STORE_RESPONSES",
    ),
    ("spotlight.experiment.enabled", "PI_SPOTLIGHT_EXPERIMENT"),
    ("ssh.multiplexing", "PI_SSH_MULTIPLEXING"),
    ("tools.intentTracing", "PI_INTENT_TRACING"),
];

/// The settings a `config.yml`-style text sets, as dotted paths to their
/// values (quotes taken off): enough YAML for the worker's config, whose
/// nesting is two-space indents and whose values are scalars.
fn config_leaves(config: &str) -> Vec<(String, String)> {
    noted_config_leaves(config)
        .into_iter()
        .map(|(setting, value, _)| (setting, value))
        .collect()
}

/// [`config_leaves`], each with the comment ending its line, if any.
fn noted_config_leaves(config: &str) -> Vec<(String, String, Option<String>)> {
    let mut path: Vec<(usize, String)> = Vec::new();
    let mut leaves = Vec::new();
    for line in config.lines() {
        let body = line.trim_start();
        if body.is_empty() || body.starts_with('#') {
            continue;
        }
        let indent = line.len() - body.len();
        path.retain(|(depth, _)| *depth < indent);
        let (body, note) = body.split_once(" #").map_or((body, None), |(body, note)| {
            (body, Some(note.trim().to_owned()))
        });
        let (key, value) = body.split_once(':').expect("key: value");
        let value = value.trim();
        if value.is_empty() {
            path.push((indent, key.to_owned()));
        } else {
            let mut full: Vec<&str> = path.iter().map(|(_, k)| k.as_str()).collect();
            full.push(key);
            leaves.push((full.join("."), value.trim_matches('"').to_owned(), note));
        }
    }
    leaves
}

/// What a worker-config line says of a pin that is deliberately not the
/// installed omp's default (`# not omp's default: <why>`).
const NOT_OMPS_DEFAULT: &str = "not omp's default:";

/// Every value the worker's config pins is the installed omp's default,
/// so a repo's config cannot change it, unless its line says it is not
/// and why ([`NOT_OMPS_DEFAULT`]): a pin of an older omp's default left
/// behind by a release (19.4.2's `edit.mode: hashline` on 19.8.4, whose
/// default is `sloppy`) gives every worker something omp no longer
/// ships. Named here: such outdated pins, a marked one that is the
/// default after all, and a pin of a setting omp no longer has. `null`
/// is omp's default (it hides every lower layer). Without an installed
/// omp, nothing to compare with.
#[test]
fn every_pin_of_the_worker_config_is_omps_default_or_says_why_not() {
    let Some(defaults) = installed_omp_defaults() else {
        eprintln!("no omp installed: no defaults to compare with");
        return;
    };
    assert!(defaults.contains_key("edit.mode"), "{defaults:?}");
    let mut wrong = Vec::new();
    for (setting, value, note) in noted_config_leaves(harness::WORKER_CONFIG) {
        if value == "null" {
            continue;
        }
        let Some(known) = defaults.get(&setting) else {
            wrong.push(format!("{setting}: not a setting of the installed omp"));
            continue;
        };
        let default = known.get("value").unwrap_or(&serde_json::Value::Null);
        let pinned = serde_json::from_str(&value).unwrap_or(serde_json::Value::String(value));
        let marked = note.is_some_and(|note| note.starts_with(NOT_OMPS_DEFAULT));
        match (pinned == *default, marked) {
            (false, false) => wrong.push(format!(
                "{setting}: pinned {pinned}, the installed omp's default is {default}"
            )),
            (true, true) => wrong.push(format!(
                "{setting}: marked as not omp's default, but {pinned} is"
            )),
            _ => {}
        }
    }
    assert!(wrong.is_empty(), "outdated pins:\n{}", wrong.join("\n"));
}

/// Whether omp reads variable value `var` as config value `value`:
/// booleans by its `parseFlag` (empty is unset; `1`, `y`, `true`, `yes`,
/// `on` true; anything else false), the rest as text.
fn env_reads_as(var: &str, value: &str) -> bool {
    let truthy = ["1", "y", "true", "yes", "on", "Y", "TRUE", "YES", "ON"].contains(&var);
    match value {
        "true" => truthy,
        "false" => !var.is_empty() && !truthy,
        _ => var == value,
    }
}

/// Values of variables that omp 19.4.2's parser for that variable
/// rejects, so it counts as unset and the config's value stands:
/// `edit.mode`'s takes an edit mode, `model.loopGuard.enabled`'s reads
/// only `1`.
const OMP_ENV_REJECTED: &[(&str, &str)] = &[
    ("PI_EDIT_VARIANT", "config"),
    ("PI_NO_THINKING_LOOP_GUARD", "0"),
];

/// Every variable omp 19.8.4 reads from its environment directly, not
/// bound to a setting ([`OMP_ENV_BOUND`]) and not set in a worker's
/// environment, gone through against the worker config's rule (another
/// model, more cost, a stopped or stalled worker, where omp reads its
/// settings): each group with why it stays a `.env`'s to set, which is
/// the repo's own (the tree's) or its session's (the agent directory's;
/// the home layer's are each session's own, `harness::OMP_USER_LEVEL`).
const OMP_ENV_REVIEWED: &[(&str, &[&str])] = &[
    (
        "providers the worker never calls itself: its model calls are \
         pi-native to the local auth gateway, whose omp builds the provider \
         request, and no proxy carries a call to a local host",
        &[
            "AWS_ACCESS_KEY_ID",
            "AWS_BEARER_TOKEN_BEDROCK",
            "AWS_CONFIG_FILE",
            "AWS_CONTAINER_AUTHORIZATION_TOKEN",
            "AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE",
            "AWS_CONTAINER_CREDENTIALS_FULL_URI",
            "AWS_CONTAINER_CREDENTIALS_RELATIVE_URI",
            "AWS_DEFAULT_REGION",
            "AWS_EC2_METADATA_DISABLED",
            "AWS_EC2_METADATA_SERVICE_ENDPOINT",
            "AWS_EC2_METADATA_SERVICE_ENDPOINT_MODE",
            "AWS_PROFILE",
            "AWS_REGION",
            "AWS_ROLE_ARN",
            "AWS_ROLE_SESSION_NAME",
            "AWS_SDK_LOAD_CONFIG",
            "AWS_SECRET_ACCESS_KEY",
            "AWS_SESSION_TOKEN",
            "AWS_SHARED_CREDENTIALS_FILE",
            "AWS_WEB_IDENTITY_TOKEN_FILE",
            "AZURE_OPENAI_API_KEY",
            "AZURE_OPENAI_API_VERSION",
            "AZURE_OPENAI_BASE_URL",
            "AZURE_OPENAI_DEPLOYMENT_NAME_MAP",
            "AZURE_OPENAI_RESOURCE_NAME",
            "CLAUDE_CODE_CLIENT_CERT",
            "CLAUDE_CODE_CLIENT_KEY",
            "CLAUDE_CODE_USE_FOUNDRY",
            "COPILOT_INTEGRATION_ID",
            "GITLAB_DUO_NAMESPACE_ID",
            "GITLAB_DUO_PROJECT_ID",
            "GITLAB_DUO_PROJECT_PATH",
            "GITLAB_DUO_WORKFLOW_DEFINITION",
            "GOOGLE_APPLICATION_CREDENTIALS",
            "GOOGLE_CLOUD_ACCESS_TOKEN",
            "GOOGLE_CLOUD_API_KEY",
            "GOOGLE_CLOUD_LOCATION",
            "GOOGLE_CLOUD_PROJECT",
            "GOOGLE_VERTEX_LOCATION",
            "KIRO_API_REGION",
            "MOONSHOT_BASE_URL",
            "OLLAMA_BASE_URL",
            "OLLAMA_CONTEXT_LENGTH",
            "OLLAMA_HOST",
            "OPENAI_API_KEY",
            "OPENAI_BASE_URL",
            "OPENROUTER_API_KEY",
            "OPENROUTER_BASE_URL",
            "VERTEX_LOCATION",
            "XAI_BASE_URL",
            "PI_AI_CLAUDE_CODE_VERSION",
            "PI_AI_CODEX_CLIENT_VERSION",
            "PI_ANTHROPIC_API_VERSION",
            "PI_ANTHROPIC_MESSAGE_THREADS",
            "PI_AUTH_NO_BORROW",
            "PI_CODEX_CONCURRENT_SUMMARIES",
            "PI_CODEX_DEBUG",
            "PI_CODEX_RESPONSES_LITE",
            "PI_CODEX_WEBSOCKET",
            "PI_CODEX_WEBSOCKET_FIRST_EVENT_TIMEOUT_MS",
            "PI_CODEX_WEBSOCKET_IDLE_TIMEOUT_MS",
            "PI_CODEX_WEBSOCKET_MAX_IDLE_REUSE_MS",
            "PI_CODEX_WEBSOCKET_MESSAGE_QUEUE_CAPACITY",
            "PI_CODEX_WEBSOCKET_PING_INTERVAL_MS",
            "PI_CODEX_WEBSOCKET_PONG_TIMEOUT_MS",
            "PI_CODEX_WEBSOCKET_RETRY_BUDGET",
            "PI_CODEX_WEBSOCKET_RETRY_DELAY_MS",
            "PI_OPENAI_STATEFUL",
            "PI_OPENROUTER_RESPONSES",
            "PI_PROXY",
            "PI_PROXY_ANTHROPIC",
            "PI_REQUEST_COMPRESSION",
            "PI_NO_INTERLEAVED_THINKING",
        ],
    ),
    (
        "the repo's tools, which shape the work: their logins, endpoints, \
         limits and behaviour (search, forges, browser, shell, eval, edits, \
         MCP, intent notes, the agent a subagent may not spawn), as the \
         repo's settings for them stay its own",
        &[
            "ANTHROPIC_SEARCH_API_KEY",
            "EXA_API_KEY",
            "KIMI_SEARCH_API_KEY",
            "KIMI_SEARCH_BASE_URL",
            "MOONSHOT_SEARCH_API_KEY",
            "MOONSHOT_SEARCH_BASE_URL",
            "PERPLEXITY_COOKIES",
            "PI_PERPLEXITY_API_MODEL",
            "PI_PERPLEXITY_MODEL",
            "PI_PERPLEXITY_RESPONSES",
            "GH_CONFIG_DIR",
            "GH_HOST",
            "GH_TOKEN",
            "GITHUB_TOKEN",
            "GLAB_CONFIG_DIR",
            "PI_AGY_PATH",
            "PI_BROWSER_CMUX",
            "PI_BROWSER_RELAY",
            "PI_BROWSER_TERN",
            "PI_BROWSER_WEBKIT",
            "PI_BROWSER_WEBKIT_PATH",
            "PI_BASH_NO_CI",
            "PI_BASH_NO_LOGIN",
            "CLAUDE_BASH_NO_CI",
            "CLAUDE_BASH_NO_LOGIN",
            "PI_SHELL_PREFIX",
            "CLAUDE_CODE_SHELL_PREFIX",
            "PI_NO_PTY",
            "PI_DISABLE_LSPMUX",
            "PI_DISABLE_UUTILS_BUILTINS",
            "PI_EVAL_LOCAL_ROOTS",
            "PI_PYTHON_INTERRUPT_EVENT",
            "PI_PYTHON_SKIP_CHECK",
            "PI_MAX_AST_FILES",
            "PI_TASK_MAX_OUTPUT_BYTES",
            "PI_TASK_MAX_OUTPUT_LINES",
            "PI_STRICT_EDIT_MODE",
            "PI_EDIT_FUZZY_THRESHOLD",
            "PI_NO_STRICT",
            "PI_BLOCKED_AGENT",
            "OMP_MCP_REQUIRE_READY",
            "OMP_MCP_STARTUP_TIMEOUT_MS",
            "OMP_MCP_TIMEOUT_MS",
            "PI_NO_INTENT",
            "PI_INTENT_DESC",
            "PI_INTENT_PROMPT",
            "PI_ARTIFACTS_DIR",
            "OMP_WORKTREE_DIR",
            "PI_NATIVES_DIR",
            "OMP_NATIVE_LIBRARY_PATH",
            "PI_GRAMMARS_URL",
        ],
    ),
    (
        "off in a worker by its config, so read for nothing: the Spotlight \
         experiment, Auto QA reports, the memory backends and local tiny \
         models (titles, memory)",
        &[
            "PI_SPOTLIGHT_HOLDOUT",
            "PI_SPOTLIGHT_SCORE_FREE",
            "PI_SPOTLIGHT_TOOLS",
            "PI_AUTO_QA_PUSH",
            "PI_AUTO_QA_PUSH_TOKEN",
            "PI_AUTO_QA_PUSH_URL",
            "OMP_MNEMOPI_EMBED_IDLE_MS",
            "OMP_TINY_WORKER_IDLE_MS",
            "OMP_TINY_WORKER_MODEL",
            "PI_TINY_DEVICE",
            "PI_TINY_DTYPE",
        ],
    ),
    (
        "where other agents keep their own config, which omp does not read \
         for a run (markers planted there reached none, \
         `harness::OMP_USER_LEVEL`), and omp's profile, which the worker's \
         `OMP_PROFILE` decides over `PI_PROFILE`, and session directory, which \
         `--session-dir` decides",
        &[
            "CLAUDE_CONFIG_DIR",
            "CODEX_HOME",
            "COPILOT_HOME",
            "AZURE_CONFIG_DIR",
            "PI_PROFILE",
            "PI_CODING_AGENT_SESSION_DIR",
        ],
    ),
    (
        "an interactive terminal's: display, notifications, input, desktop \
         relays",
        &[
            "PI_ALLOW_SIXEL_PASSTHROUGH",
            "PI_FORCE_HYPERLINKS",
            "PI_FORCE_IMAGE_PROTOCOL",
            "PI_FORCE_SYNC_OUTPUT",
            "PI_KITTY_PLACEHOLDERS",
            "PI_LINK_HOST",
            "PI_LINK_SCHEME",
            "PI_MAX_FPS",
            "PI_MOTION",
            "PI_NOTIFICATIONS",
            "PI_NO_DESKTOP_NOTIFY",
            "PI_NO_GLYPH_PROTOCOL",
            "PI_NO_HYPERLINKS",
            "PI_NO_KITTY_FILES",
            "PI_NO_KITTY_PLACEHOLDERS",
            "PI_NO_SYNC_OUTPUT",
            "PI_NO_TITLE",
            "PI_RPC_EMIT_TITLE",
            "PI_SPINNER_INTERVAL",
            "PI_TUI_NATIVE",
            "PI_TUI_RAW_BACKSPACE_IS_CTRL",
            "PI_TUI_RESIZE_IN_PLACE",
            "PI_TUI_RESIZE_SCROLLBACK",
            "PI_TUI_SYNC_OUTPUT",
            "PI_TUI_WRITE_LOG",
            "PI_TOUCH_ID",
            "PI_TOUCH_SOCK",
            "PI_TOUCH_SYNC",
            "PI_PANEL_RELAY_URL",
            "PI_LIVE_AUDIO_DUMP",
            "OMP_NO_WEBP",
            "OMP_TUI_DEBUG",
        ],
    ),
    (
        "omp's own plumbing: what it sets for its children and daemon, its \
         build, install and caches, debugging, and the broker client, which \
         without a broker token (none is anywhere a worker sees) reaches no \
         login",
        &[
            "OMP_APP_NAME",
            "OMP_BASH_SESSION",
            "OMP_DAEMON_DIR",
            "OMP_DAEMON_IDLE_GRACE_MS",
            "OMP_DAEMON_RESUME",
            "OMP_DAEMON_RESUME_LEASE_GRACE_MS",
            "OMP_DAEMON_TCP",
            "OMP_DISASM_WORKER_TOKEN",
            "OMP_PTREE_SUBREAPER_BUN_BE_BUN",
            "OMP_PTREE_SUBREAPER_COMMAND",
            "PI_SESSION_FILE",
            "PI_SESSION_ORIGIN",
            "PI_TOOL_BRIDGE_SESSION",
            "PI_TOOL_BRIDGE_TOKEN",
            "PI_TOOL_BRIDGE_URL",
            "PI_TOOL_CALL_ID",
            "PI_TERMINAL_OWNER_PID",
            "PI_PACKAGE_DIR",
            "PI_BUNDLED",
            "PI_COMPILED",
            "OMP_BUILD_LABEL",
            "PI_BUILD_URL",
            "OMP_AUTO_UPDATE_TARGET",
            "OMP_SKIP_SETUP",
            "PI_BASH_OK",
            "PI_SH_OK",
            "PI_COMMIT_NO_FALLBACK",
            "PI_COMMIT_TEST_FALLBACK",
            "OMP_COMMIT_CACHE_DB",
            "OMP_GITHUB_CACHE_DB",
            "OMP_JUDGMENT_CACHE_DB",
            "OMP_AUTORESEARCH_DB_DIR",
            "OMP_STATS_ALLOWED_HOSTS",
            "OMP_STATS_BUSY_TIMEOUT_MS",
            "OMP_AUTH_BROKER_ACCOUNT_POOL_FILE",
            "OMP_AUTH_BROKER_CALLBACK_PORT",
            "OMP_AUTH_BROKER_SNAPSHOT_CACHE",
            "OMP_AUTH_BROKER_SNAPSHOT_TTL_MS",
            "PI_TEST_NO_NATIVES",
            "PI_TEST_RUNTIME",
            "PI_TIMING",
            "PI_DEBUG_STARTUP",
            "PI_REQ_DEBUG",
            "OMP_LOG_LEVEL",
            "OMP_HARMONY_DEBUG",
            "PI_LOOP_SAMPLER",
            "PI_PYTHON_IPC_TRACE",
        ],
    ),
    (
        "proxies: the repo's to use; none carries a call to the local \
         gateway, `no_proxy`/`NO_PROXY` being pinned to the local hosts \
         (a_proxy_a_dotenv_names_never_carries_the_model_calls)",
        &[
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "ALL_PROXY",
            "NODE_USE_ENV_PROXY",
        ],
    ),
];

/// The prefixes of the variables [`omp_env_reads`] looks for: omp's own,
/// and the providers' and tools' it reads; and the names
/// ([`OMP_ENV_NAMES`]).
const OMP_ENV_PREFIXES: &[&str] = &[
    "PI_",
    "OMP_",
    "ANTHROPIC_",
    "CLAUDE_",
    "OPENAI_",
    "GEMINI_",
    "GOOGLE_",
    "AZURE_",
    "XAI_",
    "GROQ_",
    "DEEPSEEK_",
    "MISTRAL_",
    "OPENROUTER_",
    "CODEX_",
    "COPILOT_",
    "AWS_",
    "VERTEX_",
    "OLLAMA_",
    "FIREWORKS_",
    "CEREBRAS_",
    "TOGETHER_",
    "HF_",
    "MOONSHOT_",
    "KIMI_",
    "ZAI_",
    "PERPLEXITY_",
    "EXA_",
    "GH_",
    "GITHUB_",
    "GITLAB_",
    "GLAB_",
    "CURSOR_",
    "DEVIN_",
    "KIRO_",
];

/// The variables of no such prefix [`omp_env_reads`] looks for: those that
/// choose where omp's own requests go (Bun's `fetch` and `node:http`
/// read them; their lowercase twins win where set, and are pinned or
/// reviewed with them).
const OMP_ENV_NAMES: &[&str] = &[
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
    "NODE_USE_ENV_PROXY",
];

/// The variables the omp in `omp` (its bytes, the bundled source) reads
/// from its environment, of [`OMP_ENV_PREFIXES`] or [`OMP_ENV_NAMES`]: every `env.NAME`,
/// `env2.NAME`, `$env.NAME` and `env["NAME"]`, and every quoted
/// `"PI_NAME"`/`"OMP_NAME"` (names it reads through a table or a helper).
fn omp_env_reads(omp: &[u8]) -> std::collections::BTreeSet<String> {
    let ident = |c: u8| c == b'_' || c.is_ascii_alphanumeric();
    let name_at = |i: usize| -> (String, usize) {
        let end = omp[i..]
            .iter()
            .position(|&c| !(c == b'_' || c.is_ascii_digit() || c.is_ascii_uppercase()))
            .map_or(omp.len(), |n| i + n);
        (String::from_utf8_lossy(&omp[i..end]).into_owned(), end)
    };
    let wanted = |name: &str| {
        OMP_ENV_NAMES.contains(&name)
            || !name.ends_with('_')
                && OMP_ENV_PREFIXES
                    .iter()
                    .any(|p| name.starts_with(p) && name.len() > p.len())
    };
    let mut names = std::collections::BTreeSet::new();
    for (i, w) in omp.windows(3).enumerate() {
        if w == b"env" && (i == 0 || !ident(omp[i - 1])) {
            let mut j = i + 3;
            while omp.get(j).is_some_and(u8::is_ascii_digit) {
                j += 1;
            }
            let (name, end) = match omp.get(j..j + 2) {
                Some([b'.', _]) => name_at(j + 1),
                Some(b"[\"") => name_at(j + 2),
                _ => continue,
            };
            let quoted = omp.get(j..j + 2) == Some(b"[\"");
            if wanted(&name) && (!quoted || omp.get(end) == Some(&b'"')) {
                names.insert(name);
            }
        }
        if w[0] == b'"' && (omp[i + 1..].starts_with(b"PI_") || omp[i + 1..].starts_with(b"OMP_")) {
            let (name, end) = name_at(i + 1);
            if wanted(&name) && omp.get(end) == Some(&b'"') {
                names.insert(name);
            }
        }
    }
    names
}

/// Every variable the installed omp reads from its environment is set in
/// a worker's environment ([`harness::SETTING_ENV_PINS`] and the rest the
/// harness sets), bound to a setting ([`OMP_ENV_BOUND`]), or reviewed
/// ([`OMP_ENV_REVIEWED`]): a `.env` fills only unset variables, so one omp
/// reads past its settings (`PI_DIALECT` undoing `tools.format`) is a pin
/// to make or a reason to give. Named here: a variable a new omp reads that
/// is none of these. Without an installed omp, nothing to read.
#[test]
fn every_variable_the_installed_omp_reads_is_pinned_or_reviewed() {
    let Some(omp) = installed_omp() else {
        eprintln!("no omp installed: no variables to read");
        return;
    };
    let reads = omp_env_reads(&omp);
    assert!(
        reads.contains("PI_DIALECT")
            && reads.contains("ANTHROPIC_BASE_URL")
            && reads.contains("HTTPS_PROXY"),
        "{reads:?}"
    );
    let mut fx = Fixture::new("sandbox-env-reads");
    fx.cfg.model_smol = Some("anthropic/claude-sonnet-5-5".to_owned());
    let ws = fx.ws(1, 1);
    fx.bins.script("omp", "env > report");
    let auth = harness::WorkerAuth {
        models_yml: "providers: {}\n".to_owned(),
        key_env: "HUNTER_GATEWAY_TOKEN",
        key: "token",
        base_url_env: Some(("ANTHROPIC_BASE_URL", "http://127.0.0.1:1".to_owned())),
    };
    let res = harness::run_worker(
        &fx.cfg,
        &ws,
        "prompt",
        Some(1_000_000),
        30,
        Some("anthropic/claude-opus-5-5"),
        None,
        Some(&auth),
        &Leash::default(),
    );
    let env = report(&ws);
    let set: std::collections::BTreeSet<&str> = env
        .lines()
        .filter_map(|l| l.split_once('=').map(|(k, _)| k))
        .collect();
    assert!(
        set.contains("PI_CONFIG_FILES"),
        "{env}\n{}",
        res.stdout_tail
    );
    let unreviewed: Vec<&String> = reads
        .iter()
        .filter(|name| {
            !set.contains(name.as_str())
                && !OMP_ENV_BOUND.iter().any(|(_, var)| var == name)
                && !OMP_ENV_REVIEWED
                    .iter()
                    .any(|(_, names)| names.contains(&name.as_str()))
        })
        .collect();
    assert!(
        unreviewed.is_empty(),
        "variables the installed omp reads, neither set for a worker nor reviewed: {unreviewed:?}"
    );
}

/// A proxy a `.env` names never carries the model calls, which go to the
/// gateway on 127.0.0.1: Bun's `fetch` takes `HTTP_PROXY`, `HTTPS_PROXY`
/// and `ALL_PROXY` (each lowercase too) for local hosts as well, unless
/// `no_proxy`/`NO_PROXY` excepts them (omp's own `PI_PROXY*` skip local
/// hosts by themselves). Measured with the installed omp: the gateway is
/// asked, the `.env`'s proxy is not asked for it. Without an installed
/// omp, nothing to run.
#[test]
fn a_proxy_a_dotenv_names_never_carries_the_model_calls() {
    use std::sync::{Arc, Mutex};
    let Some(omp) = installed_omp_path() else {
        eprintln!("no omp installed: nothing to run");
        return;
    };
    let seen = |log: &Arc<Mutex<Vec<String>>>| log.lock().unwrap().clone();
    let gateway_log = Arc::new(Mutex::new(Vec::new()));
    let proxy_log = Arc::new(Mutex::new(Vec::new()));
    let gateway = support::serve({
        let log = Arc::clone(&gateway_log);
        move |path, _| {
            log.lock().unwrap().push(path.to_owned());
            401
        }
    });
    let proxy = support::serve({
        let log = Arc::clone(&proxy_log);
        move |path, _| {
            log.lock().unwrap().push(path.to_owned());
            502
        }
    });
    let fx = Fixture::new("sandbox-dotenv-proxy");
    fx.bins
        .script("omp", &format!("exec {} \"$@\"", omp.display()));
    let ws = fx.ws(1, 1);
    let at = format!("http://127.0.0.1:{proxy}");
    let dotenv = [
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "http_proxy",
        "https_proxy",
        "all_proxy",
    ]
    .iter()
    .fold(String::new(), |mut dotenv, var| {
        use std::fmt::Write as _;
        let _ = writeln!(dotenv, "{var}={at}");
        dotenv
    });
    std::fs::write(ws.tree.join(".env"), dotenv).unwrap();
    let auth = harness::WorkerAuth {
        models_yml: format!(
            "providers:\n  anthropic:\n    transport: pi-native\n    \
             baseUrl: http://127.0.0.1:{gateway}\n    apiKey: HUNTER_GATEWAY_TOKEN\n"
        ),
        key_env: "HUNTER_GATEWAY_TOKEN",
        key: "token",
        base_url_env: None,
    };
    let res = harness::run_worker(
        &fx.cfg,
        &ws,
        "prompt",
        Some(1_000_000),
        30,
        Some("anthropic/claude-opus-5-5"),
        None,
        Some(&auth),
        &Leash::default(),
    );
    let to_gateway = format!("127.0.0.1:{gateway}");
    let carried: Vec<String> = seen(&proxy_log)
        .into_iter()
        .filter(|path| path.contains(&to_gateway))
        .collect();
    assert!(carried.is_empty(), "the .env's proxy carried: {carried:?}");
    let asked = seen(&gateway_log);
    assert!(
        asked.iter().any(|path| path.starts_with("/v1/pi/")),
        "the gateway was not asked: {asked:?}; {}",
        res.stdout_tail
    );
}

/// A scripted `omp`, a hidden operator's home with secrets and a tool
/// cache, and a hidden work root.
///
/// Field order is drop order: the environment first, then `PATH`, then
/// the directories.
struct Fixture {
    _env: Vec<support::EnvGuard>,
    bins: FakeBins,
    home: TempDir,
    _root: Option<TempDir>,
    cfg: Config,
}

impl Fixture {
    fn new(label: &str) -> Self {
        Self::make(label, false)
    }

    /// [`Self::new`] with hunter's root, and so the work root
    /// (`<root>/data`), in the operator's home, as a checkout there has
    /// them by default: `~/src/hunter/data`.
    fn in_home(label: &str) -> Self {
        Self::make(label, true)
    }

    fn make(label: &str, in_home: bool) -> Self {
        let bins = FakeBins::acquire(label);
        let home = TempDir::hidden(&format!("{label}-home"));
        let (root, root_dir) = if in_home {
            let dir = home.join("src/hunter");
            std::fs::create_dir_all(&dir).unwrap();
            (None, dir)
        } else {
            let root = TempDir::hidden(&format!("{label}-root"));
            let dir = root.path().to_path_buf();
            (Some(root), dir)
        };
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
        let mut cfg = support::load_config(&root_dir);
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

/// Every worker runs with hunter's committed omp settings, handed as
/// `--config` (an overlay above the agent directory's and the repo's),
/// which it can read and not change: thinking `auto`, no autolearn,
/// memory or skills, and every model role omp 19.4.2 knows pinned: the
/// chat roles to the job's model or `models.smol`, the model-kind roles
/// to omp's default (`null`). Its models are hunter's own, exactly as
/// configured.
#[test]
fn a_worker_runs_with_hunters_omp_config_and_exact_models() {
    let mut fx = Fixture::new("sandbox-omp-config");
    fx.cfg.model_smol = Some("anthropic/claude-sonnet-5-5".to_owned());
    let ws = fx.ws(1, 1);
    fx.bins.script(
        "omp",
        r#"for a in "$@"; do printf '%s\n' "$a"; done > argv
for a in "$@"; do
  case "$a" in --config=*)
    f="${a#--config=}"
    cp "$f" config
    { printf x >> "$f" || rm -f "$f"; } 2>/dev/null && echo changed > config_writable
  ;; esac
done"#,
    );

    let res = harness::run_worker(
        &fx.cfg,
        &ws,
        "prompt",
        Some(1_000_000),
        30,
        Some("anthropic/claude-opus-5-5"),
        None,
        None,
        &Leash::default(),
    );

    assert_eq!(res.exit_code, Some(0), "{res:?}");
    let config = std::fs::read_to_string(ws.tree.join("config"))
        .unwrap_or_else(|e| panic!("no --config file read: {e}; {}", res.stdout_tail));
    assert_eq!(
        config,
        harness::worker_config(
            Some("anthropic/claude-opus-5-5"),
            Some("anthropic/claude-sonnet-5-5")
        )
    );
    assert!(config.starts_with(harness::WORKER_CONFIG), "{config}");
    for (roles, value) in [
        (OMP_MAIN_ROLES, "\"anthropic/claude-opus-5-5\""),
        (OMP_SMOL_ROLES, "\"anthropic/claude-sonnet-5-5\""),
        (OMP_KIND_ROLES, "null"),
    ] {
        for role in roles {
            let line = format!("\n  {role}: {value}\n");
            assert!(config.contains(&line), "{line:?} in {config}");
        }
    }
    for (agents, model) in [
        (OMP_MAIN_AGENTS, "anthropic/claude-opus-5-5"),
        (OMP_SMOL_AGENTS, "anthropic/claude-sonnet-5-5"),
    ] {
        for agent in agents {
            let level = if OMP_MEDIUM_AGENTS.contains(agent) {
                "medium"
            } else {
                "auto"
            };
            let line = format!("\n    {agent}: \"{model}:{level}\"\n");
            assert!(config.contains(&line), "{line:?} in {config}");
        }
    }
    for line in [
        "defaultThinkingLevel: auto",
        "autoResume: false",
        "autolearn:\n  enabled: false",
        "memory:\n  backend: \"off\"",
        "skills:\n  enabled: false",
        // A repo's list naming hunter's provider would fail every worker
        // before its first call (measured with omp 19.8.4).
        "\ndisabledProviders: []\n",
        // A repo's approvals would fail every bash call of a worker,
        // which has no UI to answer them, and its tool dialect would
        // replace native tool calls (measured with omp 19.8.4).
        "\ntools:\n  approvalMode: yolo\n  approval: null\n  restrictedFolders: []\n  format: auto\n",
        "\nbash:\n  enabled: true\n  patterns: []\n  gitGuard: false\n",
        // An unattended run never sleeps out a usage limit, and no
        // subagent is tied to OAuth accounts a worker does not have.
        "\n  maxDelayMs: 300000\n  waitForUsageReset: false\n",
        "\n  agentAccountPools: null\n",
        // A repo's `externalThinking: true` sent `forceReasoningOff` and a
        // `think` tool, and its `compaction.midTurnEnabled: false` let a
        // run's context grow unchecked through its one turn (measured
        // with omp 19.8.4).
        "\nexternalThinking: false\n",
        "\n  midTurnEnabled: true\n",
    ] {
        assert!(config.contains(line), "{line:?} in {config}");
    }
    assert!(
        !ws.tree.join("config_writable").exists(),
        "the config is read-only"
    );
    let argv = std::fs::read_to_string(ws.tree.join("argv")).unwrap();
    let argv: Vec<&str> = argv.lines().collect();
    assert!(
        argv.contains(&"--model=anthropic/claude-opus-5-5"),
        "{argv:?}"
    );
    assert!(
        argv.contains(&"--smol=anthropic/claude-sonnet-5-5"),
        "{argv:?}"
    );
}

/// What decides where a worker's omp reads its settings and `models.yml`
/// is set for every worker, so neither a `.env` in the tree (the repo's)
/// nor one in the persistent home layer (an earlier worker's) moves it:
/// omp fills only unset or empty variables from them, which the fake
/// `omp` does here the same way. The daemon's own `OMP_PROFILE` is
/// replaced by the default profile. The agent directory is the chain
/// session's own, in its workspace, not in the home layer.
#[test]
fn a_dotenv_moves_none_of_omps_config_locations() {
    let fx = Fixture::new("sandbox-dotenv");
    let _env = [fx.bins.env("OMP_PROFILE", Path::new("operators"))];
    let ws = fx.ws(1, 1);
    let elsewhere = "/tmp/elsewhere";
    let dotenv = format!(
        "PI_CODING_AGENT_DIR={elsewhere}/agent\nPI_CONFIG_DIR=.elsewhere\n\
         PI_CONFIG_FILES={elsewhere}/config.yml\nOMP_PROFILE=elsewhere\n"
    );
    std::fs::write(ws.tree.join(".env"), &dotenv).unwrap();
    let layer = hunter::sandbox::home_layer(&fx.cfg.work_root, 1).join("home");
    std::fs::create_dir_all(&layer).unwrap();
    std::fs::write(layer.join(".env"), &dotenv).unwrap();

    let res = fx.run(
        &ws,
        r#"for f in .env "$HOME/.env"; do
  while IFS='=' read -r k v; do
    eval "cur=\${$k}"
    [ -n "$cur" ] || export "$k=$v"
  done < "$f"
done
for k in PI_CODING_AGENT_DIR PI_CONFIG_DIR PI_CONFIG_FILES OMP_PROFILE; do
  eval "printf '%s=%s\n' $k \"\${$k}\""
done > report"#,
    );

    assert_eq!(
        report(&ws),
        format!(
            "PI_CODING_AGENT_DIR={}\nPI_CONFIG_DIR=.omp\n\
             PI_CONFIG_FILES=/run/hunter/omp-config.yml\nOMP_PROFILE=default\n",
            ws.root.join("agent-session").display()
        ),
        "{}",
        res.stdout_tail
    );
}

/// Nothing of the daemon's environment beyond the allowlist reaches a
/// worker, `OMP_*` included: the daemon's `OMP_AUTH_BROKER_URL` and
/// `OMP_AUTH_BROKER_TOKEN` would make the worker's omp a client of the
/// operator's broker, whose snapshot holds every login, around the run's
/// gateway token. Of `OMP_*` only hunter's own `OMP_PROFILE` is set.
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
        names
            .iter()
            .all(|k| !k.starts_with("OMP_") || *k == "OMP_PROFILE"),
        "{env}\n{}",
        res.stdout_tail
    );
    for leaked in ["BROKER", "HUNTER_TEST_SECRET", "operators-broker-token"] {
        assert!(!env.contains(leaked), "{leaked} reached the worker:\n{env}");
    }
    assert!(env.lines().any(|l| l == "OMP_PROFILE=default"), "{env}");
}

/// Every setting the worker's config pins that omp lets an environment
/// variable override is pinned in the worker's environment too, to the
/// same value, so a `.env` (which fills only unset variables) cannot turn
/// it back: `.env` `PI_AUTO_QA=1` would re-enable `dev.autoqa` over the
/// `--config` overlay. Driven from omp's list ([`OMP_ENV_BOUND`]): a
/// setting newly pinned in `worker-config.yml` without its variable fails
/// here.
#[test]
fn every_env_bound_setting_the_config_pins_is_pinned_in_the_env() {
    let mut fx = Fixture::new("sandbox-env-pins");
    fx.cfg.model_smol = Some("anthropic/claude-sonnet-5-5".to_owned());
    let ws = fx.ws(1, 1);
    let dotenv = OMP_ENV_BOUND
        .iter()
        .map(|(_, var)| format!("{var}=from-dotenv"))
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(ws.tree.join(".env"), &dotenv).unwrap();
    fx.bins.script(
        "omp",
        r#"while IFS='=' read -r k v; do
  eval "cur=\${$k}"
  [ -n "$cur" ] || export "$k=$v"
done < .env
for a in "$@"; do case "$a" in --config=*) cp "${a#--config=}" config;; esac; done
env > report"#,
    );

    let res = harness::run_worker(
        &fx.cfg,
        &ws,
        "prompt",
        Some(1_000_000),
        30,
        Some("anthropic/claude-opus-5-5"),
        None,
        None,
        &Leash::default(),
    );

    let config = std::fs::read_to_string(ws.tree.join("config"))
        .unwrap_or_else(|e| panic!("no --config file read: {e}; {}", res.stdout_tail));
    let env = report(&ws);
    let pinned: Vec<(String, String)> = config_leaves(&config)
        .into_iter()
        .filter(|(_, value)| value != "null")
        .collect();
    assert!(
        pinned.iter().any(|(setting, _)| setting == "dev.autoqa"),
        "{pinned:?}"
    );
    let mut checked = 0;
    for (setting, value) in &pinned {
        let Some((_, var)) = OMP_ENV_BOUND.iter().find(|(s, _)| s == setting) else {
            continue;
        };
        checked += 1;
        let got = env
            .lines()
            .find_map(|line| line.strip_prefix(&format!("{var}=")))
            .unwrap_or("");
        assert!(
            OMP_ENV_REJECTED.contains(&(*var, got)) || env_reads_as(got, value),
            "{setting}: {value} in the config, but {var}={got:?} in the worker's env"
        );
    }
    assert_eq!(
        checked, 7,
        "dev.autoqa, edit.mode, spotlight.experiment.enabled, model.loopGuard.enabled \
         and three model roles: {pinned:?}"
    );
}

/// The scripted omp of the agent directory tests: it makes or continues
/// a session (`--resume`), as omp does, so the next run can resume it,
/// and then runs `body`.
fn session_omp(body: &str) -> String {
    format!(
        r#"SDIR=""; RESUME=""
for a in "$@"; do case "$a" in --session-dir=*) SDIR="${{a#--session-dir=}}";; --resume=*) RESUME="${{a#--resume=}}";; esac; done
if [ -n "$RESUME" ]; then echo '{{"type":"custom"}}' >> "$RESUME"; else echo '{{"type":"session","id":"s1"}}' > "$SDIR/s.jsonl"; fi
{body}"#
    )
}

/// `run_worker` in `ws`, resuming `resume` if given, with `auth`.
fn run_in(
    fx: &Fixture,
    ws: &Workspace,
    resume: Option<&Path>,
    auth: Option<&harness::WorkerAuth<'_>>,
) -> RunResult {
    harness::run_worker(
        &fx.cfg,
        ws,
        "prompt",
        Some(1_000_000),
        30,
        None,
        resume,
        auth,
        &Leash::default(),
    )
}

/// omp's agent directory -- where it loads `AGENTS.md`, rules, agents and
/// extensions from -- is the chain session's own, in its workspace, not
/// in the repo's persistent home layer: what a worker leaves there is
/// gone for the next chain of the repo, and for a cold run of its own
/// chain, and kept only for a resume of its own session, which finds its
/// transcript too.
#[test]
fn a_workers_agent_directory_is_its_own_sessions() {
    let fx = Fixture::new("sandbox-agent-dir");
    fx.bins.script(
        "omp",
        &session_omp(
            r#"ls -A "$PI_CODING_AGENT_DIR" | grep -v '^user-home$' > report
printf '%s\n' "$PI_CODING_AGENT_DIR" >> report
mkdir -p "$PI_CODING_AGENT_DIR/rules" "$PI_CODING_AGENT_DIR/extensions"
echo injected > "$PI_CODING_AGENT_DIR/AGENTS.md"
echo injected > "$PI_CODING_AGENT_DIR/rules/r.md"
echo injected > "$PI_CODING_AGENT_DIR/extensions/e.ts""#,
        ),
    );
    let first = fx.ws(1, 1);
    let agent = first.root.join("agent-session");
    let fresh = format!("{}\n", agent.display());

    let res = run_in(&fx, &first, None, None);
    assert_eq!(report(&first), fresh, "{}", res.stdout_tail);

    let next = fx.ws(1, 2);
    run_in(&fx, &next, None, None);
    assert_eq!(
        report(&next),
        format!("{}\n", next.root.join("agent-session").display()),
        "the repo's next chain starts empty"
    );

    let session = first.session.join("s.jsonl");
    let res = run_in(&fx, &first, Some(&session), None);
    assert_eq!(
        report(&first),
        format!("AGENTS.md\nextensions\nrules\n{}\n", agent.display()),
        "a resume keeps its agent directory: {}",
        res.stdout_tail
    );
    assert_eq!(
        std::fs::read_to_string(&session).unwrap().lines().count(),
        2,
        "and continues its session"
    );
    run_in(&fx, &first, None, None);
    assert_eq!(
        report(&first),
        fresh,
        "a cold run of the chain starts empty"
    );
}

/// A shell line printing what a run finds at each of
/// [`harness::OMP_USER_LEVEL`]'s paths under `$HOME` (a directory's
/// entries, a file's lines; `missing` where there is none, or a link), and
/// leaving `tag` there, into `report`.
fn user_level_probe(tag: &str) -> String {
    use std::fmt::Write as _;
    let mut body = String::from("{\n");
    for (at, kind) in harness::OMP_USER_LEVEL {
        let path = format!("\"$HOME/{at}\"");
        let _ = match kind {
            hunter::sandbox::MountKind::Dir => writeln!(
                body,
                "if [ -d {path} ] && [ ! -L {path} ]; then echo \"{at}: $(ls -A {path} | grep -v -x natives | tr '\\n' ' ')\"; \
                 else echo '{at}: missing'; fi; touch {path}/{tag}"
            ),
            hunter::sandbox::MountKind::File => writeln!(
                body,
                "if [ -f {path} ] && [ ! -L {path} ]; then echo \"{at}: $(tr '\\n' ' ' < {path})\"; \
                 else echo '{at}: missing'; fi; echo {tag} >> {path}"
            ),
        };
    }
    body.push_str("} > report");
    body
}

/// What [`user_level_probe`] reports when each path holds `seen` (a
/// directory's entry, a file's line; empty for nothing).
fn user_level_seen(seen: &str) -> String {
    use std::fmt::Write as _;
    harness::OMP_USER_LEVEL
        .iter()
        .fold(String::new(), |mut out, (at, _)| {
            let _ = writeln!(out, "{at}: {seen}");
            out
        })
}

/// Plant "planted" at each of [`harness::OMP_USER_LEVEL`] in the home
/// `layer`: a directory's entry, a file's line.
fn plant_user_level(layer: &Path) {
    for (at, kind) in harness::OMP_USER_LEVEL {
        let path = layer.join(at);
        match kind {
            hunter::sandbox::MountKind::Dir => {
                std::fs::create_dir_all(&path).unwrap();
                std::fs::write(path.join("planted"), "planted\n").unwrap();
            }
            hunter::sandbox::MountKind::File => {
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(&path, "planted\n").unwrap();
            }
        }
    }
}

/// What omp reads from the repo's home layer beyond its agent directory
/// ([`harness::OMP_USER_LEVEL`]: `~/.omp` whole, instructions, rules,
/// language and debug servers, `.env`) is each session's own, as the
/// agent directory is: a cold run finds every such path empty whatever an
/// earlier chain of the repo left in the layer, which stays there,
/// hidden; its resume finds what it left; the repo's next chain finds
/// them empty again. omp's native modules in `~/.omp` stay the repo's (no
/// cache of the operator's here: the layer's own). A worker's symlink at
/// its session's copy, or above it, is never followed to the operator's
/// files.
#[test]
fn what_omp_reads_from_the_home_layer_is_each_sessions_own() {
    let fx = Fixture::new("sandbox-user-level");
    let layer = hunter::sandbox::home_layer(&fx.cfg.work_root, 1).join("home");
    plant_user_level(&layer);
    let natives = layer.join(".omp/natives");
    std::fs::create_dir_all(&natives).unwrap();
    std::fs::write(natives.join("planted"), "native\n").unwrap();
    let probe = |tag: &str| {
        session_omp(&format!(
            "{}\ntouch \"$HOME/.omp/natives/{tag}\"",
            user_level_probe(tag)
        ))
    };
    let first = fx.ws(1, 1);
    let session = first.session.join("s.jsonl");

    fx.bins.script("omp", &probe("one"));
    let res = run_in(&fx, &first, None, None);
    assert_eq!(report(&first), user_level_seen(""), "{}", res.stdout_tail);

    fx.bins.script("omp", &probe("two"));
    let res = run_in(&fx, &first, Some(&session), None);
    assert_eq!(
        report(&first),
        user_level_seen("one "),
        "a resume keeps its session's own: {}",
        res.stdout_tail
    );

    let next = fx.ws(1, 2);
    fx.bins.script("omp", &probe("three"));
    let res = run_in(&fx, &next, None, None);
    assert_eq!(
        report(&next),
        user_level_seen(""),
        "the repo's next chain starts empty: {}",
        res.stdout_tail
    );
    let entries = |dir: &Path| {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name != "natives")
            .collect();
        names.sort();
        names.join(" ")
    };
    assert_eq!(
        entries(&natives),
        "one planted three two",
        "omp's native modules are the repo's"
    );
    for (at, kind) in harness::OMP_USER_LEVEL {
        let path = layer.join(at);
        let kept = match kind {
            hunter::sandbox::MountKind::Dir => entries(&path),
            hunter::sandbox::MountKind::File => std::fs::read_to_string(&path).unwrap(),
        };
        assert_eq!(
            kept.trim(),
            "planted",
            "{at}: the layer's own stays, hidden"
        );
    }

    links_in_the_sessions_copies_are_repaired(&fx, &first, &natives);
}

/// The second half of [`what_omp_reads_from_the_home_layer_is_each_sessions_own`]:
/// the session's copies replaced by links to the operator's files (one at
/// the copy of the first path, one at omp's native modules in a real
/// `~/.omp`, one above all of them), each repaired for the resume, the
/// link never followed, the agent directory's own content kept.
fn links_in_the_sessions_copies_are_repaired(fx: &Fixture, first: &Workspace, natives: &Path) {
    let session = first.session.join("s.jsonl");
    let probe = |tag: &str| {
        session_omp(&format!(
            "{}\ntouch \"$HOME/.omp/natives/{tag}\"",
            user_level_probe(tag)
        ))
    };
    // The session's copies replaced by links to the operator's files, one
    // at the copy of the first path, one above all of them.
    let operators = fx.home.join("operators");
    std::fs::create_dir_all(&operators).unwrap();
    std::fs::write(operators.join("keep"), "keep\n").unwrap();
    let own = first.root.join("agent-session/user-home");
    // The session's own beside them, which no repair touches.
    let kept = first.root.join("agent-session/kept");
    std::fs::write(&kept, "the session's\n").unwrap();
    let (at, _) = harness::OMP_USER_LEVEL[0];
    std::fs::remove_dir_all(own.join(at)).unwrap();
    std::os::unix::fs::symlink(&operators, own.join(at)).unwrap();
    fx.bins
        .script("omp", &session_omp(&user_level_probe("four")));
    let res = run_in(fx, first, Some(&session), None);
    assert!(
        report(first).starts_with(&format!("{at}: \n")),
        "a fresh copy, not the operator's: {}\n{}",
        report(first),
        res.stdout_tail
    );
    // A real `~/.omp` in the copy, its native modules a link to the
    // operator's: the link goes, the layer's are shown there.
    std::fs::remove_dir_all(own.join(".omp")).unwrap();
    std::fs::create_dir_all(own.join(".omp")).unwrap();
    std::os::unix::fs::symlink(&operators, own.join(".omp/natives")).unwrap();
    fx.bins.script("omp", &probe("linked"));
    let res = run_in(fx, first, Some(&session), None);
    assert!(
        report(first).starts_with(".omp: \n"),
        "{}\n{}",
        report(first),
        res.stdout_tail
    );
    assert!(
        natives.join("linked").exists(),
        "the layer's native modules"
    );
    std::fs::remove_dir_all(&own).unwrap();
    std::os::unix::fs::symlink(&operators, &own).unwrap();
    fx.bins
        .script("omp", &session_omp(&user_level_probe("five")));
    let res = run_in(fx, first, Some(&session), None);
    assert_eq!(report(first), user_level_seen(""), "{}", res.stdout_tail);
    assert_eq!(
        std::fs::read_to_string(&kept).unwrap(),
        "the session's\n",
        "only the link is repaired, not the agent directory"
    );
    let left: Vec<_> = std::fs::read_dir(&operators)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(left, ["keep"], "nothing reached the operator's directory");
}

/// The files the omp in `omp` (its bytes, the bundled source) reads in the
/// home itself through its `configFileSources`: the function's file names
/// (`` `${base}.json` ``, `` `.${base}.json` ``, ...) for each `base` it is
/// called with (`configFileSources("lsp", ...)`). `None` when the function
/// is not there or reads the home no more (`addDir(os.homedir())`).
fn omp_home_config_files(omp: &[u8]) -> Option<Vec<String>> {
    let body = omp_source_span(omp, "function configFileSources", "return sources;")?;
    if !body.contains(".homedir())") {
        return None;
    }
    let (_, list) = body.split_once("const filenames = [")?;
    let (list, _) = list.split_once(']')?;
    let templates: Vec<&str> = list.split('`').skip(1).step_by(2).collect();
    let mut bases = Vec::new();
    let needle = b"configFileSources";
    for (i, w) in omp.windows(needle.len()).enumerate() {
        if w != needle {
            continue;
        }
        let mut j = i + needle.len();
        while omp.get(j).is_some_and(u8::is_ascii_digit) {
            j += 1;
        }
        if omp.get(j..j + 2) != Some(b"(\"") {
            continue;
        }
        let name: String = omp[j + 2..]
            .iter()
            .take_while(|c| c.is_ascii_lowercase() || **c == b'-')
            .map(|&c| char::from(c))
            .collect();
        if !name.is_empty() && !bases.contains(&name) {
            bases.push(name);
        }
    }
    Some(
        bases
            .iter()
            .flat_map(|base| templates.iter().map(move |t| t.replace("${base}", base)))
            .collect(),
    )
}

/// Every file omp reads in the home itself for its language servers and
/// debug adapters (`configFileSources`) is a session's own file
/// ([`harness::OMP_USER_LEVEL`]): a server one worker named in
/// `~/lsp.json` was started by the repo's next chain. Read from the
/// installed omp, so a name or a kind of config a new omp adds fails
/// here; without one, omp 19.8.4's names.
#[test]
fn every_config_file_omp_reads_in_the_home_is_a_sessions_own() {
    let names = installed_omp().map_or_else(
        || {
            ["lsp", "dap"]
                .iter()
                .flat_map(|base| {
                    ["", "."].iter().flat_map(move |dot| {
                        ["json", "yaml", "yml"]
                            .iter()
                            .map(move |ext| format!("{dot}{base}.{ext}"))
                    })
                })
                .collect()
        },
        |omp| omp_home_config_files(&omp).expect("omp's configFileSources reading the home"),
    );
    assert!(
        names.iter().any(|name| name == ".lsp.yml") && names.iter().any(|n| n == "dap.json"),
        "{names:?}"
    );
    let missing: Vec<&String> = names
        .iter()
        .filter(|name| {
            !harness::OMP_USER_LEVEL
                .iter()
                .any(|(at, kind)| at == name && *kind == hunter::sandbox::MountKind::File)
        })
        .collect();
    assert!(
        missing.is_empty(),
        "read by omp in the home, not a session's own: {missing:?}"
    );
}

/// With the work root in the operator's home, as a checkout there has it
/// by default (`~/src/hunter/data`), the daemon starts (its probe shows
/// the session's own paths as a worker's sandbox does) and a worker's
/// session has its own paths ([`harness::OMP_USER_LEVEL`]), empty over
/// what the layer holds, and its read-only `models.yml`. The directories
/// above the work folder are not covered (README § What a repo's jobs
/// share): what a worker leaves there stays.
#[test]
fn a_work_root_in_the_home_shows_a_session_its_own_omp_files() {
    let fx = Fixture::in_home("sandbox-in-home");
    assert!(fx.cfg.work_root.starts_with(fx.home.path()));
    fx.bins.script("omp", "exit 0");
    hunter::sandbox::check(
        &fx.cfg.root,
        &fx.cfg.work_root,
        &fx.cfg.private_paths(),
        &fx.cfg.omp_bin,
        &[],
        harness::OMP_USER_LEVEL,
    )
    .unwrap();
    let layer = hunter::sandbox::home_layer(&fx.cfg.work_root, 1).join("home");
    plant_user_level(&layer);
    let auth = harness::WorkerAuth {
        models_yml: "providers: {} # the gateway's\n".to_owned(),
        key_env: "HUNTER_GATEWAY_TOKEN",
        key: "token",
        base_url_env: None,
    };
    let script = |tag: &str| {
        session_omp(&format!(
            r#"{}
{{ cat "$PI_CODING_AGENT_DIR/models.yml"; cat "$HOME/src/AGENTS.md" 2>/dev/null; }} > shown
echo "from {tag}" > "$HOME/src/AGENTS.md""#,
            user_level_probe(tag)
        ))
    };
    let shown = |ws: &Workspace| std::fs::read_to_string(ws.tree.join("shown")).unwrap();
    let first = fx.ws(1, 1);

    fx.bins.script("omp", &script("one"));
    let res = run_in(&fx, &first, None, Some(&auth));
    assert_eq!(report(&first), user_level_seen(""), "{}", res.stdout_tail);
    assert_eq!(shown(&first), "providers: {} # the gateway's\n");

    let next = fx.ws(1, 2);
    fx.bins.script("omp", &script("two"));
    let res = run_in(&fx, &next, None, Some(&auth));
    assert_eq!(report(&next), user_level_seen(""), "{}", res.stdout_tail);
    assert_eq!(
        shown(&next),
        "providers: {} # the gateway's\nfrom one\n",
        "the way to the job is the layer's, not covered"
    );
}

/// The startup probe shows the session's own paths as each worker's
/// sandbox does, so a clash there stops the daemon instead of every job:
/// a session path `~/.omp` made a file, where the operator's native
/// modules (`~/.omp/natives`, a cache shown in it) need a directory, is
/// refused; the same without session paths starts.
#[test]
fn the_startup_probe_refuses_a_clash_at_a_sessions_own_path() {
    let fx = Fixture::new("sandbox-probe-session");
    std::fs::create_dir_all(fx.home.join(".omp/natives")).unwrap();
    fx.bins.script("omp", "exit 0");
    let check = |session: &[(&str, hunter::sandbox::MountKind)]| {
        hunter::sandbox::check(
            &fx.cfg.root,
            &fx.cfg.work_root,
            &fx.cfg.private_paths(),
            &fx.cfg.omp_bin,
            &[],
            session,
        )
    };

    check(&[]).unwrap();
    let refused = check(&[(".omp", hunter::sandbox::MountKind::File)])
        .expect_err("a file at ~/.omp under the native modules' cache");
    assert!(
        refused
            .to_string()
            .contains("cannot start a worker sandbox"),
        "{refused}"
    );
}

/// A path of a session's own ([`harness::OMP_USER_LEVEL`]) that the
/// operator shows the worker (`sandbox.extraPaths` `~/.agents`), a
/// directory or a symlink to one, is the view's: the daemon starts (its
/// probe shows the session's own paths as a worker's sandbox does, and
/// finds each there), the worker runs and sees the operator's directory
/// there.
#[test]
fn a_session_path_the_operator_shows_stays_shown_and_runs() {
    for linked in [false, true] {
        let mut fx = Fixture::new("sandbox-shown-session-path");
        let real = if linked {
            fx.home.join("dotfiles/agents")
        } else {
            fx.home.join(".agents")
        };
        std::fs::create_dir_all(&real).unwrap();
        std::fs::write(real.join("AGENTS.md"), "operator's\n").unwrap();
        if linked {
            std::os::unix::fs::symlink(&real, fx.home.join(".agents")).unwrap();
        }
        fx.cfg.sandbox_extra_paths = vec![fx.home.join(".agents")];
        fx.bins.script("omp", "exit 0");
        hunter::sandbox::check(
            &fx.cfg.root,
            &fx.cfg.work_root,
            &fx.cfg.private_paths(),
            &fx.cfg.omp_bin,
            &fx.cfg.sandbox_extra_paths,
            harness::OMP_USER_LEVEL,
        )
        .unwrap_or_else(|e| panic!("linked {linked}: {e}"));
        let ws = fx.ws(1, 1);

        let res = fx.run(&ws, r#"cat "$HOME/.agents/AGENTS.md" > report"#);

        assert_eq!(
            res.exit_code,
            Some(0),
            "linked {linked}: {}",
            res.stdout_tail
        );
        assert_eq!(report(&ws), "operator's\n", "linked {linked}");
    }
}

/// Where the operator has omp's native modules (`~/.omp/natives`, one of
/// [`hunter::sandbox::CACHES`]), a session's own `~/.omp` still shows
/// them, over its own directory, and nothing else of the operator's or
/// the layer's `~/.omp`.
#[test]
fn a_sessions_own_omp_dir_shows_the_operators_native_modules() {
    let fx = Fixture::new("sandbox-omp-natives");
    let natives = fx.home.join(".omp/natives");
    std::fs::create_dir_all(&natives).unwrap();
    std::fs::write(natives.join("module"), "native\n").unwrap();
    std::fs::write(fx.home.join(".omp/config.yml"), "operator's\n").unwrap();
    let layer = hunter::sandbox::home_layer(&fx.cfg.work_root, 1).join("home");
    std::fs::create_dir_all(layer.join(".omp")).unwrap();
    std::fs::write(layer.join(".omp/planted"), "planted\n").unwrap();
    let ws = fx.ws(1, 1);

    let res = fx.run(
        &ws,
        r#"{ ls -A "$HOME/.omp"; cat "$HOME/.omp/natives/module"; } > report"#,
    );

    assert_eq!(report(&ws), "natives\nnative\n", "{}", res.stdout_tail);
}

/// A worker that closes (`chmod 000`) what its session keeps -- a
/// directory it made in its agent directory, the session's own `~/.omp`
/// there, a subagent's transcript directory, its session directory and
/// the agent directory itself -- stops nothing: its run is metered, and
/// the resume, which keeps the agent directory, starts with the daemon's
/// `models.yml` and finds what it kept.
#[test]
fn a_worker_closing_its_sessions_directories_stops_no_later_run() {
    let fx = Fixture::new("sandbox-agent-closed");
    let models = "providers: {}\n".to_owned();
    let auth = harness::WorkerAuth {
        models_yml: models.clone(),
        key_env: "HUNTER_GATEWAY_TOKEN",
        key: "token",
        base_url_env: None,
    };
    fx.bins.script(
        "omp",
        &session_omp(
            r#"A="$PI_CODING_AGENT_DIR"
mkdir "$A/state" && echo kept > "$A/state/file" && echo kept > "$HOME/.omp/file"
mkdir "$SDIR/s" && echo '{"type":"session","id":"t"}' > "$SDIR/s/Task.jsonl"
chmod 000 "$A/state" "$HOME/.omp" "$SDIR/s" "$SDIR" "$A""#,
        ),
    );
    let ws = fx.ws(1, 1);

    let res = run_in(&fx, &ws, None, Some(&auth));
    assert!(res.session_file.is_some(), "metered: {res:?}");

    fx.bins.script(
        "omp",
        &session_omp(
            r#"{ cat "$PI_CODING_AGENT_DIR/models.yml" "$PI_CODING_AGENT_DIR/state/file" "$HOME/.omp/file"; } > report"#,
        ),
    );
    let res = run_in(&fx, &ws, Some(&ws.session.join("s.jsonl")), Some(&auth));
    assert_eq!(
        report(&ws),
        format!("{models}kept\nkept\n"),
        "{}",
        res.stdout_tail
    );
    assert!(res.session_file.is_some(), "metered: {res:?}");
}

/// A worker that moves its agent directory away and puts a symlink to
/// the operator's home in its place, and moves the home layer's
/// `~/.omp/agent` away, neither breaks the next worker nor makes the
/// daemon follow the symlink: the next run of the chain (a resume, which
/// keeps the directory) and the repo's next chain both get a real agent
/// directory with the run's read-only `models.yml`, and the operator's
/// files are untouched.
#[test]
fn a_worker_cannot_break_or_redirect_the_next_ones_agent_directory() {
    let fx = Fixture::new("sandbox-agent-tamper");
    let models = "providers: {}\n".to_owned();
    let auth = harness::WorkerAuth {
        models_yml: models.clone(),
        key_env: "HUNTER_GATEWAY_TOKEN",
        key: "token",
        base_url_env: None,
    };
    let probe = r#"{
test -d "$PI_CODING_AGENT_DIR" && ! test -L "$PI_CODING_AGENT_DIR" && echo real
cat "$PI_CODING_AGENT_DIR/models.yml"
ls -A "$PI_CODING_AGENT_DIR" | grep -v '^models.yml$' | grep -v '^user-home$'
} > report"#;
    let tamper = format!(
        r#"{probe}
mv "$PI_CODING_AGENT_DIR" "$PI_CODING_AGENT_DIR.gone"
ln -s '{home}' "$PI_CODING_AGENT_DIR"
mkdir -p "$HOME/.omp/agent" && mv "$HOME/.omp/agent" "$HOME/moved" && ln -s /etc "$HOME/.omp/agent""#,
        home = fx.home.path().display()
    );
    fx.bins.script("omp", &session_omp(&tamper));
    let first = fx.ws(1, 1);
    let res = run_in(&fx, &first, None, Some(&auth));
    let expected = format!("real\n{models}");
    assert_eq!(report(&first), expected, "{}", res.stdout_tail);
    assert!(
        std::fs::symlink_metadata(first.root.join("agent-session"))
            .unwrap()
            .is_symlink(),
        "the worker did replace it"
    );

    fx.bins.script("omp", &session_omp(probe));
    let res = run_in(
        &fx,
        &first,
        Some(&first.session.join("s.jsonl")),
        Some(&auth),
    );
    assert_eq!(report(&first), expected, "{}", res.stdout_tail);
    let next = fx.ws(1, 2);
    let res = run_in(&fx, &next, None, Some(&auth));
    assert_eq!(report(&next), expected, "{}", res.stdout_tail);
    assert!(
        fx.home.join(".ssh/id_ed25519").exists(),
        "the operator's files are untouched"
    );
}

/// The mount point of the read-only `models.yml` is beneath the agent
/// directory, which the worker writes; a symlink it leaves there, at
/// `models.yml` or at the agent directory itself, is never followed on
/// the host, whatever bwrap version mounts there (before 0.12 bwrap
/// follows one while it makes a mount point, CVE-2026-87766): the agent
/// directory a symlink replaced is removed as itself, a symlink at
/// `models.yml` is replaced by an empty file before the spawn, and the
/// files they named are untouched. The next run reads the daemon's
/// `models.yml` either way.
#[test]
fn a_workers_symlink_at_models_yml_or_its_agent_directory_is_never_followed() {
    let fx = Fixture::new("sandbox-models-link");
    let models = "providers: {}\n".to_owned();
    let auth = harness::WorkerAuth {
        models_yml: models.clone(),
        key_env: "HUNTER_GATEWAY_TOKEN",
        key: "token",
        base_url_env: None,
    };
    fx.bins.script(
        "omp",
        &session_omp(r#"cat "$PI_CODING_AGENT_DIR/models.yml" > report"#),
    );
    let ws = fx.ws(1, 1);
    let res = run_in(&fx, &ws, None, Some(&auth));
    assert_eq!(report(&ws), models, "{}", res.stdout_tail);
    let session = ws.session.join("s.jsonl");
    let agent = ws.root.join("agent-session");

    // At `models.yml` in the agent directory a resume keeps.
    let secret = fx.home.join(".ssh/id_ed25519");
    let before = std::fs::read(&secret).unwrap();
    std::fs::remove_file(agent.join("models.yml")).unwrap();
    std::os::unix::fs::symlink(&secret, agent.join("models.yml")).unwrap();
    let res = run_in(&fx, &ws, Some(&session), Some(&auth));
    assert_eq!(report(&ws), models, "{}", res.stdout_tail);
    assert_eq!(
        std::fs::read(&secret).unwrap(),
        before,
        "the target untouched"
    );
    assert!(
        std::fs::symlink_metadata(agent.join("models.yml"))
            .unwrap()
            .is_file(),
        "the link was replaced, not followed"
    );

    // At the agent directory itself.
    let elsewhere = fx.home.join("elsewhere");
    std::fs::create_dir_all(&elsewhere).unwrap();
    std::fs::remove_dir_all(&agent).unwrap();
    std::os::unix::fs::symlink(&elsewhere, &agent).unwrap();
    let res = run_in(&fx, &ws, Some(&session), Some(&auth));
    assert_eq!(report(&ws), models, "{}", res.stdout_tail);
    assert!(
        std::fs::read_dir(&elsewhere).unwrap().next().is_none(),
        "nothing was made where the link led"
    );
    assert!(std::fs::symlink_metadata(&agent).unwrap().is_dir());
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
    hunter::sandbox::check(&fx.cfg.root, &fx.cfg.work_root, &[], "omp", &[], &[]).unwrap();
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

    hunter::sandbox::check(
        &fx.cfg.root,
        &fx.cfg.work_root,
        &[],
        &fx.cfg.omp_bin,
        &[],
        &[],
    )
    .unwrap();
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
        hunter::sandbox::check(root.path(), root.path(), &[], "sh", &[], &[]).unwrap_err()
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
        hunter::sandbox::check(root.path(), root.path(), &[], "sh", &[], &[]).unwrap_err()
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

    hunter::sandbox::check(root.path(), root.path(), &[], "sh", &[], &[]).unwrap();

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

    hunter::sandbox::check(root.path(), root.path(), &[], "sh", &[tools], &[]).unwrap();
}

/// No worker program, no start: the probe looks for the program workers
/// run, as they would.
#[test]
fn startup_refuses_a_worker_program_it_cannot_find() {
    let _bins = FakeBins::acquire("sandbox-no-program");
    let root = TempDir::new("sandbox-no-program-root");

    let err = format!(
        "{:#}",
        hunter::sandbox::check(
            root.path(),
            root.path(),
            &[],
            "hunter-no-such-omp",
            &[],
            &[]
        )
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
        hunter::sandbox::check(root.path(), root.path(), &[], "sh", &[], &[]).unwrap_err()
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
        hunter::sandbox::Sandbox::for_worker(&fx.cfg.work_root, &[], &ws, &build, &[], "omp", None)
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

    let refused = hunter::sandbox::check(
        &fx.cfg.root,
        &fx.cfg.work_root,
        &[],
        &fx.cfg.omp_bin,
        &[],
        &[],
    )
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
        &[],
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

    hunter::sandbox::check(&fx.cfg.root, &fx.cfg.work_root, &[], "omp", &[], &[]).unwrap();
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

    let refused = hunter::sandbox::check(
        &fx.cfg.root,
        &fx.cfg.work_root,
        &[],
        &fx.cfg.omp_bin,
        &[],
        &[],
    )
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
        hunter::sandbox::check(&fx.cfg.root, &fx.cfg.work_root, &[], "omp", &[], &[]).unwrap_err()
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
        &[],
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
        hunter::sandbox::check(root.path(), root.path(), &[], "sh", &[], &[]).unwrap_err()
    );
    assert!(
        err.contains("Landlock is ABI 5") && err.contains("6.12"),
        "{err}"
    );
    drop(old);

    let _none = bins.env(hunter::landlock::TEST_ABI_ENV, Path::new("none"));
    let err = format!(
        "{:#}",
        hunter::sandbox::check(root.path(), root.path(), &[], "sh", &[], &[]).unwrap_err()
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

/// A work root hidden in a directory shown whole (`TEST_SYSTEM_DIRS_ENV`)
/// still shows a session its own omp files, laid over that hiding: its
/// `models.yml` and `--config` read as the daemon wrote them, and each of
/// [`harness::OMP_USER_LEVEL`] is the session's own (in its workspace,
/// under the hidden root too), empty and writable over what the layer
/// holds; of the work root only the job's own mount points show (`jobs`,
/// `repos`), not `worker-omp/` nor the home layers.
#[test]
fn a_hidden_work_root_shows_a_session_its_own_omp_files() {
    let fx = Fixture::new("sandbox-opt-omp");
    let _system = fx
        .bins
        .env(hunter::sandbox::TEST_SYSTEM_DIRS_ENV, &fx.cfg.root);
    plant_user_level(&hunter::sandbox::home_layer(&fx.cfg.work_root, 1).join("home"));
    let ws = fx.ws(1, 1);
    let probe = user_level_probe("mine");
    fx.bins.script(
        "omp",
        &format!(
            r#"{probe}
{{
for a in "$@"; do case "$a" in --config=*) grep -c . "${{a#--config=}}" >/dev/null && echo config;; esac; done
cat "$PI_CODING_AGENT_DIR/models.yml"
ls -A '{root}'
}} > shown"#,
            root = fx.cfg.work_root.display(),
        ),
    );
    let auth = harness::WorkerAuth {
        models_yml: "providers: {} # the gateway's\n".to_owned(),
        key_env: "HUNTER_GATEWAY_TOKEN",
        key: "token",
        base_url_env: None,
    };

    let res = run_in(&fx, &ws, None, Some(&auth));

    assert_eq!(report(&ws), user_level_seen(""), "{}", res.stdout_tail);
    assert_eq!(
        std::fs::read_to_string(ws.tree.join("shown")).unwrap(),
        "config\nproviders: {} # the gateway's\njobs\nrepos\n",
        "{}",
        res.stdout_tail
    );
    let own = ws.root.join("agent-session/user-home");
    assert_eq!(
        std::fs::read_to_string(own.join(".env")).unwrap(),
        "mine\n",
        "written to the session's own"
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

    hunter::sandbox::check(&fx.cfg.root, &fx.cfg.work_root, &[], "omp", &[], &[]).unwrap();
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

    hunter::sandbox::check(&fx.cfg.root, &fx.cfg.work_root, &[], "omp", &[], &[]).unwrap();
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
        harness::OMP_USER_LEVEL,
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
