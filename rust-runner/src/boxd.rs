//! Lazy persistent PID-1 per-box exec helper (`gator-boxd`).
//!
//! Each `FastSandboxBox` spawns `/usr/local/bin/gator-boxd` lazily on its first
//! student execution. `gator-boxd` enters the box's mount, network, IPC, and PID
//! namespaces, joins the box's cgroup v2, drops privileges to `60000 + id`, sets
//! `PR_SET_NO_NEW_PRIVS`, and installs the `seccomp-bpf` filter **once**.
//!
//! Subsequent runs send `argv`, `env`, limits, and stdio pipe FDs over an
//! `AF_UNIX` `SOCK_SEQPACKET` channel. `gator-boxd` clones PID 2 (which inherits
//! the already-JIT-compiled BPF filter with 0 us of kernel verifier/JIT overhead),
//! applies per-submission `RLIMIT`s, `execve()`s the student binary, sweeps any
//! surviving orphans via `kill(-1, SIGKILL)`, and returns exact status + `rusage`.

use crate::sandbox::{
    clone_newpid_locked, close_fd, create_pipe, set_nonblocking, FastSandboxBox, SandboxLimits,
    SandboxResult,
};
use crate::seccomp::CompiledSeccompFilter;
use std::ffi::CString;
use std::os::unix::io::RawFd;
use std::path::Path;
use std::ptr;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const BOXD_BIN: &str = "/usr/local/bin/gator-boxd";
const FIRST_UID: u32 = 60000;
const SYS_CLOSE_RANGE: libc::c_long = 436;
const MAX_BOXD_PAYLOAD: usize = 65536;
const MAX_BOXD_ARGS: usize = 256;
const MAX_BOXD_ENVS: usize = 256;

static BOXD_AVAILABLE: OnceLock<bool> = OnceLock::new();

pub fn is_boxd_available() -> bool {
    *BOXD_AVAILABLE.get_or_init(|| Path::new(BOXD_BIN).is_file())
}

#[repr(C, packed)]
#[derive(Clone, Copy)]
struct BoxdReqHeader {
    cpu_soft_secs: u32,
    cpu_hard_secs: u32,
    max_procs: u32,
    has_stdin: u8,
    merge_stderr: u8,
    argc: u16,
    envc: u16,
    reserved: u16,
    memory_limit_kb: u64,
    stack_limit_kb: u64,
    max_file_size_kb: u64,
    max_open_files: u64,
}

#[repr(C, packed)]
#[derive(Clone, Copy, Default)]
struct BoxdReply {
    kind: u8,
    code_or_sig: u8,
    reserved: u16,
    reserved2: u32,
    cpu_us: u64,
    max_rss_kb: u64,
}

#[derive(Debug)]
struct BoxdWorker {
    sock_fd: RawFd,
    pid: libc::pid_t,
}

impl Drop for BoxdWorker {
    fn drop(&mut self) {
        unsafe {
            libc::close(self.sock_fd);
            libc::kill(self.pid, libc::SIGKILL);
            let mut st: libc::c_int = 0;
            while libc::waitpid(self.pid, &mut st, 0) < 0 {
                if *libc::__errno_location() != libc::EINTR {
                    break;
                }
            }
        }
    }
}

#[derive(Debug, Default)]
pub struct BoxdSlot {
    worker: Mutex<Option<BoxdWorker>>,
}

impl BoxdSlot {
    pub fn new() -> Self {
        Self {
            worker: Mutex::new(None),
        }
    }
}

fn spawn_boxd(sb: &FastSandboxBox) -> Result<BoxdWorker, String> {
    let mut sv = [0i32; 2];
    if unsafe {
        libc::socketpair(
            libc::AF_UNIX,
            libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC,
            0,
            sv.as_mut_ptr(),
        )
    } != 0
    {
        return Err(format!(
            "boxd socketpair: {}",
            std::io::Error::last_os_error()
        ));
    }
    let parent_fd = sv[0];
    let child_fd = sv[1];

    let c_box = CString::new("/box").unwrap();
    let c_bin = CString::new(BOXD_BIN).unwrap();
    let c_devnull = CString::new("/dev/null").unwrap();
    let argv_ptrs = [c_bin.as_ptr(), ptr::null()];
    let env_ptrs = [ptr::null()];
    let uid = FIRST_UID + sb.id;
    let cg_procs_fd = sb.cgroup.as_ref().map(|c| c.procs_fd).unwrap_or(-1);
    let seccomp_filter = if CompiledSeccompFilter::is_supported() {
        Some(CompiledSeccompFilter::cached(false))
    } else {
        None
    };

    let pid = unsafe { clone_newpid_locked() };
    if pid < 0 {
        close_fd(parent_fd);
        close_fd(child_fd);
        return Err(format!("boxd clone: {}", std::io::Error::last_os_error()));
    }

    if pid == 0 {
        unsafe {
            if cg_procs_fd >= 0 {
                let zero = b"0\n";
                let _ = libc::write(cg_procs_fd, zero.as_ptr() as *const libc::c_void, zero.len());
            }

            let lift = |fd: RawFd| -> RawFd {
                if fd < 16 {
                    let d = libc::fcntl(fd, libc::F_DUPFD, 16);
                    if d < 0 {
                        libc::_exit(213);
                    }
                    d
                } else {
                    fd
                }
            };
            let m = lift(sb.mntns_fd);
            let n = lift(sb.netns_fd);
            let p = lift(sb.ipcns_fd);
            let s = lift(child_fd);

            if libc::dup2(s, 3) < 0
                || libc::dup2(m, 4) < 0
                || libc::dup2(n, 5) < 0
                || libc::dup2(p, 6) < 0
            {
                libc::_exit(213);
            }
            // Clear FD_CLOEXEC on FD 3 so gator-boxd inherits the control socket.
            libc::fcntl(3, libc::F_SETFD, 0);

            if libc::syscall(SYS_CLOSE_RANGE, 7u32, u32::MAX, 0u32) != 0 {
                for fd in 7..4096 {
                    libc::close(fd);
                }
            }

            if libc::setns(4, libc::CLONE_NEWNS) != 0 {
                libc::_exit(210);
            }
            libc::close(4);
            if libc::setns(5, libc::CLONE_NEWNET) != 0 {
                libc::_exit(211);
            }
            libc::close(5);
            if libc::setns(6, libc::CLONE_NEWIPC) != 0 {
                libc::_exit(212);
            }
            libc::close(6);

            if libc::chdir(c_box.as_ptr()) != 0 {
                libc::_exit(213);
            }

            let dn = libc::open(c_devnull.as_ptr(), libc::O_RDWR);
            if dn < 0 {
                libc::_exit(213);
            }
            libc::dup2(dn, 0);
            libc::dup2(dn, 1);
            libc::dup2(dn, 2);
            if dn > 2 {
                libc::close(dn);
            }

            if libc::syscall(libc::SYS_setgroups, 0usize, ptr::null::<libc::gid_t>()) != 0 {
                libc::_exit(213);
            }
            if libc::syscall(libc::SYS_setresgid, uid, uid, uid) != 0
                || libc::syscall(libc::SYS_setresuid, uid, uid, uid) != 0
            {
                libc::_exit(213);
            }
            if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
                libc::_exit(213);
            }
            if let Some(filter) = seccomp_filter {
                if filter.install() != 0 {
                    libc::_exit(213);
                }
            }

            libc::execve(c_bin.as_ptr(), argv_ptrs.as_ptr(), env_ptrs.as_ptr());
            libc::_exit(127);
        }
    }

    close_fd(child_fd);

    let mut pfd = libc::pollfd {
        fd: parent_fd,
        events: libc::POLLIN,
        revents: 0,
    };
    let pr = unsafe { libc::poll(&mut pfd, 1, 2000) };
    let mut ready = [0u8; 1];
    let ok = pr > 0
        && unsafe { libc::read(parent_fd, ready.as_mut_ptr() as *mut libc::c_void, 1) } == 1
        && ready[0] == 1;

    if !ok {
        unsafe {
            libc::close(parent_fd);
            libc::kill(pid, libc::SIGKILL);
            let mut st: libc::c_int = 0;
            libc::waitpid(pid, &mut st, 0);
        }
        return Err("gator-boxd failed readiness handshake".to_string());
    }

    Ok(BoxdWorker {
        sock_fd: parent_fd,
        pid,
    })
}

fn send_boxd_request(sock_fd: RawFd, payload: &[u8], fds: &[RawFd]) -> Result<(), String> {
    let mut iov = libc::iovec {
        iov_base: payload.as_ptr() as *mut libc::c_void,
        iov_len: payload.len(),
    };
    let cmsg_len = unsafe { libc::CMSG_SPACE((std::mem::size_of::<RawFd>() * fds.len()) as u32) };
    let mut cbuf = vec![0u8; cmsg_len as usize];

    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = cbuf.as_mut_ptr() as *mut libc::c_void;
    msg.msg_controllen = cbuf.len() as _;

    unsafe {
        let cm = libc::CMSG_FIRSTHDR(&msg);
        if cm.is_null() {
            return Err("CMSG_FIRSTHDR returned null".to_string());
        }
        (*cm).cmsg_level = libc::SOL_SOCKET;
        (*cm).cmsg_type = libc::SCM_RIGHTS;
        (*cm).cmsg_len = libc::CMSG_LEN((std::mem::size_of::<RawFd>() * fds.len()) as u32) as _;
        ptr::copy_nonoverlapping(
            fds.as_ptr() as *const u8,
            libc::CMSG_DATA(cm),
            std::mem::size_of_val(fds),
        );
    }

    let n = unsafe { libc::sendmsg(sock_fd, &msg, libc::MSG_NOSIGNAL) };
    if n < 0 || (n as usize) != payload.len() {
        return Err(format!(
            "boxd sendmsg failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(())
}

/// Try running a student command via the box's lazy persistent `gator-boxd` PID-1
/// helper (zero per-run seccomp JIT, zero per-run setns/CLONE_NEWPID/uid-drop).
/// Returns `None` if this request should use the direct `clone_newpid_locked` path.
pub fn try_run_via_boxd(
    sb: &FastSandboxBox,
    argv: &[String],
    env: &[String],
    stdin_bytes: &[u8],
    limits: &SandboxLimits,
    max_output_bytes: usize,
) -> Option<Result<SandboxResult, String>> {
    if !limits.apply_seccomp || limits.enable_network || !is_boxd_available() {
        return None;
    }
    if argv.is_empty() || argv.len() > MAX_BOXD_ARGS || env.len() > MAX_BOXD_ENVS {
        return None;
    }

    // Build contiguous request packet: [BoxdReqHeader][argv NUL strings][env NUL strings].
    let strings_len: usize = argv.iter().map(|s| s.len() + 1).sum::<usize>()
        + env.iter().map(|s| s.len() + 1).sum::<usize>();
    if strings_len > MAX_BOXD_PAYLOAD {
        return None;
    }
    for s in argv.iter().chain(env.iter()) {
        if s.as_bytes().contains(&0) {
            return Some(Err("NUL byte in argv/env".to_string()));
        }
    }

    let cpu_soft = (limits.cpu_time_limit.ceil().max(1.0) as u32).max(1);
    let cpu_hard = ((limits.cpu_time_limit + limits.cpu_extra_time)
        .ceil()
        .max(cpu_soft as f64 + 1.0)) as u32;
    let hdr = BoxdReqHeader {
        cpu_soft_secs: cpu_soft,
        cpu_hard_secs: cpu_hard,
        max_procs: limits.max_procs,
        has_stdin: if stdin_bytes.is_empty() { 0 } else { 1 },
        merge_stderr: if limits.redirect_stderr_to_stdout { 1 } else { 0 },
        argc: argv.len() as u16,
        envc: env.len() as u16,
        reserved: 0,
        memory_limit_kb: limits.memory_limit_kb,
        stack_limit_kb: limits.stack_limit_kb,
        max_file_size_kb: limits.max_file_size_kb,
        max_open_files: limits.max_open_files,
    };

    let mut packet = Vec::with_capacity(std::mem::size_of::<BoxdReqHeader>() + strings_len);
    let hdr_bytes = unsafe {
        std::slice::from_raw_parts(
            (&hdr as *const BoxdReqHeader) as *const u8,
            std::mem::size_of::<BoxdReqHeader>(),
        )
    };
    packet.extend_from_slice(hdr_bytes);
    for s in argv {
        packet.extend_from_slice(s.as_bytes());
        packet.push(0);
    }
    for s in env {
        packet.extend_from_slice(s.as_bytes());
        packet.push(0);
    }

    if let Some(cg) = &sb.cgroup {
        cg.configure_if_changed(limits.memory_limit_kb, limits.max_procs);
    }

    let mut guard = sb.boxd.worker.lock().unwrap_or_else(|e| e.into_inner());
    if guard.is_none() {
        match spawn_boxd(sb) {
            Ok(w) => *guard = Some(w),
            Err(_) => return None, // fallback cleanly to direct clone path
        }
    }

    let (in_rd, in_wr) = if stdin_bytes.is_empty() {
        (-1, -1)
    } else {
        match create_pipe() {
            Ok(p) => p,
            Err(e) => return Some(Err(e)),
        }
    };
    let (out_rd, out_wr) = match create_pipe() {
        Ok(p) => p,
        Err(e) => {
            close_fd(in_rd);
            close_fd(in_wr);
            return Some(Err(e));
        }
    };
    let (err_rd, err_wr) = if limits.redirect_stderr_to_stdout {
        (-1, -1)
    } else {
        match create_pipe() {
            Ok(p) => p,
            Err(e) => {
                close_fd(in_rd);
                close_fd(in_wr);
                close_fd(out_rd);
                close_fd(out_wr);
                return Some(Err(e));
            }
        }
    };

    let mut fds_to_send = [0i32; 3];
    let mut n_fds = 0usize;
    if in_rd >= 0 {
        fds_to_send[n_fds] = in_rd;
        n_fds += 1;
    }
    fds_to_send[n_fds] = out_wr;
    n_fds += 1;
    if err_wr >= 0 {
        fds_to_send[n_fds] = err_wr;
        n_fds += 1;
    }

    let wall_start = Instant::now();
    let sock_fd = guard.as_ref().unwrap().sock_fd;
    if send_boxd_request(sock_fd, &packet, &fds_to_send[..n_fds]).is_err() {
        // Stale helper (e.g. previously killed): respawn once and retry.
        *guard = None;
        match spawn_boxd(sb) {
            Ok(w) => {
                let sfd = w.sock_fd;
                *guard = Some(w);
                if send_boxd_request(sfd, &packet, &fds_to_send[..n_fds]).is_err() {
                    *guard = None;
                    close_fd(in_rd);
                    close_fd(in_wr);
                    close_fd(out_rd);
                    close_fd(out_wr);
                    close_fd(err_rd);
                    close_fd(err_wr);
                    return None;
                }
            }
            Err(_) => {
                close_fd(in_rd);
                close_fd(in_wr);
                close_fd(out_rd);
                close_fd(out_wr);
                close_fd(err_rd);
                close_fd(err_wr);
                return None;
            }
        }
    }

    // Close child-side pipe ends immediately so parent observes EOF on PID 2 exit.
    close_fd(in_rd);
    close_fd(out_wr);
    close_fd(err_wr);

    let sock_fd = guard.as_ref().unwrap().sock_fd;
    Some(collect_boxd_run(
        &mut guard,
        sock_fd,
        in_wr,
        out_rd,
        err_rd,
        stdin_bytes,
        limits,
        max_output_bytes,
        wall_start,
        sb.cgroup.as_ref(),
    ))
}

#[allow(clippy::too_many_arguments)]
fn collect_boxd_run(
    worker_slot: &mut Option<BoxdWorker>,
    sock_fd: RawFd,
    mut in_wr: RawFd,
    mut out_rd: RawFd,
    mut err_rd: RawFd,
    stdin_bytes: &[u8],
    limits: &SandboxLimits,
    max_output_bytes: usize,
    wall_start: Instant,
    cgroup: Option<&crate::cgroup::BoxCgroup>,
) -> Result<SandboxResult, String> {
    if in_wr >= 0 {
        set_nonblocking(in_wr);
    }
    set_nonblocking(out_rd);
    if err_rd >= 0 {
        set_nonblocking(err_rd);
    }

    let deadline = wall_start + Duration::from_secs_f64(limits.wall_time_limit.max(0.2));
    let mut in_off = 0usize;
    let mut out_buf = Vec::with_capacity(256);
    let mut err_buf = Vec::new();
    let mut tmp = [0u8; 8192];

    let mut reply: Option<BoxdReply> = None;
    let mut sock_dead = false;
    let mut timed_out = false;

    while in_wr >= 0 || out_rd >= 0 || err_rd >= 0 || (reply.is_none() && !sock_dead) {
        let now = Instant::now();
        if now >= deadline {
            timed_out = true;
            if let Some(cg) = cgroup {
                cg.kill_all();
            }
            *worker_slot = None; // SIGKILL + reap boxd_pid
            break;
        }
        let rem_ms = (deadline - now).as_millis().min(50) as libc::c_int;

        let mut pfds = [libc::pollfd {
            fd: -1,
            events: 0,
            revents: 0,
        }; 4];
        let mut nfds = 0usize;
        let mut idx_in = usize::MAX;
        let mut idx_out = usize::MAX;
        let mut idx_err = usize::MAX;
        let mut idx_sock = usize::MAX;

        if in_wr >= 0 {
            idx_in = nfds;
            pfds[nfds] = libc::pollfd {
                fd: in_wr,
                events: libc::POLLOUT,
                revents: 0,
            };
            nfds += 1;
        }
        if out_rd >= 0 {
            idx_out = nfds;
            pfds[nfds] = libc::pollfd {
                fd: out_rd,
                events: libc::POLLIN,
                revents: 0,
            };
            nfds += 1;
        }
        if err_rd >= 0 {
            idx_err = nfds;
            pfds[nfds] = libc::pollfd {
                fd: err_rd,
                events: libc::POLLIN,
                revents: 0,
            };
            nfds += 1;
        }
        if reply.is_none() && !sock_dead {
            idx_sock = nfds;
            pfds[nfds] = libc::pollfd {
                fd: sock_fd,
                events: libc::POLLIN,
                revents: 0,
            };
            nfds += 1;
        }

        let pr = unsafe { libc::poll(pfds.as_mut_ptr(), nfds as libc::nfds_t, rem_ms) };
        if pr < 0 {
            if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            break;
        }
        if pr == 0 {
            continue;
        }

        if idx_in != usize::MAX && pfds[idx_in].revents != 0 {
            if (pfds[idx_in].revents & (libc::POLLERR | libc::POLLHUP)) != 0 {
                close_fd(in_wr);
                in_wr = -1;
            } else {
                while in_off < stdin_bytes.len() {
                    let n = unsafe {
                        libc::write(
                            in_wr,
                            stdin_bytes[in_off..].as_ptr() as *const libc::c_void,
                            stdin_bytes.len() - in_off,
                        )
                    };
                    if n > 0 {
                        in_off += n as usize;
                    } else if n < 0 {
                        let e = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
                        if e == libc::EAGAIN || e == libc::EWOULDBLOCK {
                            break;
                        }
                        close_fd(in_wr);
                        in_wr = -1;
                        break;
                    } else {
                        break;
                    }
                }
                if in_wr >= 0 && in_off >= stdin_bytes.len() {
                    close_fd(in_wr);
                    in_wr = -1;
                }
            }
        }

        if idx_out != usize::MAX && pfds[idx_out].revents != 0 {
            loop {
                let n = unsafe {
                    libc::read(out_rd, tmp.as_mut_ptr() as *mut libc::c_void, tmp.len())
                };
                if n > 0 {
                    let take = (n as usize).min(max_output_bytes.saturating_sub(out_buf.len()));
                    if take > 0 {
                        out_buf.extend_from_slice(&tmp[..take]);
                    }
                } else if n == 0 {
                    close_fd(out_rd);
                    out_rd = -1;
                    break;
                } else {
                    let e = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
                    if e == libc::EAGAIN || e == libc::EWOULDBLOCK {
                        break;
                    }
                    close_fd(out_rd);
                    out_rd = -1;
                    break;
                }
            }
        }

        if idx_err != usize::MAX && pfds[idx_err].revents != 0 {
            loop {
                let n = unsafe {
                    libc::read(err_rd, tmp.as_mut_ptr() as *mut libc::c_void, tmp.len())
                };
                if n > 0 {
                    let take = (n as usize).min(max_output_bytes.saturating_sub(err_buf.len()));
                    if take > 0 {
                        err_buf.extend_from_slice(&tmp[..take]);
                    }
                } else if n == 0 {
                    close_fd(err_rd);
                    err_rd = -1;
                    break;
                } else {
                    let e = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
                    if e == libc::EAGAIN || e == libc::EWOULDBLOCK {
                        break;
                    }
                    close_fd(err_rd);
                    err_rd = -1;
                    break;
                }
            }
        }

        if idx_sock != usize::MAX && pfds[idx_sock].revents != 0 {
            let mut rep = BoxdReply::default();
            let n = unsafe {
                libc::read(
                    sock_fd,
                    (&mut rep as *mut BoxdReply) as *mut libc::c_void,
                    std::mem::size_of::<BoxdReply>(),
                )
            };
            if n == std::mem::size_of::<BoxdReply>() as isize {
                reply = Some(rep);
            } else {
                sock_dead = true;
                *worker_slot = None;
                close_fd(in_wr);
                in_wr = -1;
            }
        }
    }

    close_fd(in_wr);
    close_fd(out_rd);
    close_fd(err_rd);

    let wall_secs = wall_start.elapsed().as_secs_f64();

    // Only touch cgroup sysfs on abnormal termination (timeout, boxd OOM death, or SIGKILL).
    let abnormal = timed_out
        || sock_dead
        || reply.is_none()
        || matches!(reply, Some(r) if r.kind == 1 && r.code_or_sig == 9);
    if abnormal {
        if let Some(cg) = cgroup {
            cg.kill_all();
            if cg.check_and_consume_oom() {
                *worker_slot = None;
                let mut max_rss_kb = reply.map(|r| r.max_rss_kb).unwrap_or(0);
                let peak = cg.read_peak_kb();
                if peak > max_rss_kb {
                    max_rss_kb = peak;
                }
                return Ok(SandboxResult {
                    stdout: out_buf,
                    stderr: err_buf,
                    exit_code: None,
                    exit_signal: Some(9),
                    cpu_secs: reply.map(|r| r.cpu_us as f64 / 1_000_000.0).unwrap_or(0.0),
                    wall_secs,
                    max_rss_kb,
                    status_code: "SG",
                    message: Some("Memory limit exceeded".to_string()),
                });
            }
        }
    }

    if timed_out {
        return Ok(SandboxResult {
            stdout: out_buf,
            stderr: err_buf,
            exit_code: None,
            exit_signal: Some(9),
            cpu_secs: 0.0,
            wall_secs,
            max_rss_kb: 0,
            status_code: "TO",
            message: Some("Time limit exceeded".to_string()),
        });
    }

    let Some(rep) = reply else {
        *worker_slot = None;
        return Ok(SandboxResult {
            stdout: out_buf,
            stderr: err_buf,
            exit_code: None,
            exit_signal: Some(9),
            cpu_secs: 0.0,
            wall_secs,
            max_rss_kb: 0,
            status_code: "XX",
            message: Some("sandbox helper exited unexpectedly".to_string()),
        });
    };

    let cpu_secs = rep.cpu_us as f64 / 1_000_000.0;
    let max_rss_kb = rep.max_rss_kb;

    if rep.kind == 2 {
        return Ok(SandboxResult {
            stdout: out_buf,
            stderr: err_buf,
            exit_code: Some(rep.code_or_sig as i32),
            exit_signal: None,
            cpu_secs,
            wall_secs,
            max_rss_kb,
            status_code: "XX",
            message: Some(format!("sandbox setup failed (code={})", rep.code_or_sig)),
        });
    }
    if rep.kind == 3 {
        let msg = match rep.code_or_sig {
            201 => "No such file or directory",
            202 => "Permission denied",
            203 => "Exec format error",
            _ => "Execution failed",
        };
        return Ok(SandboxResult {
            stdout: out_buf,
            stderr: err_buf,
            exit_code: Some(127),
            exit_signal: None,
            cpu_secs,
            wall_secs,
            max_rss_kb,
            status_code: "XX",
            message: Some(msg.to_string()),
        });
    }

    if rep.kind == 1 {
        let sig = rep.code_or_sig as i32;
        if sig == libc::SIGXCPU || (sig == libc::SIGKILL && cpu_secs >= limits.cpu_time_limit) {
            return Ok(SandboxResult {
                stdout: out_buf,
                stderr: err_buf,
                exit_code: None,
                exit_signal: Some(sig),
                cpu_secs,
                wall_secs,
                max_rss_kb,
                status_code: "TO",
                message: Some("Time limit exceeded".to_string()),
            });
        }
        return Ok(SandboxResult {
            stdout: out_buf,
            stderr: err_buf,
            exit_code: None,
            exit_signal: Some(sig),
            cpu_secs,
            wall_secs,
            max_rss_kb,
            status_code: "SG",
            message: Some(format!("Caught fatal signal {sig}")),
        });
    }

    let code = rep.code_or_sig as i32;
    if cpu_secs > limits.cpu_time_limit {
        return Ok(SandboxResult {
            stdout: out_buf,
            stderr: err_buf,
            exit_code: Some(code),
            exit_signal: None,
            cpu_secs,
            wall_secs,
            max_rss_kb,
            status_code: "TO",
            message: Some("Time limit exceeded".to_string()),
        });
    }

    if code == 0 {
        Ok(SandboxResult {
            stdout: out_buf,
            stderr: err_buf,
            exit_code: Some(0),
            exit_signal: None,
            cpu_secs,
            wall_secs,
            max_rss_kb,
            status_code: "OK",
            message: None,
        })
    } else {
        Ok(SandboxResult {
            stdout: out_buf,
            stderr: err_buf,
            exit_code: Some(code),
            exit_signal: None,
            cpu_secs,
            wall_secs,
            max_rss_kb,
            status_code: "RE",
            message: Some(format!("Exited with error status {code}")),
        })
    }
}
