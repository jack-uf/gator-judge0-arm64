//! Per-box Linux cgroup v2 enforcement (`memory.max`, `memory.swap.max`,
//! `memory.oom.group`, `pids.max`, `memory.events`, and atomic `cgroup.kill`).
//!
//! Hot-path optimized: caches the last configured `(memory.max, pids.max)` and
//! `oom_kill` counter per box using atomics so steady-state runs perform ZERO
//! sysfs open/read/write syscalls in the parent (only a single 2us `write("0\n")`
//! to the pre-opened `cgroup.procs` FD in the child).

use std::ffi::CString;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::io::RawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;

const CGROUP_ROOT: &str = "/sys/fs/cgroup";
const SERVER_CGROUP: &str = "/sys/fs/cgroup/gator_server";
const BOXES_CGROUP: &str = "/sys/fs/cgroup/gator_boxes";

#[derive(Debug)]
struct BoxCgroupState {
    last_mem_kb: AtomicU64,
    last_procs: AtomicU32,
    last_oom_kills: AtomicU64,
}

#[derive(Debug, Clone)]
pub struct BoxCgroup {
    pub dir: PathBuf,
    procs_fd: RawFd,
    state: Arc<BoxCgroupState>,
}

pub struct CgroupManager;

impl CgroupManager {
    pub fn init() -> std::io::Result<Self> {
        fs::create_dir_all(SERVER_CGROUP)?;
        let procs = fs::read_to_string(Path::new(CGROUP_ROOT).join("cgroup.procs"))?;
        let server_procs = Path::new(SERVER_CGROUP).join("cgroup.procs");
        for pid in procs.lines().filter(|line| !line.is_empty()) {
            fs::write(&server_procs, pid)?;
        }
        fs::write(Path::new(CGROUP_ROOT).join("cgroup.subtree_control"), "+memory +pids")?;
        fs::create_dir_all(BOXES_CGROUP)?;
        fs::write(Path::new(BOXES_CGROUP).join("cgroup.subtree_control"), "+memory +pids")?;
        Ok(Self)
    }

    pub fn prepare_box(&self, id: u32) -> std::io::Result<BoxCgroup> {
        let dir = PathBuf::from(BOXES_CGROUP).join(format!("box_{id}"));
        fs::create_dir_all(&dir)?;
        fs::write(dir.join("memory.swap.max"), "0")?;
        fs::write(dir.join("memory.oom.group"), "1")?;
        // Check controller access before accepting any work.
        fs::write(dir.join("memory.max"), "max")?;
        fs::write(dir.join("pids.max"), "max")?;
        fs::metadata(dir.join("cgroup.kill"))?;
        let procs_path = dir.join("cgroup.procs");
        let c_path = CString::new(procs_path.as_os_str().as_bytes())?;
        let fd = unsafe { libc::open(c_path.as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let cg = BoxCgroup {
            dir,
            procs_fd: fd,
            state: Arc::new(BoxCgroupState {
                last_mem_kb: AtomicU64::new(u64::MAX),
                last_procs: AtomicU32::new(u32::MAX),
                last_oom_kills: AtomicU64::new(0),
            }),
        };
        let initial_oom = cg.read_oom_kills();
        cg.state.last_oom_kills.store(initial_oom, Ordering::Relaxed);
        Ok(cg)
    }
}

impl BoxCgroup {
    /// Called in the forked child before closing inherited descriptors.
    /// Only async-signal-safe operations are permitted here.
    pub unsafe fn join_or_exit(&self) {
        let zero = b"0\n";
        if libc::write(self.procs_fd, zero.as_ptr().cast(), zero.len()) != zero.len() as isize {
            libc::_exit(125);
        }
    }

    /// Update `memory.max` and `pids.max` ONLY when changed from the box's previous run.
    pub fn configure_if_changed(&self, memory_limit_kb: u64, max_procs: u32) -> std::io::Result<()> {
        // Each box is leased exclusively. Cache only successful kernel writes.
        if self.state.last_mem_kb.load(Ordering::Relaxed) != memory_limit_kb {
            let bytes = memory_limit_kb.saturating_mul(1024);
            let limit = if bytes == 0 { "max".into() } else { bytes.to_string() };
            fs::write(self.dir.join("memory.max"), limit)?;
            self.state.last_mem_kb.store(memory_limit_kb, Ordering::Relaxed);
        }
        if self.state.last_procs.load(Ordering::Relaxed) != max_procs {
            let limit = if max_procs == 0 { "max".into() } else { max_procs.saturating_add(2).to_string() };
            fs::write(self.dir.join("pids.max"), limit)?;
            self.state.last_procs.store(max_procs, Ordering::Relaxed);
        }
        Ok(())
    }

    pub fn kill_all(&self) {
        let _ = fs::write(self.dir.join("cgroup.kill"), "1");
    }

    /// Check whether an OOM kill occurred in this box since the last check.
    /// Only called on abnormal termination (SIGKILL / wall timeout / missing status).
    pub fn check_and_consume_oom(&self) -> bool {
        let now = self.read_oom_kills();
        let prev = self.state.last_oom_kills.swap(now, Ordering::Relaxed);
        now > prev
    }

    pub fn read_oom_kills(&self) -> u64 {
        let Ok(content) = fs::read_to_string(self.dir.join("memory.events")) else {
            return 0;
        };
        for line in content.lines() {
            if let Some(rest) = line.strip_prefix("oom_kill ") {
                if let Ok(v) = rest.trim().parse::<u64>() {
                    return v;
                }
            }
        }
        0
    }

    pub fn read_peak_kb(&self) -> u64 {
        let Ok(content) = fs::read_to_string(self.dir.join("memory.peak")) else {
            return 0;
        };
        content
            .trim()
            .parse::<u64>()
            .map(|b| b / 1024)
            .unwrap_or(0)
    }
}
