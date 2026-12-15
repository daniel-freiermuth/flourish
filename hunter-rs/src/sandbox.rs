//! The worker sandbox: every omp worker (and the pre-PR reviewer, which
//! is one) runs under bwrap, in a filesystem that shows it its job and
//! the system's programs, and nothing of the operator's: no home, no ssh
//! or gpg agent, no credentials, no other job's files.
//!
//! **Scope: what the worker process can reach itself** -- its mounts,
//! home, environment, sockets, `/run/user`, `/proc`, cgroups, `/tmp` and
//! the config the daemon generates for it. A worker acts on untrusted
//! repository content with network access, so whatever it can reach can
//! leak: the operator's home is private unless named. What the *daemon*
//! does on the strength of what a worker left -- reading, writing or
//! removing a worker's files (symlinks included), running git in the
//! clone a worker commits into (its config, hooks, refs) -- is the
//! confused-deputy class, the standalone job repositories' to close, not
//! this sandbox's.
//!
//! **What a worker sees** ([`Sandbox::for_worker`]; bwrap's own root is
//! an empty tmpfs, read-only once everything is mounted):
//!
//! - read-only: `/usr`, `/etc`, `/opt`, the `/bin`, `/sbin`, `/lib*`
//!   links (or directories), `/sys`; `/proc` and a minimal `/dev`;
//! - empty: `/run` (only a `/etc/resolv.conf` it names is shown, so DNS
//!   works), so `/run/user/<uid>` with the session's agents and bus is
//!   not there; `/sys/fs/cgroup`, but for the worker's own cgroup, the
//!   one its run was started in (`<unit>/<n>-bwrap`), shown read-write
//!   at its own path (so `/proc/self/cgroup` names a writable cgroup):
//!   a worker may make cgroups below it and move its own processes there
//!   (hunter's own test suite does, as the daemon does), and end itself
//!   with its `cgroup.kill`, but reaches no cgroup above or beside it --
//!   no other unit's, not the daemon's, not its claim. The daemon's end
//!   of the run covers the cgroups below: freeze, SIGTERM and
//!   `cgroup.kill` are the whole subtree's. `/var/tmp`;
//! - `$HOME`, at the operator's own path so toolchains' absolute paths
//!   still resolve: the repo's persistent home layer (below), not the
//!   operator's home;
//! - read-write, at the paths the daemon names them by: the chain's
//!   workspace root `jobs/<origin>/` (tree, session, reviewer sessions
//!   and outputs); `/tmp`, the chain's `tmp/`, per-run scratch: made
//!   empty for each run and removed when it ends, however it ends
//!   ([`Scratch`]), and with the tree; the clone's `.git`, which the
//!   worktree commits into (see the scope above); the clone's `target/`
//!   (`Workspace::build_cache`); the run's own files under
//!   `<work_root>/out/` ([`Workspace::outputs`]) and no other;
//! - the operator's toolchains on the daemon's `PATH`, which is the
//!   worker's ([`View::plan`]). Outside `HOME`, by install prefix,
//!   read-only: an entry's parent when it is a `bin` or `sbin`, and the
//!   prefix of every executable's resolved file, the Nix store whole for
//!   one there. Under `HOME`, or the account's home should `HOME` name
//!   another (as given or resolved), nothing but what is
//!   named: a `PATH` directory there is shown as that directory only,
//!   copy-on-write in the repo's layer (so `pip install --user` into
//!   `~/.local/bin` stays with the repo), never its parent, and a link in
//!   it into the rest of the home is not followed. Never one overlapping
//!   a credential path ([`CREDENTIALS`]) or the work root. An entry not
//!   shown, and an executable whose resolved file is not, are warned
//!   about at startup ([`unshown_path_entries`],
//!   [`unshown_path_executables`]), the latter naming what to add to
//!   `sandbox.extraPaths`;
//! - read-only: the daemon's ssh wrapper directory
//!   (`child::install_ssh_wrapper`),
//!   `~/.gitconfig`, which the daemon writes for each run
//!   ([`worker_gitconfig`]): the operator's commit identity and no other
//!   setting of theirs, and the files the caller adds
//!   ([`Sandbox::ro_file`]: omp's worker config).
//!
//! **Home.** `$HOME` is `<work_root>/homes/repo-<id>/home` ([`home_layer`],
//! keyed by the repo, whatever its clone's path): empty at first, and
//! whatever a worker writes there stays for the repo's next worker, and
//! only for it. Over it, each of the operator's tool caches that exists
//! ([`CACHES`]), and each directory the operator adds with
//! `sandbox.extraPaths` (tool data elsewhere: uv's Pythons in
//! `~/.local/share/uv`, say; none overlapping a credential path), is an
//! overlay: the real directory below, read-only, and the repo's own
//! writable layer above (`overlays/<name>/{upper,work}`).
//! So a worker starts with the operator's toolchains and downloads, and
//! what it adds or changes there stays in its repo's layer; the real
//! caches never change. `~/.cargo` itself is not one (its
//! `credentials.toml`), only its `bin`, `registry`, `git` and advisory
//! databases; of `~/.omp` only `natives/`, the native modules and
//! grammars omp extracts on first start (a hundred megabytes a repo,
//! otherwise), and no config, login or session. omp's agent directory
//! is not in the layer but in the chain's workspace, one per session
//! (`backends::omp_scavenge::harness`): what one worker leaves there
//! never reaches another chain's.
//! Everything in the layer counts toward the repo's `repoCacheCapGiB`
//! and goes with the clone's untracked files when over it
//! (`workspace::sweep` step f).
//!
//! The layer is mounted by one worker at a time: the job lane runs one
//! job at a time (`crate::daemon`), and two mounts of one overlay upper
//! directory would corrupt it, so a second concurrent mount of a repo's
//! layer is refused ([`Sandbox::for_worker`]) rather than assumed away.
//!
//! **Process.** `bwrap --die-with-parent --unshare-pid ... -- setpriv
//! --pdeathsig KILL -- /usr/bin/env --default-signal=TERM <program> ...`,
//! started through [`crate::child`] like every process (its cgroup, its
//! leash), with the host's network (the auth gateway listens on
//! loopback) and a PID namespace of its own: no host process is there to
//! see, signal, renice, re-pin or re-prioritize, which the kernel allows
//! any process of the same uid and Landlock has no hook for. bwrap is its
//! init, reaping orphans. Lifetime stays with the cgroup, which freeze,
//! SIGTERM and `cgroup.kill` reach whatever the namespace: bwrap's
//! launcher starts with SIGTERM ignored (`child::Command::ignore_term`),
//! so an end's SIGTERM to every process in the cgroup reaches the worker,
//! which `env` gives back SIGTERM's default and whose trap runs, while
//! the launcher waits for it and exits with its status. The namespace
//! ends when the worker does: bwrap returns at the worker's exit and
//! whatever the worker left running is killed with the namespace
//! (SIGKILL, no grace). A daemon that dies outright takes the launcher
//! with it (SIGKILL), and the launcher the namespace.
//!
//! **Landlock.** bwrap starts in a Landlock domain ([`crate::landlock`],
//! set with no-new-privileges right before its exec) that handles no
//! filesystem or network access, only two scopes: no process in the
//! sandbox connects to an abstract unix socket made outside it (the host
//! network namespace's X server and D-Bus sockets) or signals a process
//! outside it (beside the PID namespace, which leaves none to name).
//! Processes outside still signal into it: the daemon's SIGTERM, the
//! cgroup's kill.
//!
//! **Keyring.** Right before the Landlock step bwrap joins a new
//! anonymous session keyring (`child::Command::confine`): the daemon's,
//! which under a systemd user service (`KeyringMode=inherit`) links the
//! operator's user keyring `_uid.<uid>`, and so every key in it, is not
//! the worker's. That alone does not do: `_uid.<uid>` lets its owner
//! link it and is listed in `/proc/keys`, so after Landlock a seccomp
//! filter ([`crate::seccomp`]) makes `keyctl`, `add_key` and
//! `request_key` fail with `ENOSYS` for everything in the sandbox. Tools
//! that need kernel keys (a Kerberos `KEYRING:` cache) do not work there.
//!
//! **Environment** (set inside, over what the caller passes): `HOME`;
//! `TMPDIR`, `TMP`, `TEMP` = `/tmp`; `GIT_SSH_COMMAND` = ssh with the
//! sandbox home's `.ssh/config`, or none (`-F /dev/null`): in the user
//! namespace root's files read as nobody's, and ssh refuses a system
//! config it cannot trust. `SSH_AUTH_SOCK` and `XDG_RUNTIME_DIR` are
//! removed: there is no agent and no runtime directory.
//!
//! **Startup.** The daemon starts no worker without this sandbox: it
//! refuses to start unless bwrap is on its `PATH`, the kernel has
//! Landlock's scopes (ABI 6, Linux 6.12), the worker program
//! (`ompBin`) resolves to a file a sandbox shows (one in the home outside
//! anything shown is refused, naming what to add to `sandbox.extraPaths`),
//! and a probe sandbox, overlay included, runs it there ([`check`]).

use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{LazyLock, Mutex, PoisonError};

use crate::workspace::Workspace;

/// The directory in the work root that holds every repo's home layer.
const HOMES_DIR: &str = "homes";

/// In a repo's layer: the directory the worker's `$HOME` is.
const HOME_DIR: &str = "home";

/// In a repo's layer: one `<name>/{upper,work}` per overlaid cache.
const OVERLAYS_DIR: &str = "overlays";

/// In a chain's workspace root: the worker's `/tmp`.
const TMP_DIR: &str = "tmp";

/// In a chain's workspace root: where the run's [`Workspace::outputs`]
/// are while it runs ([`Staged`]).
const OUTPUTS_DIR: &str = "out";

/// In [`HOMES_DIR`]: the scratch directory of the startup probe.
const PROBE_DIR: &str = ".probe";

/// The operator's tool caches, relative to `$HOME`, each shown to a
/// worker as an overlay when it exists (module docs).
pub const CACHES: &[&str] = &[
    ".rustup",
    ".cargo/bin",
    ".cargo/registry",
    ".cargo/git",
    ".cargo/advisory-db",
    ".cargo/advisory-dbs",
    ".bun",
    ".npm",
    ".local/share/pnpm",
    ".cache/pnpm",
    ".cache/ms-playwright",
    ".cache/pip",
    ".gradle/caches",
    ".gradle/wrapper",
    ".gradle/jdks",
    ".jdks",
    "go",
    ".omp/natives",
];

/// In a repo's layer, beside `home/` (so outside what a worker sees but
/// through its read-only bind): the run's git configuration
/// ([`worker_gitconfig`]).
const GITCONFIG_FILE: &str = "gitconfig";

/// The identity a worker commits as when the operator's git config names
/// none: an address no mail reaches (`.invalid`, RFC 2606).
pub const NEUTRAL_IDENTITY: (&str, &str) = ("hunter", "hunter@hunter.invalid");

/// What runs the worker's program inside, giving SIGTERM back its
/// default action (module docs: process).
const ENV_PROGRAM: &str = "/usr/bin/env";

/// The links (or directories) at `/` that point into `/usr` on a
/// merged-usr system, shown as they are.
const ROOT_LINKS: &[&str] = &["/bin", "/sbin", "/lib", "/lib32", "/lib64", "/libx32"];

/// Test builds only: more directories, `PATH`-style, every sandbox
/// shows read-write at their own paths (the tests' scratch directories,
/// where their scripted programs and fixtures live). Never read by the
/// daemon itself.
#[cfg(feature = "test-support")]
pub const TEST_BINDS_ENV: &str = "HUNTER_TEST_SANDBOX_BINDS";

/// The home layers mounted right now ([`Sandbox::for_worker`]).
static MOUNTED: Mutex<BTreeSet<PathBuf>> = Mutex::new(BTreeSet::new());

/// The absolute path of `bwrap`, looked up on the daemon's `PATH` once
/// per process (a worker's own `PATH` may differ, and tests narrow the
/// daemon's to a directory of fakes).
fn bwrap() -> io::Result<&'static Path> {
    static BWRAP: LazyLock<Option<PathBuf>> = LazyLock::new(|| on_path(OsStr::new("bwrap")));
    BWRAP.as_deref().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "bwrap (bubblewrap) not found on PATH: hunter runs every worker in a bwrap \
             sandbox and starts none without it",
        )
    })
}

/// The absolute path of `setpriv` (util-linux), looked up like
/// [`bwrap`]: what re-arms the worker's parent-death signal inside the
/// sandbox ([`Sandbox::command`]).
fn setpriv() -> io::Result<&'static Path> {
    static SETPRIV: LazyLock<Option<PathBuf>> =
        LazyLock::new(|| on_path(OsStr::new("setpriv")).and_then(|p| p.canonicalize().ok()));
    SETPRIV.as_deref().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "setpriv (util-linux) not found on PATH: hunter starts every sandboxed worker \
             with it, so that the worker dies with its sandbox",
        )
    })
}

/// `name` on the daemon's `PATH`, as an executable file.
fn on_path(name: &OsStr) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(name))
        .find(|candidate| is_executable_file(candidate))
}

fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// The program a worker runs, as the daemon would start it: a name with
/// a `/` in it as the path it is, any other looked up on its `PATH` (as
/// `execvp` does); and the file it resolves to. Not found is the spawn's
/// error, as it was before the sandbox.
fn resolve(program: &OsStr) -> io::Result<(PathBuf, PathBuf)> {
    use std::os::unix::ffi::OsStrExt as _;
    let given = Path::new(program);
    let found = if program.as_bytes().contains(&b'/') {
        Some(given.to_owned()).filter(|p| is_executable_file(p))
    } else {
        on_path(program)
    }
    .ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            format!("{}: no such executable on PATH", given.display()),
        )
    })?;
    let target = found.canonicalize()?;
    Ok((found, target))
}

/// Repo `repo_id`'s home layer: `<work_root>/homes/repo-<id>`. Keyed by
/// the repo, not its clone's path, so two repos never share one and a
/// repo whose row names the operator's own checkout has one the cap and
/// the reaper find like any other.
pub fn home_layer(work_root: &Path, repo_id: i64) -> PathBuf {
    work_root.join(HOMES_DIR).join(format!("repo-{repo_id}"))
}

/// Remove a home layer, or anything else an overlay or a worker worked
/// in: overlayfs leaves its `work/work` directory mode 000, and a worker
/// may leave any mode, which `remove_dir_all` cannot enter, so every
/// directory is made the owner's first. No symlink is followed: one is
/// removed as itself, and so is `layer` when it is one or a file. Gone
/// already is success.
pub fn remove_layer(layer: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    match fs::symlink_metadata(layer) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
        Ok(meta) if !meta.is_dir() => return fs::remove_file(layer),
        Ok(_) => {}
    }
    let mut stack = vec![layer.to_owned()];
    while let Some(dir) = stack.pop() {
        let Ok(meta) = fs::symlink_metadata(&dir) else {
            continue;
        };
        if !meta.is_dir() {
            continue;
        }
        // Unconditionally: a no-op for a directory that is the owner's
        // already, and every directory in a layer is the daemon's.
        let mode = meta.permissions().mode() | 0o700;
        fs::set_permissions(&dir, fs::Permissions::from_mode(mode))?;
        if let Ok(entries) = fs::read_dir(&dir) {
            stack.extend(entries.flatten().map(|e| e.path()));
        }
    }
    fs::remove_dir_all(layer)
}

/// bwrap's arguments, built in order: bwrap applies its mounts in the
/// order given, a later one over an earlier. With the destinations of its
/// binds, overlays and links, the paths it makes in the sandbox
/// ([`make_way`]).
#[derive(Clone, Default)]
struct Args {
    args: Vec<OsString>,
    dests: Vec<PathBuf>,
}

impl Args {
    fn arg(&mut self, arg: impl AsRef<OsStr>) -> &mut Self {
        self.args.push(arg.as_ref().to_owned());
        self
    }

    /// `op src dest`: a bind of `src` at `dest`.
    fn bind(&mut self, op: &str, src: impl AsRef<OsStr>, dest: impl AsRef<OsStr>) -> &mut Self {
        self.dests.push(PathBuf::from(dest.as_ref()));
        self.arg(op).arg(src).arg(dest)
    }

    /// An overlay at `dest`: `lower` below, read-only; `upper` above,
    /// where writes go; `work`, overlayfs's scratch on `upper`'s
    /// filesystem.
    fn overlay(&mut self, lower: &Path, upper: &Path, work: &Path, dest: &Path) -> &mut Self {
        self.dests.push(dest.to_owned());
        self.arg("--overlay-src")
            .arg(lower)
            .arg("--overlay")
            .arg(upper)
            .arg(work)
            .arg(dest)
    }

    /// A symlink at `link` to `target`.
    fn symlink(&mut self, target: impl AsRef<OsStr>, link: &Path) -> &mut Self {
        self.dests.push(link.to_owned());
        self.arg("--symlink").arg(target).arg(link)
    }

    fn setenv(&mut self, key: &str, value: impl AsRef<OsStr>) -> &mut Self {
        self.arg("--setenv").arg(key).arg(value)
    }
}

/// System directories every sandbox shows already (`system`): a `PATH`
/// entry inside one needs no bind of its own.
const SYSTEM_DIRS: &[&str] = &["/usr", "/etc", "/opt"];

/// What a worker never sees, relative to `$HOME`: keys, logins and
/// tokens, the session's keyrings and browser profiles. Neither a `PATH`
/// entry nor a `sandbox.extraPaths` entry inside one of these, or holding
/// one, is shown ([`credential_overlap`]). `~/.omp` but its `natives/`
/// (one of [`CACHES`]). What a worker's `~/.omp` holds besides is the
/// repo's layer, never the operator's directory; the daemon's own omp
/// settings and gateway `models.yml` ([`Sandbox::ro_file`]) are files it
/// writes for the worker in `<work_root>/worker-omp/`, not the
/// operator's, so no credential of theirs.
pub const CREDENTIALS: &[&str] = &[
    ".ssh",
    ".gnupg",
    ".config/gh",
    ".config/glab-cli",
    ".omp",
    ".local/share/keyrings",
    ".password-store",
    ".git-credentials",
    ".netrc",
    ".cargo/credentials",
    ".cargo/credentials.toml",
    ".docker",
    ".aws",
    ".kube",
    ".config/gcloud",
    ".mozilla",
    ".librewolf",
    ".config/google-chrome",
    ".config/chromium",
    ".config/BraveSoftware",
    ".config/vivaldi",
];

/// The one part of a [`CREDENTIALS`] entry a worker sees: omp's native
/// modules.
const OMP_NATIVES: &str = ".omp/natives";

/// `raw` as an absolute path: `~` and `~/…` against `HOME`, an absolute
/// path as it is; `None` for anything else.
pub fn expand_home(raw: &str) -> Option<PathBuf> {
    let home = || {
        std::env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|h| h.is_absolute())
    };
    match raw.strip_prefix('~') {
        Some("") => home(),
        Some(rest) => rest
            .strip_prefix('/')
            .and_then(|rest| Some(home()?.join(rest))),
        None => Some(PathBuf::from(raw)).filter(|p| p.is_absolute()),
    }
}

/// The credential path (a [`CREDENTIALS`] entry under `HOME` or under the
/// operator's home as the user database names it, should `HOME` say
/// otherwise, or the session's `/run/user`) that `path` lies inside or
/// holds, if any. Both sides as given and as the filesystem resolves them
/// ([`resolved`]: a credential path that is a symlink, `~/.ssh ->
/// /data/ssh`, or lies under one, `~/.config -> /data/config`, is also
/// where it leads), so a symlink is no way around it.
pub fn credential_overlap(path: &Path) -> Option<PathBuf> {
    let homes = private_homes(std::env::var_os("HOME").map(PathBuf::from).as_deref());
    let paths: Vec<PathBuf> = [Some(path.to_owned()), path.canonicalize().ok()]
        .into_iter()
        .flatten()
        .collect();
    let overlaps =
        |secret: &Path, path: &Path| path.starts_with(secret) || secret.starts_with(path);
    for path in &paths {
        if overlaps(Path::new("/run/user"), path) {
            return Some(PathBuf::from("/run/user"));
        }
    }
    for home in &homes {
        let natives = home.join(OMP_NATIVES);
        let natives = [resolved(&natives), natives];
        for rel in CREDENTIALS {
            let secret = home.join(rel);
            for form in [resolved(&secret), secret.clone()] {
                let hit = paths.iter().any(|path| {
                    overlaps(&form, path) && !natives.iter().any(|n| path.starts_with(n))
                });
                if hit {
                    return Some(secret);
                }
            }
        }
    }
    None
}

/// The operator's homes, private unless named: `home` (`HOME`) and the
/// account's home as the user database names it, should `HOME` say
/// otherwise; each as given and as resolved.
fn private_homes(home: Option<&Path>) -> Vec<PathBuf> {
    let account = nix::unistd::User::from_uid(nix::unistd::getuid())
        .ok()
        .flatten()
        .map(|user| user.dir);
    [home.map(Path::to_owned), account]
        .into_iter()
        .flatten()
        .filter(|home| home.is_absolute())
        .flat_map(|home| [home.canonicalize().ok(), Some(home)])
        .flatten()
        .collect()
}

/// `path` as the filesystem resolves it: its deepest existing ancestor
/// canonicalized, the rest as given (a credential path need not exist to
/// be one, while a symlink above it still decides where it would be).
fn resolved(path: &Path) -> PathBuf {
    let mut rest = Vec::new();
    let mut at = path;
    loop {
        if let Ok(real) = at.canonicalize() {
            return rest.iter().rev().fold(real, |acc, part| acc.join(part));
        }
        match (at.parent(), at.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name);
                at = parent;
            }
            _ => return path.to_owned(),
        }
    }
}

/// The directories on the daemon's `PATH`, which a worker's `PATH` is.
fn path_dirs() -> Vec<PathBuf> {
    std::env::var_os("PATH").map_or_else(Vec::new, |path| std::env::split_paths(&path).collect())
}

/// Whether `path` lies inside the work root or holds it, as given and as
/// resolved: the work root holds every job's files, which a worker sees
/// only of its own job.
pub fn overlaps_work_root(path: &Path, work_root: &Path) -> bool {
    let both = |p: &Path| -> Vec<PathBuf> {
        [Some(p.to_owned()), p.canonicalize().ok()]
            .into_iter()
            .flatten()
            .collect()
    };
    let roots = both(work_root);
    both(path)
        .iter()
        .any(|p| roots.iter().any(|r| p.starts_with(r) || r.starts_with(p)))
}

/// Whether the sandbox can show directory `dir` of the operator's tools,
/// and why not otherwise: not an absolute path, missing, overlapping a
/// credential path ([`credential_overlap`]) or the work root
/// ([`overlaps_work_root`]).
fn shown(dir: &Path, work_root: &Path) -> Result<(), String> {
    if !dir.is_absolute() {
        return Err("not an absolute path".to_owned());
    }
    if !dir.is_dir() {
        return Err("not a directory".to_owned());
    }
    if let Some(secret) = credential_overlap(dir) {
        return Err(format!(
            "overlaps {}, which holds credentials",
            secret.display()
        ));
    }
    if overlaps_work_root(dir, work_root) {
        return Err(format!("overlaps the work root {}", work_root.display()));
    }
    Ok(())
}

/// Every entry of the daemon's `PATH` a worker will not see, and why: the
/// daemon warns about each at startup, since a tool there is missing in
/// every worker.
pub fn unshown_path_entries(work_root: &Path) -> Vec<(PathBuf, String)> {
    path_dirs()
        .into_iter()
        .filter_map(|dir| shown(&dir, work_root).err().map(|why| (dir, why)))
        .collect()
}

/// Every executable in a `PATH` entry a worker sees that resolves (a
/// symlink) to a file the worker does not see, with that file, and the
/// directory to name in `sandbox.extraPaths` to show it where that would
/// do ([`extra_path_for`]: the file lies in the home, outside anything
/// shown, and the directory may be shown): what the daemon warns about at
/// startup ([`View`]). `HOME` and `extra` as the workers' sandboxes have
/// them.
pub fn unshown_path_executables(
    work_root: &Path,
    extra: &[PathBuf],
) -> Vec<(PathBuf, PathBuf, Option<PathBuf>)> {
    let Some(home) = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|h| h.is_absolute())
    else {
        return Vec::new();
    };
    let view = View::plan(&home, work_root, extra, None);
    view.resolutions()
        .into_iter()
        .filter(|(_, target)| !view.visible(target))
        .map(|(exe, target)| {
            let add = Some(extra_path_for(&target))
                .filter(|dir| view.in_home(&target) && shown(dir, work_root).is_ok());
            (exe, target, add)
        })
        .collect()
}

/// The directory to name in `sandbox.extraPaths` to show `file`: the
/// install prefix of its directory (an npm package's `node_modules/omp`
/// for its `bin/omp.js`).
pub fn extra_path_for(file: &Path) -> PathBuf {
    file.parent()
        .map_or_else(|| file.to_owned(), install_prefix)
}

/// Where the Nix store is: a store path's programs run an interpreter and
/// load libraries from other store paths, so the store is shown whole.
const NIX_STORE: &str = "/nix/store";

/// The install prefix a `bin` or `sbin` directory belongs to, its parent
/// (`/opt/node/v22` for `.../v22/bin`, whose `npm` links into `../lib`);
/// any other directory is its own. Only ever shown outside `HOME`.
fn install_prefix(dir: &Path) -> PathBuf {
    // `/bin`'s parent is `/`, which is never shown (it holds the work
    // root and the home's credentials), so the entry itself is.
    match (dir.file_name().and_then(OsStr::to_str), dir.parent()) {
        (Some("bin" | "sbin"), Some(parent)) => parent.to_owned(),
        _ => dir.to_owned(),
    }
}

/// The tool caches ([`CACHES`] under `home`) and the operator's `extra`
/// directories, which are shown copy-on-write where they may be.
fn shared_dirs<'a>(home: &'a Path, extra: &'a [PathBuf]) -> impl Iterator<Item = PathBuf> + 'a {
    CACHES
        .iter()
        .map(|rel| home.join(rel))
        .chain(extra.iter().cloned())
}

/// Every tool cache and `extra` directory that exists but a worker will
/// not see, and why ([`shown`]: it overlaps a credential path or the work
/// root, a work root under `~/go` say): the daemon warns about each at
/// startup. `HOME` as the workers' sandboxes have it.
pub fn unshown_caches(work_root: &Path, extra: &[PathBuf]) -> Vec<(PathBuf, String)> {
    let Some(home) = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|h| h.is_absolute())
    else {
        return Vec::new();
    };
    shared_dirs(&home, extra)
        .filter(|dir| dir.is_dir())
        .filter_map(|dir| shown(&dir, work_root).err().map(|why| (dir, why)))
        .collect()
}

/// How a sandbox shows a directory beyond the system's and the job's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Show {
    /// An overlay with the repo's own writable layer above the real
    /// directory: tool caches, `sandbox.extraPaths`, and `PATH`
    /// directories under `HOME`, where `pip install --user` and the like
    /// write.
    CopyOnWrite,
    /// A read-only bind: toolchains outside `HOME`.
    ReadOnly,
}

/// The directories a worker sees of the operator's tools, and how
/// ([`Self::plan`]).
#[derive(Debug, Default)]
struct View {
    /// Where each shown directory is mounted, the path it resolves to,
    /// and how; in mount order once planned: a directory before any
    /// inside it.
    dirs: Vec<(PathBuf, Show)>,
    /// A shown directory's path as given where that is not the path it
    /// resolves to (it is a symlink, or lies under one: `~/.bun ->
    /// /data/bun`, a symlinked `HOME`), with that path: a symlink to the
    /// mount in the sandbox, unless the given path lies in one of the
    /// system's or another shown directory, where the host's own symlink
    /// is seen already.
    links: std::collections::BTreeMap<PathBuf, PathBuf>,
    /// What a path lies in to be seen: the mounts, and the given paths
    /// that lead to them.
    seen: Vec<PathBuf>,
    /// The `PATH` entries a worker sees.
    entries: Vec<PathBuf>,
    /// The worker's program: where it was found, and the file it is.
    program: Option<(PathBuf, PathBuf)>,
    /// `HOME`, as given and as resolved: what copy-on-write layers are
    /// named relative to ([`overlay_name`]).
    homes: Vec<PathBuf>,
    /// [`private_homes`]: what nothing is shown of unless named.
    private: Vec<PathBuf>,
}

impl View {
    /// What a worker sees of the operator's tools:
    ///
    /// - every tool cache ([`CACHES`] under `home`) and `extra` directory
    ///   that exists and may be shown ([`shown`]: not overlapping a
    ///   credential path or the work root), copy-on-write, exactly as
    ///   named;
    /// - each `PATH` entry, and the directory the `program` was found in:
    ///   under `home` ([`Self::in_home`]) that directory only,
    ///   copy-on-write; elsewhere its install prefix ([`install_prefix`]),
    ///   or the entry itself where the prefix may not be shown, read-only;
    ///   nothing where neither may ([`shown`]) or it is seen already;
    /// - for each executable in a seen entry that resolves to a file
    ///   outside `home` (a symlink: a linuxbrew or `/opt` tool, the
    ///   program), the install prefix of that file, by the same rule, the
    ///   whole Nix store for one in it. One that resolves into `home`
    ///   outside what is shown is not followed: the home is private
    ///   unless named ([`unshown_path_executables`]).
    fn plan(
        home: &Path,
        work_root: &Path,
        extra: &[PathBuf],
        program: Option<(PathBuf, PathBuf)>,
    ) -> Self {
        let mut view = Self {
            homes: [Some(home.to_owned()), home.canonicalize().ok()]
                .into_iter()
                .flatten()
                .collect(),
            private: private_homes(Some(home)),
            ..Self::default()
        };
        for dir in shared_dirs(home, extra) {
            if shown(&dir, work_root).is_ok() {
                view.add(dir, Show::CopyOnWrite);
            }
        }
        for dir in path_dirs() {
            if dir.is_absolute() && dir.is_dir() && view.show_prefix(&dir, work_root) {
                view.entries.push(dir);
            }
        }
        if let Some((found, _)) = &program
            && let Some(dir) = found.parent()
        {
            view.show_prefix(dir, work_root);
        }
        view.program = program;
        for (_, target) in view.resolutions() {
            view.show_target(&target, work_root);
        }
        // Parents first, so a directory inside another is mounted over
        // it; a read-only one inside another is shown by it already.
        view.dirs.sort_by_key(|(dir, _)| dir.components().count());
        let dirs = std::mem::take(&mut view.dirs);
        for (dir, show) in &dirs {
            let inside = dirs
                .iter()
                .any(|(other, _)| other != dir && dir.starts_with(other));
            if !(inside && *show == Show::ReadOnly) {
                view.dirs.push((dir.clone(), *show));
            }
        }
        // A given path in a directory the sandbox shows as the host has
        // it (the system's, a mount, another given path made a link) is
        // the host's own symlink there already: no link is made over it.
        let given: Vec<PathBuf> = view.links.keys().cloned().collect();
        let mirrored: Vec<&Path> = SYSTEM_DIRS
            .iter()
            .chain(ROOT_LINKS)
            .map(Path::new)
            .chain(dirs.iter().map(|(dir, _)| dir.as_path()))
            .collect();
        view.links.retain(|link, _| {
            !mirrored
                .iter()
                .copied()
                .chain(given.iter().map(PathBuf::as_path).filter(|g| g != link))
                .any(|dir| link.starts_with(dir))
        });
        view
    }

    /// Whether `path` lies in a directory a worker sees of the system or
    /// of this view.
    fn visible(&self, path: &Path) -> bool {
        SYSTEM_DIRS
            .iter()
            .chain(ROOT_LINKS)
            .map(Path::new)
            .chain(self.seen.iter().map(PathBuf::as_path))
            .any(|dir| path.starts_with(dir))
    }

    /// Show `dir` at the path it resolves to, its given path leading
    /// there ([`Self::links`]).
    fn add(&mut self, dir: PathBuf, show: Show) {
        let mount = dir.canonicalize().unwrap_or_else(|_| dir.clone());
        if mount != dir {
            self.seen.push(dir.clone());
            self.links.insert(dir, mount.clone());
        }
        if self.dirs.iter().any(|(d, _)| *d == mount) {
            return;
        }
        self.seen.push(mount.clone());
        self.dirs.push((mount, show));
    }

    /// Show `dir`'s install prefix, else `dir` itself, if either may be
    /// shown and `dir` is not seen already; whether `dir` is seen after.
    /// Seen by its own path: one that resolves into a shown directory
    /// (`~/bin -> /usr/local/bin`) is added all the same, for the link
    /// its path needs ([`Self::add`]).
    fn show_prefix(&mut self, dir: &Path, work_root: &Path) -> bool {
        if self.visible(dir) {
            return true;
        }
        let in_home = self.in_home(dir);
        let prefix = (!in_home).then(|| install_prefix(dir));
        for candidate in prefix.into_iter().chain([dir.to_owned()]) {
            if shown(&candidate, work_root).is_ok() {
                let show = if in_home {
                    Show::CopyOnWrite
                } else {
                    Show::ReadOnly
                };
                self.add(candidate, show);
                return true;
            }
        }
        false
    }

    /// Whether `path`, as given or as resolved, lies in a home (`HOME` or
    /// the account's, [`private_homes`]), of which nothing is shown
    /// unless named.
    fn in_home(&self, path: &Path) -> bool {
        let resolved = path.canonicalize().ok();
        self.private.iter().any(|home| {
            path.starts_with(home) || resolved.as_ref().is_some_and(|r| r.starts_with(home))
        })
    }

    /// Make the file `target` an executable resolves to seen, if it lies
    /// outside the home: the Nix store whole for one in it, else its
    /// directory's install prefix.
    fn show_target(&mut self, target: &Path, work_root: &Path) {
        if self.visible(target) || self.in_home(target) {
            return;
        }
        if target.starts_with(NIX_STORE) {
            if Path::new(NIX_STORE).is_dir() {
                self.add(PathBuf::from(NIX_STORE), Show::ReadOnly);
            }
        } else if let Some(dir) = target.parent() {
            self.show_prefix(dir, work_root);
        }
    }

    /// Why the program cannot run, when its file lies in the home outside
    /// anything shown: shown alone it would not do (an npm or bun install
    /// runs its whole package), and the home is private unless named, so
    /// the operator names it.
    fn program_in_hidden_home(&self) -> Option<io::Error> {
        let (_, file) = self.program.as_ref()?;
        (!self.visible(file) && self.in_home(file)).then(|| {
            io::Error::other(format!(
                "the worker program is {}, in your home outside anything workers see \
                 (the home is private unless named): add {} to sandbox.extraPaths",
                file.display(),
                extra_path_for(file).display()
            ))
        })
    }

    /// Every executable of the seen `PATH` entries, and the program, that
    /// resolves to another file, with that file. Only symlinks: any other
    /// file of a seen entry is seen with it.
    fn resolutions(&self) -> Vec<(PathBuf, PathBuf)> {
        let mut found = Vec::new();
        for dir in &self.entries {
            let Ok(entries) = fs::read_dir(dir) else {
                continue;
            };
            for entry in entries.flatten() {
                if !entry.file_type().is_ok_and(|t| t.is_symlink()) {
                    continue;
                }
                let exe = entry.path();
                if let Ok(target) = exe.canonicalize()
                    && is_executable_file(&target)
                {
                    found.push((exe, target));
                }
            }
        }
        if let Some((exe, target)) = &self.program
            && exe != target
        {
            found.push((exe.clone(), target.clone()));
        }
        found
    }
}

/// The name of shared directory `dir`'s writable layer in a repo's
/// `overlays/`: its path under the first of `homes` it lies in (`HOME`
/// as given and as resolved) with `/` as `+` (`.cargo+bin`), or its
/// absolute path so for one elsewhere, after a `+` (`+opt+tools`), so the
/// two never meet.
fn overlay_name(homes: &[PathBuf], dir: &Path) -> String {
    homes
        .iter()
        .find_map(|home| dir.strip_prefix(home).ok())
        .map_or_else(
            || {
                format!(
                    "+{}",
                    dir.to_string_lossy()
                        .trim_start_matches('/')
                        .replace('/', "+")
                )
            },
            |rel| rel.to_string_lossy().replace('/', "+"),
        )
}

/// Make way in the home layer `base`, which the sandbox shows at `home`,
/// for what bwrap puts at `dest` (a mount, a symlink; [`Args::dests`]):
/// it follows a symlink above `dest` and fails on anything there that is
/// not a directory, and a symlink refuses anything in its place. What a
/// worker left there (a `~/.cargo` renamed away and replaced by a symlink
/// or a file) is removed, without following a symlink ([`remove_layer`]):
/// the first directory above `dest` that is not a real directory, else
/// what is at `dest` itself, which the mount or link hides anyway; bwrap
/// makes what is missing. Nothing for a `dest` outside `home`.
fn make_way(base: &Path, home: &Path, dest: &Path) -> io::Result<()> {
    let Ok(rel) = dest.strip_prefix(home) else {
        return Ok(());
    };
    let mut at = base.to_owned();
    let mut parts = rel.components();
    let last = parts.next_back();
    for part in parts {
        at.push(part);
        match fs::symlink_metadata(&at) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => return remove_layer(&at),
            Err(_) => return Ok(()),
        }
    }
    last.map_or(Ok(()), |last| remove_layer(&at.join(last)))
}

/// A chain's `jobs/<origin>/tmp`, which a worker's run has as `/tmp`.
pub fn scratch_dir(root: &Path) -> PathBuf {
    root.join(TMP_DIR)
}

/// Remove a chain's `/tmp` with all that is in it, following no symlink a
/// worker left there ([`remove_layer`]). Gone already is success.
pub fn clear_scratch(root: &Path) -> io::Result<()> {
    remove_layer(&scratch_dir(root))
}

/// The run's `/tmp`, made empty for it and removed when the run is over:
/// per-run scratch, nothing of it reaches the chain's next run.
struct Scratch(PathBuf);

impl Scratch {
    fn make(root: &Path) -> io::Result<Self> {
        clear_scratch(root)?;
        let dir = scratch_dir(root);
        fs::create_dir(&dir)?;
        Ok(Self(dir))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if let Err(e) = remove_layer(&self.0) {
            tracing::warn!("sandbox: clearing {}: {e}", self.0.display());
        }
    }
}

/// A worker's sandbox, prepared: its directories made, its home layer
/// claimed, its outputs staged. Keep it until the worker has ended:
/// dropping it clears the run's `/tmp`, puts the outputs back and lets go
/// of the layer.
pub struct Sandbox {
    args: Args,
    /// The file the program resolves to, which the sandbox runs.
    program: PathBuf,
    /// The repo's home layer and where the sandbox shows it, for
    /// [`make_way`] of what [`Self::ro_file`] adds.
    base: PathBuf,
    home: PathBuf,
    _scratch: Scratch,
    _staged: Option<Staged>,
    _claim: Claim,
}

impl Sandbox {
    /// The sandbox for a worker running `program` (looked up on the
    /// daemon's `PATH` as a spawn would) in `ws`, the chain's workspace in
    /// the work root `work_root`, building into `build_cache`, with the
    /// operator's `extra_paths` (module docs). An error when it cannot be
    /// made: the program not found, a path that is not absolute, no
    /// `HOME`, a directory that cannot be made, or the repo's home layer
    /// already mounted by another worker.
    pub fn for_worker(
        work_root: &Path,
        ws: &Workspace,
        build_cache: &Path,
        extra_paths: &[PathBuf],
        program: impl AsRef<OsStr>,
    ) -> io::Result<Self> {
        let (found, program) = resolve(program.as_ref())?;
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|home| home.is_absolute())
            .ok_or_else(|| io::Error::other("HOME is not set to an absolute path"))?;
        for path in [work_root, &ws.root, &ws.tree, build_cache] {
            if !path.is_absolute() {
                return Err(io::Error::other(format!(
                    "{} is not an absolute path",
                    path.display()
                )));
            }
        }
        let repo_id = ws.repo_id.ok_or_else(|| {
            io::Error::other(format!(
                "workspace {} names no repo, so no home layer",
                ws.root.display()
            ))
        })?;
        let layer = home_layer(work_root, repo_id);
        let claim = Claim::take(&layer)?;
        let base = layer.join(HOME_DIR);
        fs::create_dir_all(&base)?;

        let mut args = Args::default();
        args.arg("--die-with-parent")
            .arg("--new-session")
            .arg("--unshare-ipc")
            // Its own PID namespace: no host process is there to see,
            // signal, renice, re-pin or re-prioritize (the kernel checks
            // only the uid for those, and Landlock has no hook there).
            .arg("--unshare-pid");
        system(&mut args);
        // `/tmp` first: a later bind of a path under it (a work root or a
        // home there) then lands on the job's `/tmp`, rather than being
        // hidden by it. Made afresh: whatever is there (an earlier run's
        // leftovers, a symlink a worker put in its place) goes first.
        let scratch = Scratch::make(&ws.root)?;
        args.bind("--bind", &scratch.0, "/tmp");
        args.bind("--bind", &base, &home);
        let view = View::plan(
            &home,
            work_root,
            extra_paths,
            Some((found, program.clone())),
        );
        for (dir, show) in &view.dirs {
            match show {
                Show::CopyOnWrite => {
                    let own = layer
                        .join(OVERLAYS_DIR)
                        .join(overlay_name(&view.homes, dir));
                    let (upper, work) = (own.join("upper"), own.join("work"));
                    fs::create_dir_all(&upper)?;
                    fs::create_dir_all(&work)?;
                    args.overlay(dir, &upper, &work, dir);
                }
                Show::ReadOnly => {
                    args.bind("--ro-bind", dir, dir);
                }
            }
        }
        for (link, mount) in &view.links {
            args.symlink(mount, link);
        }
        let gitconfig = worker_gitconfig(&layer, &ws.clone)?;
        args.bind("--ro-bind", &gitconfig, home.join(".gitconfig"));
        // A program in the home outside anything shown is refused, not
        // shown alone: an npm or bun install runs its whole package, and
        // the home is private unless named. One whose install prefix may
        // not be shown elsewhere (a credential path, the work root) is
        // shown alone.
        if let Some(refused) = view.program_in_hidden_home() {
            return Err(refused);
        }
        if !view.visible(&program) {
            args.bind("--ro-bind", &program, &program);
        }
        args.bind("--bind", &ws.root, &ws.root);
        // Before what protects or narrows a part of the job's, which one
        // holding the work root would undo.
        test_binds(&mut args);
        git_dir(&mut args, &ws.clone);
        fs::create_dir_all(build_cache)?;
        args.bind("--bind", build_cache, build_cache);
        let staged = Staged::stage(ws)?;
        if let Some(staged) = &staged {
            args.bind("--bind", &staged.stage, &staged.dir);
        }
        if let Some(wrapper) = crate::child::ssh_wrapper_dir() {
            args.bind("--ro-bind-try", &wrapper, &wrapper);
        }
        args.setenv("HOME", &home)
            .setenv("TMPDIR", "/tmp")
            .setenv("TMP", "/tmp")
            .setenv("TEMP", "/tmp")
            .setenv("GIT_SSH_COMMAND", git_ssh_command(&base, &home))
            .arg("--unsetenv")
            .arg("SSH_AUTH_SOCK")
            .arg("--unsetenv")
            .arg("XDG_RUNTIME_DIR")
            .arg("--chdir")
            .arg(&ws.tree);
        // Last, once every destination is known: whatever a worker left in
        // the layer can make bwrap fail for every later worker of the repo.
        for dest in &args.dests {
            make_way(&base, &home, dest)?;
        }
        Ok(Self {
            args,
            program,
            base,
            home,
            _scratch: scratch,
            _staged: staged,
            _claim: claim,
        })
    }

    /// Show the daemon's file `src` read-only at `dest`, over whatever
    /// is there, for every [`Self::command`] made after this. The file is
    /// a mount point in the sandbox: the worker can neither change, remove
    /// nor replace it. A `dest` that does not exist is made by bwrap, in
    /// whatever writable directory shows there; one in the home layer is
    /// made way for as every other destination is ([`make_way`]), so a
    /// worker that moved its parent away breaks no later run.
    pub fn ro_file(&mut self, src: &Path, dest: &Path) -> io::Result<()> {
        self.args.bind("--ro-bind", src, dest);
        make_way(&self.base, &self.home, dest)
    }

    /// The program, to run in this sandbox: a [`crate::child::Command`]
    /// for bwrap, configured as any other, whose further arguments are the
    /// program's, with the cgroup the run will be in, made now, shown
    /// read-write at its own path (module docs).
    pub fn command(&self) -> io::Result<crate::child::Command> {
        let program = &self.program;
        let setpriv = setpriv()?;
        let mut cmd = crate::child::command(bwrap()?);
        let own = cmd.cgroup()?;
        let mut args = self.args.clone();
        // The program dies with bwrap's process that waits for it, the
        // one that dies with the daemon (`--die-with-parent`, and the
        // SIGKILL `child::Command::die_with_spawner` arms before bwrap
        // starts): re-armed by `setpriv` inside, because the signal bwrap
        // arms itself is cleared again where an LSM changes the
        // program's credentials at its exec (Ubuntu's AppArmor profile
        // for bwrap moves it to `unpriv_bwrap`), and kept from there on
        // across the execs of `env` and the program.
        args.bind("--bind", &own, &own)
            .bind("--ro-bind", setpriv, setpriv)
            .arg("--remount-ro")
            .arg("/")
            .arg("--")
            .arg(setpriv)
            .arg("--pdeathsig")
            .arg("KILL")
            .arg("--")
            .arg(ENV_PROGRAM)
            .arg("--default-signal=TERM")
            .arg(program);
        // In a session keyring of its own, which links nothing: the
        // daemon's links the operator's user keyring under systemd
        // (`KeyringMode=inherit`). And in a Landlock domain scoped to
        // abstract unix sockets and signals (`crate::landlock`): the host
        // network namespace's X and D-Bus sockets, and every process
        // outside the sandbox, are out of reach.
        cmd.ignore_term()
            .confine(crate::landlock::scoped_ruleset()?)
            .args(args.args);
        Ok(cmd)
    }
}

/// The system's read-only part of every sandbox (module docs).
fn system(args: &mut Args) {
    args.bind("--ro-bind", "/usr", "/usr");
    // A root link as the host has it: a symlink (`/bin -> usr/bin` on a
    // merged-/usr system) as the same symlink, a directory (or anything
    // else that exists) bound read-only, a missing one not at all.
    for link in ROOT_LINKS {
        if let Ok(target) = fs::read_link(link) {
            args.arg("--symlink").arg(target).arg(link);
        } else {
            args.bind("--ro-bind-try", link, link);
        }
    }
    args.bind("--ro-bind", "/etc", "/etc")
        .bind("--ro-bind-try", "/opt", "/opt")
        .arg("--proc")
        .arg("/proc")
        .arg("--dev")
        .arg("/dev")
        .bind("--ro-bind-try", "/sys", "/sys")
        .arg("--tmpfs")
        .arg("/sys/fs/cgroup")
        .arg("--tmpfs")
        .arg("/run");
    // systemd-resolved and NetworkManager link /etc/resolv.conf into
    // /run; that one file comes back, so names still resolve.
    if let Ok(resolv) = fs::canonicalize("/etc/resolv.conf")
        && resolv.starts_with("/run")
    {
        args.bind("--ro-bind", &resolv, &resolv);
    }
    args.arg("--dir")
        .arg("/var")
        .arg("--symlink")
        .arg("../run")
        .arg("/var/run")
        .arg("--tmpfs")
        .arg("/var/tmp");
}

/// The clone's `.git`, writable: the worktree commits into it. Nothing
/// for a clone without one.
fn git_dir(args: &mut Args, clone: &Path) {
    let git = clone.join(".git");
    if git.is_dir() {
        args.bind("--bind", &git, &git);
    }
}

/// Write the run's git configuration in `layer` and return its path. The
/// operator's own configuration files are not shown to a worker: their
/// includes, credential helpers, URL rewrites and signing setup are the
/// operator's. A worker's git gets the operator's commit identity alone
/// (`user.name` and `user.email` as the operator's effective config gives
/// them, includes followed; [`NEUTRAL_IDENTITY`] for one it leaves
/// unset), and signing off: a worker has no key to sign with, so its
/// commits are unsigned by design.
///
/// Read in the repo's `clone` (the daemon's, outside the sandbox), so
/// conditional includes see the repository the worker works on:
/// `hasconfig:remote.*.url:` matches its real remote, `onbranch:` the
/// clone's `HEAD`. A `gitdir:` condition matches the clone's own path
/// (`<workRoot>/repos/repo-<id>`), not wherever the operator keeps a
/// checkout of the same repository.
fn worker_gitconfig(layer: &Path, clone: &Path) -> io::Result<PathBuf> {
    let at = if clone.is_dir() {
        clone
    } else {
        Path::new("/")
    };
    let operator = |key: &str| {
        let (rc, out) = crate::clones::Unheld::Config { key }.run(at, 10);
        let value = out.trim();
        (rc == 0 && !value.is_empty() && !value.contains('\n')).then(|| value.to_owned())
    };
    let name = operator("user.name").unwrap_or_else(|| NEUTRAL_IDENTITY.0.to_owned());
    let email = operator("user.email").unwrap_or_else(|| NEUTRAL_IDENTITY.1.to_owned());
    let path = layer.join(GITCONFIG_FILE);
    let staged = layer.join(format!("{GITCONFIG_FILE}.new"));
    fs::write(
        &staged,
        format!(
            "[user]\n\tname = {}\n\temail = {}\n[commit]\n\tgpgsign = false\n\
             [tag]\n\tgpgsign = false\n",
            quoted(&name),
            quoted(&email)
        ),
    )?;
    fs::rename(&staged, &path)?;
    Ok(path)
}

/// `value` as a quoted git config value: backslashes and quotes escaped,
/// control characters dropped.
fn quoted(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for c in value.chars().filter(|c| !c.is_control()) {
        if matches!(c, '\\' | '"') {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    out
}

/// The `GIT_SSH_COMMAND` a worker's git runs ssh with: ssh with the
/// sandbox home's own `.ssh/config` (`base`, the layer, is shown at
/// `home`), `/dev/null` when there is none. In the user namespace root's
/// files read as owned by nobody, and ssh refuses a system config it
/// cannot trust (`/etc/ssh/ssh_config` and its includes); with `-F` it
/// reads the given file and no system one.
fn git_ssh_command(base: &Path, home: &Path) -> String {
    let config = Path::new(".ssh").join("config");
    if base.join(&config).is_file()
        && let Some(path) = home.join(&config).to_str()
    {
        // Run by git through the shell: quoted whole.
        return format!("ssh -F '{}'", path.replace('\'', r"'\''"));
    }
    "ssh -F /dev/null".to_owned()
}

#[cfg(feature = "test-support")]
fn test_binds(args: &mut Args) {
    if let Some(dirs) = std::env::var_os(TEST_BINDS_ENV) {
        for dir in std::env::split_paths(&dirs) {
            args.bind("--bind-try", &dir, &dir);
        }
    }
}

#[cfg(not(feature = "test-support"))]
const fn test_binds(_args: &mut Args) {}

/// A repo's home layer, mounted by the worker holding this ([`MOUNTED`]).
struct Claim(PathBuf);

impl Claim {
    fn take(layer: &Path) -> io::Result<Self> {
        if MOUNTED
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(layer.to_owned())
        {
            Ok(Self(layer.to_owned()))
        } else {
            Err(io::Error::new(
                io::ErrorKind::ResourceBusy,
                format!(
                    "home layer {} is mounted by another worker: one worker per repo at a time",
                    layer.display()
                ),
            ))
        }
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        MOUNTED
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.0);
    }
}

/// A run's [`Workspace::outputs`], while it runs: moved from their
/// directory (`dir`, `<work_root>/out`) into the chain's own `stage`
/// (`jobs/<origin>/out`), which the sandbox shows at `dir`, so the
/// worker sees, writes and replaces those files and no other there; and
/// moved back when dropped, once the worker has ended, where the daemon
/// reads them. Only regular files go back: a worker's symlink or
/// directory under an output's name stays in the stage, logged. Left in
/// the stage by a daemon that died mid-run, an output goes back after
/// the chain's next run.
struct Staged {
    stage: PathBuf,
    dir: PathBuf,
    names: Vec<OsString>,
}

impl Staged {
    fn stage(ws: &Workspace) -> io::Result<Option<Self>> {
        let Some(first) = ws.outputs.first() else {
            return Ok(None);
        };
        let dir = first
            .parent()
            .filter(|dir| dir.is_absolute())
            .ok_or_else(|| {
                io::Error::other(format!("output {} has no directory", first.display()))
            })?
            .to_owned();
        let mut names = Vec::new();
        for output in &ws.outputs {
            match (output.parent(), output.file_name()) {
                (Some(parent), Some(name)) if parent == dir => names.push(name.to_owned()),
                _ => {
                    return Err(io::Error::other(format!(
                        "output {} is not in {}, the run's other outputs' directory",
                        output.display(),
                        dir.display()
                    )));
                }
            }
        }
        let stage = ws.root.join(OUTPUTS_DIR);
        // A worker sees the workspace root: what it left in the stage's
        // place that is not a directory (a symlink to a directory of the
        // operator's, say) is removed, never bound or moved into.
        if fs::symlink_metadata(&stage).is_ok_and(|m| !m.is_dir()) {
            remove_layer(&stage)?;
        }
        fs::create_dir_all(&stage)?;
        fs::create_dir_all(&dir)?;
        for name in &names {
            let at = dir.join(name);
            if fs::symlink_metadata(&at).is_ok() {
                fs::rename(&at, stage.join(name))?;
            }
        }
        Ok(Some(Self { stage, dir, names }))
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        if !fs::symlink_metadata(&self.stage).is_ok_and(|m| m.is_dir()) {
            tracing::warn!(
                "sandbox: output stage {} is no longer a directory; outputs left",
                self.stage.display()
            );
            return;
        }
        for name in &self.names {
            let from = self.stage.join(name);
            match fs::symlink_metadata(&from) {
                Ok(meta) if meta.is_file() => {
                    if let Err(e) = fs::rename(&from, self.dir.join(name)) {
                        tracing::warn!("sandbox: putting back output {}: {e}", from.display());
                    }
                }
                Ok(_) => tracing::warn!(
                    "sandbox: output {} is not a regular file; left where the worker made it",
                    from.display()
                ),
                Err(_) => {}
            }
        }
    }
}

/// Start a probe sandbox, as a worker running `program` (`ompBin`) with
/// the operator's `extra_paths` is started and with an overlay like its
/// caches, running `sh` to check it sees the overlay and the very file a
/// worker would run, and require it to succeed. The daemon runs this at
/// startup and does not start otherwise.
///
/// bwrap on `PATH` is not enough: where it may not create its user
/// namespace (the `AppArmor` policy `kernel.apparmor_restrict_unprivileged_userns`
/// on Ubuntu, `kernel.unprivileged_userns_clone=0`, a container,
/// systemd's `RestrictNamespaces=`), or is too old for `--overlay`
/// (bubblewrap before 0.11) or setuid (which refuses overlays), every
/// worker would start and exit 1 at once, read as its own failure; and a
/// program the sandbox did not show would have every worker exit 127.
/// Nor is a kernel without Landlock's scopes ([`landlock_scopes`]).
pub fn check(work_root: &Path, program: &str, extra_paths: &[PathBuf]) -> anyhow::Result<()> {
    bwrap()?;
    setpriv()?;
    landlock_scopes()?;
    let (found, file) = resolve(OsStr::new(program))
        .map_err(|e| anyhow::anyhow!("ompBin {program}: {e}: hunter runs every worker with it"))?;
    if let Some(home) = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|h| h.is_absolute())
        && let Some(refused) =
            View::plan(&home, work_root, extra_paths, Some((found, file.clone())))
                .program_in_hidden_home()
    {
        anyhow::bail!("ompBin {program}: {refused}");
    }
    let probe = work_root.join(HOMES_DIR).join(PROBE_DIR);
    let _ = remove_layer(&probe);
    let probed = probe_in(&probe, program, extra_paths);
    if let Err(e) = remove_layer(&probe) {
        tracing::warn!("removing the sandbox probe {}: {e}", probe.display());
    }
    probed.map_err(|e| {
        anyhow::anyhow!(
            "cannot start a worker sandbox for {} ({e}). hunter runs every worker under bwrap \
             and starts none without it. Needs bubblewrap 0.11 or later, not setuid, and \
             unprivileged user namespaces: check kernel.apparmor_restrict_unprivileged_userns \
             (Ubuntu), kernel.unprivileged_userns_clone, a container that forbids them, or \
             systemd's RestrictNamespaces=",
            file.display()
        )
    })
}

/// Landlock with the scopes for abstract unix sockets and signals (ABI 6,
/// Linux 6.12), which every sandbox is started in (`crate::landlock`):
/// without them a worker could reach the host's abstract sockets (an X
/// server, a D-Bus bus) and signal the operator's other processes.
fn landlock_scopes() -> anyhow::Result<()> {
    match crate::landlock::abi() {
        Ok(abi) if abi >= crate::landlock::SCOPES_ABI => Ok(()),
        Ok(abi) => anyhow::bail!(
            "the kernel's Landlock is ABI {abi}; hunter needs ABI {} (Linux 6.12 or later) to keep \
             workers from host abstract unix sockets and from signalling your other processes",
            crate::landlock::SCOPES_ABI
        ),
        Err(e) => anyhow::bail!(
            "Landlock is not available ({e}); hunter needs it (Linux 6.12 or later, with landlock \
             in the kernel's lsm= list) to keep workers from host abstract unix sockets and from \
             signalling your other processes"
        ),
    }
}

/// [`check`]'s work in the scratch directory `probe`: the sandbox a
/// worker running `program` gets, running `sh` in its place, which checks
/// the program's file is there to run.
fn probe_in(probe: &Path, program: &str, extra_paths: &[PathBuf]) -> io::Result<()> {
    use std::io::Read as _;
    let ws = Workspace::for_chain(probe, &probe.join("clone"), 0).of_repo(0);
    fs::create_dir_all(&ws.tree)?;
    let lower = probe.join("lower");
    fs::create_dir_all(&lower)?;
    fs::write(lower.join("probe"), b"")?;
    let (upper, work, seen) = (probe.join("upper"), probe.join("work"), probe.join("seen"));
    fs::create_dir_all(&upper)?;
    fs::create_dir_all(&work)?;
    let mut sandbox = Sandbox::for_worker(probe, &ws, &probe.join("target"), extra_paths, program)?;
    sandbox.args.overlay(&lower, &upper, &work, &seen);
    let file = std::mem::replace(&mut sandbox.program, PathBuf::from("/bin/sh"));
    let mut cmd = sandbox.command()?;
    cmd.arg("-c")
        .arg(
            "test -e \"$0\" || { echo \"the overlay $0 is not there\" >&2; exit 1; }\n\
             test -x \"$1\" || { echo \"$1, the worker program, is not there to run\" >&2; exit 1; }",
        )
        .arg(seen.join("probe"))
        .arg(file)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn()?;
    let mut said = Vec::new();
    if let Some(mut stderr) = child.take_stderr() {
        let _ = stderr.read_to_end(&mut said);
    }
    let status = child.wait()?;
    child.kill_tree();
    if status.success() {
        return Ok(());
    }
    Err(io::Error::other(format!(
        "{status}: {}",
        String::from_utf8_lossy(&said).trim()
    )))
}
