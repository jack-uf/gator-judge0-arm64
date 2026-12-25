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
    pub procs_fd: RawFd,
    state: Arc<BoxCgroupState>,
}

#[derive(Debug, Default)]
pub struct CgroupManager {
    pub enabled: bool,
}

impl CgroupManager {
    pub fn init() -> Self {
        let controllers_path = Path::new(CGROUP_ROOT).join("cgroup.controllers");
        let Ok(controllers) = fs::read_to_string(&controllers_path) else {
            eprintln!("[cgroup] cgroup v2 not mounted; using RLIMIT-only isolation");
            return Self { enabled: false };
        };
        if !controllers.split_whitespace().any(|c| c == "memory")
            || !controllers.split_whitespace().any(|c| c == "pids")
        {
            eprintln!(
                "[cgroup] memory/pids controllers unavailable ({}); using RLIMIT-only isolation",
                controllers.trim()
            );
            return Self { enabled: false };
        }

        if fs::create_dir_all(SERVER_CGROUP).is_err() {
            eprintln!("[cgroup] cannot create {SERVER_CGROUP}; using RLIMIT-only isolation");
            return Self { enabled: false };
        }
        if let Ok(procs) = fs::read_to_string(Path::new(CGROUP_ROOT).join("cgroup.procs")) {
            let server_procs = Path::new(SERVER_CGROUP).join("cgroup.procs");
            for line in procs.lines() {
                let pid = line.trim();
                if !pid.is_empty() {
                    let _ = fs::write(&server_procs, pid);
                }
            }
        }

        if let Err(e) = fs::write(
            Path::new(CGROUP_ROOT).join("cgroup.subtree_control"),
            "+memory +pids",
        ) {
            eprintln!("[cgroup] failed to enable root subtree_control: {e}; using RLIMIT-only isolation");
            return Self { enabled: false };
        }

        if fs::create_dir_all(BOXES_CGROUP).is_err() {
            return Self { enabled: false };
        }
        if let Err(e) = fs::write(
            Path::new(BOXES_CGROUP).join("cgroup.subtree_control"),
            "+memory +pids",
        ) {
            eprintln!("[cgroup] failed to enable boxes subtree_control: {e}; using RLIMIT-only isolation");
            return Self { enabled: false };
        }

        eprintln!("[cgroup] cgroup v2 per-box memory.max + pids.max + oom.group + cgroup.kill enabled");
        Self { enabled: true }
    }

    pub fn prepare_box(&self, id: u32) -> Option<BoxCgroup> {
        if !self.enabled {
            return None;
        }
        let dir = PathBuf::from(BOXES_CGROUP).join(format!("box_{id}"));
        let _ = fs::create_dir_all(&dir);
        let procs_path = dir.join("cgroup.procs");
        let c_path = CString::new(procs_path.as_os_str().as_bytes()).ok()?;
        let fd = unsafe { libc::open(c_path.as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC) };
        if fd < 0 {
            return None;
        }
        let _ = fs::write(dir.join("memory.max"), "max");
        let _ = fs::write(dir.join("memory.swap.max"), "0");
        // Atomic whole-box kill on OOM so multi-process submissions never leave orphans.
        let _ = fs::write(dir.join("memory.oom.group"), "1");
        let _ = fs::write(dir.join("pids.max"), "max");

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
        Some(cg)
    }
}

impl BoxCgroup {
    /// Update `memory.max` and `pids.max` ONLY when changed from the box's previous run.
    pub fn configure_if_changed(&self, memory_limit_kb: u64, max_procs: u32) {
        if self.state.last_mem_kb.swap(memory_limit_kb, Ordering::Relaxed) != memory_limit_kb {
            if memory_limit_kb > 0 {
                let bytes = memory_limit_kb.saturating_mul(1024);
                let _ = fs::write(self.dir.join("memory.max"), bytes.to_string());
            } else {
                let _ = fs::write(self.dir.join("memory.max"), "max");
            }
        }
        if self.state.last_procs.swap(max_procs, Ordering::Relaxed) != max_procs {
            if max_procs > 0 {
                let _ = fs::write(self.dir.join("pids.max"), (max_procs + 2).to_string());
            } else {
                let _ = fs::write(self.dir.join("pids.max"), "max");
            }
        }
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
