use crate::sandbox::{DirectCppToolchain, FastSandboxBox, SandboxLimits, SandboxResult};
use std::collections::HashMap;
use std::ffi::CString;
use std::os::unix::io::RawFd;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const GCC_PLUGIN_PATH: &str = "/usr/local/lib/gator_gcc_zygote.so";
const HARNESS_PATH: &str = "/usr/local/pch/c++/zygote_harness.cpp";
const FIRST_UID: u32 = 60000;

#[repr(C, packed)]
#[derive(Clone, Copy)]
struct ZygoteRequest {
    uid: u32,
    use_gator_stl: u8,
    reserved1: u8,
    reserved2: u16,
    cpu_soft_secs: u32,
    cpu_hard_secs: u32,
    wall_ms: u32,
    max_procs: u32,
    memory_limit_kb: u64,
    stack_limit_kb: u64,
    max_file_size_kb: u64,
    max_open_files: u64,
}

#[repr(C, packed)]
#[derive(Clone, Copy, Default)]
struct ZygoteReply {
    status_kind: u8,
    code_or_sig: u8,
    reserved: u16,
    reserved2: u32,
    cpu_us: u64,
    max_rss_kb: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct GccZygoteKey {
    pub std_id: u8, // 0 = gnu++17, 1 = c++17, 2 = c++20
    pub pch_id: u8, // 1 = ios, 2 = gator_c, 3 = stl_basic, 4 = stl_gator, 5 = gator_full, 6 = stl_full
}

struct GccZygoteWorker {
    sock_fd: RawFd,
    send_lock: Mutex<()>,
    child_pid: libc::pid_t,
}

impl Drop for GccZygoteWorker {
    fn drop(&mut self) {
        unsafe {
            libc::close(self.sock_fd);
            libc::kill(self.child_pid, libc::SIGKILL);
            let mut st: libc::c_int = 0;
            libc::waitpid(self.child_pid, &mut st, 0);
        }
    }
}

struct PooledWorker {
    worker: Arc<GccZygoteWorker>,
    last_used: Instant,
}

pub struct GccZygotePool {
    tc: Arc<DirectCppToolchain>,
    pch_base_dir: PathBuf,
    max_workers: usize,
    workers: Mutex<HashMap<GccZygoteKey, PooledWorker>>,
}

impl GccZygotePool {
    pub fn new(
        tc: Arc<DirectCppToolchain>,
        pch_base_dir: PathBuf,
        max_workers: usize,
        idle_secs: u64,
    ) -> Option<Arc<Self>> {
        if !Path::new(GCC_PLUGIN_PATH).is_file() || !Path::new(HARNESS_PATH).is_file() {
            return None;
        }
        let max_workers = max_workers.clamp(1, 8);
        let pool = Arc::new(Self {
            tc,
            pch_base_dir,
            max_workers,
            workers: Mutex::new(HashMap::new()),
        });

        // Start the grid puzzles' C++17 compiler before advertising readiness.
        // It shares the normal worker budget and idle eviction policy.
        pool.get_or_spawn(GccZygoteKey { std_id: 1, pch_id: crate::cache::GRID_PCH_ID })
            .expect("failed to start C++17 grid worker, rebuild the judge image");

        if idle_secs > 0 {
            let weak = Arc::downgrade(&pool);
            std::thread::spawn(move || loop {
                std::thread::sleep(Duration::from_secs(30));
                let Some(p) = weak.upgrade() else { break };
                p.evict_idle(Duration::from_secs(idle_secs));
            });
        }

        eprintln!(
            "[gcc-zygote] persistent GCC 13 cc1plus fork-zygote pool ready (LRU max_workers={max_workers} idle_ttl={}s)",
            idle_secs
        );
        Some(pool)
    }

    fn evict_idle(&self, ttl: Duration) {
        let now = Instant::now();
        let mut stale: Vec<Arc<GccZygoteWorker>> = Vec::new();
        {
            let mut map = self.workers.lock().unwrap_or_else(|e| e.into_inner());
            map.retain(|_, entry| {
                if now.duration_since(entry.last_used) >= ttl {
                    stale.push(Arc::clone(&entry.worker));
                    false
                } else {
                    true
                }
            });
        }
        // Drop evicted Arcs outside lock; active compiles finish cleanly before Drop runs.
        drop(stale);
    }

    fn pch_include_path(&self, key: GccZygoteKey) -> Option<PathBuf> {
        let std_dir = match key.std_id {
            0 => "gnu17",
            1 => "cpp17",
            2 => "cpp20",
            _ => return None,
        };
        let fname = match key.pch_id {
            1 => "gator_ios.hpp",
            2 => "gator_c.hpp",
            3 => "stl_basic.hpp",
            4 => "stl_gator.hpp",
            5 => "gator_full.hpp",
            6 => "stl_full.hpp",
            crate::cache::GRID_PCH_ID => "grid.hpp",
            _ => return None,
        };
        let hdr = self.pch_base_dir.join(std_dir).join(fname);
        let gch = self.pch_base_dir.join(std_dir).join(format!("{fname}.gch"));
        if hdr.is_file() && gch.is_file() {
            Some(hdr)
        } else {
            None
        }
    }

    fn get_or_spawn(&self, key: GccZygoteKey) -> Option<Arc<GccZygoteWorker>> {
        {
            let mut map = self.workers.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = map.get_mut(&key) {
                entry.last_used = Instant::now();
                return Some(Arc::clone(&entry.worker));
            }
        }
        let pch_hdr = self.pch_include_path(key)?;
        let spawned = spawn_gcc_worker(&self.tc, key.std_id, &pch_hdr)?;
        let mut evicted: Vec<Arc<GccZygoteWorker>> = Vec::new();
        let chosen = {
            let mut map = self.workers.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = map.get_mut(&key) {
                existing.last_used = Instant::now();
                evicted.push(spawned);
                Arc::clone(&existing.worker)
            } else {
                while map.len() >= self.max_workers {
                    if let Some((&oldest_k, _)) = map.iter().min_by_key(|(_, v)| v.last_used) {
                        if let Some(old) = map.remove(&oldest_k) {
                            evicted.push(old.worker);
                        }
                    } else {
                        break;
                    }
                }
                map.insert(
                    key,
                    PooledWorker {
                        worker: Arc::clone(&spawned),
                        last_used: Instant::now(),
                    },
                );
                spawned
            }
        };
        drop(evicted);
        Some(chosen)
    }

    pub fn compile_cpp(
        &self,
        sb: &FastSandboxBox,
        key: GccZygoteKey,
        use_gator_stl: bool,
        limits: &SandboxLimits,
        max_output_bytes: usize,
    ) -> Result<SandboxResult, String> {
        let Some(worker) = self.get_or_spawn(key) else {
            return Err("gcc zygote worker unavailable".to_string());
        };
        match worker.compile_cpp(sb, use_gator_stl, limits, max_output_bytes) {
            Ok(res) => Ok(res),
            Err(e) => {
                // Evict dead worker so next call respawns cleanly.
                let mut map = self.workers.lock().unwrap_or_else(|e| e.into_inner());
                map.remove(&key);
                Err(e)
            }
        }
    }
}

fn spawn_gcc_worker(
    tc: &DirectCppToolchain,
    std_id: u8,
    pch_hdr: &Path,
) -> Option<Arc<GccZygoteWorker>> {
    let std_flag = match std_id {
        0 => "-std=gnu++17",
        1 => "-std=c++17",
        2 => "-std=c++20",
        _ => return None,
    };

    let mut fds = [0i32; 2];
    if unsafe {
        libc::socketpair(
            libc::AF_UNIX,
            libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC,
            0,
            fds.as_mut_ptr(),
        )
    } != 0
    {
        return None;
    }
    let parent_fd = fds[0];
    let child_fd = fds[1];

    let args: Vec<CString> = vec![
        tc.cc1plus.clone(),
        CString::new("-quiet").ok()?,
        CString::new("-I").ok()?,
        CString::new(".").ok()?,
        CString::new("-imultiarch").ok()?,
        tc.multiarch.clone(),
        CString::new("-D_GNU_SOURCE").ok()?,
        CString::new("-include").ok()?,
        CString::new(pch_hdr.to_string_lossy().as_ref()).ok()?,
        CString::new(format!("-iplugindir={}", plugin_dir_hint())).ok()?,
        CString::new(format!("-fplugin={GCC_PLUGIN_PATH}")).ok()?,
        CString::new(HARNESS_PATH).ok()?,
        CString::new("-quiet").ok()?,
        CString::new("-O0").ok()?,
        CString::new(std_flag).ok()?,
        CString::new("-g0").ok()?,
        CString::new("-fno-ident").ok()?,
        CString::new("-fno-stack-protector").ok()?,
        CString::new("-fno-stack-clash-protection").ok()?,
        CString::new("-fno-pie").ok()?,
        CString::new("-ftrack-macro-expansion=0").ok()?,
        CString::new("-fno-canonical-system-headers").ok()?,
        CString::new("-o").ok()?,
        CString::new("/dev/null").ok()?,
    ];
    let mut ptrs: Vec<*const libc::c_char> = args.iter().map(|s| s.as_ptr()).collect();
    ptrs.push(ptr::null());

    let pid = unsafe { libc::fork() };
    if pid < 0 {
        unsafe {
            libc::close(parent_fd);
            libc::close(child_fd);
        }
        return None;
    }
    if pid == 0 {
        unsafe {
            libc::close(parent_fd);
            if libc::dup2(child_fd, 3) < 0 {
                libc::_exit(127);
            }
            if child_fd != 3 {
                libc::close(child_fd);
            }
            libc::fcntl(3, libc::F_SETFD, 0);
            libc::execv(args[0].as_ptr(), ptrs.as_ptr());
            libc::_exit(127);
        }
    }
    unsafe { libc::close(child_fd) };

    let mut pfd = libc::pollfd {
        fd: parent_fd,
        events: libc::POLLIN,
        revents: 0,
    };
    let pr = unsafe { libc::poll(&mut pfd, 1, 10000) };
    let mut ready = [0u8; 1];
    let ok = pr > 0
        && unsafe { libc::read(parent_fd, ready.as_mut_ptr() as *mut libc::c_void, 1) } == 1
        && ready[0] == 1;
    if !ok {
        unsafe {
            libc::kill(pid, libc::SIGKILL);
            let mut st: libc::c_int = 0;
            libc::waitpid(pid, &mut st, 0);
            libc::close(parent_fd);
        }
        return None;
    }

    Some(Arc::new(GccZygoteWorker {
        sock_fd: parent_fd,
        send_lock: Mutex::new(()),
        child_pid: pid,
    }))
}

fn plugin_dir_hint() -> String {
    std::process::Command::new("/usr/bin/g++")
        .arg("-print-file-name=plugin")
        .output()
        .ok()
        .and_then(|o| {
            if o.status.success() {
                Some(String::from_utf8_lossy(&o.stdout).trim().to_string())
            } else {
                None
            }
        })
        .unwrap_or_else(|| "/usr/lib/gcc".to_string())
}

impl GccZygoteWorker {
    fn compile_cpp(
        &self,
        sb: &FastSandboxBox,
        use_gator_stl: bool,
        limits: &SandboxLimits,
        max_output_bytes: usize,
    ) -> Result<SandboxResult, String> {
        let mut out_fds = [0i32; 2];
        let mut rep_fds = [0i32; 2];
        if unsafe { libc::pipe2(out_fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
            return Err("gcc-zygote out pipe failed".to_string());
        }
        if unsafe { libc::pipe2(rep_fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
            unsafe {
                libc::close(out_fds[0]);
                libc::close(out_fds[1]);
            }
            return Err("gcc-zygote reply pipe failed".to_string());
        }
        let (out_rd, out_wr) = (out_fds[0], out_fds[1]);
        let (rep_rd, rep_wr) = (rep_fds[0], rep_fds[1]);

        let cpu_soft = limits.cpu_time_limit.ceil().max(1.0) as u32;
        let cpu_hard =
            (limits.cpu_time_limit + limits.cpu_extra_time).ceil().max(cpu_soft as f64) as u32 + 1;
        let wall_ms = (limits.wall_time_limit.max(0.2) * 1000.0) as u32;

        let req = ZygoteRequest {
            uid: FIRST_UID + sb.id,
            use_gator_stl: if use_gator_stl { 1 } else { 0 },
            reserved1: 0,
            reserved2: 0,
            cpu_soft_secs: cpu_soft,
            cpu_hard_secs: cpu_hard,
            wall_ms,
            max_procs: limits.max_procs,
            memory_limit_kb: limits.memory_limit_kb,
            stack_limit_kb: limits.stack_limit_kb,
            max_file_size_kb: limits.max_file_size_kb,
            max_open_files: limits.max_open_files,
        };

        let send_fds: [RawFd; 5] = [sb.mntns_fd, sb.netns_fd, sb.ipcns_fd, out_wr, rep_wr];
        let wall_start = Instant::now();

        let send_res = {
            let _lock = self.send_lock.lock().unwrap_or_else(|e| e.into_inner());
            send_request_with_fds(self.sock_fd, &req, &send_fds)
        };

        unsafe {
            libc::close(out_wr);
            libc::close(rep_wr);
        }

        if let Err(e) = send_res {
            unsafe {
                libc::close(out_rd);
                libc::close(rep_rd);
            }
            return Err(e);
        }

        set_nonblocking(out_rd);
        set_nonblocking(rep_rd);

        let mut out_buf = Vec::new();
        let mut rep_bytes = [0u8; std::mem::size_of::<ZygoteReply>()];
        let mut rep_len = 0usize;
        let mut out_open = true;
        let mut rep_open = true;
        let mut tmp = [0u8; 8192];
        let hard_deadline =
            wall_start + Duration::from_secs_f64(limits.wall_time_limit.max(0.2) + 2.0);

        while out_open || rep_open {
            let now = Instant::now();
            if now >= hard_deadline {
                break;
            }
            let rem_ms = (hard_deadline - now).as_millis().min(50) as libc::c_int;
            let mut pfds = [libc::pollfd {
                fd: -1,
                events: 0,
                revents: 0,
            }; 2];
            let mut nfds = 0usize;
            let mut idx_out = usize::MAX;
            let mut idx_rep = usize::MAX;
            if out_open {
                idx_out = nfds;
                pfds[nfds] = libc::pollfd {
                    fd: out_rd,
                    events: libc::POLLIN,
                    revents: 0,
                };
                nfds += 1;
            }
            if rep_open {
                idx_rep = nfds;
                pfds[nfds] = libc::pollfd {
                    fd: rep_rd,
                    events: libc::POLLIN,
                    revents: 0,
                };
                nfds += 1;
            }
            let pr = unsafe { libc::poll(pfds.as_mut_ptr(), nfds as libc::nfds_t, rem_ms) };
            if pr < 0 {
                if unsafe { *libc::__errno_location() } == libc::EINTR {
                    continue;
                }
                break;
            }
            if pr == 0 {
                continue;
            }

            if idx_out != usize::MAX && pfds[idx_out].revents != 0 {
                loop {
                    let n = unsafe {
                        libc::read(out_rd, tmp.as_mut_ptr() as *mut libc::c_void, tmp.len())
                    };
                    if n > 0 {
                        let n = n as usize;
                        if out_buf.len() < max_output_bytes {
                            let take = n.min(max_output_bytes - out_buf.len());
                            out_buf.extend_from_slice(&tmp[..take]);
                        }
                    } else if n == 0 {
                        out_open = false;
                        break;
                    } else {
                        let err = unsafe { *libc::__errno_location() };
                        if err == libc::EAGAIN || err == libc::EWOULDBLOCK {
                            break;
                        }
                        out_open = false;
                        break;
                    }
                }
            }

            if idx_rep != usize::MAX && pfds[idx_rep].revents != 0 {
                loop {
                    if rep_len >= rep_bytes.len() {
                        rep_open = false;
                        break;
                    }
                    let n = unsafe {
                        libc::read(
                            rep_rd,
                            rep_bytes[rep_len..].as_mut_ptr() as *mut libc::c_void,
                            rep_bytes.len() - rep_len,
                        )
                    };
                    if n > 0 {
                        rep_len += n as usize;
                        if rep_len >= rep_bytes.len() {
                            rep_open = false;
                            break;
                        }
                    } else if n == 0 {
                        rep_open = false;
                        break;
                    } else {
                        let err = unsafe { *libc::__errno_location() };
                        if err == libc::EAGAIN || err == libc::EWOULDBLOCK {
                            break;
                        }
                        rep_open = false;
                        break;
                    }
                }
            }
        }

        unsafe {
            libc::close(out_rd);
            libc::close(rep_rd);
        }

        let out_buf = clean_zygote_diagnostics(out_buf);
        let wall_secs = wall_start.elapsed().as_secs_f64();
        if rep_len != rep_bytes.len() {
            return Ok(SandboxResult {
                stdout: out_buf,
                stderr: Vec::new(),
                exit_code: None,
                exit_signal: Some(9),
                cpu_secs: limits.cpu_time_limit,
                wall_secs,
                max_rss_kb: 0,
                status_code: "TO",
                message: Some("Compilation time limit exceeded".to_string()),
            });
        }

        let rep: ZygoteReply =
            unsafe { ptr::read_unaligned(rep_bytes.as_ptr() as *const ZygoteReply) };
        let cpu_secs = (rep.cpu_us as f64) / 1_000_000.0;
        let max_rss_kb = rep.max_rss_kb;
        let val = rep.code_or_sig as i32;

        match rep.status_kind {
            0 => Ok(SandboxResult {
                stdout: out_buf,
                stderr: Vec::new(),
                exit_code: Some(val),
                exit_signal: None,
                cpu_secs,
                wall_secs,
                max_rss_kb,
                status_code: if val == 0 { "OK" } else { "RE" },
                message: if val == 0 {
                    None
                } else {
                    Some(format!("Exited with status {val}"))
                },
            }),
            1 => {
                let (status_code, msg) = if val == libc::SIGXCPU {
                    ("TO", Some("Compilation time limit exceeded".to_string()))
                } else {
                    ("SG", Some(format!("Caught fatal signal {val}")))
                };
                Ok(SandboxResult {
                    stdout: out_buf,
                    stderr: Vec::new(),
                    exit_code: None,
                    exit_signal: Some(val),
                    cpu_secs,
                    wall_secs,
                    max_rss_kb,
                    status_code,
                    message: msg,
                })
            }
            2 => Ok(SandboxResult {
                stdout: out_buf,
                stderr: Vec::new(),
                exit_code: None,
                exit_signal: Some(9),
                cpu_secs: limits.cpu_time_limit,
                wall_secs,
                max_rss_kb,
                status_code: "TO",
                message: Some("Compilation time limit exceeded".to_string()),
            }),
            _ => Ok(SandboxResult {
                stdout: out_buf,
                stderr: Vec::new(),
                exit_code: Some(val),
                exit_signal: None,
                cpu_secs,
                wall_secs,
                max_rss_kb,
                status_code: "XX",
                message: Some(format!("gcc-zygote sandbox setup failed (code={val})")),
            }),
        }
    }
}

fn send_request_with_fds(
    sock_fd: RawFd,
    req: &ZygoteRequest,
    fds: &[RawFd; 5],
) -> Result<(), String> {
    let mut iov = libc::iovec {
        iov_base: (req as *const ZygoteRequest) as *mut libc::c_void,
        iov_len: std::mem::size_of::<ZygoteRequest>(),
    };
    let cmsg_space =
        unsafe { libc::CMSG_SPACE((std::mem::size_of::<RawFd>() * 5) as u32) } as usize;
    let mut cbuf = vec![0u8; cmsg_space];

    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = cbuf.as_mut_ptr() as *mut libc::c_void;
    msg.msg_controllen = cmsg_space as _;

    unsafe {
        let cm = libc::CMSG_FIRSTHDR(&msg);
        if cm.is_null() {
            return Err("CMSG_FIRSTHDR returned null".to_string());
        }
        (*cm).cmsg_level = libc::SOL_SOCKET;
        (*cm).cmsg_type = libc::SCM_RIGHTS;
        (*cm).cmsg_len = libc::CMSG_LEN((std::mem::size_of::<RawFd>() * 5) as u32) as _;
        ptr::copy_nonoverlapping(
            fds.as_ptr() as *const u8,
            libc::CMSG_DATA(cm),
            std::mem::size_of::<RawFd>() * 5,
        );

        let sent = libc::sendmsg(sock_fd, &msg, libc::MSG_NOSIGNAL);
        if sent != std::mem::size_of::<ZygoteRequest>() as isize {
            return Err(format!(
                "sendmsg to gcc-zygote failed: {}",
                std::io::Error::last_os_error()
            ));
        }
    }
    Ok(())
}

fn clean_zygote_diagnostics(raw: Vec<u8>) -> Vec<u8> {
    if raw.is_empty() {
        return raw;
    }
    let Ok(text) = std::str::from_utf8(&raw) else {
        return raw;
    };
    let mut out = String::with_capacity(text.len());
    for line in text.split_inclusive('\n') {
        if line.starts_with("In file included from /usr/local/pch/c++/zygote_harness.cpp:") {
            continue;
        }
        if let Some(rest) = line.strip_prefix("./main.cpp:") {
            out.push_str("main.cpp:");
            out.push_str(rest);
        } else {
            out.push_str(line);
        }
    }
    out.into_bytes()
}

fn set_nonblocking(fd: RawFd) {
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags >= 0 {
            libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
    }
}
