//! Removing and measuring what a worker left (`hunter::trees`): deeper than
//! a path can name, closed, linking out.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::io::Write as _;
use std::os::fd::OwnedFd;
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::path::Path;

use hunter::trees;
use nix::fcntl::{AT_FDCWD, OFlag, openat};
use nix::sys::stat::{Mode, mkdirat};
use nix::unistd::symlinkat;
use support::TempDir;

/// Set in the child [`a_tree_deeper_than_a_path_can_name_goes_on_a_small_stack`]
/// runs itself in: how many files it may have open.
const LIMIT_ENV: &str = "HUNTER_TEST_NOFILE";

/// Directories `d` nested in `dir`, `levels` deep; the innermost.
fn nest(dir: &Path, levels: usize) -> OwnedFd {
    let flags = OFlag::O_DIRECTORY | OFlag::O_CLOEXEC;
    let mut at = openat(AT_FDCWD, dir, flags, Mode::empty()).unwrap();
    for _ in 0..levels {
        mkdirat(&at, c"d", Mode::S_IRWXU).unwrap();
        at = openat(&at, c"d", flags, Mode::empty()).unwrap();
    }
    at
}

fn close(dir: &Path) {
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o000)).unwrap();
}

/// 20,000 nested directories, as `mkdir d; cd d` leaves them, with a link
/// out at the bottom: measured and removed on a thread with the stack of a
/// tokio blocking one, with the usual limit on open files and with 1024
/// (in a child each: a limit is the whole process's, and a stack overflow
/// its end), and what the link leads to is left alone.
#[test]
fn a_tree_deeper_than_a_path_can_name_goes_on_a_small_stack() {
    let Ok(limit) = std::env::var(LIMIT_ENV) else {
        for limit in ["$(ulimit -Hn)", "1024"] {
            let ran = std::process::Command::new("sh")
                .arg("-c")
                .arg(format!(
                    "ulimit -Sn {limit} && export {LIMIT_ENV}=$(ulimit -Sn) && exec \"$0\" \"$@\""
                ))
                .arg(std::env::current_exe().unwrap())
                .args(["--exact", "--nocapture"])
                .arg("a_tree_deeper_than_a_path_can_name_goes_on_a_small_stack")
                .output()
                .unwrap();
            assert!(
                ran.status.success(),
                "{limit} open files: {}: {}{}",
                ran.status,
                String::from_utf8_lossy(&ran.stdout),
                String::from_utf8_lossy(&ran.stderr)
            );
        }
        return;
    };
    let dir = TempDir::new(&format!("trees-deep-{limit}"));
    let outside = dir.subdir("outside");
    std::fs::write(outside.join("theirs"), "kept\n").unwrap();
    let tree = dir.subdir("tree");
    let innermost = nest(&tree, 20_000);
    symlinkat(&outside, &innermost, c"out").unwrap();
    let flags = OFlag::O_CREAT | OFlag::O_WRONLY | OFlag::O_CLOEXEC;
    let blob = openat(&innermost, c"blob", flags, Mode::S_IRUSR).unwrap();
    std::fs::File::from(blob)
        .write_all(&vec![1; 256 << 10])
        .unwrap();

    let walked = tree.clone();
    let (taken, removed) = std::thread::Builder::new()
        .stack_size(2 << 20)
        .spawn(move || {
            (
                trees::allocated_bytes(std::iter::once(walked.clone())),
                trees::remove(&walked),
            )
        })
        .unwrap()
        .join()
        .unwrap();

    removed.unwrap();
    assert!(taken >= 256 << 10, "down to the innermost: {taken} bytes");
    assert!(!tree.exists());
    assert_eq!(
        std::fs::read_to_string(outside.join("theirs")).unwrap(),
        "kept\n"
    );
}

/// Whatever a directory's mode, what is in it is measured and goes with it,
/// one closed inside another included; a link, to a directory or to
/// nothing, goes as itself, and is no more than itself in the measure.
#[test]
fn closed_directories_and_links_go_and_what_the_links_lead_to_stays() {
    let dir = TempDir::new("trees-closed");
    let outside = dir.subdir("outside");
    std::fs::write(outside.join("theirs"), vec![1_u8; 1 << 20]).unwrap();
    let tree = dir.subdir("tree");
    let inner = dir.subdir("tree/closed/inner");
    std::fs::write(inner.join("blob"), vec![1_u8; 256 << 10]).unwrap();
    symlink(&outside, inner.join("out")).unwrap();
    symlink("/nonexistent", tree.join("dangling")).unwrap();
    close(&inner);
    close(&dir.join("tree/closed"));

    let taken = trees::allocated_bytes(std::iter::once(tree.clone()));
    assert!((256 << 10..512 << 10).contains(&taken), "{taken} bytes");
    trees::remove(&tree).unwrap();
    assert!(!tree.exists());

    let link = dir.join("link");
    symlink(&outside, &link).unwrap();
    trees::remove(&link).unwrap();
    assert!(!link.is_symlink());
    assert!(outside.join("theirs").exists());
}

/// Directories nested so deep that a removal moves them up into the root
/// first, branching and closed at every level, go all the same, whatever
/// else has the name they would get there.
#[test]
fn deep_branches_go_past_what_is_in_the_way_of_moving_them() {
    let dir = TempDir::new("trees-branches");
    let tree = dir.subdir("tree");
    std::fs::write(tree.join("hoisted-1"), "theirs\n").unwrap();
    std::fs::create_dir_all(tree.join("hoisted-2/full")).unwrap();
    let mut at = tree.clone();
    let mut levels = Vec::new();
    for _ in 0..200 {
        for branch in ["a", "b"] {
            std::fs::create_dir_all(at.join(branch).join("leaf")).unwrap();
        }
        at = at.join("a");
        levels.push(at.clone());
    }
    let closed = std::fs::Permissions::from_mode(0o555);
    for level in levels.iter().rev() {
        std::fs::set_permissions(level.with_file_name("b"), closed.clone()).unwrap();
        std::fs::set_permissions(level, closed.clone()).unwrap();
    }

    trees::remove(&tree).unwrap();

    assert!(!tree.exists());
}

/// What cannot be looked at (a path under a file) or removed (here the
/// kernel's own files, which nothing removes) is an error, not taken for
/// gone; what is gone already is success.
#[test]
fn what_cannot_be_removed_is_an_error() {
    let dir = TempDir::new("trees-errors");
    std::fs::write(dir.join("file"), "").unwrap();

    let under_a_file = trees::remove(&dir.join("file/layer")).unwrap_err();
    assert_eq!(under_a_file.kind(), std::io::ErrorKind::NotADirectory);
    let unremovable = trees::remove(Path::new("/proc/self/fdinfo")).unwrap_err();
    assert_eq!(unremovable.kind(), std::io::ErrorKind::PermissionDenied);
    trees::remove(&dir.join("gone")).unwrap();
}

/// A directory gets its owner's bits back, and keeps the others; nothing is
/// done through a link in its place.
#[test]
fn a_closed_directory_is_reclaimed_but_not_through_a_link() {
    let dir = TempDir::new("trees-reclaim");
    let mode = |of: &Path| std::fs::metadata(of).unwrap().permissions().mode() & 0o7777;
    let closed = dir.subdir("closed");
    std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o055)).unwrap();
    symlink(&closed, dir.join("link")).unwrap();

    trees::reclaim_dir(&dir.join("link")).unwrap_err();
    assert_eq!(mode(&closed), 0o055);
    trees::reclaim_dir(&closed).unwrap();
    assert_eq!(mode(&closed), 0o755);
}
