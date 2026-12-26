//! The worker sandbox's seccomp filter (`child::Command::confine`): the
//! kernel keyring's system calls, `keyctl`, `add_key` and `request_key`,
//! fail with `ENOSYS`, as in Flatpak; every other call is allowed.
//!
//! A fresh session keyring alone is not enough: the operator's user
//! keyring `_uid.<uid>` lets its owner link it (permission `0x1f3f0000`)
//! and is listed in `/proc/keys`, so a process of the same uid could link
//! it into its own session keyring and read every key in it. Programs
//! that need kernel keys (a Kerberos `KEYRING:` credential cache) do not
//! work in a worker.
//!
//! Every ABI a process may call the kernel in on this machine is known,
//! each with its own numbers for the three calls ([`ABIS`]): on x86-64
//! the native one, x32 (the same arch, numbers with `__X32_SYSCALL_BIT`
//! set) and i386 (`int 0x80`: 32-bit programs, `-m32` builds, Wine); on
//! aarch64 the native one and 32-bit ARM. A call in an arch none of them
//! is kills the process.
//!
//! Raw classic BPF through `libc`'s structs, a few dozen instructions,
//! rather than a crate: the program is built in the parent
//! ([`KeyringFilter::new`]) and the child only installs it
//! ([`KeyringFilter::install`]), one system call, between fork and exec.

use std::io;

/// `offsetof(struct seccomp_data, nr)`.
const NR: u32 = 0;
/// `offsetof(struct seccomp_data, arch)`.
const ARCH: u32 = 4;

const LD_W_ABS: u16 = 0x20; // BPF_LD | BPF_W | BPF_ABS
const JEQ_K: u16 = 0x15; // BPF_JMP | BPF_JEQ | BPF_K
const RET_K: u16 = 0x06; // BPF_RET | BPF_K

const RET_ALLOW: u32 = 0x7fff_0000;
const RET_ERRNO: u32 = 0x0005_0000;
const RET_KILL_PROCESS: u32 = 0x8000_0000;

/// Each arch a call may come in (`seccomp_data.arch`, `AUDIT_ARCH_*`),
/// with its numbers of `add_key`, `request_key` and `keyctl`, from the
/// kernel's syscall tables.
#[cfg(target_arch = "x86_64")]
const ABIS: &[(u32, &[u32])] = &[
    // AUDIT_ARCH_X86_64: syscall_64.tbl 248-250 (0xf8-0xfa), and the same
    // "common" entries in x32's numbering: with `__X32_SYSCALL_BIT`
    // (0x4000_0000) set.
    (
        0xc000_003e,
        &[248, 249, 250, 0x4000_00f8, 0x4000_00f9, 0x4000_00fa],
    ),
    // AUDIT_ARCH_I386: syscall_32.tbl 286-288.
    (0x4000_0003, &[286, 287, 288]),
];
#[cfg(target_arch = "aarch64")]
const ABIS: &[(u32, &[u32])] = &[
    // AUDIT_ARCH_AARCH64: unistd.h (asm-generic) 217-219.
    (0xc000_00b7, &[217, 218, 219]),
    // AUDIT_ARCH_ARM: arm's syscall.tbl 309-311.
    (0x4000_0028, &[309, 310, 311]),
];

/// The filter, built ([`Self::new`]) before a fork, for a child to
/// install ([`Self::install`]).
pub struct KeyringFilter(Vec<libc::sock_filter>);

const fn stmt(code: u16, k: u32) -> libc::sock_filter {
    libc::sock_filter {
        code,
        jt: 0,
        jf: 0,
        k,
    }
}

const fn jump(code: u16, k: u32, jt: u8, jf: u8) -> libc::sock_filter {
    libc::sock_filter { code, jt, jf, k }
}

impl KeyringFilter {
    /// The program, laid out as: load the arch; one test per arch in
    /// [`ABIS`], to its block; kill (no arch matched); then per arch a
    /// block: load the number, one test per keyring call to errno,
    /// allow; last, errno. A jump counts the instructions it skips.
    #[allow(
        clippy::cast_possible_truncation,
        reason = "the program is a few dozen instructions: every offset fits"
    )]
    pub fn new() -> Self {
        let block = |calls: &[u32]| 1 + calls.len() + 1;
        let errno = 1 + ABIS.len() + 1 + ABIS.iter().map(|(_, c)| block(c)).sum::<usize>();
        let mut prog = vec![stmt(LD_W_ABS, ARCH)];
        let mut start = 1 + ABIS.len() + 1;
        for (i, (arch, calls)) in ABIS.iter().enumerate() {
            let at = 1 + i;
            prog.push(jump(JEQ_K, *arch, (start - at - 1) as u8, 0));
            start += block(calls);
        }
        prog.push(stmt(RET_K, RET_KILL_PROCESS));
        for (_, calls) in ABIS {
            prog.push(stmt(LD_W_ABS, NR));
            for nr in *calls {
                let at = prog.len();
                prog.push(jump(JEQ_K, *nr, (errno - at - 1) as u8, 0));
            }
            prog.push(stmt(RET_K, RET_ALLOW));
        }
        debug_assert_eq!(prog.len(), errno);
        prog.push(stmt(RET_K, RET_ERRNO | libc::ENOSYS.unsigned_abs()));
        Self(prog)
    }

    /// Install the filter on the calling process, which must have
    /// no-new-privileges set (`crate::landlock::restrict_self` sets it).
    /// Async-signal-safe: prctl(2) only, on a program made before the
    /// fork.
    pub fn install(&self) -> io::Result<()> {
        let prog = libc::sock_fprog {
            #[allow(clippy::cast_possible_truncation, reason = "a dozen instructions")]
            len: self.0.len() as u16,
            filter: self.0.as_ptr().cast_mut(),
        };
        // SAFETY: `prog` points at the filter, alive for the call.
        #[allow(unsafe_code)]
        let done = unsafe {
            libc::prctl(
                libc::PR_SET_SECCOMP,
                libc::SECCOMP_MODE_FILTER,
                &raw const prog,
            )
        };
        nix::errno::Errno::result(done)?;
        Ok(())
    }
}

impl Default for KeyringFilter {
    fn default() -> Self {
        Self::new()
    }
}
