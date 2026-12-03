//! Files a worker could have made: half of what "the daemon trusts nothing
//! a worker leaves" means (the other half is its git, which runs in a
//! worker's repository only jailed: `crate::clones::JobRepo`), as the
//! worker sandbox (`crate::sandbox`) is what the worker process can reach
//! itself. Everything the daemon reads or writes
//! in a chain's workspace `jobs/<origin>/` -- the tree's reports
//! (`PR-DESCRIPTION.md`, `PR-REPLY.md`, `BLOCKED.md`, ...), the
//! reviewer's outputs beside it, the daemon's own markers there.
//!
//! The worker can write the whole workspace, so any of these may be a
//! symlink, or sit below a directory that is one: to the operator's
//! `~/.ssh/id_ed25519`, which the worker cannot read but the daemon can,
//! and would then post on a public PR, or write over. So every such path
//! is opened here, beneath a directory the daemon trusts (`within`: the
//! workspace root, whose parent no worker can write), with `openat2`'s
//! `RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS`: no component below `within`
//! may be a symlink, the file itself included, and nothing may lead out
//! of it. What is read must be a regular file (not a FIFO that would
//! block, nor a device) of at most [`MAX_BYTES`]. A path that breaks any
//! of this is an error, as a file that is not there is.

use std::fs::{File, Metadata};
use std::io::{self, Read as _, Write as _};
use std::os::fd::OwnedFd;
use std::path::Path;

use rustix::fs::{Mode, OFlags, ResolveFlags};

/// The most the daemon reads of a worker's file: far more than any report
/// or review output, far less than would hurt to hold in memory.
pub const MAX_BYTES: u64 = 16 << 20;

/// `path`, which must lie beneath `within`, opened with `flags` without
/// following any symlink below `within` (module docs).
fn open(within: &Path, path: &Path, flags: OFlags, mode: Mode) -> io::Result<OwnedFd> {
    let rel = path.strip_prefix(within).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not beneath {}", path.display(), within.display()),
        )
    })?;
    let base = rustix::fs::open(
        within,
        OFlags::DIRECTORY | OFlags::PATH | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let fd = rustix::fs::openat2(
        &base,
        rel,
        flags | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        mode,
        ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_MAGICLINKS,
    )?;
    Ok(fd)
}

/// The file's metadata, an error unless it is a regular file.
fn regular(file: &File, path: &Path) -> io::Result<Metadata> {
    let meta = file.metadata()?;
    if meta.is_file() {
        Ok(meta)
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{} is not a regular file", path.display()),
        ))
    }
}

/// The bytes of the worker's file `path` beneath `within` (module docs).
pub fn read(within: &Path, path: &Path) -> io::Result<Vec<u8>> {
    let file = File::from(open(
        within,
        path,
        OFlags::RDONLY | OFlags::NONBLOCK,
        Mode::empty(),
    )?);
    let meta = regular(&file, path)?;
    if meta.len() > MAX_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "{} is {} bytes, more than the {MAX_BYTES} read of a worker's file",
                path.display(),
                meta.len()
            ),
        ));
    }
    let mut bytes = Vec::new();
    file.take(MAX_BYTES).read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// [`read`], as UTF-8 text; an error when it is not.
pub fn read_string(within: &Path, path: &Path) -> io::Result<String> {
    String::from_utf8(read(within, path)?).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{} is not UTF-8", path.display()),
        )
    })
}

/// [`read`] of a file directly in a directory the daemon trusts (a
/// workspace root, `<work_root>/out`): only the file itself may not be a
/// symlink.
pub fn read_beside(path: &Path) -> io::Result<Vec<u8>> {
    read(path.parent().unwrap_or_else(|| Path::new("/")), path)
}

/// The metadata of the worker's file `path` beneath `within` if it is a
/// regular file reached without a symlink, else `None`.
pub fn metadata(within: &Path, path: &Path) -> Option<Metadata> {
    let file = File::from(open(within, path, OFlags::PATH, Mode::empty()).ok()?);
    regular(&file, path).ok()
}

/// Whether `path` beneath `within` is a regular file reached without a
/// symlink ([`metadata`]).
pub fn is_file(within: &Path, path: &Path) -> bool {
    metadata(within, path).is_some()
}

/// Write `bytes` to `path` beneath `within`, made if missing and
/// truncated if there, without following a symlink to anywhere else
/// (module docs); a path that is not a regular file is an error, left as
/// it is.
pub fn write(within: &Path, path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut file = File::from(open(
        within,
        path,
        OFlags::WRONLY | OFlags::CREATE | OFlags::NONBLOCK,
        Mode::from_raw_mode(0o644),
    )?);
    regular(&file, path)?;
    file.set_len(0)?;
    file.write_all(bytes)
}

/// Remove the worker's file `path` beneath `within`: unlinked through
/// its directory, opened beneath `within` without following a symlink
/// (module docs), so a tree or a directory in it that a worker left a
/// symlink deletes nothing elsewhere; the file itself, a symlink
/// included, is unlinked as itself. Not there is success; a directory is
/// an error, left as it is.
pub fn remove(within: &Path, path: &Path) -> io::Result<()> {
    let (dir, name) = parent_beneath(within, path)?;
    match rustix::fs::unlinkat(&dir, name, rustix::fs::AtFlags::empty()) {
        Err(rustix::io::Errno::NOENT) => Ok(()),
        other => other.map_err(|e| in_path(path, e)),
    }
}

/// [`remove`], and a directory at `path` too, with all in it, walked
/// without following a symlink (`crate::sandbox::remove_tree`, which
/// gives each directory to its owner first): whatever a worker put
/// there goes.
pub fn remove_all(within: &Path, path: &Path) -> io::Result<()> {
    let (dir, name) = parent_beneath(within, path)?;
    match rustix::fs::unlinkat(&dir, name, rustix::fs::AtFlags::empty()) {
        Err(rustix::io::Errno::NOENT) => Ok(()),
        Err(rustix::io::Errno::ISDIR) => crate::sandbox::remove_tree(&dir, name)
            .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", path.display()))),
        other => other.map_err(|e| in_path(path, e)),
    }
}

/// The directory `path` lies in, opened beneath `within` without
/// following a symlink (`within` itself as given), and `path`'s name in
/// it.
fn parent_beneath<'a>(within: &Path, path: &'a Path) -> io::Result<(OwnedFd, &'a std::ffi::OsStr)> {
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} names no file", path.display()),
        ));
    };
    let dir = if parent == within {
        rustix::fs::open(
            within,
            OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )?
    } else {
        open(
            within,
            parent,
            OFlags::PATH | OFlags::DIRECTORY,
            Mode::empty(),
        )?
    };
    Ok((dir, name))
}

/// `e`, saying which path it is about.
fn in_path(path: &Path, e: rustix::io::Errno) -> io::Error {
    let e = io::Error::from(e);
    io::Error::new(e.kind(), format!("{}: {e}", path.display()))
}

/// [`remove`] of a file directly in a directory the daemon trusts (a
/// workspace root): only the file itself may be a symlink, which goes as
/// itself.
pub fn remove_beside(path: &Path) -> io::Result<()> {
    remove(path.parent().unwrap_or_else(|| Path::new("/")), path)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("worker-files-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("root/tree")).unwrap();
        std::fs::write(dir.join("secret"), "operator's secret\n").unwrap();
        dir
    }

    /// A regular file is read; a symlink to one outside, a file below a
    /// symlinked directory, a FIFO, and a file over the cap are not, and
    /// neither is a path outside `within`.
    #[test]
    fn only_a_regular_file_reached_without_symlinks_is_read() {
        let dir = scratch("read");
        let root = dir.join("root");
        let tree = root.join("tree");
        std::fs::write(tree.join("ok.md"), "fine\n").unwrap();
        std::os::unix::fs::symlink(dir.join("secret"), tree.join("link.md")).unwrap();
        std::fs::create_dir(dir.join("outside")).unwrap();
        std::fs::write(dir.join("outside/PR-DESCRIPTION.md"), "operator's secret\n").unwrap();
        std::os::unix::fs::symlink(dir.join("outside"), tree.join("dir")).unwrap();
        rustix::fs::mkfifoat(
            rustix::fs::CWD,
            tree.join("fifo"),
            Mode::from_raw_mode(0o600),
        )
        .unwrap();
        let big = File::create(tree.join("big")).unwrap();
        big.set_len(MAX_BYTES + 1).unwrap();

        assert_eq!(read(&root, &tree.join("ok.md")).unwrap(), b"fine\n");
        for refused in ["link.md", "dir/PR-DESCRIPTION.md", "fifo", "big", "missing"] {
            assert!(read(&root, &tree.join(refused)).is_err(), "{refused}");
            if refused != "big" {
                assert!(!is_file(&root, &tree.join(refused)), "{refused}");
            }
        }
        assert!(read(&tree, &root.join("tree/../../secret")).is_err());
        assert!(read(&root, &dir.join("secret")).is_err(), "outside within");
    }

    /// A removal unlinks a file, a symlink as itself, and nothing through
    /// a symlinked directory: the file there survives.
    #[test]
    fn a_removal_never_follows_a_symlinked_directory() {
        let dir = scratch("remove");
        let root = dir.join("root");
        let tree = root.join("tree");
        std::fs::write(tree.join("BLOCKED.md"), "x").unwrap();
        std::os::unix::fs::symlink(dir.join("secret"), tree.join("link.md")).unwrap();
        std::fs::create_dir(dir.join("elsewhere")).unwrap();
        std::fs::write(dir.join("elsewhere/BLOCKED.md"), "theirs").unwrap();
        std::os::unix::fs::symlink(dir.join("elsewhere"), root.join("linked")).unwrap();

        remove(&root, &tree.join("BLOCKED.md")).unwrap();
        remove(&root, &tree.join("link.md")).unwrap();
        remove(&root, &tree.join("missing")).unwrap();

        assert!(!tree.join("BLOCKED.md").exists());
        assert!(dir.join("secret").is_file(), "a symlink goes as itself");
        assert!(remove(&root, &root.join("linked/BLOCKED.md")).is_err());
        assert!(dir.join("elsewhere/BLOCKED.md").is_file());
    }

    /// A write goes to a regular file or makes one, and never through a
    /// symlink: the file it names stays as it was.
    #[test]
    fn a_write_never_follows_a_symlink() {
        let dir = scratch("write");
        let root = dir.join("root");
        std::os::unix::fs::symlink(dir.join("secret"), root.join("engage-pushed")).unwrap();

        assert!(write(&root, &root.join("engage-pushed"), b"x").is_err());
        assert_eq!(
            std::fs::read_to_string(dir.join("secret")).unwrap(),
            "operator's secret\n"
        );
        write(&root, &root.join("marker"), b"one two").unwrap();
        write(&root, &root.join("marker"), b"three").unwrap();
        assert_eq!(std::fs::read(root.join("marker")).unwrap(), b"three");
    }
}
