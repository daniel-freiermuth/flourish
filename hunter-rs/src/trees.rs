//! Removing and measuring trees a worker wrote: a chain's workspace and
//! `/tmp`, a repo's clone and home layer (`crate::sandbox`).
//!
//! A worker may leave anything there: directories nested deeper than any
//! path can name (`mkdir d; cd d`, over and over), of any mode, and
//! symlinks to the operator's files. So [`walk`] goes from directory to
//! directory by descriptor instead of by path: it never recurses (one
//! level, one stack frame, is how `std::fs::remove_dir_all` overflows a 2
//! MiB blocking thread at some 12,000 levels, aborting the daemon), keeps
//! a few descriptors open however deep it is, needs no path longer
//! than a name, and follows no symlink. In the process rather than through
//! `rm -rf`: that would need a second pass for the modes, and coreutils
//! differ in how deep they go.
//!
//! No worker of the tree runs while it is walked. One that is changed all
//! the same (a directory moved away) ends the walk with an error rather
//! than leading it elsewhere.

use std::ffi::{CStr, CString};
use std::io;
use std::os::fd::{AsFd, AsRawFd as _, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use nix::dir::{Dir, Type};
use nix::fcntl::{AT_FDCWD, AtFlags, OFlag, openat, renameat};
use nix::sys::stat::{FileStat, Mode, SFlag, fstat, fstatat};
use nix::unistd::{UnlinkatFlags, unlinkat};

/// The owner's bits a directory needs to be listed, entered and changed.
const OWNER: u32 = 0o700;

/// Remove `path` and everything under it, of any mode and depth. A symlink
/// is removed as itself, and so is `path` when it is one or a file. Gone
/// already is success. What cannot be removed stays, with the directories
/// leading to it, and the first such error is returned; the rest goes all
/// the same.
pub fn remove(path: &Path) -> io::Result<()> {
    remove_at(AT_FDCWD, path.as_os_str())
}

/// [`remove`] of the entry `name` in the directory `at`: reached through
/// `at`, so no symlink on the way to it is followed either (a worker's
/// file in a tree opened beneath its root, `crate::worker_files`).
pub fn remove_at(at: BorrowedFd<'_>, name: &std::ffi::OsStr) -> io::Result<()> {
    walk((at, name), true, |at, name, is_dir| {
        let flag = if is_dir {
            UnlinkatFlags::RemoveDir
        } else {
            UnlinkatFlags::NoRemoveDir
        };
        Ok(unlinkat(at, name, flag)?)
    })
}

/// What `roots` and everything under them take on disk: allocated blocks,
/// not apparent sizes, so a sparse file counts what it holds. Symlinks are
/// counted as themselves and never followed, and each file counts once
/// however many hard links name it (cargo links each binary from `deps/`).
/// What cannot be read counts nothing.
pub fn allocated_bytes(roots: impl Iterator<Item = PathBuf>) -> u64 {
    let mut counted = std::collections::HashSet::new();
    let mut total = 0;
    for root in roots {
        let walked = walk((AT_FDCWD, root.as_os_str()), false, |at, name, is_dir| {
            let stat = lstat_at(at, name)?;
            if is_dir || counted.insert(id(&stat)) {
                total += u64::try_from(stat.st_blocks).unwrap_or(0) * 512;
            }
            Ok(())
        });
        if let Err(e) = walked {
            tracing::debug!("measuring {}: {e}", root.display());
        }
    }
    total
}

/// Give the directory at `path` its owner's bits back, which a worker may
/// have taken off, so that the daemon and the next worker can use it. Not
/// through a symlink at `path`, nor anything but a directory: an error.
pub fn reclaim_dir(path: &Path) -> io::Result<()> {
    enter(AT_FDCWD, &c_name(path)?).map(drop)
}

/// A directory the walk is in: its name in its parent, which directory
/// that parent is, and the directories in it still to be walked.
struct Level {
    name: CString,
    parent: Option<(u64, u64)>,
    dirs: Vec<CString>,
}

/// How deep a removal goes down in place. A directory below that is moved
/// up into the root first ([`hoist`]): removing thousands of nested ones
/// from the innermost out costs the kernel milliseconds each (3,000 took
/// 77 seconds on btrfs, `rm -rf` the same, and under one moved up).
const DEEPEST: usize = 64;

/// Move the directory `name` in `at` up into `root`, as the `n`th so moved
/// or, where a worker has that name there, a later one; its new name.
fn hoist(
    at: BorrowedFd<'_>,
    name: &CStr,
    (root, n): (BorrowedFd<'_>, &mut u64),
) -> io::Result<CString> {
    // Its owner's bits first: moving a directory changes it.
    enter(at, name)?;
    let free = loop {
        *n += 1;
        let free = CString::new(format!("hoisted-{n}"))?;
        // Not there, or not to be looked at, which the move then says.
        if lstat_at(root, &free).is_err() {
            break free;
        }
    };
    renameat(at, name, root, free.as_c_str())?;
    Ok(free)
}

/// Call `visit` for `root` (an entry of a directory, its name there; a
/// path from the working directory) and everything under it: with the open directory
/// an entry is in, its name there, and whether it is a directory itself,
/// which is visited after everything in it. A failure on one entry does not
/// keep the walk from the others; the first is returned. A `root` that is
/// not there is an empty tree. With `flatten`, for a tree that goes anyway,
/// what is nested below [`DEEPEST`] is moved up into `root` and visited
/// there.
fn walk(
    (at, root): (BorrowedFd<'_>, &std::ffi::OsStr),
    flatten: bool,
    mut visit: impl FnMut(BorrowedFd<'_>, &CStr, bool) -> io::Result<()>,
) -> io::Result<()> {
    let name = c_name(Path::new(root))?;
    match lstat_at(at, &name) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
        Ok(stat) if !is_dir(&stat) => return visit(at, &name, false),
        Ok(_) => {}
    }
    let mut failed = None;
    let mut dir = enter(at, &name)?;
    let (top, mut hoisted) = (dir.try_clone()?, 0);
    let mut levels = vec![Level {
        name,
        parent: None,
        dirs: list(&dir, &mut visit, &mut failed),
    }];
    while let Some(level) = levels.last_mut() {
        if let Some(name) = level.dirs.pop() {
            // One that cannot be moved (another filesystem's) is walked
            // where it is.
            if flatten
                && levels.get(DEEPEST).is_some()
                && let Ok(moved) = hoist(dir.as_fd(), &name, (top.as_fd(), &mut hoisted))
            {
                levels[0].dirs.push(moved);
                continue;
            }
            let entered = fstat(&dir)
                .map_err(io::Error::from)
                .and_then(|here| Ok((id(&here), enter(dir.as_fd(), &name)?)));
            match entered {
                Ok((parent, below)) => {
                    dir = below;
                    levels.push(Level {
                        name,
                        parent: Some(parent),
                        dirs: list(&dir, &mut visit, &mut failed),
                    });
                }
                Err(e) => {
                    failed.get_or_insert(e);
                }
            }
            continue;
        }
        let Some(done) = levels.pop() else { break };
        let visited = if let Some(parent) = done.parent {
            let up = openat(&dir, c"..", DIRECTORY, Mode::empty())?;
            if id(&fstat(&up)?) != parent {
                return Err(io::Error::other(format!(
                    "{} was changed while it was walked",
                    Path::new(root).display()
                )));
            }
            dir = up;
            visit(dir.as_fd(), &done.name, true)
        } else {
            visit(at, &done.name, true)
        };
        if let Err(e) = visited {
            failed.get_or_insert(e);
        }
    }
    failed.map_or(Ok(()), Err)
}

/// Visit everything in `dir` that is not a directory, and return the names
/// of its directories. What fails is recorded in `failed`, unless something
/// before it was.
fn list(
    dir: &OwnedFd,
    visit: &mut impl FnMut(BorrowedFd<'_>, &CStr, bool) -> io::Result<()>,
    failed: &mut Option<io::Error>,
) -> Vec<CString> {
    let mut dirs = Vec::new();
    let mut fail = |e: io::Error| {
        failed.get_or_insert(e);
    };
    let flags = OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC;
    let mut listed = match Dir::openat(dir, c".", flags, Mode::empty()) {
        Ok(listed) => listed,
        Err(e) => {
            fail(e.into());
            return dirs;
        }
    };
    for entry in listed.iter() {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) => {
                fail(e.into());
                break;
            }
        };
        let name = entry.file_name();
        if name == c"." || name == c".." {
            continue;
        }
        // Not every filesystem says what an entry is.
        let directory = match entry.file_type() {
            Some(kind) => Ok(kind == Type::Directory),
            None => lstat_at(dir.as_fd(), name).map(|stat| is_dir(&stat)),
        };
        match directory {
            Ok(true) => dirs.push(name.to_owned()),
            Ok(false) => {
                if let Err(e) = visit(dir.as_fd(), name, false) {
                    fail(e);
                }
            }
            Err(e) => fail(e),
        }
    }
    dirs
}

/// How a directory is held: only as a place to start from, which takes no
/// permission on it, and never through a symlink.
const DIRECTORY: OFlag = OFlag::O_PATH
    .union(OFlag::O_DIRECTORY)
    .union(OFlag::O_NOFOLLOW)
    .union(OFlag::O_CLOEXEC);

/// Open the directory `name` in `at`, no symlink, with its owner's bits
/// given back ([`OWNER`]): overlayfs leaves its `work/work` mode 000, and a
/// worker any mode.
fn enter(at: BorrowedFd<'_>, name: &CStr) -> io::Result<OwnedFd> {
    let dir = openat(at, name, DIRECTORY, Mode::empty())?;
    reclaim(&dir)?;
    Ok(dir)
}

/// [`reclaim_dir`] of the entry `name` in `at` and, if it is a directory,
/// of every directory under it, each reached by descriptor and never
/// through a symlink (a symlink or a file there is left as it is). Errors
/// as [`remove`]'s: one directory that fails does not keep the walk from
/// the others.
pub fn reclaim_all(at: BorrowedFd<'_>, name: &std::ffi::OsStr) -> io::Result<()> {
    walk((at, name), false, |_, _, _| Ok(()))
}

/// [`reclaim_dir`] of the directory `dir` is open as, whatever its name is
/// now (`O_PATH` included: a directory of mode 000 opens no other way).
pub fn reclaim(dir: &OwnedFd) -> io::Result<()> {
    let mode = fstat(dir)?.st_mode & 0o7777;
    if mode & OWNER != OWNER {
        // By the descriptor, so it is this very directory whatever its name
        // is now; `fchmod` takes no `O_PATH` one.
        std::fs::set_permissions(
            format!("/proc/self/fd/{}", dir.as_raw_fd()),
            std::fs::Permissions::from_mode(mode | OWNER),
        )?;
    }
    Ok(())
}

fn lstat_at(at: BorrowedFd<'_>, name: &CStr) -> io::Result<FileStat> {
    Ok(fstatat(at, name, AtFlags::AT_SYMLINK_NOFOLLOW)?)
}

const fn is_dir(stat: &FileStat) -> bool {
    stat.st_mode & SFlag::S_IFMT.bits() == SFlag::S_IFDIR.bits()
}

/// Which file `stat` is of.
const fn id(stat: &FileStat) -> (u64, u64) {
    (stat.st_dev, stat.st_ino)
}

fn c_name(path: &Path) -> io::Result<CString> {
    Ok(CString::new(path.as_os_str().as_bytes())?)
}
