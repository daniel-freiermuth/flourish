//! The worker sandbox: every omp worker (and the pre-PR reviewer, which
//! is one) runs under bwrap, in a filesystem that shows it its job and
//! the system's programs, and nothing of the operator's: no home, no ssh
//! or gpg agent, no credentials, no other job's files.
//!
//! **Scope: what the worker process can reach itself** -- its mounts,
//! home, environment, sockets, `/run/user`, `/proc`, cgroups, `/tmp` and
//! the config the daemon generates for it. A worker acts on untrusted
//! repository content with network access, so whatever it can reach can
//! leak: the operator's home is private unless named. That is half of
//! one boundary; the other half is that the daemon trusts nothing a
//! worker leaves: what it does on the strength of a worker's state --
//! reading, writing or removing a worker's files (symlinks included),
//! running git in a repository a worker wrote -- is the confused-deputy
//! class, closed by the job repositories (`crate::clones::JobRepo`),
//! the git [`jail`] and `crate::worker_files` (below).
//!
//! **What a worker sees** ([`Sandbox::for_worker`]; bwrap's own root is
//! an empty tmpfs, read-only once everything is mounted):
//!
//! - read-only: `/usr`, `/etc`, `/opt`, the `/bin`, `/sbin`, `/lib*`
//!   links (or directories), `/sys`; `/proc` and a minimal `/dev`;
//! - covered ([`View::hidden`]): the operator's homes where a system
//!   directory shows them (by an empty tmpfs; the repo's layer lands on
//!   top), and the work root and hunter's project root (its
//!   `config.json`) by an empty tmpfs, the database and its journals by
//!   `/dev/null`, wherever anything shown shows them (a system
//!   directory, a cache holding a checkout), so a worker sees of them
//!   only its job's own mounts;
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
//!   `cgroup.kill` are the whole subtree's, and the files a worker may
//!   chmod away (it has their owner's uid) are taken back first; a worker
//!   that keeps them away loses its grace, not its end: after it, bwrap
//!   itself gets a SIGKILL, and the PID namespace goes with it
//!   (`child::Child::kill_tree`, `child::Leash::cut`). `/var/tmp`;
//! - `$HOME`, at the operator's own path so toolchains' absolute paths
//!   still resolve: the repo's persistent home layer (below), not the
//!   operator's home;
//! - read-write, where they resolve to, their paths as the daemon names
//!   them leading there ([`bind_job`]: the work root may be reached
//!   through a symlink): the
//!   chain's workspace root `jobs/<origin>/` (tree, which is the job's
//!   own repository, `.git` included; session, reviewer sessions and
//!   outputs); the clone's `target/`
//!   (`Workspace::build_cache`); and at the paths the daemon names them
//!   by: `/tmp`, the chain's `tmp/`, per-run scratch: made empty for each
//!   run and removed when it ends, however it ends ([`Scratch`]), and
//!   with the tree; the run's own files under `<work_root>/out/`
//!   ([`Workspace::outputs`]) and no other. Every mount point inside the
//!   workspace, which the worker writes, is made by the daemon right
//!   before the spawn without following a symlink ([`mount_point`]): bwrap
//!   before 0.12 follows them while it makes one, with the whole host at
//!   `/oldroot` (CVE-2026-87766), so it finds them made, and an older
//!   bwrap is safe here;
//! - the operator's toolchains on the daemon's `PATH`, which is the
//!   worker's ([`View::plan`]): each `PATH` directory as that directory
//!   only, never its parent or an install prefix (`/data/cargo/bin`
//!   shows no `/data/cargo/credentials.toml`): read-only outside `HOME`,
//!   copy-on-write in the repo's layer under `HOME` or the account's home
//!   should `HOME` name another (as given or resolved; so `pip install
//!   --user` into `~/.local/bin` stays with the repo). The system
//!   directories are shown anyway, and the Nix store whole when an
//!   executable resolves into it. A link in a shown directory to a file
//!   outside everything shown is not followed. Never one overlapping a
//!   credential path ([`CREDENTIALS`]) or the work root. An entry not
//!   shown, and an executable whose resolved file is not, are warned
//!   about at startup ([`unshown_path_entries`],
//!   [`unshown_path_executables`]), the latter naming what to add to
//!   `sandbox.extraPaths`; a worker program whose file is not shown is
//!   refused ([`View::program_unseen`]);
//! - read-only: the clone's object store (`.git/objects`), which the
//!   job repository borrows from (`crate::clones::JobRepo`), and
//!   nothing else of the clone's `.git`, so no worker changes a ref,
//!   config or hook of the clone, nor the identity the daemon reads
//!   there ([`worker_gitconfig`]); the daemon's ssh wrapper directory
//!   (`child::install_ssh_wrapper`), and
//!   `~/.gitconfig`, which the daemon writes for each run
//!   ([`worker_gitconfig`]): the operator's commit identity and no other
//!   setting of theirs (no filter drivers: a repo whose content uses Git
//!   LFS gets no worker, `clones::uses_lfs`); and the files the caller
//!   adds ([`Sandbox::ro_file`]: omp's worker config and `models.yml`).
//!
//! The program is run by the path it was found at (`ompBin`, or on
//! `PATH`), not the file it resolves to, so a shim that dispatches on its
//! name (mise's, Volta's) runs as `omp`; both must be shown.
//!
//! **The daemon trusts nothing a worker leaves: its git and a worker's
//! repository.** A repository's config,
//! hooks and attributes make git run code (`core.fsmonitor`, a hook, a
//! filter, `diff.external`), and git's own advice is to run no git in a
//! repository from an untrusted source. With worktrees the worker wrote
//! the clone's `.git` and its tree's, and the daemon then ran status,
//! diff, log, reset, checkout and push there: code the worker planted
//! ran as the operator, with the operator's ssh agent and forge login.
//! Now the daemon runs no git of its own in a job repository: what the
//! worker committed is fetched out of it into the clone, with the
//! serving side in a [`jail`], and read and pushed from there; what only
//! its work tree knows (its status, a reviewer's changes undone) is asked
//! of git in that jail too (`crate::clones::JobRepo`). The jail shows the
//! chain's workspace root, never the tree by its host path, so a tree
//! the worker left a symlink names nothing outside it; the run's `tmp/`
//! and `out/` stage, which a worker can replace too, are bound by the
//! descriptor of the directory checked (`--bind-fd`), never through a
//! link; and every file of the workspace the daemon reads or writes goes
//! through `crate::worker_files`, which follows no symlink.
//!
//! **Home.** `$HOME` is `<work_root>/homes/repo-<id>/home` ([`home_layer`],
//! keyed by the repo, whatever its clone's path): empty at first, and
//! whatever a worker writes there stays for the repo's next worker, and
//! only for it. Over it, each of the operator's tool caches that exists
//! ([`CACHES`]), and each directory the operator adds with
//! `sandbox.extraPaths` (tool data elsewhere: uv's Pythons in
//! `~/.local/share/uv`, a Homebrew prefix `/home/linuxbrew/.linuxbrew`
//! or an nvm outside the home, whose `bin` links into the prefix; in the
//! home or not, none overlapping a credential path or the work root), is
//! an overlay at its own path: the real directory below, read-only, and
//! the repo's own writable layer above (`overlays/<name>/{upper,work}`).
//! So a worker starts with the operator's toolchains and downloads, and
//! what it adds or changes there stays in its repo's layer; the real
//! caches never change. `~/.cargo` itself is not one (its
//! `credentials.toml`), only its `bin`, `registry`, `git` and advisory
//! databases; of `~/.omp` only `natives/`, the native modules and
//! grammars omp extracts on first start (a hundred megabytes a repo,
//! otherwise), and no config, login or session. omp's agent directory
//! is not in the layer but in the chain's workspace, one per session
//! (`backends::omp_scavenge::harness`): what one worker leaves there
//! never reaches another chain's; nor do the places in the home omp
//! itself reads instructions, plugins, servers and variables from, which
//! the harness has shown per session over the layer's ([`SessionHome`]),
//! nor the directories between `$HOME` and the job's own when the work
//! root lies in the home, each an empty tmpfs ([`walk_up_dirs`]), so
//! nothing an earlier worker left there is found walking up from the
//! tree. That keeps what omp loads from carrying over by accident; it is
//! no barrier against a worker that means to reach the next: the rest of
//! the layer (shell rc files, `~/.local/bin`, tools and caches) is the
//! repo's, kept so that tools are installed once.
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
use std::os::fd::{AsFd, AsRawFd as _, OwnedFd};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{LazyLock, Mutex, PoisonError};

use rustix::fs::Mode;

use crate::worker_files::flags;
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
/// through its read-only bind): an empty file, shown over what a program
/// would find walking up from the tree ([`cover_walk_up`]).
const EMPTY_FILE: &str = "empty";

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

/// Test builds only: more directories, `PATH`-style, every sandbox shows
/// read-only and whole, as it does `/opt` ([`shown_whole`]): a test of a
/// work root in such a directory, which a test cannot make under `/opt`.
/// Never read by the daemon itself.
#[cfg(feature = "test-support")]
pub const TEST_SYSTEM_DIRS_ENV: &str = "HUNTER_TEST_SANDBOX_SYSTEM_DIRS";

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
/// may leave any mode and any depth, so every directory is made the
/// owner's as it is reached ([`remove_tree`]). No symlink is followed: one
/// is removed as itself, and so is `layer` when it is one or a file. Gone
/// already is success.
///
/// Also how a chain's tree goes, which its worker made: every directory
/// is reached through the descriptor of its parent and opened as itself,
/// never through a symlink, so a link a worker left names nothing whose
/// mode is changed or that is removed, and the walk holds a constant
/// number of descriptors and stack frames however deep the tree is.
pub fn remove_layer(layer: &Path) -> io::Result<()> {
    match fs::symlink_metadata(layer) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
        Ok(meta) if !meta.is_dir() => return fs::remove_file(layer),
        Ok(_) => {}
    }
    let (Some(parent), Some(name)) = (layer.parent(), layer.file_name()) else {
        return Err(io::Error::other(format!(
            "{} names no directory",
            layer.display()
        )));
    };
    let top = rustix::fs::open(
        if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        },
        flags::DIR,
        Mode::empty(),
    )?;
    remove_tree(&top, name)
}

/// Remove the directory `name` in `top` and all in it: a walk with an
/// explicit stack, holding a constant number of descriptors however deep
/// the tree goes (a worker can leave a chain of a hundred thousand
/// directories; a recursive walk overflows the thread's stack, one that
/// keeps a descriptor per level runs out of them). It goes down through
/// each directory's descriptor, opening the next as itself (`O_NOFOLLOW`,
/// so a symlink is unlinked, never followed) and giving it to its owner
/// first (a worker or overlayfs may leave mode 000), and back up through
/// `..`, checked to be the directory it came from, removing each
/// directory once it is empty. The stack holds only names and identities.
pub(crate) fn remove_tree(top: &OwnedFd, name: &OsStr) -> io::Result<()> {
    use std::os::unix::ffi::OsStrExt as _;
    /// A directory on the way down: its name in its parent, and its
    /// parent's device and inode, to check the way back up.
    struct Level {
        name: OsString,
        parent: (u64, u64),
    }
    let id = |fd: &OwnedFd| -> io::Result<(u64, u64)> {
        let st = rustix::fs::fstat(fd)?;
        Ok((st.st_dev, st.st_ino))
    };
    let mut stack = vec![Level {
        name: name.to_owned(),
        parent: id(top)?,
    }];
    let mut cur = open_unlocked(top, name)?;
    loop {
        // The first entry left, if any: every one found before it is gone.
        let mut down = None;
        for entry in rustix::fs::Dir::read_from(&cur)? {
            let entry = entry?;
            let child = entry.file_name().to_bytes();
            if child == b"." || child == b".." {
                continue;
            }
            let child = OsStr::from_bytes(child).to_owned();
            // Unlinked as itself, a symlink included; a directory says so
            // (`EISDIR`), and is gone down into. No file type to trust:
            // the entry is what the unlink finds.
            match rustix::fs::unlinkat(&cur, child.as_os_str(), rustix::fs::AtFlags::empty()) {
                Err(rustix::io::Errno::ISDIR) => {
                    down = Some(child);
                    break;
                }
                other => other?,
            }
        }
        if let Some(child) = down {
            let next = open_unlocked(&cur, &child)?;
            stack.push(Level {
                name: child,
                parent: id(&cur)?,
            });
            cur = next;
            continue;
        }
        // Empty: up to its parent, which must be the one it was reached
        // from, and remove it there.
        let Some(level) = stack.pop() else {
            return Ok(());
        };
        let parent = if stack.is_empty() {
            rustix::fs::openat(top, ".", flags::LISTING, Mode::empty())?
        } else {
            rustix::fs::openat(&cur, "..", flags::LISTING_ITSELF, Mode::empty())?
        };
        if id(&parent)? != level.parent {
            return Err(io::Error::other(format!(
                "{}: its parent changed while it was removed",
                Path::new(&level.name).display()
            )));
        }
        rustix::fs::unlinkat(
            &parent,
            level.name.as_os_str(),
            rustix::fs::AtFlags::REMOVEDIR,
        )?;
        if stack.is_empty() {
            return Ok(());
        }
        cur = parent;
    }
}

/// The directory `name` in `parent`, opened as itself (`O_NOFOLLOW`) for
/// reading and its owner's to enter and change: its mode gets `0o700`
/// first, through an `O_PATH` descriptor and `/proc/self/fd` (the one way
/// to reach a directory of mode 000, and one that cannot be `fchmod`ed).
fn open_unlocked(parent: &OwnedFd, name: &OsStr) -> io::Result<OwnedFd> {
    let path = rustix::fs::openat(parent, name, flags::DIR_ITSELF, Mode::empty())?;
    let mode = Mode::from_bits_truncate(rustix::fs::fstat(&path)?.st_mode);
    if !mode.contains(Mode::RWXU) {
        rustix::fs::chmod(
            format!("/proc/self/fd/{}", path.as_raw_fd()),
            mode.union(Mode::RWXU),
        )?;
    }
    Ok(rustix::fs::openat(
        &path,
        ".",
        flags::LISTING,
        Mode::empty(),
    )?)
}

/// bwrap's arguments, built in order: bwrap applies its mounts in the
/// order given, a later one over an earlier. With the destinations of its
/// binds, overlays and links, the paths it makes in the sandbox, and what
/// each is: a mount of a directory or a file, or `None` for a link
/// ([`make_way`], [`Args::mount_points`]).
#[derive(Clone, Default)]
struct Args {
    args: Vec<OsString>,
    dests: Vec<(PathBuf, Option<MountKind>)>,
}

impl Args {
    fn arg(&mut self, arg: impl AsRef<OsStr>) -> &mut Self {
        self.args.push(arg.as_ref().to_owned());
        self
    }

    /// `op src dest`: a bind of `src` at `dest`, a directory's or a
    /// file's as `src` is (the daemon's path, followed).
    fn bind(&mut self, op: &str, src: impl AsRef<OsStr>, dest: impl AsRef<OsStr>) -> &mut Self {
        let kind = if Path::new(src.as_ref()).is_dir() {
            MountKind::Dir
        } else {
            MountKind::File
        };
        self.dests.push((PathBuf::from(dest.as_ref()), Some(kind)));
        self.arg(op).arg(src).arg(dest)
    }

    /// `--bind-fd fd dest`: a bind of what `fd` is open on, a directory
    /// ([`own_dir`]) or a file of `kind` ([`own_beneath`]), at `dest`.
    fn bind_fd(&mut self, fd: &OwnedFd, dest: &Path, kind: MountKind) -> &mut Self {
        self.dests.push((dest.to_owned(), Some(kind)));
        self.arg("--bind-fd")
            .arg(fd.as_raw_fd().to_string())
            .arg(dest)
    }

    /// An overlay at `dest`: `lower` below, read-only; `upper` above,
    /// where writes go; `work`, overlayfs's scratch on `upper`'s
    /// filesystem.
    fn overlay(&mut self, lower: &Path, upper: &Path, work: &Path, dest: &Path) -> &mut Self {
        self.dests.push((dest.to_owned(), Some(MountKind::Dir)));
        self.arg("--overlay-src")
            .arg(lower)
            .arg("--overlay")
            .arg(upper)
            .arg(work)
            .arg(dest)
    }

    /// An empty tmpfs at `dest`.
    fn tmpfs(&mut self, dest: &Path) -> &mut Self {
        self.dests.push((dest.to_owned(), Some(MountKind::Dir)));
        self.arg("--tmpfs").arg(dest)
    }

    /// A symlink at `link` to `target`.
    fn symlink(&mut self, target: impl AsRef<OsStr>, link: &Path) -> &mut Self {
        self.dests.push((link.to_owned(), None));
        self.arg("--symlink").arg(target).arg(link)
    }

    fn setenv(&mut self, key: &str, value: impl AsRef<OsStr>) -> &mut Self {
        self.arg("--setenv").arg(key).arg(value)
    }

    /// Make every mount destination lying in one of `roots` (directories
    /// a worker writes: a workspace root, a job repository) ready for
    /// bwrap ([`mount_point`]), so bwrap creates nothing there and follows
    /// no symlink a worker planted. Called once every destination is
    /// known, right before the spawn. A link destination in one is an
    /// error: nothing in a worker's files is made a link.
    fn mount_points(&self, roots: &[&Path]) -> io::Result<()> {
        for (dest, kind) in &self.dests {
            let Some(root) = roots.iter().find(|root| dest.starts_with(root)) else {
                continue;
            };
            let kind = kind.ok_or_else(|| {
                io::Error::other(format!(
                    "{} is in {}, which a worker writes: no link is made there",
                    dest.display(),
                    root.display()
                ))
            })?;
            mount_point(root, dest, kind)?;
        }
        Ok(())
    }
}

/// What bwrap mounts at a destination ([`mount_point`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MountKind {
    /// A directory: a bind of one, an overlay, a tmpfs.
    Dir,
    /// A regular file: a bind of one.
    File,
}

/// Make `dest`, in `root`, a directory a worker writes (a workspace root,
/// a job repository), ready for a bwrap mount of `kind`, without
/// following a symlink anywhere from `root` down: so bwrap, which before
/// 0.12 follows symlinks while it makes a missing mount point (with the
/// whole host at `/oldroot` then, CVE-2026-87766), finds every component
/// there and makes nothing. `root` and every directory between it and
/// `dest` must be real directories, made where missing; anything else
/// there (a worker's symlink, a file) is refused, never removed. At
/// `dest` itself, which the mount covers: a real directory or regular
/// file of `kind` stays as it is; a symlink, or anything that is neither
/// a directory nor a regular file (a fifo, a socket), is replaced by an
/// empty one of `kind`; a directory where a file is mounted or a file
/// where a directory is, a worker's, is refused rather than removed; a
/// missing one is made. Run while no process of the worker's runs (before
/// its spawn), so nothing changes between this and bwrap.
///
/// Both are host paths: where a sandbox shows `root` at another path than
/// its own, the caller passes the host path its destination lands on
/// ([`Args::mount_points`] serves sandboxes that show it at its own).
pub fn mount_point(root: &Path, dest: &Path, kind: MountKind) -> io::Result<()> {
    let refuse = |at: &Path, what: &str| {
        io::Error::other(format!(
            "mount point {}: {} is {what}, not what is mounted there; it is in {}, which a \
             worker writes, so it is refused rather than followed or removed",
            dest.display(),
            at.display(),
            root.display()
        ))
    };
    let rel = dest.strip_prefix(root).map_err(|_| {
        io::Error::other(format!(
            "mount point {} is not in {}",
            dest.display(),
            root.display()
        ))
    })?;
    let mut parts: Vec<_> = rel.components().collect();
    let last = parts.pop();
    // Whatever a lookup fails on (missing, or anything else), `create_dir`
    // makes a directory there or fails with its own error: it follows no
    // symlink and replaces nothing.
    let real_dir = |at: &Path| match fs::symlink_metadata(at) {
        Ok(meta) if meta.is_dir() => Ok(()),
        Ok(meta) => Err(refuse(at, file_kind(&meta))),
        Err(_) => fs::create_dir(at),
    };
    let mut at = root.to_owned();
    real_dir(&at)?;
    for part in parts {
        at.push(part);
        real_dir(&at)?;
    }
    let Some(last) = last else {
        // `dest` is `root` itself, a real directory now.
        return match kind {
            MountKind::Dir => Ok(()),
            MountKind::File => Err(refuse(root, "a directory")),
        };
    };
    at.push(last);
    match fs::symlink_metadata(&at) {
        Ok(meta) if meta.is_dir() && kind == MountKind::Dir => return Ok(()),
        Ok(meta) if meta.is_file() && kind == MountKind::File => return Ok(()),
        Ok(meta) if meta.is_dir() || meta.is_file() => {
            return Err(refuse(&at, file_kind(&meta)));
        }
        // A symlink, a fifo, a socket: hidden by the mount anyway.
        Ok(_) => fs::remove_file(&at)?,
        // Missing, or a lookup that failed: the creation below makes it or
        // fails with its own error, following nothing.
        Err(_) => {}
    }
    match kind {
        MountKind::Dir => fs::create_dir(&at),
        // `create_new`: fails on anything there, a symlink included.
        MountKind::File => fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&at)
            .map(drop),
    }
}

/// What `meta` is, to name it in an error.
fn file_kind(meta: &fs::Metadata) -> &'static str {
    let t = meta.file_type();
    if t.is_symlink() {
        "a symlink"
    } else if t.is_dir() {
        "a directory"
    } else if t.is_file() {
        "a regular file"
    } else {
        "a special file"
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

/// Why `path` may not be shown, if it lies in (or is) the work root or one
/// of hunter's `private` paths (`Config::private_paths`), as given or as
/// resolved: the work root holds every job's files, the project root its
/// `config.json` with tokens, then the database and its journals. Every
/// sandbox covers each of them wherever something shows it
/// ([`View::hidden`]), so a directory merely holding one (a checkout under
/// `~/go`) is shown, but for that part.
pub fn own_overlap(path: &Path, work_root: &Path, private: &[PathBuf]) -> Option<String> {
    let both = |p: &Path| -> Vec<PathBuf> {
        [Some(p.to_owned()), p.canonicalize().ok()]
            .into_iter()
            .flatten()
            .collect()
    };
    let paths = both(path);
    let inside = |dir: &Path| {
        both(dir)
            .iter()
            .any(|d| paths.iter().any(|p| p.starts_with(d)))
    };
    if inside(work_root) {
        return Some(format!(
            "lies in the work root {}, which holds every job's files",
            work_root.display()
        ));
    }
    private.iter().find(|dir| inside(dir)).map(|dir| {
        format!(
            "lies in {}, hunter's own (its config.json, its database)",
            dir.display()
        )
    })
}

/// Whether the sandbox can show directory `dir` of the operator's tools,
/// and why not otherwise: not an absolute path, missing, overlapping a
/// credential path ([`credential_overlap`]), or in the work root or one
/// of hunter's `private` directories ([`own_overlap`]).
fn shown(dir: &Path, work_root: &Path, private: &[PathBuf]) -> Result<(), String> {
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
    own_overlap(dir, work_root, private).map_or(Ok(()), Err)
}

/// Every entry of the daemon's `PATH` a worker will not see, and why: the
/// daemon warns about each at startup, since a tool there is missing in
/// every worker.
pub fn unshown_path_entries(work_root: &Path, private: &[PathBuf]) -> Vec<(PathBuf, String)> {
    path_dirs()
        .into_iter()
        .filter_map(|dir| shown(&dir, work_root, private).err().map(|why| (dir, why)))
        .collect()
}

/// Every executable in a `PATH` entry a worker sees that resolves (a
/// symlink, through one or more) to a file, where a link on the way or the
/// file itself lies where the worker does not see it: the executable, the
/// first such hop, and the directory to name in `sandbox.extraPaths` to
/// show it where that would do ([`extra_path_for`], where it may be
/// shown): what the daemon warns about at startup ([`View`]). `HOME`,
/// hunter's `private` directories and `extra` as the workers' sandboxes
/// have them.
pub fn unshown_path_executables(
    work_root: &Path,
    private: &[PathBuf],
    extra: &[PathBuf],
) -> Vec<(PathBuf, PathBuf, Option<PathBuf>)> {
    let Some(home) = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|h| h.is_absolute())
    else {
        return Vec::new();
    };
    let view = View::plan(&home, (work_root, private), extra, None);
    view.resolutions()
        .into_iter()
        .filter_map(|(exe, walk)| match walk {
            Walk::Unseen(unseen) => {
                let add = Some(extra_path_for(&unseen))
                    .filter(|dir| shown(dir, work_root, private).is_ok());
                Some((exe, unseen, add))
            }
            Walk::Seen(_) | Walk::Nowhere => None,
        })
        .collect()
}

/// The most symlinks a path's resolution follows, as Linux's
/// `MAXSYMLINKS`: past that it is a loop.
const MAX_LINK_HOPS: usize = 40;

/// Where a path leads in a worker's sandbox ([`View::walk`]).
#[derive(Debug, PartialEq, Eq)]
enum Walk {
    /// To this file, which the worker sees.
    Seen(PathBuf),
    /// Into this path, as the hop leading there names it, which the
    /// worker does not see: a link on the way, or the file itself.
    Unseen(PathBuf),
    /// Nowhere on the host either: a missing file, an unreadable link, a
    /// relative path, a loop (more than [`MAX_LINK_HOPS`] links), or a
    /// directory the sandbox makes on the way to what it shows.
    Nowhere,
}

/// Push `path`'s components onto `rest`, a stack of what is still to
/// resolve, the next last; `..` is never a normal component's name, so it
/// stands for itself here.
fn push_components(rest: &mut Vec<OsString>, path: &Path) {
    use std::path::Component;
    for c in path.components().rev() {
        match c {
            Component::Normal(name) => rest.push(name.to_owned()),
            Component::ParentDir => rest.push(OsString::from("..")),
            Component::RootDir | Component::CurDir | Component::Prefix(_) => {}
        }
    }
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
/// any other directory is its own. Only ever suggested
/// ([`extra_path_for`]), never shown unasked: a prefix may hold more than
/// tools (`/data/cargo/credentials.toml` beside `/data/cargo/bin`).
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
/// not see, and why ([`shown`]: it overlaps a credential path, or lies in
/// the work root or one of hunter's `private` directories): the daemon
/// warns about each at startup. One merely holding them (a work root
/// under `~/go`) is shown, but for them. `HOME` as the workers'
/// sandboxes have it.
pub fn unshown_caches(
    work_root: &Path,
    private: &[PathBuf],
    extra: &[PathBuf],
) -> Vec<(PathBuf, String)> {
    let Some(home) = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|h| h.is_absolute())
    else {
        return Vec::new();
    };
    shared_dirs(&home, extra)
        .filter(|dir| dir.is_dir())
        .filter_map(|dir| shown(&dir, work_root, private).err().map(|why| (dir, why)))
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
    /// A read-only bind: `PATH` directories outside `HOME`, the Nix store.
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
    /// The work root, of which nothing is shown but a job's own paths.
    work_root: PathBuf,
    /// hunter's other paths no worker sees (`Config::private_paths`).
    own: Vec<PathBuf>,
    /// What the sandbox covers with an empty tmpfs, which is its own,
    /// whatever the host or a mount has there: first the operator's homes
    /// where a system directory shows them ([`Self::homes_hidden`], before
    /// the home layer, which lands on top), then the work root and
    /// hunter's other directories wherever anything shown shows them
    /// (after the view's mounts, before the job's own). Nothing in one of
    /// them is seen as the host has it ([`Self::visible`]).
    hidden: Vec<PathBuf>,
    /// How many of [`Self::hidden`], from the start, are homes.
    homes_hidden: usize,
    /// hunter's own files (the database and its journals) shown by
    /// something and in none of [`Self::hidden`]: each covered by
    /// `/dev/null`, with hunter's directories.
    covered_files: Vec<PathBuf>,
}

impl View {
    /// What a worker sees of the operator's tools:
    ///
    /// - every tool cache ([`CACHES`] under `home`) and `extra` directory
    ///   that exists and may be shown ([`shown`]: not overlapping a
    ///   credential path, not in the work root or one of hunter's
    ///   `private` directories), copy-on-write, exactly as named;
    /// - each `PATH` entry, and the directory the `program` was found in,
    ///   as that directory only, never a parent: under `home`
    ///   ([`Self::in_home`]) copy-on-write, elsewhere read-only; nothing
    ///   where it may not be shown ([`shown`]) or is seen already;
    /// - the whole Nix store when an executable in a seen entry, or the
    ///   program, resolves into it (a store path runs an interpreter and
    ///   loads libraries from other store paths). Any other executable
    ///   that resolves outside what is shown (a linuxbrew or nvm link into
    ///   its prefix) is not followed: its prefix may hold more than tools,
    ///   so the operator names it ([`unshown_path_executables`],
    ///   [`Self::program_unseen`]);
    /// - and what it covers ([`Self::hidden`]).
    fn plan(
        home: &Path,
        (work_root, private): (&Path, &[PathBuf]),
        extra: &[PathBuf],
        program: Option<(PathBuf, PathBuf)>,
    ) -> Self {
        let mut view = Self {
            homes: [Some(home.to_owned()), home.canonicalize().ok()]
                .into_iter()
                .flatten()
                .collect(),
            ..Self::covering(Some(home), (work_root, private))
        };
        for dir in shared_dirs(home, extra) {
            if view.may_show(&dir).is_ok() {
                view.add(dir, Show::CopyOnWrite);
            }
        }
        for dir in path_dirs() {
            if dir.is_absolute() && dir.is_dir() && view.show_dir(&dir) {
                view.entries.push(dir);
            }
        }
        if let Some((found, _)) = &program
            && let Some(dir) = found.parent()
        {
            view.show_dir(dir);
        }
        view.program = program;
        // Every executable's walk only where there is a store to find.
        let in_store = Path::new(NIX_STORE).is_dir()
            && view
                .resolutions()
                .into_iter()
                .map(|(_, walk)| walk)
                .chain(view.program_walk())
                .any(|walk| match walk {
                    Walk::Seen(to) | Walk::Unseen(to) => to.starts_with(NIX_STORE),
                    Walk::Nowhere => false,
                });
        if in_store {
            view.add(PathBuf::from(NIX_STORE), Show::ReadOnly);
        }
        view.finish()
    }

    /// A view that shows nothing yet and covers the operator's homes
    /// (`home`, and the account's: [`private_homes`]) where a system
    /// directory shows them ([`Self::hidden`]); hunter's own, the work
    /// root and its `private` paths, are covered once the rest is known
    /// ([`Self::finish`]). The start of [`Self::plan`] and
    /// [`Self::for_program`].
    fn covering(home: Option<&Path>, (work_root, private): (&Path, &[PathBuf])) -> Self {
        let mut view = Self {
            private: private_homes(home),
            work_root: work_root.to_owned(),
            own: private.to_vec(),
            ..Self::default()
        };
        let homes: Vec<PathBuf> = view
            .private
            .iter()
            .filter_map(|home| home.canonicalize().ok())
            .flat_map(|real| through_system(&real))
            .collect();
        view.hidden = outermost(homes);
        view.homes_hidden = view.hidden.len();
        view
    }

    /// The view in mount order, its links pruned, and what it covers of
    /// hunter's own wherever anything shown shows it (the end of
    /// [`Self::plan`] and [`Self::for_program`]).
    fn finish(self) -> Self {
        let mut view = self;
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
        // it (the system's, a mount, another given path made a link; not
        // where it covers that) is the host's own symlink there already:
        // no link is made over it.
        let given: Vec<PathBuf> = view.links.keys().cloned().collect();
        let test = test_system_dirs();
        let mirrored: Vec<&Path> = SYSTEM_DIRS
            .iter()
            .chain(ROOT_LINKS)
            .map(Path::new)
            .chain(test.iter().map(PathBuf::as_path))
            .chain(dirs.iter().map(|(dir, _)| dir.as_path()))
            .collect();
        let hidden = view.hidden.clone();
        view.links.retain(|link, _| {
            !(shown_as_host(link, mirrored.iter().copied(), &hidden)
                || given
                    .iter()
                    .filter(|g| *g != link)
                    .any(|g| link.starts_with(g)))
        });
        // The work root and hunter's other paths, wherever what is shown
        // by now shows them: a directory covered by an empty tmpfs, a
        // file (the database) by `/dev/null`.
        let (own, files): (Vec<PathBuf>, Vec<PathBuf>) = std::iter::once(&view.work_root)
            .chain(&view.own)
            .filter_map(|path| path.canonicalize().ok())
            .flat_map(|real| {
                let mut at = through_system(&real);
                at.push(real);
                at
            })
            .filter(|at| view.visible(at))
            .partition(|at| at.is_dir());
        view.covered_files = files;
        // One holding a home is covered before the home layer, which lands
        // on top (whatever else of it is shown is refused, as in it).
        for dir in outermost(own) {
            if view.private.iter().any(|home| home.starts_with(&dir)) {
                view.hidden.insert(view.homes_hidden, dir);
                view.homes_hidden += 1;
            } else {
                view.hidden.push(dir);
            }
        }
        let hidden = view.hidden.clone();
        view.covered_files
            .retain(|file| !hidden.iter().any(|dir| file.starts_with(dir)));
        view
    }

    /// What a [`jail`] sees of the operator's tools: the one `program` it
    /// runs (git), found where the daemon finds it, by the rules of
    /// [`Self::plan`] for the program: the directory it was found in, a
    /// `sandbox.extraPaths` directory holding the file it resolves to,
    /// the Nix store whole for a file there; no parent of any. The jail
    /// mounts every directory read-only: it writes nothing but the job
    /// repo. It covers what a worker's sandbox covers ([`Self::hidden`],
    /// [`Self::covered_files`]): the operator's homes (`home`, and the
    /// account's) and hunter's own (the `work_root`, its `private` paths)
    /// wherever anything shown shows them. A program whose file nothing
    /// shown holds is refused ([`Self::program_unseen`]).
    fn for_program(
        home: Option<&Path>,
        (work_root, private): (&Path, &[PathBuf]),
        extra: &[PathBuf],
        program: (PathBuf, PathBuf),
    ) -> Self {
        let mut view = Self::covering(home, (work_root, private));
        if let Some(dir) = program.0.parent() {
            view.show_dir(dir);
        }
        for dir in extra {
            if program.1.starts_with(dir) {
                view.show_dir(dir);
            }
        }
        if program.1.starts_with(NIX_STORE) {
            view.add(PathBuf::from(NIX_STORE), Show::ReadOnly);
        }
        view.program = Some(program);
        view.finish()
    }

    /// Whether `path` lies in a directory a worker sees as the host has
    /// it, of the system or of this view, and not in one the sandbox
    /// covers there ([`Self::hidden`]): the deeper of the two decides.
    fn visible(&self, path: &Path) -> bool {
        let test = test_system_dirs();
        let shown = SYSTEM_DIRS
            .iter()
            .chain(ROOT_LINKS)
            .map(Path::new)
            .chain(test.iter().map(PathBuf::as_path))
            .chain(self.seen.iter().map(PathBuf::as_path));
        shown_as_host(path, shown, &self.hidden)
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

    /// [`shown`], with this view's work root and hunter's directories.
    fn may_show(&self, dir: &Path) -> Result<(), String> {
        shown(dir, &self.work_root, &self.own)
    }

    /// Show `dir` itself, never a parent, if it may be shown and is not
    /// seen already: copy-on-write in the home, else read-only; whether
    /// `dir` is seen after. Seen by its own path: one that resolves into a
    /// shown directory (`~/bin -> /usr/local/bin`) is added all the same,
    /// for the link its path needs ([`Self::add`]).
    fn show_dir(&mut self, dir: &Path) -> bool {
        if self.visible(dir) {
            return true;
        }
        if self.may_show(dir).is_err() {
            return false;
        }
        let show = if self.in_home(dir) {
            Show::CopyOnWrite
        } else {
            Show::ReadOnly
        };
        self.add(dir.to_owned(), show);
        true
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

    /// Why the program cannot run, when the path it was found at (which
    /// the sandbox runs), a link on its way to its file, or its file lies
    /// outside anything shown, naming the first such ([`Self::walk`]):
    /// shown alone it would not do (an npm or bun install runs its whole
    /// package), and its install prefix may hold more than the program,
    /// so the operator names what to show.
    fn program_unseen(&self) -> Option<io::Error> {
        let Some(Walk::Unseen(unseen)) = self.program_walk() else {
            return None;
        };
        let add = extra_path_for(&unseen);
        let what = match self.may_show(&add) {
            Ok(()) => format!("add {} to sandbox.extraPaths", add.display()),
            Err(why) => format!("{} cannot be shown to them: {why}", add.display()),
        };
        Some(io::Error::other(format!(
            "the worker program is {}, outside anything workers see: {what}",
            unseen.display()
        )))
    }

    /// Where the program's path leads in the sandbox ([`Self::walk`]).
    /// Nowhere only in a race with the host's resolution at startup: the
    /// probe, or the run's exit 127, reports that.
    fn program_walk(&self) -> Option<Walk> {
        let (found, _) = self.program.as_ref()?;
        Some(self.walk(found))
    }

    /// Where absolute `path` leads in a worker's sandbox, resolved one
    /// component and one symlink at a time as the kernel does there: a
    /// given path the sandbox makes a link ([`Self::links`]) leads to its
    /// mount; in a directory shown as the host has it ([`Self::visible`])
    /// the host's own symlinks are followed; a directory on the way to
    /// what is shown is the sandbox's own (whatever the host has there: a
    /// symlinked `/home`); anything else is unseen, named as the hop
    /// leading there names it (its `..` taken lexically), so the hint for
    /// it ([`extra_path_for`]), once followed, shows it at that very path.
    /// At most [`MAX_LINK_HOPS`] links.
    fn walk(&self, path: &Path) -> Walk {
        if !path.is_absolute() {
            return Walk::Nowhere;
        }
        let mut rest = Vec::new();
        push_components(&mut rest, path);
        let mut at = PathBuf::from("/");
        // Links still to follow, as the kernel allows them.
        let mut budget = MAX_LINK_HOPS;
        while let Some(name) = rest.pop() {
            if name == ".." {
                // `at` is resolved, so its parent is the real one.
                at.pop();
                continue;
            }
            let next = at.join(&name);
            let target = if let Some(mount) = self.links.get(&next) {
                mount.clone()
            } else if self.visible(&next) {
                match fs::symlink_metadata(&next) {
                    Ok(meta) if meta.file_type().is_symlink() => match fs::read_link(&next) {
                        Ok(target) => target,
                        Err(_) => return Walk::Nowhere,
                    },
                    Ok(_) => {
                        at = next;
                        continue;
                    }
                    Err(_) => return Walk::Nowhere,
                }
            } else if self.leads_to_shown(&next) {
                at = next;
                continue;
            } else {
                let mut unseen = next;
                for name in rest.iter().rev() {
                    if name == ".." {
                        unseen.pop();
                    } else {
                        unseen.push(name);
                    }
                }
                return Walk::Unseen(unseen);
            };
            let Some(left) = budget.checked_sub(1) else {
                return Walk::Nowhere;
            };
            budget = left;
            if target.is_absolute() {
                at = PathBuf::from("/");
            }
            push_components(&mut rest, &target);
        }
        if self.visible(&at) {
            Walk::Seen(at)
        } else {
            Walk::Nowhere
        }
    }

    /// Whether `dir` lies on the way to something the sandbox shows: it
    /// makes such a directory itself.
    fn leads_to_shown(&self, dir: &Path) -> bool {
        let test = test_system_dirs();
        SYSTEM_DIRS
            .iter()
            .chain(ROOT_LINKS)
            .map(Path::new)
            .chain(test.iter().map(PathBuf::as_path))
            .chain(self.seen.iter().map(PathBuf::as_path))
            .any(|shown| shown.starts_with(dir))
    }

    /// Every executable of the seen `PATH` entries that is a symlink to an
    /// executable file on the host, with where it leads in the sandbox
    /// ([`Self::walk`]). Only symlinks of an entry: any other file of a
    /// seen entry is seen with it.
    fn resolutions(&self) -> Vec<(PathBuf, Walk)> {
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
                if exe
                    .canonicalize()
                    .is_ok_and(|file| is_executable_file(&file))
                {
                    let walk = self.walk(&exe);
                    found.push((exe, walk));
                }
            }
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
    make_way_keeping(base, home, dest, None)
}

/// [`make_way`], keeping what is at `dest` itself when it is a real
/// directory or regular file of `keep`: the mount hides it, and it stays
/// in the layer as it was (a symlink or anything else there still goes).
fn make_way_keeping(
    base: &Path,
    home: &Path,
    dest: &Path,
    keep: Option<MountKind>,
) -> io::Result<()> {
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
    let Some(last) = last else {
        return Ok(());
    };
    let at = at.join(last);
    let kept = fs::symlink_metadata(&at).is_ok_and(|meta| match keep {
        Some(MountKind::Dir) => meta.is_dir(),
        Some(MountKind::File) => meta.is_file(),
        None => false,
    });
    if kept { Ok(()) } else { remove_layer(&at) }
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

/// What a worker's session keeps of its own under `$HOME`
/// ([`Sandbox::for_worker`]): each of `paths` (relative to `$HOME`, a
/// directory or a file) shown read-write from `<within>/<dir>/<path>`,
/// over whatever the repo's home layer has there, which stays in the
/// layer, hidden, and no run sees. For what the layer would otherwise
/// carry from one worker to the repo's every later one. `within` is a
/// directory the daemon trusts (the chain's workspace root) and `dir` a
/// path beneath it, in which each path is made where missing (an empty
/// directory or file) and opened without following a symlink anywhere
/// beneath `within` ([`own_beneath`]): a link a worker put in its place,
/// or above it, is removed and the source made afresh, never followed to
/// a directory of the operator's. Bound by that descriptor, so bwrap
/// binds what was checked; what the sandbox shows inside one (omp's
/// native modules in `~/.omp`) has its way made in the session's copy.
/// `walk_up` are the names the worker's program reads in every directory
/// on the way up from its tree, covered where such a directory is the
/// repo's to write through what the sandbox shows ([`cover_walk_up`]).
pub struct SessionHome<'a> {
    pub within: &'a Path,
    pub dir: PathBuf,
    pub paths: &'a [(&'a str, MountKind)],
    pub walk_up: &'a [(&'a str, MountKind)],
}

/// One of a [`SessionHome`]'s paths as bound: where the sandbox shows it
/// (`at`, under `$HOME`), the session's copy it shows, and its kind.
struct Shadow {
    at: PathBuf,
    src: PathBuf,
    kind: MountKind,
}

impl SessionHome<'_> {
    /// Bind each path over `home`, by the descriptor of the session's
    /// copy ([`own_beneath`]), which `fds` keeps for bwrap.
    fn bind(
        &self,
        args: &mut Args,
        fds: &mut Vec<OwnedFd>,
        home: &Path,
    ) -> io::Result<Vec<Shadow>> {
        let mut shadows = Vec::new();
        for (at, kind) in self.paths {
            let rel = self.dir.join(at);
            let fd = own_beneath(self.within, &rel, *kind)?;
            let at = home.join(at);
            args.bind_fd(&fd, &at, *kind);
            fds.push(fd);
            shadows.push(Shadow {
                at,
                src: self.within.join(rel),
                kind: *kind,
            });
        }
        Ok(shadows)
    }
}

/// The worker's home, in order: the homes a system directory shows
/// covered ([`View::hidden`]), then the repo's home `layer` (`base`, shown
/// at `home`), and right on it, before anything shown in it, the job's own
/// ancestors in the home ([`walk_up_dirs`] of the work root, the
/// workspace root and the build cache) and the session's own paths
/// ([`SessionHome`]), so what the view shows there lands on them; then
/// the view, omp's native modules ([`layer_natives`]), hunter's own
/// covered after every mount of the view and before the job's, which land
/// in it, and the walk up through what the view shows copy-on-write
/// ([`cover_walk_up`]). The way to the job is covered too for what the
/// job's mounts make visible ([`View::visible`]): added to `view.hidden`
/// after the tmpfs over hunter's own, which must not lay a second one
/// over what the view shows in it. The tmpfs'd ancestors and the bound
/// session paths, for [`make_way_for`].
fn mount_home(
    args: &mut Args,
    fds: &mut Vec<OwnedFd>,
    view: &mut View,
    (layer, base, home): (&Path, &Path, &Path),
    (work_root, root, build_cache): (&Path, &Path, &Path),
    session: Option<&SessionHome<'_>>,
) -> io::Result<(Vec<PathBuf>, Vec<Shadow>)> {
    let (homes, own) = view.hidden.split_at(view.homes_hidden);
    for dir in homes {
        args.tmpfs(dir);
    }
    args.bind("--bind", base, home);
    let walk = walk_up_dirs(home, &[work_root, root, build_cache], view);
    for dir in &walk {
        args.tmpfs(dir);
    }
    let shadows =
        session.map_or_else(|| Ok(Vec::new()), |session| session.bind(args, fds, home))?;
    mount_view(args, view, layer)?;
    layer_natives(args, fds, (base, home), &shadows, view)?;
    for dir in own {
        args.tmpfs(dir);
    }
    for file in &view.covered_files {
        args.bind("--ro-bind", "/dev/null", file);
    }
    if let Some(session) = session {
        cover_walk_up(args, (home, work_root), view, (layer, session.walk_up))?;
    }
    view.hidden.extend(walk.iter().cloned());
    Ok((walk, shadows))
}

/// omp's native modules stay the repo's when a session's own `~/.omp`
/// covers them and no cache of the operator's is shown there (`view`):
/// the layer's (`base`, shown at `home`), opened as [`own_beneath`] does
/// (the layer is a worker's to write) and bound by descriptor, so each
/// session does not extract them anew.
fn layer_natives(
    args: &mut Args,
    fds: &mut Vec<OwnedFd>,
    (base, home): (&Path, &Path),
    shadows: &[Shadow],
    view: &View,
) -> io::Result<()> {
    let natives = home.join(OMP_NATIVES);
    let covered = shadows
        .iter()
        .any(|s| s.kind == MountKind::Dir && natives.starts_with(&s.at));
    let shown =
        view.dirs.iter().any(|(dir, _)| *dir == natives) || view.links.contains_key(&natives);
    if covered && !shown {
        let fd = own_beneath(base, Path::new(OMP_NATIVES), MountKind::Dir)?;
        args.bind_fd(&fd, &natives, MountKind::Dir);
        fds.push(fd);
    }
    Ok(())
}

/// [`make_way`] for every destination of `args` in the home layer `base`,
/// shown at `home`: one in a session's own path ([`Shadow`]) is made way
/// for in that copy, one in a fresh tmpfs (`walk`, [`walk_up_dirs`])
/// needs nothing, and what the layer has at a path a session's copy or a
/// tmpfs covers stays in it, hidden ([`make_way_keeping`]).
fn make_way_for(
    args: &Args,
    (base, home): (&Path, &Path),
    walk: &[PathBuf],
    shadows: &[Shadow],
) -> io::Result<()> {
    for (dest, _) in &args.dests {
        if walk.iter().any(|dir| dest != dir && dest.starts_with(dir)) {
            continue;
        }
        if let Some(s) = shadows
            .iter()
            .find(|s| *dest != s.at && dest.starts_with(&s.at))
        {
            make_way(&s.src, &s.at, dest)?;
            continue;
        }
        let keep = shadows
            .iter()
            .find(|s| s.at == *dest)
            .map(|s| s.kind)
            .or_else(|| walk.contains(dest).then_some(MountKind::Dir));
        make_way_keeping(base, home, dest, keep)?;
    }
    Ok(())
}

/// A worker's sandbox, prepared: its directories made, its home layer
/// claimed, its outputs staged. Keep it until the worker has ended:
/// dropping it clears the run's `/tmp`, puts the outputs back and lets go
/// of the layer.
pub struct Sandbox {
    args: Args,
    /// The path the program was found at (`ompBin` as given, or on
    /// `PATH`), which the sandbox runs, not the file it resolves to: a
    /// shim dispatching on its own name (mise's, Volta's) runs as that
    /// name ([`View::program_unseen`] checks both are there).
    program: PathBuf,
    /// The chain's workspace root, which the worker writes: every mount
    /// destination in it is made ready by [`Self::command`], once nothing
    /// more can be added ([`Args::mount_points`]).
    workspace: PathBuf,
    _scratch: Scratch,
    /// What is bound by descriptor (`--bind-fd`, [`own_dir`],
    /// [`own_beneath`]), which bwrap inherits ([`Self::command`]).
    fds: Vec<OwnedFd>,
    _staged: Option<Staged>,
    _claim: Claim,
}

impl Sandbox {
    /// The sandbox for a worker running `program` (looked up on the
    /// daemon's `PATH` as a spawn would) in `ws`, the chain's workspace in
    /// the work root `work_root`, building into `build_cache`, with the
    /// operator's `extra_paths` (module docs). `private` are hunter's own
    /// paths besides the work root (`Config::private_paths`), covered with
    /// it wherever something shows them ([`View::hidden`]).
    /// `session` names what the worker's session keeps of its own under
    /// `$HOME`, shown over the repo's home layer ([`SessionHome`]). An
    /// error when it cannot be made: the program not found, a path that
    /// is not absolute, no `HOME`, a directory that cannot be made, or
    /// the repo's home layer already mounted by another worker.
    pub fn for_worker(
        work_root: &Path,
        private: &[PathBuf],
        ws: &Workspace,
        build_cache: &Path,
        extra_paths: &[PathBuf],
        program: impl AsRef<OsStr>,
        session: Option<&SessionHome<'_>>,
    ) -> io::Result<Self> {
        let (found, file) = resolve(program.as_ref())?;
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
        let tmp = own_dir(&scratch.0)?;
        args.bind_fd(&tmp, Path::new("/tmp"), MountKind::Dir);
        let mut fds = vec![tmp];
        // In test builds, directories shown whole as `/opt` is: after
        // `/tmp`, under which they lie.
        for dir in test_system_dirs() {
            args.bind("--ro-bind", &dir, &dir);
        }
        let mut view = View::plan(
            &home,
            (work_root, private),
            extra_paths,
            Some((found.clone(), file)),
        );
        let (walk, shadows) = mount_home(
            &mut args,
            &mut fds,
            &mut view,
            (&layer, &base, &home),
            (work_root, &ws.root, build_cache),
            session,
        )?;
        let gitconfig = worker_gitconfig(&layer, &ws.clone)?;
        args.bind("--ro-bind", &gitconfig, home.join(".gitconfig"));
        // A program outside anything shown is refused, not shown alone:
        // an npm or bun install runs its whole package, and its prefix may
        // hold more than the program.
        if let Some(refused) = view.program_unseen() {
            return Err(refused);
        }
        // The job's own paths where they resolve to, given paths linked
        // there ([`bind_job`]).
        bind_job(&mut args, &view, &ws.root);
        // Before what protects or narrows a part of the job's, which one
        // holding the work root would undo.
        test_binds(&mut args);
        // The clone's objects, which the job repo borrows, read-only, at the
        // daemon's path for them ([`crate::clones::objects_of`]): never a
        // path a file in the clone names (a gitfile, `commondir`,
        // alternates), which workers of earlier versions could write.
        clone_objects(&mut args, &ws.clone);
        fs::create_dir_all(build_cache)?;
        bind_job(&mut args, &view, build_cache);
        let staged = Staged::stage(ws)?;
        if let Some(staged) = &staged {
            let stage = staged.stage.try_clone()?;
            args.bind_fd(&stage, &staged.dir, MountKind::Dir);
            fds.push(stage);
        }
        if let Some(wrapper) = crate::child::ssh_wrapper_dir() {
            args.bind("--ro-bind-try", &wrapper, &wrapper);
        }
        args.setenv("HOME", &home)
            .setenv("TMPDIR", "/tmp")
            .setenv("TMP", "/tmp")
            .setenv("TEMP", "/tmp")
            .setenv("GIT_SSH_COMMAND", git_ssh_command(&base, &home))
            // Every git of the worker's sees objects as they are: a replace
            // ref an earlier worker of the chain made (`refs/replace/*`)
            // shows no reviewer other content than what ships. omp keeps
            // the value it was started with for its tools, whatever a
            // `.env` in the tree says.
            .setenv("GIT_NO_REPLACE_OBJECTS", "1")
            .arg("--unsetenv")
            .arg("SSH_AUTH_SOCK")
            .arg("--unsetenv")
            .arg("XDG_RUNTIME_DIR")
            .arg("--chdir")
            .arg(&ws.tree);
        // Last, once every destination is known: whatever a worker left in
        // the layer can make bwrap fail for every later worker of the repo.
        // (Those in the workspace are made ready by `command`, right before
        // the spawn, so one added after this is covered too.)
        make_way_for(&args, (&base, &home), &walk, &shadows)?;
        Ok(Self {
            args,
            program: found,
            workspace: ws.root.canonicalize()?,
            _scratch: scratch,
            fds,
            _staged: staged,
            _claim: claim,
        })
    }

    /// Show the daemon's file `src` read-only at `dest`, over whatever
    /// is there, for every [`Self::command`] made after this. The file is
    /// a mount point in the sandbox: the worker can neither change, remove
    /// nor replace it. A `dest` in the workspace, which the worker writes
    /// (`models.yml` in its agent directory), is recorded with every other
    /// destination and made ready by [`Self::command`] before the spawn,
    /// following no symlink a worker planted there or above it
    /// ([`Args::mount_points`], [`mount_point`]); one elsewhere is in the
    /// sandbox's own tree (`/run`), which no worker writes.
    pub fn ro_file(&mut self, src: &Path, dest: &Path) {
        self.args.bind("--ro-bind", src, dest);
    }

    /// The program, to run in this sandbox: a [`crate::child::Command`]
    /// for bwrap, configured as any other, whose further arguments are the
    /// program's, with the cgroup the run will be in, made now, shown
    /// read-write at its own path (module docs).
    pub fn command(&self) -> io::Result<crate::child::Command> {
        let program = &self.program;
        // A symlink a worker left where bwrap makes a mount point would
        // lead bwrap before 0.12 out of the sandbox ([`mount_point`]).
        self.args.mount_points(&[&self.workspace])?;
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
        for fd in &self.fds {
            cmd.inherit_fd(fd.as_fd());
        }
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
    programs(args);
    args.bind("--ro-bind-try", "/opt", "/opt")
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

/// Bind the job's `path` (its workspace root, the build cache)
/// read-write where it resolves to, and make its given path, the one the
/// daemon's config and database hold, a link there: the work root or a
/// clone may
/// be reached through a symlink (`hunter/data -> /mnt/big/data`, a
/// symlinked home), as a shown tool directory may ([`View::add`]). No
/// link where the given path lies in a directory the sandbox shows as the
/// host has it ([`View::visible`]: not where it covers that), whose own
/// symlink leads there already.
fn bind_job(args: &mut Args, view: &View, path: &Path) {
    let real = path.canonicalize().unwrap_or_else(|_| path.to_owned());
    args.bind("--bind", &real, &real);
    if real != path && !view.visible(path) {
        args.symlink(&real, path);
    }
}

/// Mount `view`'s directories, parents first (copy-on-write ones with
/// their upper and work directories in the repo's `layer`), and make its
/// given paths' links.
fn mount_view(args: &mut Args, view: &View, layer: &Path) -> io::Result<()> {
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
    Ok(())
}

/// The directories [`system`] shows whole, as the host has them: `/usr`,
/// `/etc`, `/opt` ([`SYSTEM_DIRS`]), each root link that is a directory
/// rather than a symlink ([`ROOT_LINKS`]), and in test builds
/// [`TEST_SYSTEM_DIRS_ENV`]'s.
fn shown_whole() -> Vec<PathBuf> {
    SYSTEM_DIRS
        .iter()
        .chain(
            ROOT_LINKS
                .iter()
                .filter(|link| fs::read_link(link).is_err()),
        )
        .map(PathBuf::from)
        .chain(test_system_dirs())
        .collect()
}

/// Where `real`, a resolved path, shows through a directory the system
/// part shows whole ([`shown_whole`]): at itself where it lies in such a
/// directory, or, where it lies in the path such a directory resolves to
/// (`/opt -> /var/opt`), at the directory's own path with the rest.
fn through_system(real: &Path) -> Vec<PathBuf> {
    let mut at = Vec::new();
    for dir in shown_whole() {
        let resolved = dir.canonicalize().unwrap_or_else(|_| dir.clone());
        for base in [&dir, &resolved] {
            if let Ok(rest) = real.strip_prefix(base) {
                at.push(dir.join(rest));
            }
        }
    }
    at
}

/// `dirs` without any that lies in another of them, outermost first.
fn outermost(mut dirs: Vec<PathBuf>) -> Vec<PathBuf> {
    dirs.sort_by_key(|dir| dir.components().count());
    let mut kept: Vec<PathBuf> = Vec::new();
    for dir in dirs {
        if !kept.iter().any(|outer| dir.starts_with(outer)) {
            kept.push(dir);
        }
    }
    kept
}

/// Whether `path` is seen as the host has it, lying in one of `shown`
/// (directories the sandbox shows so) and in none of `hidden` (covered
/// by an empty tmpfs) deeper than that one: each is mounted over what
/// holds it.
fn shown_as_host<'a>(
    path: &Path,
    shown: impl Iterator<Item = &'a Path>,
    hidden: &[PathBuf],
) -> bool {
    let depth = |dir: &Path| path.starts_with(dir).then(|| dir.components().count());
    let shown = shown.filter_map(depth).max();
    let hidden = hidden.iter().filter_map(|dir| depth(dir)).max();
    match (shown, hidden) {
        (Some(shown), Some(hidden)) => shown > hidden,
        (shown, _) => shown.is_some(),
    }
}

/// The first directory below `home` on the way to each of `paths`, as
/// given and as resolved, that lies in it: in the sandbox `home` is the
/// repo's home layer, so the directories bwrap makes there on the way to
/// the job's mounts would be the layer's, kept for its every later
/// worker, and what a worker left in them is what a program walking up
/// from the tree finds (omp's `AGENTS.md`, `.omp/agents`, plugin
/// registry, `.editorconfig`). Each is made an empty tmpfs instead
/// ([`Sandbox::for_worker`]). None for a path that is `home` or not in it,
/// nor where `view` shows that directory, or one it lies in (an
/// `extraPaths` entry holding the work root): the view's mount would lie
/// over the tmpfs, and its names are covered instead ([`cover_walk_up`]).
fn walk_up_dirs(home: &Path, paths: &[&Path], view: &View) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    for path in paths {
        let resolved = path.canonicalize().ok();
        for path in std::iter::once(path.to_path_buf()).chain(resolved) {
            let first = path
                .strip_prefix(home)
                .ok()
                .and_then(|rest| rest.components().next());
            if let Some(first) = first {
                let dir = home.join(first);
                let shown = view.dirs.iter().any(|(shown, _)| dir.starts_with(shown));
                if !shown && !dirs.contains(&dir) {
                    dirs.push(dir);
                }
            }
        }
    }
    dirs
}

/// Where the way up from the work root to `home` runs through a directory
/// `view` shows copy-on-write (an `extraPaths` entry or a cache holding
/// the work root), whose upper layer is the repo's and outlives the job:
/// each of `names` in every directory on that way below `home` covered,
/// a file with an empty one ([`EMPTY_FILE`] in the repo's `layer`), a
/// directory with an empty tmpfs, after the view's mounts, so what a worker left there for a
/// program walking up from its tree is not found by the next. Above the
/// work root only: it is hunter's own and covered as such
/// ([`View::hidden`]). A read-only directory holds only what the
/// operator put there.
fn cover_walk_up(
    args: &mut Args,
    (home, work_root): (&Path, &Path),
    view: &View,
    (layer, names): (&Path, &[(&str, MountKind)]),
) -> io::Result<()> {
    let resolved = work_root.canonicalize().ok();
    let mut dirs: Vec<PathBuf> = Vec::new();
    for root in std::iter::once(work_root.to_path_buf()).chain(resolved) {
        for dir in root.ancestors().skip(1) {
            if !dir.starts_with(home) || dir == home {
                break;
            }
            let writable = view
                .dirs
                .iter()
                .filter(|(shown, _)| dir.starts_with(shown))
                .max_by_key(|(shown, _)| shown.components().count())
                .is_some_and(|(_, show)| matches!(show, Show::CopyOnWrite));
            if writable && !dirs.iter().any(|d| d == dir) {
                dirs.push(dir.to_path_buf());
            }
        }
    }
    if dirs.is_empty() {
        return Ok(());
    }
    // Made afresh each time: it is the daemon's, beside the home a worker
    // sees, never in it.
    let empty = layer.join(EMPTY_FILE);
    if !fs::symlink_metadata(&empty).is_ok_and(|meta| meta.is_file() && meta.len() == 0) {
        let _ = fs::remove_file(&empty);
        fs::write(&empty, b"")?;
    }
    for dir in &dirs {
        for (name, kind) in names {
            let at = dir.join(name);
            match kind {
                MountKind::Dir => {
                    args.tmpfs(&at);
                }
                MountKind::File => {
                    args.bind("--ro-bind", &empty, &at);
                }
            }
        }
    }
    Ok(())
}

#[cfg(feature = "test-support")]
fn test_system_dirs() -> Vec<PathBuf> {
    std::env::var_os(TEST_SYSTEM_DIRS_ENV)
        .map_or_else(Vec::new, |dirs| std::env::split_paths(&dirs).collect())
}

#[cfg(not(feature = "test-support"))]
const fn test_system_dirs() -> Vec<PathBuf> {
    Vec::new()
}

/// Write the run's git configuration in `layer` and return its path. The
/// operator's own configuration files are not shown to a worker: their
/// includes, credential helpers, URL rewrites, filter drivers and signing
/// setup are the operator's. A worker's git gets the operator's commit
/// identity alone (`user.name` and `user.email` as the operator's
/// effective config gives them, includes followed; [`NEUTRAL_IDENTITY`]
/// for one it leaves unset), and signing off: a worker has no key to sign
/// with, so its commits are unsigned by design. A repo whose content uses
/// Git LFS gets no worker at all (`clones::uses_lfs`).
///
/// Read in the repo's `clone` (the daemon's, outside the sandbox), so
/// conditional includes see the repository the worker works on:
/// `hasconfig:remote.*.url:` matches its real remote, `onbranch:` the
/// clone's `HEAD`. A `gitdir:` condition matches the clone's own path
/// (`<workRoot>/repos/repo-<id>`), not wherever the operator keeps a
/// checkout of the same repository. No worker can steer what is read
/// there: a job repo shares only the clone's objects, read-only, never
/// its `.git/config` (with worktrees a worker could write it).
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
    let config = format!(
        "[user]\n\tname = {}\n\temail = {}\n[commit]\n\tgpgsign = false\n\
         [tag]\n\tgpgsign = false\n",
        quoted(&name),
        quoted(&email)
    );
    let path = layer.join(GITCONFIG_FILE);
    let staged = layer.join(format!("{GITCONFIG_FILE}.new"));
    fs::write(&staged, config)?;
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

/// The clone's object store, read-only: what a job repo's alternates
/// name ([`crate::clones::JobRepo`]), so the worker reads the clone's
/// history and writes none of it. Nothing else of the clone's `.git`:
/// its config, hooks, refs and worktree registry are the daemon's.
///
/// Over an empty, read-only `.git`: bwrap makes the directories a mount
/// point needs where they are missing, and where `.git` falls under a
/// writable mount already made (the job's `/tmp`, where a test's or an
/// operator's work root may be), it would make `.git` there, writable,
/// and the worker could write a file at the clone's `.git/config` path
/// (one of its own, but one it should not have).
///
/// At the daemon's path for it ([`crate::clones::objects_of`]), and only
/// where `.git` and `objects` there are directories, neither a symlink a
/// worker of an earlier version could have left in the clone's `.git`,
/// which bwrap would follow ([`own_objects`]); none is shown otherwise, and
/// the worker's git finds no objects.
fn clone_objects(args: &mut Args, clone: &Path) {
    let objects = crate::clones::objects_of(clone);
    if own_objects(&objects)
        && let Some(git) = objects.parent()
    {
        args.arg("--tmpfs")
            .arg(git)
            .bind("--ro-bind", &objects, &objects)
            .arg("--remount-ro")
            .arg(git);
    }
}

/// Whether `objects`, a clone's `.git/objects`, and its `.git` are
/// directories themselves, not symlinks: a mount of it shows what the
/// clone has, not a path a link names.
fn own_objects(objects: &Path) -> bool {
    let real_dir = |at: &Path| fs::symlink_metadata(at).is_ok_and(|meta| meta.is_dir());
    real_dir(objects) && objects.parent().is_some_and(real_dir)
}

/// The directory at `path`, made if missing, opened as itself: an error
/// when it is (or became) a symlink or anything but a directory. For a
/// directory in a chain's workspace, which the chain's workers can
/// replace, bound by its descriptor (`--bind-fd`), so bwrap binds the
/// directory checked, never one a link put in its place.
fn own_dir(path: &Path) -> io::Result<OwnedFd> {
    fs::create_dir_all(path)?;
    rustix::fs::open(path, flags::DIR_ITSELF, Mode::empty()).map_err(|e| {
        io::Error::new(
            io::Error::from(e).kind(),
            format!("{} is not a directory of its own", path.display()),
        )
    })
}

/// The directory or regular file (`kind`) at `rel` beneath `within`, a
/// directory the daemon trusts (a chain's workspace root), made where
/// missing, and opened component by component, each as itself
/// (`O_NOFOLLOW`), so no symlink anywhere beneath `within` is followed.
/// Whatever a worker put there instead (a symlink, a FIFO, a file where a
/// directory belongs) is removed without following it
/// ([`crate::worker_files::remove_all`]) and the path made afresh, once.
/// An `O_PATH` descriptor, to bind by ([`Args::bind_fd`]).
fn own_beneath(within: &Path, rel: &Path, kind: MountKind) -> io::Result<OwnedFd> {
    use rustix::fs::{FileType, OFlags};
    use rustix::io::Errno;
    let made = || -> rustix::io::Result<OwnedFd> {
        let mut dir = rustix::fs::open(within, flags::DIR, Mode::empty())?;
        let mut parts = rel.iter().peekable();
        while let Some(name) = parts.next() {
            if parts.peek().is_none() && kind == MountKind::File {
                match rustix::fs::openat(
                    &dir,
                    name,
                    flags::NEW.union(flags::ITSELF),
                    Mode::RUSR | Mode::WUSR,
                ) {
                    Ok(_) | Err(Errno::EXIST) => {}
                    Err(e) => return Err(e),
                }
                let file = rustix::fs::openat(
                    &dir,
                    name,
                    OFlags::PATH.union(flags::ITSELF),
                    Mode::empty(),
                )?;
                let stat = rustix::fs::fstat(&file)?;
                return if FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile {
                    Ok(file)
                } else {
                    Err(Errno::INVAL)
                };
            }
            match rustix::fs::mkdirat(&dir, name, Mode::RWXU) {
                Ok(()) | Err(Errno::EXIST) => {}
                Err(e) => return Err(e),
            }
            dir = rustix::fs::openat(&dir, name, flags::DIR_ITSELF, Mode::empty())?;
        }
        Ok(dir)
    };
    made().or_else(|_| {
        // The first component beneath `within` that is not a real
        // directory goes (all above it are, checked in order), or the
        // path itself where every one above it is.
        let mut at = within.to_owned();
        for name in rel {
            at.push(name);
            let real_dir = fs::symlink_metadata(&at).is_ok_and(|meta| meta.is_dir());
            if !real_dir || at == within.join(rel) {
                crate::worker_files::remove_all(within, &at)?;
                break;
            }
        }
        made().map_err(|e| {
            io::Error::new(
                io::Error::from(e).kind(),
                format!(
                    "{} is not a {kind:?} of its own",
                    within.join(rel).display()
                ),
            )
        })
    })
}

/// `/usr`, the links at `/` into it and `/etc`, read-only: the system's
/// programs and their configuration.
fn programs(args: &mut Args) {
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
    args.bind("--ro-bind", "/etc", "/etc");
}

/// What a [`jail`]'s command may do to the job repo it is shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    /// The repo is read-only.
    Read,
    /// The repo is writable (a reviewer's changes undone).
    Write,
}

/// The command line, up to and including `--`, that runs `program` in
/// the jail of a job repo, started in `repo` (a path inside the jail):
/// how the daemon runs git in a repo a worker had: its config, hooks,
/// attributes and refs are the worker's, and git runs code they name
/// (`core.fsmonitor`, a hook, a filter). So that code runs with no more
/// than the worker had, and less: bwrap with every namespace unshared
/// (no network), an empty environment and `$HOME`, the system's programs
/// and `/etc` read-only, and git's own install prefix if it lies elsewhere
/// ([`View::for_program`]), read-only, an empty `/tmp`, the clone's `objects` (which
/// the repo's alternates name) read-only, and the chain's workspace root
/// `root`, which the daemon made, at `mount`, read-only, the repo's own
/// directory in it (`repo`, with its `.git`) writable for
/// [`Access::Write`]; nothing else of the host's. The repo's
/// own `.git/config` is never read: the daemon's `config` is bound over
/// it, read-only, and git is told the repo's git and common directory
/// and work tree (`GIT_DIR`, `GIT_COMMON_DIR`, `GIT_WORK_TREE`), so a
/// `.git` file a worker left is no repository to it and a `commondir`
/// file leads it to no other config (git's refs backend still follows
/// one, to refs in the workspace, the worker's either way). So a path
/// in it, the repo's own included, that a worker made a symlink resolves
/// in the jail and names nothing outside it (`crate::clones::JobRepo`).
/// Its own process group, and gone with the process that started it.
/// Started confined as a worker's sandbox is (`crate::util::run_cmd_scoped`,
/// by every caller): in a session keyring of its own, so none of the
/// daemon's keys, and a Landlock domain scoped to abstract unix sockets
/// and signals, redundant with the namespaces as long as bwrap makes them
/// and what still holds if a jailed process escaped them. An
/// error when a path is not UTF-8 (the daemon runs commands from
/// `&str`s) or bwrap or setpriv is not on its `PATH`.
pub fn jail(
    program: &OsStr,
    (root, mount): (&Path, &Path),
    repo: &Path,
    (objects, config): (&Path, &Path),
    access: Access,
) -> io::Result<Vec<String>> {
    // `program` (git) as the daemon finds it, shown as a worker's program
    // is ([`View::for_program`]). Its directory comes first on the jail's
    // `PATH`, so the name there is that one.
    let (found, program) = resolve(program)?;
    // The work root a workspace root lies in (`<work_root>/jobs/<origin>`),
    // which no directory shown may overlap ([`shown`]).
    let work_root = root.parent().and_then(Path::parent).unwrap_or(root);
    let mut path = OsString::from(found.parent().unwrap_or(Path::new("/")));
    path.push(":/usr/local/bin:/usr/bin:/bin");
    if !own_objects(objects) {
        return Err(io::Error::other(format!(
            "{} is not a directory of the clone's own (a symlink, or missing): refused",
            objects.display()
        )));
    }
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let view = View::for_program(
        home.as_deref(),
        (work_root, jail_private()),
        jail_extra_paths(),
        (found, program),
    );
    if let Some(refused) = view.program_unseen() {
        return Err(refused);
    }
    // The host paths of the mounts made in the job repo, a worker's: made
    // ready now, with no worker running, following no symlink it left
    // ([`mount_point`]): its `.git` and the tree must be directories of
    // their own, the config a file.
    let host = repo
        .strip_prefix(mount)
        .map(|rel| root.join(rel))
        .map_err(|_| {
            io::Error::other(format!("{} is not in {}", repo.display(), mount.display()))
        })?;
    mount_point(root, &host, MountKind::Dir)?;
    mount_point(root, &host.join(".git").join("config"), MountKind::File)?;
    let mut args = Args::default();
    args.arg(bwrap()?)
        .arg("--unshare-all")
        .arg("--die-with-parent")
        .arg("--new-session")
        .arg("--clearenv")
        .setenv("PATH", &path)
        .setenv("HOME", "/tmp")
        .setenv("LC_ALL", "C")
        // No config but the daemon's (`config`, bound over the repo's
        // own below), and no attributes but the repo's: none of the
        // system's, which the jail shows, and none of a home.
        .setenv("GIT_CONFIG_NOSYSTEM", "1")
        .setenv("GIT_CONFIG_GLOBAL", "/dev/null")
        .setenv("GIT_ATTR_NOSYSTEM", "1")
        .setenv("GIT_DIR", repo.join(".git"))
        .setenv("GIT_COMMON_DIR", repo.join(".git"))
        .setenv("GIT_WORK_TREE", repo)
        // The repo's objects and history as they are: no replace refs
        // (which could show another object in place of one that ships),
        // no grafts and no shallow file (which could give a commit other
        // parents). Paths that cannot exist: git reads no file there, and
        // says nothing (an empty file is a graft file it warns about, and
        // a shallow file that makes the repo shallow).
        .setenv("GIT_NO_REPLACE_OBJECTS", "1")
        .setenv("GIT_GRAFT_FILE", "/dev/null/grafts")
        .setenv("GIT_SHALLOW_FILE", "/dev/null/shallow")
        // An untracked cache in the index (a worker's git may have made
        // one) records the tree at the path it was made at, never the
        // jail's: git would only warn that it cannot use it here.
        .setenv("GIT_DISABLE_UNTRACKED_CACHE", "1");
    programs(&mut args);
    // `/tmp` first, so a program shown from under it lands on the jail's
    // `/tmp` rather than being hidden by it.
    args.arg("--tmpfs").arg("/tmp");
    // In test builds, directories shown whole as `/usr` is: after `/tmp`,
    // under which they lie.
    for dir in test_system_dirs() {
        args.bind("--ro-bind", &dir, &dir);
    }
    // What the jail covers, as a worker's sandbox does ([`View::hidden`]):
    // the operator's homes a system directory shows; then, after the
    // view's mounts, hunter's own wherever anything shown shows it (a
    // work root, `config.json` or the database under `/usr` or `/etc`),
    // before the workspace root, the clone's objects and the daemon's
    // config for the repo land in it.
    let (homes, own) = view.hidden.split_at(view.homes_hidden);
    for dir in homes {
        args.tmpfs(dir);
    }
    // As a worker's sandbox shows them ([`View::add`]), read-only: each
    // directory at the path it resolves to, its given path a symlink
    // there.
    for (dir, _) in &view.dirs {
        args.bind("--ro-bind", dir, dir);
    }
    for (link, mount) in &view.links {
        args.symlink(mount, link);
    }
    for dir in own {
        args.tmpfs(dir);
    }
    for file in &view.covered_files {
        args.bind("--ro-bind", "/dev/null", file);
    }
    args.arg("--proc")
        .arg("/proc")
        .arg("--dev")
        .arg("/dev")
        .bind("--ro-bind", objects, objects);
    // The command dies with bwrap's waiting process, as a worker does
    // (`Sandbox::command`): re-armed by `setpriv` inside.
    let setpriv = setpriv()?;
    args.bind("--ro-bind", root, mount);
    // Writable, the tree alone (its `.git` included): not the review
    // outputs, the daemon's markers, `tmp/` or `out/` beside it, which
    // code a submodule's own config names may run near (the clean's
    // `submodule foreach`). Bound from the host path the tree has, a
    // directory of its own (`JobRepo`), with no worker running.
    if matches!(access, Access::Write) {
        args.bind("--bind", &host, repo);
    }
    args.bind("--ro-bind", config, repo.join(".git").join("config"))
        .bind("--ro-bind", setpriv, setpriv)
        .arg("--remount-ro")
        .arg("/")
        .arg("--chdir")
        .arg(repo)
        .arg("--")
        .arg(setpriv)
        .arg("--pdeathsig")
        .arg("KILL")
        .arg("--");
    args.args
        .into_iter()
        .map(|arg| {
            arg.into_string().map_err(|arg| {
                io::Error::other(format!("{} is not UTF-8", Path::new(&arg).display()))
            })
        })
        .collect()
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
    /// The chain's `out/`, opened as itself ([`own_dir`]): every move in
    /// and out of it is relative to this descriptor, never through a
    /// link a worker put at its path.
    stage: OwnedFd,
    stage_path: PathBuf,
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
        let stage_path = ws.root.join(OUTPUTS_DIR);
        // A worker sees the workspace root: what it left in the stage's
        // place that is not a directory (a symlink to a directory of the
        // operator's, say) is removed, never bound or moved into.
        if fs::symlink_metadata(&stage_path).is_ok_and(|m| !m.is_dir()) {
            remove_layer(&stage_path)?;
        }
        let stage = own_dir(&stage_path)?;
        fs::create_dir_all(&dir)?;
        for name in &names {
            let at = dir.join(name);
            if fs::symlink_metadata(&at).is_ok() {
                move_at(rustix::fs::CWD, &at, &stage, Path::new(name))?;
            }
        }
        Ok(Some(Self {
            stage,
            stage_path,
            dir,
            names,
        }))
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        // Through the stage's descriptor: the directory staged into, even
        // if a worker has since put something else at its path.
        for name in &self.names {
            let from = self.stage_path.join(name);
            let found =
                rustix::fs::statat(&self.stage, name, rustix::fs::AtFlags::SYMLINK_NOFOLLOW);
            match found.map(|st| rustix::fs::FileType::from_raw_mode(st.st_mode)) {
                Ok(rustix::fs::FileType::RegularFile) => {
                    let back = move_at(
                        &self.stage,
                        Path::new(name),
                        rustix::fs::CWD,
                        &self.dir.join(name),
                    );
                    if let Err(e) = back {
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

/// Move the file `from` in the directory `from_dir` to `to` in `to_dir`
/// (a descriptor, or `CWD` for a path of the daemon's) by rename, or,
/// where they are on two filesystems (the work root's `out/` and `jobs/`
/// on different mounts), by a copy: `from`, never followed if a symlink
/// and only a regular file, is copied into a new file next to `to`
/// (`O_EXCL`: a symlink there is refused, not followed), which is renamed
/// over `to` (replacing whatever is there, a worker's symlink included,
/// without following it), and then `from` is removed.
fn move_at(from_dir: impl AsFd, from: &Path, to_dir: impl AsFd, to: &Path) -> io::Result<()> {
    // Any failed rename tries the copy, which fails with its own error
    // where the rename's was not `EXDEV` (a missing source, no
    // permission).
    if rustix::fs::renameat(&from_dir, from, &to_dir, to).is_ok() {
        return Ok(());
    }
    let src = rustix::fs::openat(
        &from_dir,
        from,
        crate::worker_files::flags::READ.union(crate::worker_files::flags::ITSELF),
        Mode::empty(),
    )?;
    let mut src = fs::File::from(src);
    let meta = src.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::other(format!(
            "{} is not a regular file",
            from.display()
        )));
    }
    let mut part = OsString::from(".");
    part.push(to.file_name().unwrap_or_default());
    part.push(".hunter-part");
    let part = to.with_file_name(part);
    // A leftover of a move cut short, or anything a worker put there:
    // unlinked itself, never followed, and what cannot be removed the
    // `O_EXCL` open below refuses.
    let _ = rustix::fs::unlinkat(&to_dir, &part, rustix::fs::AtFlags::empty());

    let copied = (|| {
        let dst = rustix::fs::openat(
            &to_dir,
            &part,
            flags::NEW.union(flags::ITSELF),
            // The mode `st_mode` gives, its file type dropped.
            Mode::from_raw_mode(std::os::unix::fs::PermissionsExt::mode(&meta.permissions())),
        )?;
        let mut dst = fs::File::from(dst);
        io::copy(&mut src, &mut dst)?;
        dst.sync_all()?;
        rustix::fs::renameat(&to_dir, &part, &to_dir, to)?;
        Ok::<_, io::Error>(())
    })();
    if let Err(e) = copied {
        let _ = rustix::fs::unlinkat(&to_dir, &part, rustix::fs::AtFlags::empty());
        return Err(e);
    }
    Ok(rustix::fs::unlinkat(
        &from_dir,
        from,
        rustix::fs::AtFlags::empty(),
    )?)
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
///
/// Then a probe [`jail`], with the jail's own flags: it unshares every
/// namespace (`--unshare-all`: user, mount, IPC, PID, network, UTS,
/// cgroup), more than a worker's sandbox, so a host that allows the one
/// and forbids a namespace only the jail makes (systemd's
/// `RestrictNamespaces=` without `net`, say) would start a daemon whose
/// every git in a job repo fails, and no fix, review or engage could end.
/// `private` as [`Sandbox::for_worker`] takes them, hidden as there.
pub fn check(
    work_root: &Path,
    private: &[PathBuf],
    program: &str,
    extra_paths: &[PathBuf],
) -> anyhow::Result<()> {
    bwrap()?;
    setpriv()?;
    landlock_scopes()?;
    // The first check's, the daemon's at startup: what every later jail
    // may show its git from ([`jail_extra_paths`]).
    let _ = JAIL_EXTRA_PATHS.set(extra_paths.to_vec());
    let _ = JAIL_PRIVATE.set(private.to_vec());
    let (found, file) = resolve(OsStr::new(program))
        .map_err(|e| anyhow::anyhow!("ompBin {program}: {e}: hunter runs every worker with it"))?;
    if let Some(home) = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|h| h.is_absolute())
        && let Some(refused) = View::plan(
            &home,
            (work_root, private),
            extra_paths,
            Some((found, file.clone())),
        )
        .program_unseen()
    {
        anyhow::bail!("ompBin {program}: {refused}");
    }
    let probe = work_root.join(HOMES_DIR).join(PROBE_DIR);
    let _ = remove_layer(&probe);
    let hidden: Vec<PathBuf> = std::iter::once(work_root.to_path_buf())
        .chain(private.iter().cloned())
        .collect();
    let probed = probe_in(&probe, &hidden, program, extra_paths).map_err(|e| {
        anyhow::anyhow!(
            "cannot start a worker sandbox for {} ({e}). hunter runs every worker under bwrap \
             and starts none without it. Needs bubblewrap 0.11 or later (0.12 recommended), \
             not setuid, and \
             unprivileged user namespaces: check kernel.apparmor_restrict_unprivileged_userns \
             (Ubuntu), kernel.unprivileged_userns_clone, a container that forbids them, or \
             systemd's RestrictNamespaces=",
            file.display()
        )
    });
    let probed = probed.and_then(|()| {
        jail_probe_in(&probe).map_err(|e| {
            anyhow::anyhow!(
                "cannot start a git jail ({e}). hunter runs its git in a worker's repository \
                 only in a jail of bwrap --unshare-all, which needs user, mount, IPC, PID, \
                 network, UTS and cgroup namespaces: check systemd's RestrictNamespaces= (it \
                 must allow all of them) or a container that forbids one; and a git the jail \
                 shows (one in your home only if named in sandbox.extraPaths)"
            )
        })
    });
    if let Err(e) = remove_layer(&probe) {
        tracing::warn!("removing the sandbox probe {}: {e}", probe.display());
    }
    probed
}

/// The `sandbox.extraPaths` a [`jail`] may show its program from, as
/// [`check`] was given them at startup (the daemon's config, which a
/// restart changes); none before it ran.
fn jail_extra_paths() -> &'static [PathBuf] {
    JAIL_EXTRA_PATHS.get().map_or(&[], Vec::as_slice)
}

static JAIL_EXTRA_PATHS: std::sync::OnceLock<Vec<PathBuf>> = std::sync::OnceLock::new();

/// hunter's own paths besides the work root (`Config::private_paths`) a
/// [`jail`] covers wherever what it shows holds them, as [`check`] was
/// given them at startup; none before it ran.
fn jail_private() -> &'static [PathBuf] {
    JAIL_PRIVATE.get().map_or(&[], Vec::as_slice)
}

static JAIL_PRIVATE: std::sync::OnceLock<Vec<PathBuf>> = std::sync::OnceLock::new();

/// [`check`]'s jail probe in the scratch directory `probe`: the jail's
/// git (`crate::clones::GIT`, as the daemon finds it) asked its version
/// in a [`jail`] of a workspace root there, as a job repo's git runs.
fn jail_probe_in(probe: &Path) -> io::Result<()> {
    let root = probe.join("jail-root");
    let objects = probe.join("jail-objects");
    fs::create_dir_all(root.join("tree").join(".git"))?;
    fs::write(root.join("tree").join(".git").join("config"), "")?;
    fs::create_dir_all(&objects)?;
    let config = probe.join("jail-config");
    fs::write(&config, "")?;
    let mount = objects.with_file_name("jail-mount");
    let argv = jail(
        OsStr::new(crate::clones::GIT),
        (&root, &mount),
        &mount.join("tree"),
        (&objects, &config),
        Access::Read,
    )?;
    let mut argv: Vec<&str> = argv.iter().map(String::as_str).collect();
    argv.extend([crate::clones::GIT, "--version"]);
    let (rc, out) = crate::util::run_cmd_scoped(&argv, None, 30);
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::other(format!("exit {rc}: {}", out.trim())))
    }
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
/// the path the program is run by is there to run, and that a job repo's
/// alternates, naming the clone's objects as the daemon does, lead to
/// them (a work root reached through a symlink, [`clone_objects`]).
/// `private` hidden as a worker's are: the probe's work root is `probe`,
/// in the real one.
fn probe_in(
    probe: &Path,
    private: &[PathBuf],
    program: &str,
    extra_paths: &[PathBuf],
) -> io::Result<()> {
    use std::io::Read as _;
    let ws = Workspace::for_chain(probe, &probe.join("clone"), 0).of_repo(0);
    // The clone's object store, which a job repo names in its alternates
    // as `clone_objects` finds it.
    fs::create_dir_all(ws.clone.join(".git").join("objects"))?;
    let info = ws.tree.join(".git/objects/info");
    fs::create_dir_all(&info)?;
    let objects = crate::clones::objects_of(&ws.clone);
    fs::write(info.join("alternates"), format!("{}\n", objects.display()))?;
    let lower = probe.join("lower");
    fs::create_dir_all(&lower)?;
    fs::write(lower.join("probe"), b"")?;
    let (upper, work, seen) = (probe.join("upper"), probe.join("work"), probe.join("seen"));
    fs::create_dir_all(&upper)?;
    fs::create_dir_all(&work)?;
    let mut sandbox = Sandbox::for_worker(
        probe,
        private,
        &ws,
        &probe.join("target"),
        extra_paths,
        program,
        None,
    )?;
    sandbox.args.overlay(&lower, &upper, &work, &seen);
    let found = std::mem::replace(&mut sandbox.program, PathBuf::from("/bin/sh"));
    let mut cmd = sandbox.command()?;
    cmd.arg("-c")
        .arg(
            "test -e \"$0\" || { echo \"the overlay $0 is not there\" >&2; exit 1; }\n\
             test -x \"$1\" || { echo \"$1, the worker program, is not there to run\" >&2; exit 1; }\n\
             objects=$(cat .git/objects/info/alternates)\n\
             test -d \"$objects\" || { echo \"the clone's objects $objects, which a job repo borrows, are not there\" >&2; exit 1; }",
        )
        .arg(seen.join("probe"))
        .arg(found)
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

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use rustix::fs::OFlags;

    /// The jail shows the directory its git was found in and, for a git
    /// that resolves elsewhere, the `sandbox.extraPaths` directory holding
    /// its file, read-only, and nothing beside them: without that entry
    /// such a git is refused.
    #[test]
    fn a_jails_git_resolving_elsewhere_runs_only_if_named() {
        let dir = std::env::temp_dir().join(format!("jail-git-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let (home, work_root) = (dir.join("home"), dir.join("work"));
        let tools = home.join("tools/git");
        fs::create_dir_all(tools.join("libexec")).unwrap();
        fs::create_dir_all(home.join("bin")).unwrap();
        fs::create_dir_all(&work_root).unwrap();
        let file = tools.join("libexec/git");
        fs::write(&file, "").unwrap();
        let found = home.join("bin/git");
        std::os::unix::fs::symlink(&file, &found).unwrap();

        let own = (work_root.as_path(), &[][..]);
        let unnamed = View::for_program(None, own, &[], (found.clone(), file.clone()));
        let named = View::for_program(None, own, std::slice::from_ref(&tools), (found, file));

        assert!(unnamed.program_unseen().is_some());
        assert!(named.program_unseen().is_none());
        let mut shown: Vec<_> = named
            .dirs
            .iter()
            .map(|(d, show)| (d.clone(), *show))
            .collect();
        shown.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(
            shown,
            [
                (home.join("bin"), Show::ReadOnly),
                (tools.clone(), Show::ReadOnly)
            ]
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// A chain twenty thousand directories deep, one of them mode 000,
    /// with a file and a symlink to a file outside at the bottom, goes on
    /// a thread with a 64 KiB stack (about three bytes a level: no walk
    /// that recursed would fit) under a limit of 32 open files; the file
    /// the symlink names stays.
    #[test]
    fn a_very_deep_tree_goes_with_a_small_stack_and_few_descriptors() {
        let dir = std::env::temp_dir().join(format!("deep-tree-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let outside = dir.join("outside");
        fs::write(&outside, "kept\n").unwrap();
        let root = dir.join("tree");
        fs::create_dir(&root).unwrap();
        let mut cur = rustix::fs::open(
            &root,
            OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .unwrap();
        for depth in 0..20_000 {
            rustix::fs::mkdirat(&cur, "d", Mode::from_raw_mode(0o700)).unwrap();
            let next = rustix::fs::openat(
                &cur,
                "d",
                OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .unwrap();
            if depth == 10_000 {
                rustix::fs::chmod(format!("/proc/self/fd/{}", cur.as_raw_fd()), Mode::empty())
                    .unwrap();
            }
            cur = next;
        }
        let bottom = rustix::fs::openat(
            &cur,
            ".",
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .unwrap();
        let file = rustix::fs::openat(
            &bottom,
            "file",
            OFlags::WRONLY | OFlags::CREATE | OFlags::CLOEXEC,
            Mode::from_raw_mode(0o600),
        )
        .unwrap();
        drop(file);
        rustix::fs::symlinkat(&outside, &bottom, "link").unwrap();
        drop((bottom, cur));
        let limit = rustix::process::getrlimit(rustix::process::Resource::Nofile);
        rustix::process::setrlimit(
            rustix::process::Resource::Nofile,
            rustix::process::Rlimit {
                current: Some(32),
                maximum: limit.maximum,
            },
        )
        .unwrap();

        let removing = root.clone();
        let removed = std::thread::Builder::new()
            .stack_size(64 * 1024)
            .spawn(move || remove_layer(&removing))
            .unwrap()
            .join()
            .unwrap();

        removed.unwrap();
        assert!(!root.exists());
        assert_eq!(fs::read_to_string(&outside).unwrap(), "kept\n");
        let _ = fs::remove_dir_all(&dir);
    }
}
