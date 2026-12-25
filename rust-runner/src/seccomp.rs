//! Zero-dependency Linux seccomp-bpf syscall allowlist for sandboxed student
//! binaries (supports both `aarch64` and `x86_64`).
//!
//! Applied inside PID 2 immediately before `execve()`, after `PR_SET_NO_NEW_PRIVS`
//! is already enabled:
//! - Verifies `seccomp_data.arch` matches the native architecture (kills on mismatch
//!   to prevent 32-bit/compat syscall-number confusion).
//! - Returns `ENOSYS` for `clone3` so glibc 2.39 cleanly falls back to `clone`,
//!   where namespace-creation flags (`CLONE_NEW*`) are explicitly rejected with `EPERM`.
//! - Blocks all high-risk kernel attack-surface syscalls (`io_uring_*`, `bpf`,
//!   `userfaultfd`, `ptrace`, `mount`/`umount`/`pivot_root`/`unshare`/`setns`,
//!   `perf_event_open`, `keyctl`, `*_module`, `kexec_*`, `open_by_handle_at`,
//!   `memfd_secret`, etc.) via strict allowlist (default `EPERM`).
//! - Blocks `socket`/`socketpair` when `enable_network == false`.

use std::mem::offset_of;
use std::sync::OnceLock;

const BPF_LD: u16 = 0x00;
const BPF_JMP: u16 = 0x05;
const BPF_RET: u16 = 0x06;
const BPF_W: u16 = 0x00;
const BPF_ABS: u16 = 0x20;
const BPF_JEQ: u16 = 0x10;
const BPF_JSET: u16 = 0x40;
const BPF_K: u16 = 0x00;

const SECCOMP_RET_KILL_PROCESS: u32 = 0x8000_0000;
const SECCOMP_RET_ERRNO: u32 = 0x0005_0000;
const SECCOMP_RET_ALLOW: u32 = 0x7fff_0000;

#[cfg(target_arch = "aarch64")]
const AUDIT_ARCH_CURRENT: u32 = 0xc000_00b7; // AUDIT_ARCH_AARCH64
#[cfg(target_arch = "x86_64")]
const AUDIT_ARCH_CURRENT: u32 = 0xc000_003e; // AUDIT_ARCH_X86_64

// Namespace creation flags disallowed in clone(2) arg0:
// CLONE_NEWNS | CLONE_NEWCGROUP | CLONE_NEWUTS | CLONE_NEWIPC | CLONE_NEWUSER | CLONE_NEWPID | CLONE_NEWNET | CLONE_NEWTIME
const FORBIDDEN_CLONE_FLAGS: u32 = 0x7e02_0080;

#[repr(C)]
#[derive(Clone, Copy)]
struct SockFilter {
    code: u16,
    jt: u8,
    jf: u8,
    k: u32,
}

#[repr(C)]
struct SockFprog {
    len: u16,
    filter: *const SockFilter,
}

#[repr(C)]
struct SeccompData {
    nr: i32,
    arch: u32,
    instruction_pointer: u64,
    args: [u64; 6],
}

#[inline]
const fn bpf_stmt(code: u16, k: u32) -> SockFilter {
    SockFilter {
        code,
        jt: 0,
        jf: 0,
        k,
    }
}

#[inline]
const fn bpf_jump(code: u16, k: u32, jt: u8, jf: u8) -> SockFilter {
    SockFilter { code, jt, jf, k }
}

const MAX_BPF_INSNS: usize = 256;

/// Pre-compiled seccomp-bpf program stored on the stack/heap BEFORE `clone()` so
/// applying it in the child performs zero heap allocations (100% async-signal-safe).
pub struct CompiledSeccompFilter {
    insns: [SockFilter; MAX_BPF_INSNS],
    len: u16,
}

static FILTER_NO_NET: OnceLock<CompiledSeccompFilter> = OnceLock::new();
static FILTER_WITH_NET: OnceLock<CompiledSeccompFilter> = OnceLock::new();
static SECCOMP_SUPPORTED: OnceLock<bool> = OnceLock::new();

impl CompiledSeccompFilter {
    /// Probe once at startup (via a 1-shot child process) whether the host kernel
    /// supports `SECCOMP_MODE_FILTER` with our compiled BPF bytecode. Returns `true`
    /// on native Linux `aarch64` and `x86_64`, and gracefully returns `false` under
    /// user-space emulators that reject `PR_SET_SECCOMP` (such as Apple Rosetta 2).
    pub fn is_supported() -> bool {
        *SECCOMP_SUPPORTED.get_or_init(|| {
            let filter = Self::cached(false);
            let pid = unsafe { libc::fork() };
            if pid < 0 {
                return false;
            }
            if pid == 0 {
                unsafe {
                    if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
                        libc::_exit(2);
                    }
                    if filter.install() != 0 {
                        libc::_exit(3);
                    }
                    let _ = libc::getpid();
                    libc::_exit(0);
                }
            }
            let mut st: libc::c_int = 0;
            while unsafe { libc::waitpid(pid, &mut st, 0) } < 0 {
                if std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
                    return false;
                }
            }
            let ok = libc::WIFEXITED(st) && libc::WEXITSTATUS(st) == 0;
            if ok {
                eprintln!("[seccomp] multi-arch strict seccomp-bpf syscall allowlist enabled");
            } else {
                eprintln!("[seccomp] kernel/emulator does not support SECCOMP_MODE_FILTER; using namespaces + cgroups + RLIMITs");
            }
            ok
        })
    }

    /// Return a cached pre-compiled BPF filter (zero allocations on the hot path).
    pub fn cached(enable_network: bool) -> &'static Self {
        if enable_network {
            FILTER_WITH_NET.get_or_init(|| Self::build(true))
        } else {
            FILTER_NO_NET.get_or_init(|| Self::build(false))
        }
    }

    pub fn build(enable_network: bool) -> Self {
        let mut insns = [bpf_stmt(0, 0); MAX_BPF_INSNS];
        let mut n = 0usize;
        let mut push = |f: SockFilter| {
            debug_assert!(n < MAX_BPF_INSNS);
            if n < MAX_BPF_INSNS {
                insns[n] = f;
                n += 1;
            }
        };

        let off_arch = offset_of!(SeccompData, arch) as u32;
        let off_nr = offset_of!(SeccompData, nr) as u32;
        let off_arg0_lo = offset_of!(SeccompData, args) as u32; // little-endian low 32 bits of arg0

        // 1. Validate architecture; kill process immediately on mismatch.
        push(bpf_stmt(BPF_LD | BPF_W | BPF_ABS, off_arch));
        push(bpf_jump(BPF_JMP | BPF_JEQ | BPF_K, AUDIT_ARCH_CURRENT, 1, 0));
        push(bpf_stmt(BPF_RET | BPF_K, SECCOMP_RET_KILL_PROCESS));

        // 2. Load syscall number.
        push(bpf_stmt(BPF_LD | BPF_W | BPF_ABS, off_nr));

        // 3. Return ENOSYS for clone3 (435 on both aarch64 & x86_64) so glibc falls back to clone(2).
        push(bpf_jump(BPF_JMP | BPF_JEQ | BPF_K, 435, 0, 1));
        push(bpf_stmt(BPF_RET | BPF_K, SECCOMP_RET_ERRNO | (libc::ENOSYS as u32)));

        // 4. Inspect clone(2): allow only if no CLONE_NEW* namespace bits are set in arg0.
        push(bpf_jump(BPF_JMP | BPF_JEQ | BPF_K, libc::SYS_clone as u32, 0, 4));
        push(bpf_stmt(BPF_LD | BPF_W | BPF_ABS, off_arg0_lo));
        push(bpf_jump(BPF_JMP | BPF_JSET | BPF_K, FORBIDDEN_CLONE_FLAGS, 0, 1));
        push(bpf_stmt(BPF_RET | BPF_K, SECCOMP_RET_ERRNO | (libc::EPERM as u32)));
        push(bpf_stmt(BPF_RET | BPF_K, SECCOMP_RET_ALLOW));

        // 5. Strict allowlist of safe POSIX/glibc/libstdc++/bash/perl syscalls.
        let allowed = allowed_syscalls(enable_network);
        assert!(
            allowed.len() < 240,
            "seccomp BPF allowlist exceeded capacity"
        );
        // Reserve 2 final instructions: [default EPERM, ALLOW].
        // Each allowed syscall jumps to the final ALLOW instruction.
        // We compute exact forward jump distance after knowing total allowed count.
        let total = allowed.len();
        for (idx, &nr) in allowed.iter().enumerate() {
            let remaining = total - 1 - idx;
            // Jump target is ALLOW, which is `remaining + 1` instructions after this JEQ
            // (skipping the rest of the JEQs and the default EPERM).
            let jt = (remaining + 1) as u8;
            push(bpf_jump(BPF_JMP | BPF_JEQ | BPF_K, nr as u32, jt, 0));
        }

        // Default deny with EPERM.
        push(bpf_stmt(BPF_RET | BPF_K, SECCOMP_RET_ERRNO | (libc::EPERM as u32)));
        // Shared ALLOW target.
        push(bpf_stmt(BPF_RET | BPF_K, SECCOMP_RET_ALLOW));

        Self {
            insns,
            len: n as u16,
        }
    }

    /// Install the pre-built BPF filter in the current process (async-signal-safe).
    pub unsafe fn install(&self) -> libc::c_int {
        let prog = SockFprog {
            len: self.len,
            filter: self.insns.as_ptr(),
        };
        libc::prctl(
            libc::PR_SET_SECCOMP,
            libc::SECCOMP_MODE_FILTER,
            &prog as *const SockFprog,
        )
    }
}

fn allowed_syscalls(enable_network: bool) -> Vec<libc::c_long> {
    let mut list: Vec<libc::c_long> = vec![
        // Core I/O & file descriptors
        libc::SYS_read,
        libc::SYS_write,
        libc::SYS_openat,
        libc::SYS_close,
        libc::SYS_close_range,
        libc::SYS_fstat,
        libc::SYS_newfstatat,
        libc::SYS_statx,
        libc::SYS_lseek,
        libc::SYS_pread64,
        libc::SYS_pwrite64,
        libc::SYS_readv,
        libc::SYS_writev,
        libc::SYS_ioctl,
        libc::SYS_fcntl,
        libc::SYS_flock,
        libc::SYS_fsync,
        libc::SYS_fdatasync,
        libc::SYS_fadvise64,
        libc::SYS_statfs,
        libc::SYS_fstatfs,
        libc::SYS_truncate,
        libc::SYS_ftruncate,
        libc::SYS_dup,
        libc::SYS_dup3,
        libc::SYS_pipe2,
        libc::SYS_faccessat,
        439, // SYS_faccessat2 (aarch64 & x86_64 unified)
        libc::SYS_getdents64,
        libc::SYS_getcwd,
        libc::SYS_chdir,
        libc::SYS_fchdir,
        libc::SYS_renameat,
        libc::SYS_renameat2,
        libc::SYS_mkdirat,
        libc::SYS_unlinkat,
        libc::SYS_symlinkat,
        libc::SYS_readlinkat,
        libc::SYS_fchmod,
        libc::SYS_fchmodat,
        452, // SYS_fchmodat2
        libc::SYS_umask,
        libc::SYS_utimensat,
        // Memory management
        libc::SYS_brk,
        libc::SYS_mmap,
        libc::SYS_mprotect,
        libc::SYS_munmap,
        libc::SYS_mremap,
        libc::SYS_madvise,
        libc::SYS_membarrier,
        // Process, thread & signal lifecycle
        libc::SYS_execve,
        libc::SYS_exit,
        libc::SYS_exit_group,
        libc::SYS_wait4,
        libc::SYS_waitid,
        libc::SYS_kill,
        libc::SYS_tkill,
        libc::SYS_tgkill,
        libc::SYS_rt_sigaction,
        libc::SYS_rt_sigprocmask,
        libc::SYS_rt_sigreturn,
        libc::SYS_rt_sigpending,
        libc::SYS_rt_sigtimedwait,
        libc::SYS_rt_sigsuspend,
        libc::SYS_sigaltstack,
        libc::SYS_futex,
        libc::SYS_set_tid_address,
        libc::SYS_set_robust_list,
        libc::SYS_get_robust_list,
        libc::SYS_rseq,
        libc::SYS_sched_yield,
        libc::SYS_sched_getaffinity,
        libc::SYS_getpid,
        libc::SYS_getppid,
        libc::SYS_gettid,
        libc::SYS_getuid,
        libc::SYS_geteuid,
        libc::SYS_getgid,
        libc::SYS_getegid,
        libc::SYS_getgroups,
        libc::SYS_getpgid,
        libc::SYS_setpgid,
        libc::SYS_getsid,
        libc::SYS_setsid,
        libc::SYS_getrlimit,
        libc::SYS_prlimit64,
        libc::SYS_getrusage,
        libc::SYS_times,
        libc::SYS_uname,
        libc::SYS_sysinfo,
        libc::SYS_prctl,
        // Time, randomness & polling
        libc::SYS_clock_gettime,
        libc::SYS_clock_getres,
        libc::SYS_clock_nanosleep,
        libc::SYS_nanosleep,
        libc::SYS_gettimeofday,
        libc::SYS_getrandom,
        libc::SYS_ppoll,
        libc::SYS_pselect6,
        libc::SYS_epoll_create1,
        libc::SYS_epoll_ctl,
        libc::SYS_epoll_pwait,
        libc::SYS_eventfd2,
    ];

    // x86_64 legacy syscalls used by glibc/bash/perl in addition to *at() variants.
    #[cfg(target_arch = "x86_64")]
    {
        list.extend_from_slice(&[
            libc::SYS_open,
            libc::SYS_stat,
            libc::SYS_lstat,
            libc::SYS_poll,
            libc::SYS_select,
            libc::SYS_pipe,
            libc::SYS_dup2,
            libc::SYS_fork,
            libc::SYS_vfork,
            libc::SYS_rename,
            libc::SYS_mkdir,
            libc::SYS_rmdir,
            libc::SYS_unlink,
            libc::SYS_symlink,
            libc::SYS_readlink,
            libc::SYS_chmod,
            libc::SYS_access,
            libc::SYS_getdents,
            libc::SYS_getpgrp,
            libc::SYS_alarm,
            libc::SYS_time,
            libc::SYS_arch_prctl,
            libc::SYS_epoll_wait,
            libc::SYS_epoll_create,
            libc::SYS_creat,
            libc::SYS_utimes,
        ]);
    }

    if enable_network {
        list.extend_from_slice(&[
            libc::SYS_socket,
            libc::SYS_socketpair,
            libc::SYS_connect,
            libc::SYS_sendto,
            libc::SYS_recvfrom,
            libc::SYS_sendmsg,
            libc::SYS_recvmsg,
            libc::SYS_shutdown,
            libc::SYS_bind,
            libc::SYS_listen,
            libc::SYS_accept,
            libc::SYS_accept4,
            libc::SYS_getsockname,
            libc::SYS_getpeername,
            libc::SYS_setsockopt,
            libc::SYS_getsockopt,
        ]);
    }

    list
}
