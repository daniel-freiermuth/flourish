//! Landlock scoping for the worker sandbox (`crate::sandbox`): a domain
//! that handles no filesystem or network access, only the two scopes, so
//! a process in it can neither connect to an abstract unix socket made
//! outside it (an X server's `@/tmp/.X11-unix/X0`, an abstract D-Bus bus:
//! workers share the host's network namespace, where those live) nor
//! signal a process outside it (the operator's other processes of the
//! same uid; the sandbox's own PID namespace already leaves none to name,
//! this closes what a pid does not reach, `F_SETOWN` signals and the
//! like). Processes outside still signal into it, so the daemon's SIGTERM
//! and a cgroup's kill reach a worker.
//!
//! Raw syscalls through `libc`, as no crate wraps them in what a child may
//! run between fork and exec: the ruleset is made in the parent
//! ([`scoped_ruleset`]), and the child only sets no-new-privileges and
//! restricts itself ([`restrict_self`]), two system calls.

use std::io;
use std::os::fd::{AsRawFd as _, BorrowedFd, FromRawFd as _, OwnedFd};

/// The ABI that brought the scopes (Linux 6.12).
pub const SCOPES_ABI: i64 = 6;

/// `LANDLOCK_SCOPE_ABSTRACT_UNIX_SOCKET` (`0b01`) and
/// `LANDLOCK_SCOPE_SIGNAL` (`0b10`).
const SCOPES: u64 = 0b11;

/// `LANDLOCK_CREATE_RULESET_VERSION`: `landlock_create_ruleset` returns
/// the kernel's ABI version instead of a ruleset.
const CREATE_RULESET_VERSION: u32 = 1;

/// `struct landlock_ruleset_attr` as of ABI 6.
#[repr(C)]
struct RulesetAttr {
    handled_access_fs: u64,
    handled_access_net: u64,
    scoped: u64,
}

/// The test suite's stand-in for the kernel's answer ([`abi`]), so the
/// startup refusal is tested on a kernel that has the scopes.
#[cfg(feature = "test-support")]
pub const TEST_ABI_ENV: &str = "HUNTER_TEST_LANDLOCK_ABI";

/// The kernel's Landlock ABI version: an error where Landlock is not
/// built in (`ENOSYS`) or not enabled (`EOPNOTSUPP`: not in `lsm=`).
pub fn abi() -> io::Result<i64> {
    #[cfg(feature = "test-support")]
    if let Some(fake) = std::env::var_os(TEST_ABI_ENV) {
        return fake
            .to_str()
            .and_then(|v| v.parse().ok())
            .ok_or_else(|| io::Error::from_raw_os_error(libc::EOPNOTSUPP));
    }
    // SAFETY: the version query reads no attribute (null, size 0).
    #[allow(unsafe_code)]
    let version = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            std::ptr::null::<RulesetAttr>(),
            0usize,
            CREATE_RULESET_VERSION,
        )
    };
    Ok(nix::errno::Errno::result(version)?)
}

/// A ruleset with the two scopes and nothing else, for [`restrict_self`]
/// in a child. Its descriptor is close-on-exec, as the kernel makes it.
pub fn scoped_ruleset() -> io::Result<OwnedFd> {
    let attr = RulesetAttr {
        handled_access_fs: 0,
        handled_access_net: 0,
        scoped: SCOPES,
    };
    // SAFETY: `attr` is a live `landlock_ruleset_attr` of the size given.
    #[allow(unsafe_code)]
    let fd = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            &raw const attr,
            size_of::<RulesetAttr>(),
            0u32,
        )
    };
    let fd = nix::errno::Errno::result(fd)?;
    let fd = i32::try_from(fd).map_err(io::Error::other)?;
    // SAFETY: the kernel just returned this descriptor, owned by no one.
    #[allow(unsafe_code)]
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Put the calling process in `ruleset`'s domain, after setting
/// no-new-privileges, which an unprivileged `landlock_restrict_self`
/// requires. Async-signal-safe: `prctl(2)` and `landlock_restrict_self(2)`
/// only, for a child between fork and exec.
pub fn restrict_self(ruleset: BorrowedFd<'_>) -> io::Result<()> {
    nix::sys::prctl::set_no_new_privs()?;
    // SAFETY: a ruleset descriptor and no flags.
    #[allow(unsafe_code)]
    let done =
        unsafe { libc::syscall(libc::SYS_landlock_restrict_self, ruleset.as_raw_fd(), 0u32) };
    nix::errno::Errno::result(done)?;
    Ok(())
}
