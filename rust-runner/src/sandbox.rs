use crate::boxd::{is_boxd_available, try_run_via_boxd, BoxdSlot};
use crate::cgroup::{BoxCgroup, CgroupManager};
use crate::seccomp::CompiledSeccompFilter;
use std::ffi::CString;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::RawFd;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

pub const FAST_BOX_ROOT: &str = "/var/local/lib/isolate/fast";
const FIRST_UID: u32 = 60000;
const SYS_PIDFD_OPEN: libc::c_long = 434; // Linux arm64 & x86_64 unified syscall number
const SYS_CLOSE_RANGE: libc::c_long = 436; // Linux arm64 & x86_64 unified syscall number

/// Coordinates staging executable binaries (read lock, fully parallel) with
/// `SYS_clone` (brief write lock, ~15us) so no sandbox child can ever inherit
/// an open writable FD to another box's `a.out` and trigger `ETXTBSY`.
static FORK_EXEC_LOCK: RwLock<()> = RwLock::new(());

pub fn stage_cached_binary(src: &Path, dst: &Path) -> Result<(), String> {
    let _guard = FORK_EXEC_LOCK.read().unwrap_or_else(|e| e.into_inner());
    let _ = fs::remove_file(dst);
    fs::copy(src, dst).map_err(|e| format!("copy cached binary failed: {e}"))?;
    let _ = fs::set_permissions(dst, fs::Permissions::from_mode(0o755));
    Ok(())
}

#[derive(Debug, Clone)]
pub struct FastSandboxBox {
    pub id: u32,
    pub boxdir: PathBuf,
    pub tmpdir: PathBuf,
    pub mntns_fd: RawFd,
    pub netns_fd: RawFd,
    pub ipcns_fd: RawFd,
    pub cgroup: Option<BoxCgroup>,
    pub boxd: Arc<BoxdSlot>,
}

#[derive(Debug, Clone)]
pub struct SandboxLimits {
    pub cpu_time_limit: f64,
    pub cpu_extra_time: f64,
    pub wall_time_limit: f64,
    pub memory_limit_kb: u64,
    pub stack_limit_kb: u64,
    pub max_procs: u32,
    pub max_file_size_kb: u64,
    pub max_open_files: u64,
    pub enable_network: bool,
    pub redirect_stderr_to_stdout: bool,
    pub apply_seccomp: bool,
}

#[derive(Debug, Clone)]
pub struct SandboxResult {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub exit_code: Option<i32>,
    pub exit_signal: Option<i32>,
    pub cpu_secs: f64,
    pub wall_secs: f64,
    pub max_rss_kb: u64,
    pub status_code: &'static str, // "OK", "RE", "SG", "TO", "XX"
    pub message: Option<String>,
}

#[derive(Debug, Clone)]
pub struct DirectCppToolchain {
    pub cc1plus: CString,
    pub as_bin: CString,
    pub mold_bin: CString,
    pub multiarch: CString,
    pub dyn_linker: CString,
    pub crt1: CString,
    pub crti: CString,
    pub crtbegin: CString,
    pub crtend: CString,
    pub crtn: CString,
    pub lib_gcc_flag: CString,
    pub lib_sys_flag: CString,
    pub as_extra_args: Vec<CString>,
    pub has_gator_stl: bool,
}

impl DirectCppToolchain {
    pub fn probe() -> Option<Self> {
        let cmd_out = |prog: &str, args: &[&str]| -> Option<String> {
            let out = std::process::Command::new(prog).args(args).output().ok()?;
            if !out.status.success() {
                return None;
            }
            let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if s.is_empty() {
                None
            } else {
                Some(s)
            }
        };

        let cc1plus_path = cmd_out("/usr/bin/g++", &["-print-prog-name=cc1plus"])?;
        if !Path::new(&cc1plus_path).is_file() {
            return None;
        }
        let libgcc = cmd_out("/usr/bin/g++", &["-print-libgcc-file-name"])?;
        let gcc_lib_dir = Path::new(&libgcc).parent()?.to_path_buf();
        let multiarch = cmd_out("/usr/bin/g++", &["-print-multiarch"])?;
        let sys_lib_dir = PathBuf::from(format!("/usr/lib/{multiarch}"));

        let (dyn_linker, as_extra_args) = match std::env::consts::ARCH {
            "aarch64" => (
                "/lib/ld-linux-aarch64.so.1",
                vec![
                    CString::new("-EL").ok()?,
                    CString::new("-mabi=lp64").ok()?,
                ],
            ),
            "x86_64" => (
                "/lib64/ld-linux-x86-64.so.2",
                vec![CString::new("--64").ok()?],
            ),
            _ => return None,
        };

        if !Path::new("/usr/bin/as").is_file() || !Path::new("/usr/bin/mold").is_file() {
            return None;
        }

        let crt1 = sys_lib_dir.join("crt1.o");
        let crti = sys_lib_dir.join("crti.o");
        let crtn = sys_lib_dir.join("crtn.o");
        let crtbegin = gcc_lib_dir.join("crtbegin.o");
        let crtend = gcc_lib_dir.join("crtend.o");
        for p in [&crt1, &crti, &crtn, &crtbegin, &crtend] {
            if !p.is_file() {
                return None;
            }
        }

        let has_gator_stl = Path::new("/usr/local/lib/libgator_stl.so").is_file();

        eprintln!(
            "[toolchain] direct cc1plus+as+mold ready (arch={} multiarch={} gator_stl={})",
            std::env::consts::ARCH,
            multiarch,
            has_gator_stl
        );

        Some(Self {
            cc1plus: CString::new(cc1plus_path).ok()?,
            as_bin: CString::new("/usr/bin/as").ok()?,
            mold_bin: CString::new("/usr/bin/mold").ok()?,
            multiarch: CString::new(multiarch).ok()?,
            dyn_linker: CString::new(dyn_linker).ok()?,
            crt1: path_to_cstring(&crt1)?,
            crti: path_to_cstring(&crti)?,
            crtbegin: path_to_cstring(&crtbegin)?,
            crtend: path_to_cstring(&crtend)?,
            crtn: path_to_cstring(&crtn)?,
            lib_gcc_flag: CString::new(format!("-L{}", gcc_lib_dir.display())).ok()?,
            lib_sys_flag: CString::new(format!("-L{}", sys_lib_dir.display())).ok()?,
            as_extra_args,
            has_gator_stl,
        })
    }
}

pub struct FastBoxPool {
    ready_rx: Mutex<tokio::sync::mpsc::Receiver<FastSandboxBox>>,
    ready_tx: tokio::sync::mpsc::Sender<FastSandboxBox>,
}

impl FastBoxPool {
    pub fn new(pool_size: u32, cgroup_mgr: &CgroupManager) -> Result<Arc<Self>, String> {
        fs::create_dir_all(FAST_BOX_ROOT)
            .map_err(|e| format!("create fast box root {FAST_BOX_ROOT}: {e}"))?;

        let (ready_tx, ready_rx) = tokio::sync::mpsc::channel(pool_size as usize + 8);

        for id in 0..pool_size {
            let sb = prepare_fast_box(id, cgroup_mgr)?;
            ready_tx
                .try_send(sb)
                .map_err(|_| "fast box pool channel full".to_string())?;
        }

        let seccomp_ok = CompiledSeccompFilter::is_supported();
        let boxd_ok = is_boxd_available();
        eprintln!(
            "[fast_sandbox] pre-mounted {} persistent setns pivot_root boxes (per-box net/ipc/mnt + pidfd + seccomp={} + cgroup={} + boxd={})",
            pool_size,
            seccomp_ok,
            cgroup_mgr.enabled,
            boxd_ok
        );
        Ok(Arc::new(Self {
            ready_rx: Mutex::new(ready_rx),
            ready_tx,
        }))
    }

    pub async fn acquire(&self) -> Result<FastSandboxBox, String> {
        let mut rx = self.ready_rx.lock().await;
        rx.recv()
            .await
            .ok_or_else(|| "fast box pool closed".to_string())
    }

    pub fn release_async(&self, sb: FastSandboxBox) {
        let tx = self.ready_tx.clone();
        tokio::task::spawn_blocking(move || {
            clean_box(&sb);
            let _ = tx.blocking_send(sb);
        });
    }

    pub fn release_from_blocking(&self, sb: FastSandboxBox) {
        clean_box(&sb);
        let _ = self.ready_tx.blocking_send(sb);
    }
}

fn clean_box(sb: &FastSandboxBox) {
    clean_dir_contents(&sb.boxdir);
    clean_dir_contents(&sb.tmpdir);
    // Restore directory ownership and permissions on every release so untrusted
    // code calling chmod("/box", 0) or chmod("/tmp", 0) can never brick a box.
    let uid = FIRST_UID + sb.id;
    unsafe {
        if let Some(c_box) = path_to_cstring(&sb.boxdir) {
            libc::chown(c_box.as_ptr(), uid, uid);
            libc::chmod(c_box.as_ptr(), 0o755);
        }
        if let Some(c_tmp) = path_to_cstring(&sb.tmpdir) {
            libc::chown(c_tmp.as_ptr(), 0, 0);
            libc::chmod(c_tmp.as_ptr(), 0o1777);
        }
    }
}

fn create_empty_netns() -> Result<RawFd, String> {
    create_pinned_ns(libc::CLONE_NEWNET, "net")
}

fn create_isolated_ipcns() -> Result<RawFd, String> {
    create_pinned_ns(libc::CLONE_NEWIPC, "ipc")
}

fn create_pinned_ns(flag: libc::c_int, name: &str) -> Result<RawFd, String> {
    let (ready_rd, ready_wr) = create_pipe()?;
    let (done_rd, done_wr) = create_pipe()?;

    let pid = unsafe { libc::fork() };
    if pid < 0 {
        close_fd(ready_rd);
        close_fd(ready_wr);
        close_fd(done_rd);
        close_fd(done_wr);
        return Err(format!("fork {name} ns helper failed"));
    }
    if pid == 0 {
        close_fd(ready_rd);
        close_fd(done_wr);
        if unsafe { libc::unshare(flag) } != 0 {
            unsafe { libc::_exit(1) };
        }
        let b = [1u8];
        unsafe {
            libc::write(ready_wr, b.as_ptr() as *const libc::c_void, 1);
            close_fd(ready_wr);
            let mut tmp = [0u8; 1];
            libc::read(done_rd, tmp.as_mut_ptr() as *mut libc::c_void, 1);
            close_fd(done_rd);
            libc::_exit(0);
        }
    }

    close_fd(ready_wr);
    close_fd(done_rd);
    let mut b = [0u8; 1];
    let n = unsafe { libc::read(ready_rd, b.as_mut_ptr() as *mut libc::c_void, 1) };
    close_fd(ready_rd);

    let res = if n == 1 {
        let ns_path = CString::new(format!("/proc/{pid}/ns/{name}")).unwrap();
        let fd = unsafe { libc::open(ns_path.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) };
        if fd >= 0 {
            Ok(fd)
        } else {
            Err(format!("open {name} ns: {}", std::io::Error::last_os_error()))
        }
    } else {
        Err(format!("{name} ns helper failed"))
    };

    let _ = unsafe { libc::write(done_wr, b.as_ptr() as *const libc::c_void, 1) };
    close_fd(done_wr);
    let mut st: libc::c_int = 0;
    unsafe { libc::waitpid(pid, &mut st, 0) };
    res
}

fn create_pivoted_mntns(rootdir: &Path) -> Result<RawFd, String> {
    let c_root = path_to_cstring(rootdir).ok_or("invalid rootdir")?;
    let c_slash = CString::new("/").unwrap();
    let c_dot = CString::new(".").unwrap();
    let c_old = CString::new(".oldroot").unwrap();
    let c_old_abs = CString::new("/.oldroot").unwrap();

    let (ready_rd, ready_wr) = create_pipe()?;
    let (done_rd, done_wr) = create_pipe()?;

    let pid = unsafe { libc::fork() };
    if pid < 0 {
        close_fd(ready_rd);
        close_fd(ready_wr);
        close_fd(done_rd);
        close_fd(done_wr);
        return Err("fork mntns helper failed".to_string());
    }
    if pid == 0 {
        close_fd(ready_rd);
        close_fd(done_wr);
        unsafe {
            if libc::unshare(libc::CLONE_NEWNS) != 0 {
                libc::_exit(1);
            }
            libc::mount(
                ptr::null(),
                c_slash.as_ptr(),
                ptr::null(),
                libc::MS_REC | libc::MS_PRIVATE,
                ptr::null(),
            );
            if libc::chdir(c_root.as_ptr()) != 0 {
                libc::_exit(2);
            }
            if libc::syscall(libc::SYS_pivot_root, c_dot.as_ptr(), c_old.as_ptr()) != 0 {
                libc::_exit(3);
            }
            libc::chdir(c_slash.as_ptr());
            libc::umount2(c_old_abs.as_ptr(), libc::MNT_DETACH);
            let b = [1u8];
            libc::write(ready_wr, b.as_ptr() as *const libc::c_void, 1);
            close_fd(ready_wr);
            let mut tmp = [0u8; 1];
            libc::read(done_rd, tmp.as_mut_ptr() as *mut libc::c_void, 1);
            close_fd(done_rd);
            libc::_exit(0);
        }
    }

    close_fd(ready_wr);
    close_fd(done_rd);
    let mut b = [0u8; 1];
    let n = unsafe { libc::read(ready_rd, b.as_mut_ptr() as *mut libc::c_void, 1) };
    close_fd(ready_rd);

    let res = if n == 1 {
        let ns_path = CString::new(format!("/proc/{pid}/ns/mnt")).unwrap();
        let fd = unsafe { libc::open(ns_path.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) };
        if fd >= 0 {
            Ok(fd)
        } else {
            Err(format!("open mntns: {}", std::io::Error::last_os_error()))
        }
    } else {
        Err(format!("pivot_root mntns helper failed for {}", rootdir.display()))
    };

    let _ = unsafe { libc::write(done_wr, b.as_ptr() as *const libc::c_void, 1) };
    close_fd(done_wr);
    let mut st: libc::c_int = 0;
    unsafe { libc::waitpid(pid, &mut st, 0) };
    res
}

fn prepare_fast_box(id: u32, cgroup_mgr: &CgroupManager) -> Result<FastSandboxBox, String> {
    let base = PathBuf::from(FAST_BOX_ROOT).join(id.to_string());
    let rootdir = base.join("root");
    let boxdir = rootdir.join("box");
    let tmpdir = rootdir.join("tmp");
    let oldroot = rootdir.join(".oldroot");

    let _ = unmount_tree(&rootdir);
    fs::create_dir_all(&rootdir).map_err(|e| format!("mkdir {}: {e}", rootdir.display()))?;

    let c_tmpfs = CString::new("tmpfs").unwrap();
    let c_root = path_to_cstring(&rootdir).ok_or("invalid root path")?;
    let c_opts = CString::new("size=64m,mode=0755,nr_inodes=4096").unwrap();
    let rc = unsafe {
        libc::mount(
            c_tmpfs.as_ptr(),
            c_root.as_ptr(),
            c_tmpfs.as_ptr(),
            libc::MS_NOSUID | libc::MS_NODEV,
            c_opts.as_ptr() as *const libc::c_void,
        )
    };
    if rc != 0 {
        return Err(format!(
            "mount box tmpfs {}: {}",
            rootdir.display(),
            std::io::Error::last_os_error()
        ));
    }

    fs::create_dir_all(&boxdir).map_err(|e| format!("mkdir box: {e}"))?;
    fs::create_dir_all(&tmpdir).map_err(|e| format!("mkdir tmp: {e}"))?;
    fs::create_dir_all(&oldroot).map_err(|e| format!("mkdir oldroot: {e}"))?;
    fs::create_dir_all(rootdir.join("dev")).map_err(|e| format!("mkdir dev: {e}"))?;
    fs::create_dir_all(rootdir.join("proc")).map_err(|e| format!("mkdir proc: {e}"))?;
    fs::create_dir_all(rootdir.join("etc")).map_err(|e| format!("mkdir etc: {e}"))?;

    let uid = FIRST_UID + id;
    unsafe {
        let c_box = path_to_cstring(&boxdir).unwrap();
        let c_tmp = path_to_cstring(&tmpdir).unwrap();
        libc::chown(c_box.as_ptr(), uid, uid);
        libc::chmod(c_box.as_ptr(), 0o755);
        // Keep /tmp owned by root:root with sticky bit (01777) so untrusted
        // code cannot chmod /tmp to lock out subsequent submissions.
        libc::chown(c_tmp.as_ptr(), 0, 0);
        libc::chmod(c_tmp.as_ptr(), 0o1777);
    }

    for sys_dir in ["/usr", "/lib", "/lib64", "/bin"] {
        let src = Path::new(sys_dir);
        if !src.exists() {
            continue;
        }
        let meta = match fs::symlink_metadata(src) {
            Ok(m) => m,
            Err(_) => continue,
        };
        let dst = rootdir.join(sys_dir.trim_start_matches('/'));
        if meta.file_type().is_symlink() {
            if let Ok(target) = fs::read_link(src) {
                let _ = std::os::unix::fs::symlink(target, &dst);
            }
            continue;
        }
        fs::create_dir_all(&dst).map_err(|e| format!("mkdir {}: {e}", dst.display()))?;
        bind_mount_ro(src, &dst)?;
    }

    // Bind only minimal read-only /etc entries needed by the dynamic linker and
    // GCC/binutils alternatives (avoids exposing Docker's writable /etc/hosts or
    // /etc/resolv.conf submounts).
    for etc_entry in [
        "/etc/ld.so.cache",
        "/etc/ld.so.conf",
        "/etc/ld.so.conf.d",
        "/etc/alternatives",
    ] {
        let src = Path::new(etc_entry);
        let Ok(meta) = fs::symlink_metadata(src) else {
            continue;
        };
        let dst = rootdir.join(etc_entry.trim_start_matches('/'));
        if meta.file_type().is_symlink() {
            if let Ok(target) = fs::read_link(src) {
                let _ = std::os::unix::fs::symlink(target, &dst);
            }
            continue;
        }
        if meta.is_dir() {
            fs::create_dir_all(&dst).map_err(|e| format!("mkdir {}: {e}", dst.display()))?;
        } else {
            let _ = fs::File::create(&dst);
        }
        bind_mount_ro(src, &dst)?;
    }

    for dev in ["null", "zero", "urandom", "random"] {
        let src = Path::new("/dev").join(dev);
        if !src.exists() {
            continue;
        }
        let dst = rootdir.join("dev").join(dev);
        let _ = fs::File::create(&dst);
        let c_src = path_to_cstring(&src).unwrap();
        let c_dst = path_to_cstring(&dst).unwrap();
        let rc = unsafe {
            libc::mount(
                c_src.as_ptr(),
                c_dst.as_ptr(),
                ptr::null(),
                libc::MS_BIND,
                ptr::null(),
            )
        };
        if rc != 0 {
            return Err(format!(
                "bind mount {}: {}",
                src.display(),
                std::io::Error::last_os_error()
            ));
        }
    }

    let mntns_fd = create_pivoted_mntns(&rootdir)?;
    let netns_fd = create_empty_netns()?;
    let ipcns_fd = create_isolated_ipcns()?;
    let cgroup = cgroup_mgr.prepare_box(id);

    Ok(FastSandboxBox {
        id,
        boxdir,
        tmpdir,
        mntns_fd,
        netns_fd,
        ipcns_fd,
        cgroup,
        boxd: Arc::new(BoxdSlot::new()),
    })
}

fn bind_mount_ro(src: &Path, dst: &Path) -> Result<(), String> {
    let c_src = path_to_cstring(src).ok_or("bad src path")?;
    let c_dst = path_to_cstring(dst).ok_or("bad dst path")?;
    let rc = unsafe {
        libc::mount(
            c_src.as_ptr(),
            c_dst.as_ptr(),
            ptr::null(),
            libc::MS_BIND,
            ptr::null(),
        )
    };
    if rc != 0 {
        return Err(format!(
            "bind mount {} -> {}: {}",
            src.display(),
            dst.display(),
            std::io::Error::last_os_error()
        ));
    }
    let remount_rc = unsafe {
        libc::mount(
            ptr::null(),
            c_dst.as_ptr(),
            ptr::null(),
            libc::MS_BIND | libc::MS_REMOUNT | libc::MS_RDONLY | libc::MS_NOSUID | libc::MS_NODEV,
            ptr::null(),
        )
    };
    if remount_rc != 0 {
        return Err(format!(
            "remount ro {} -> {}: {}",
            src.display(),
            dst.display(),
            std::io::Error::last_os_error()
        ));
    }
    Ok(())
}

fn unmount_tree(root: &Path) -> Result<(), String> {
    if !root.exists() {
        return Ok(());
    }
    let c_root = path_to_cstring(root).ok_or("bad root path")?;
    unsafe {
        libc::umount2(c_root.as_ptr(), libc::MNT_DETACH);
    }
    Ok(())
}

pub fn clean_dir_contents(dir: &Path) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    for entry in rd.flatten() {
        let p = entry.path();
        if p.is_dir() && !p.is_symlink() {
            let _ = fs::remove_dir_all(&p);
        } else {
            let _ = fs::remove_file(&p);
        }
    }
}

fn path_to_cstring(p: &Path) -> Option<CString> {
    CString::new(p.as_os_str().as_bytes()).ok()
}

/// Fork directly into PID 1 of a brand-new PID namespace while briefly holding
/// `FORK_EXEC_LOCK` write lock so no child inherits an open writable binary FD.
pub(crate) unsafe fn clone_newpid_locked() -> libc::pid_t {
    let guard = FORK_EXEC_LOCK.write().unwrap_or_else(|e| e.into_inner());
    let pid = libc::syscall(
        libc::SYS_clone,
        (libc::CLONE_NEWPID | libc::SIGCHLD) as libc::c_long,
        0usize,
        0usize,
        0usize,
        0usize,
    ) as libc::pid_t;
    if pid == 0 {
        // Never run RwLockWriteGuard::drop (futex/libc) inside the raw-cloned child.
        std::mem::forget(guard);
    } else {
        drop(guard);
    }
    pid
}

/// Raw `SYS_clone(SIGCHLD)` for spawning PID 2 / pipeline stages inside a
/// `clone_newpid_locked()` child without invoking glibc's pthread `atfork` / NPTL machinery.
unsafe fn clone_child() -> libc::pid_t {
    libc::syscall(
        libc::SYS_clone,
        libc::SIGCHLD as libc::c_long,
        0usize,
        0usize,
        0usize,
        0usize,
    ) as libc::pid_t
}

const META_WR_FD: RawFd = 9;

unsafe fn write_meta_and_exit(kind: u8, code: u8, exit_status: i32) -> ! {
    let msg = [kind, code];
    let _ = libc::write(META_WR_FD, msg.as_ptr() as *const libc::c_void, 2);
    libc::close(META_WR_FD);
    libc::_exit(exit_status);
}

/// Immediately sanitize all inherited FDs inside a freshly cloned PID 1 child so
/// no writable FDs from sibling threads can trigger ETXTBSY or leak into sandboxes.
/// Moves `mntns_fd` -> 3, `netns_fd` -> 4, `ipcns_fd` -> 5, `in_rd` -> 6, `out_wr` -> 7,
/// `err_wr` -> 8, `meta_wr` -> 9 (with FD_CLOEXEC), then closes every FD >= 10.
unsafe fn enter_namespaces_and_setup_fds(
    mntns_fd: RawFd,
    netns_fd: RawFd,
    ipcns_fd: RawFd,
    in_rd: RawFd,
    out_wr: RawFd,
    err_wr: RawFd,
    meta_wr: RawFd,
    merge_stderr: bool,
    c_box: *const libc::c_char,
) {
    let lift = |fd: RawFd| -> RawFd {
        if fd < 0 {
            -1
        } else if fd < 16 {
            let duped = libc::fcntl(fd, libc::F_DUPFD, 16);
            if duped < 0 {
                libc::_exit(213);
            }
            duped
        } else {
            fd
        }
    };
    let m = lift(mntns_fd);
    let n = lift(netns_fd);
    let p = lift(ipcns_fd);
    let i = lift(in_rd);
    let o = lift(out_wr);
    let e = lift(err_wr);
    let mw = lift(meta_wr);

    if libc::dup2(mw, META_WR_FD) < 0 {
        libc::_exit(213);
    }
    libc::fcntl(META_WR_FD, libc::F_SETFD, libc::FD_CLOEXEC);

    if libc::dup2(m, 3) < 0 {
        write_meta_and_exit(2, 210, 1);
    }
    if n >= 0 {
        if libc::dup2(n, 4) < 0 {
            write_meta_and_exit(2, 211, 1);
        }
    } else {
        libc::close(4);
    }
    if libc::dup2(p, 5) < 0 {
        write_meta_and_exit(2, 212, 1);
    }
    if i >= 0 {
        if libc::dup2(i, 6) < 0 {
            write_meta_and_exit(2, 213, 1);
        }
    } else {
        libc::close(6);
    }
    if libc::dup2(o, 7) < 0 {
        write_meta_and_exit(2, 213, 1);
    }
    if e >= 0 {
        if libc::dup2(e, 8) < 0 {
            write_meta_and_exit(2, 213, 1);
        }
    } else {
        libc::close(8);
    }

    if libc::syscall(SYS_CLOSE_RANGE, 10u32, u32::MAX, 0u32) != 0 {
        let mut rl = libc::rlimit {
            rlim_cur: 4096,
            rlim_max: 4096,
        };
        let _ = libc::getrlimit(libc::RLIMIT_NOFILE, &mut rl);
        let upper = (rl.rlim_cur as i32).clamp(1024, 65536);
        for fd in 10..upper {
            libc::close(fd);
        }
    }

    if libc::setns(3, libc::CLONE_NEWNS) != 0 {
        write_meta_and_exit(2, 210, 1);
    }
    libc::close(3);

    if n >= 0 {
        if libc::setns(4, libc::CLONE_NEWNET) != 0 {
            write_meta_and_exit(2, 211, 1);
        }
        libc::close(4);
    }

    if libc::setns(5, libc::CLONE_NEWIPC) != 0 {
        write_meta_and_exit(2, 212, 1);
    }
    libc::close(5);

    if libc::chdir(c_box) != 0 {
        write_meta_and_exit(2, 213, 1);
    }

    setup_child_fds(
        if i >= 0 { 6 } else { -1 },
        7,
        if e >= 0 { 8 } else { -1 },
        merge_stderr,
    );
}

/// Run a single command inside the persistent setns pivot_root sandbox using
/// `clone(CLONE_NEWPID)` PID 1 reaper + PID 2 child (preserving genuine Linux
/// `SIGABRT`/`SIGXFSZ`/`SIGXCPU`/`SIGPIPE` semantics) and `pidfd_open` + `wait4`.
pub fn run_command_sandboxed(
    sb: &FastSandboxBox,
    argv: &[String],
    env: &[String],
    stdin_bytes: &[u8],
    limits: &SandboxLimits,
    max_output_bytes: usize,
) -> Result<SandboxResult, String> {
    if argv.is_empty() {
        return Err("empty argv".to_string());
    }

    // Fast path: lazy persistent PID-1 per-box helper with pre-installed seccomp-bpf
    // (0 us per-run BPF JIT, 0 us setns/CLONE_NEWPID/uid-drop, zero FORK_EXEC_LOCK).
    if let Some(res) = try_run_via_boxd(sb, argv, env, stdin_bytes, limits, max_output_bytes) {
        return res;
    }

    let c_argv: Vec<CString> = argv
        .iter()
        .map(|a| CString::new(a.as_str()).map_err(|_| "NUL in argv".to_string()))
        .collect::<Result<Vec<_>, _>>()?;
    let mut argv_ptrs: Vec<*const libc::c_char> = c_argv.iter().map(|s| s.as_ptr()).collect();
    argv_ptrs.push(ptr::null());

    let c_env: Vec<CString> = env
        .iter()
        .map(|e| CString::new(e.as_str()).map_err(|_| "NUL in env".to_string()))
        .collect::<Result<Vec<_>, _>>()?;
    let mut env_ptrs: Vec<*const libc::c_char> = c_env.iter().map(|s| s.as_ptr()).collect();
    env_ptrs.push(ptr::null());

    let c_box = CString::new("/box").unwrap();
    let uid = FIRST_UID + sb.id;
    let net_fd = if limits.enable_network { -1 } else { sb.netns_fd };
    let seccomp_filter = if limits.apply_seccomp && CompiledSeccompFilter::is_supported() {
        Some(CompiledSeccompFilter::cached(limits.enable_network))
    } else {
        None
    };

    let cg_procs_fd = if let Some(cg) = &sb.cgroup {
        cg.configure_if_changed(limits.memory_limit_kb, limits.max_procs);
        cg.procs_fd
    } else {
        -1
    };

    let (in_rd, in_wr) = if stdin_bytes.is_empty() {
        (-1, -1)
    } else {
        create_pipe()?
    };
    let (out_rd, out_wr) = create_pipe()?;
    let (err_rd, err_wr) = if limits.redirect_stderr_to_stdout {
        (-1, -1)
    } else {
        create_pipe()?
    };
    let (meta_rd, meta_wr) = create_pipe()?;

    let wall_start = Instant::now();
    let child_pid = unsafe { clone_newpid_locked() };
    if child_pid < 0 {
        close_fd(in_rd);
        close_fd(in_wr);
        close_fd(out_rd);
        close_fd(out_wr);
        close_fd(err_rd);
        close_fd(err_wr);
        close_fd(meta_rd);
        close_fd(meta_wr);
        return Err(format!("clone failed: {}", std::io::Error::last_os_error()));
    }

    if child_pid == 0 {
        // === PID 1 IN NEW PID NAMESPACE (100% async-signal-safe syscalls only!) ===
        unsafe {
            // Join this box's cgroup v2 BEFORE entering namespaces or closing FDs
            // so PID 1, PID 2, and all descendants are strictly bounded by memory.max + pids.max.
            if cg_procs_fd >= 0 {
                let zero = b"0\n";
                let _ = libc::write(cg_procs_fd, zero.as_ptr() as *const libc::c_void, zero.len());
            }
            enter_namespaces_and_setup_fds(
                sb.mntns_fd,
                net_fd,
                sb.ipcns_fd,
                in_rd,
                out_wr,
                err_wr,
                meta_wr,
                limits.redirect_stderr_to_stdout,
                c_box.as_ptr(),
            );
            // Drop privileges and reserve 1 extra NPROC slot for this sleeping PID 1 reaper.
            drop_privs_and_set_nproc(uid, limits.max_procs.saturating_add(1));

            // Spawn the target as PID 2 so Linux does NOT mark it SIGNAL_UNKILLABLE
            // (preserving SIGABRT, SIGXFSZ, SIGXCPU, and SIGPIPE behavior).
            let target_pid = clone_child();
            if target_pid < 0 {
                write_meta_and_exit(2, 214, 1);
            }
            if target_pid == 0 {
                apply_execution_rlimits(limits);
                libc::signal(libc::SIGPIPE, libc::SIG_DFL);
                if let Some(ref filter) = seccomp_filter {
                    if filter.install() != 0 {
                        write_meta_and_exit(2, 213, 1);
                    }
                }

                for attempt in 0..32u32 {
                    libc::execve(c_argv[0].as_ptr(), argv_ptrs.as_ptr(), env_ptrs.as_ptr());
                    let err = *libc::__errno_location();
                    if err == libc::ETXTBSY {
                        if attempt < 8 {
                            libc::sched_yield();
                        } else {
                            let ts = libc::timespec {
                                tv_sec: 0,
                                tv_nsec: 50_000,
                            };
                            libc::nanosleep(&ts, ptr::null_mut());
                        }
                        continue;
                    }
                    let code = if err == libc::ENOENT {
                        201
                    } else if err == libc::EACCES {
                        202
                    } else if err == libc::ENOEXEC {
                        203
                    } else {
                        204
                    };
                    write_meta_and_exit(3, code, 127);
                }
                write_meta_and_exit(3, 204, 127);
            }

            // Close stdio in PID 1 immediately so parent sees EOF when PID 2 exits.
            libc::close(libc::STDIN_FILENO);
            libc::close(libc::STDOUT_FILENO);
            libc::close(libc::STDERR_FILENO);

            let mut st: libc::c_int = 0;
            while libc::waitpid(target_pid, &mut st, 0) < 0 {
                if *libc::__errno_location() != libc::EINTR {
                    write_meta_and_exit(2, 214, 1);
                }
            }

            if libc::WIFSIGNALED(st) {
                let sig = libc::WTERMSIG(st) as u8;
                write_meta_and_exit(1, sig, 0);
            }
            if libc::WIFEXITED(st) {
                let code = libc::WEXITSTATUS(st) as u8;
                write_meta_and_exit(0, code, 0);
            }
            write_meta_and_exit(2, 214, 1);
        }
    }

    close_fd(in_rd);
    close_fd(out_wr);
    close_fd(err_wr);
    close_fd(meta_wr);

    collect_direct_child(
        child_pid,
        in_wr,
        out_rd,
        err_rd,
        meta_rd,
        stdin_bytes,
        limits,
        max_output_bytes,
        wall_start,
        sb.cgroup.as_ref(),
    )
}

/// Run the direct `cc1plus | as && mold` C++ compilation pipeline inside a SINGLE
/// `clone(CLONE_NEWPID)` sandbox (zero guardian process, zero g++, zero collect2, zero isolate.bin).
pub fn compile_cpp_direct_sandboxed(
    sb: &FastSandboxBox,
    tc: &DirectCppToolchain,
    std_flag: &str,
    pch_mode: DirectPchArg<'_>,
    use_gator_stl: bool,
    limits: &SandboxLimits,
    max_output_bytes: usize,
) -> Result<SandboxResult, String> {
    let c_box = CString::new("/box").unwrap();
    let uid = FIRST_UID + sb.id;

    let mut cc1_args: Vec<CString> = vec![
        tc.cc1plus.clone(),
        CString::new("-quiet").unwrap(),
    ];
    match pch_mode {
        DirectPchArg::None => {}
        DirectPchArg::IncludeDir(d) => {
            cc1_args.push(CString::new("-I").unwrap());
            cc1_args.push(path_to_cstring(d).ok_or("bad pch dir")?);
        }
        DirectPchArg::ForcedInclude(f) => {
            cc1_args.push(CString::new("-include").unwrap());
            cc1_args.push(path_to_cstring(f).ok_or("bad pch file")?);
        }
    }
    cc1_args.extend([
        CString::new("-imultiarch").unwrap(),
        tc.multiarch.clone(),
        CString::new("-D_GNU_SOURCE").unwrap(),
        CString::new("main.cpp").unwrap(),
        CString::new("-quiet").unwrap(),
        CString::new("-O0").unwrap(),
        CString::new(std_flag).unwrap(),
        CString::new("-g0").unwrap(),
        CString::new("-fno-ident").unwrap(),
        CString::new("-fno-stack-protector").unwrap(),
        CString::new("-fno-stack-clash-protection").unwrap(),
        CString::new("-fno-pie").unwrap(),
        CString::new("-ftrack-macro-expansion=0").unwrap(),
        CString::new("-fno-canonical-system-headers").unwrap(),
        CString::new("-o").unwrap(),
        CString::new("-").unwrap(),
    ]);
    let mut cc1_ptrs: Vec<*const libc::c_char> = cc1_args.iter().map(|s| s.as_ptr()).collect();
    cc1_ptrs.push(ptr::null());

    let mut as_args: Vec<CString> = vec![tc.as_bin.clone()];
    as_args.extend(tc.as_extra_args.iter().cloned());
    as_args.extend([
        CString::new("-o").unwrap(),
        CString::new("/tmp/main.o").unwrap(),
    ]);
    let mut as_ptrs: Vec<*const libc::c_char> = as_args.iter().map(|s| s.as_ptr()).collect();
    as_ptrs.push(ptr::null());

    let mut mold_args: Vec<CString> = vec![
        tc.mold_bin.clone(),
        CString::new("--no-fork").unwrap(),
        CString::new("--threads=1").unwrap(),
        CString::new("--build-id=none").unwrap(),
        CString::new("-s").unwrap(),
        CString::new("-z").unwrap(),
        CString::new("norelro").unwrap(),
        CString::new("--no-rosegment").unwrap(),
        CString::new("-dynamic-linker").unwrap(),
        tc.dyn_linker.clone(),
        tc.crt1.clone(),
        tc.crti.clone(),
        tc.crtbegin.clone(),
        tc.lib_gcc_flag.clone(),
        tc.lib_sys_flag.clone(),
        CString::new("/tmp/main.o").unwrap(),
    ];
    if use_gator_stl && tc.has_gator_stl {
        mold_args.push(CString::new("-L/usr/local/lib").unwrap());
        mold_args.push(CString::new("-lgator_stl").unwrap());
    }
    mold_args.extend([
        CString::new("-lstdc++").unwrap(),
        CString::new("-lm").unwrap(),
        CString::new("-lgcc_s").unwrap(),
        CString::new("-lgcc").unwrap(),
        CString::new("-lc").unwrap(),
        tc.crtend.clone(),
        tc.crtn.clone(),
        CString::new("-o").unwrap(),
        CString::new("/box/a.out").unwrap(),
    ]);
    let mut mold_ptrs: Vec<*const libc::c_char> = mold_args.iter().map(|s| s.as_ptr()).collect();
    mold_ptrs.push(ptr::null());

    let c_env = vec![
        CString::new("HOME=/tmp").unwrap(),
        CString::new("TMPDIR=/tmp").unwrap(),
        CString::new("PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin").unwrap(),
        CString::new("LANG=C.UTF-8").unwrap(),
    ];
    let mut env_ptrs: Vec<*const libc::c_char> = c_env.iter().map(|s| s.as_ptr()).collect();
    env_ptrs.push(ptr::null());

    let (out_rd, out_wr) = create_pipe()?;
    let (meta_rd, meta_wr) = create_pipe()?;
    let wall_start = Instant::now();

    let child_pid = unsafe { clone_newpid_locked() };
    if child_pid < 0 {
        close_fd(out_rd);
        close_fd(out_wr);
        close_fd(meta_rd);
        close_fd(meta_wr);
        return Err(format!("clone compile failed: {}", std::io::Error::last_os_error()));
    }

    if child_pid == 0 {
        unsafe {
            enter_namespaces_and_setup_fds(
                sb.mntns_fd,
                sb.netns_fd,
                sb.ipcns_fd,
                -1,
                out_wr,
                -1,
                meta_wr,
                true,
                c_box.as_ptr(),
            );
            drop_privs_and_set_nproc(uid, limits.max_procs.saturating_add(4));

            let mut pipe_fds = [0i32; 2];
            if libc::pipe(pipe_fds.as_mut_ptr()) != 0 {
                write_meta_and_exit(2, 214, 1);
            }

            let cc1_pid = clone_child();
            if cc1_pid < 0 {
                write_meta_and_exit(2, 214, 1);
            }
            if cc1_pid == 0 {
                apply_execution_rlimits(limits);
                libc::signal(libc::SIGPIPE, libc::SIG_DFL);
                libc::close(pipe_fds[0]);
                libc::dup2(pipe_fds[1], libc::STDOUT_FILENO);
                libc::close(pipe_fds[1]);
                libc::execve(cc1_args[0].as_ptr(), cc1_ptrs.as_ptr(), env_ptrs.as_ptr());
                libc::_exit(127);
            }

            let as_pid = clone_child();
            if as_pid < 0 {
                libc::kill(cc1_pid, libc::SIGKILL);
                write_meta_and_exit(2, 214, 1);
            }
            if as_pid == 0 {
                apply_execution_rlimits(limits);
                libc::signal(libc::SIGPIPE, libc::SIG_DFL);
                libc::close(pipe_fds[1]);
                libc::dup2(pipe_fds[0], libc::STDIN_FILENO);
                libc::close(pipe_fds[0]);
                libc::execve(as_args[0].as_ptr(), as_ptrs.as_ptr(), env_ptrs.as_ptr());
                libc::_exit(127);
            }

            libc::close(pipe_fds[0]);
            libc::close(pipe_fds[1]);

            let mut cc1_st: libc::c_int = 0;
            let mut as_st: libc::c_int = 0;
            while libc::waitpid(cc1_pid, &mut cc1_st, 0) < 0 {
                if *libc::__errno_location() != libc::EINTR {
                    break;
                }
            }
            while libc::waitpid(as_pid, &mut as_st, 0) < 0 {
                if *libc::__errno_location() != libc::EINTR {
                    break;
                }
            }

            if libc::WIFSIGNALED(cc1_st) {
                write_meta_and_exit(1, libc::WTERMSIG(cc1_st) as u8, 0);
            }
            if !libc::WIFEXITED(cc1_st) || libc::WEXITSTATUS(cc1_st) != 0 {
                let code = if libc::WIFEXITED(cc1_st) {
                    libc::WEXITSTATUS(cc1_st) as u8
                } else {
                    1
                };
                write_meta_and_exit(0, code, 0);
            }
            if libc::WIFSIGNALED(as_st) {
                write_meta_and_exit(1, libc::WTERMSIG(as_st) as u8, 0);
            }
            if !libc::WIFEXITED(as_st) || libc::WEXITSTATUS(as_st) != 0 {
                let code = if libc::WIFEXITED(as_st) {
                    libc::WEXITSTATUS(as_st) as u8
                } else {
                    1
                };
                write_meta_and_exit(0, code, 0);
            }

            let mold_pid = clone_child();
            if mold_pid < 0 {
                write_meta_and_exit(2, 214, 1);
            }
            if mold_pid == 0 {
                apply_execution_rlimits(limits);
                libc::signal(libc::SIGPIPE, libc::SIG_DFL);
                libc::execve(mold_args[0].as_ptr(), mold_ptrs.as_ptr(), env_ptrs.as_ptr());
                libc::_exit(127);
            }

            libc::close(libc::STDIN_FILENO);
            libc::close(libc::STDOUT_FILENO);
            libc::close(libc::STDERR_FILENO);

            let mut mold_st: libc::c_int = 0;
            while libc::waitpid(mold_pid, &mut mold_st, 0) < 0 {
                if *libc::__errno_location() != libc::EINTR {
                    write_meta_and_exit(2, 214, 1);
                }
            }
            if libc::WIFSIGNALED(mold_st) {
                write_meta_and_exit(1, libc::WTERMSIG(mold_st) as u8, 0);
            }
            if libc::WIFEXITED(mold_st) {
                write_meta_and_exit(0, libc::WEXITSTATUS(mold_st) as u8, 0);
            }
            write_meta_and_exit(2, 214, 1);
        }
    }

    close_fd(out_wr);
    close_fd(meta_wr);

    collect_direct_child(
        child_pid,
        -1,
        out_rd,
        -1,
        meta_rd,
        &[],
        limits,
        max_output_bytes,
        wall_start,
        None,
    )
}

pub enum DirectPchArg<'a> {
    None,
    IncludeDir(&'a Path),
    ForcedInclude(&'a Path),
}

#[allow(clippy::too_many_arguments)]
fn collect_direct_child(
    child_pid: libc::pid_t,
    in_wr: RawFd,
    out_rd: RawFd,
    err_rd: RawFd,
    meta_rd: RawFd,
    stdin_bytes: &[u8],
    limits: &SandboxLimits,
    max_output_bytes: usize,
    wall_start: Instant,
    cgroup: Option<&BoxCgroup>,
) -> Result<SandboxResult, String> {
    let pidfd = unsafe { libc::syscall(SYS_PIDFD_OPEN, child_pid, 0u32) as RawFd };

    set_nonblocking(out_rd);
    if err_rd >= 0 {
        set_nonblocking(err_rd);
    }
    if in_wr >= 0 {
        set_nonblocking(in_wr);
    }

    let mut out_buf = Vec::new();
    let mut err_buf = Vec::new();
    let mut stdin_pos = 0usize;
    let mut in_open = in_wr >= 0;
    let mut out_open = true;
    let mut err_open = err_rd >= 0;

    let deadline = wall_start + Duration::from_secs_f64(limits.wall_time_limit.max(0.2));
    let mut timed_out = false;
    let mut tmp = [0u8; 8192];

    let kill_box = |cg: Option<&BoxCgroup>| {
        if let Some(c) = cg {
            c.kill_all();
        }
        unsafe { libc::kill(child_pid, libc::SIGKILL) };
    };

    while in_open || out_open || err_open {
        let now = Instant::now();
        if now >= deadline {
            timed_out = true;
            kill_box(cgroup);
            break;
        }
        let rem_ms = (deadline - now).as_millis().min(50) as libc::c_int;

        let mut pfds = [libc::pollfd {
            fd: -1,
            events: 0,
            revents: 0,
        }; 3];
        let mut nfds = 0usize;
        let mut idx_in = usize::MAX;
        let mut idx_out = usize::MAX;
        let mut idx_err = usize::MAX;

        if in_open {
            idx_in = nfds;
            pfds[nfds] = libc::pollfd {
                fd: in_wr,
                events: libc::POLLOUT,
                revents: 0,
            };
            nfds += 1;
        }
        if out_open {
            idx_out = nfds;
            pfds[nfds] = libc::pollfd {
                fd: out_rd,
                events: libc::POLLIN,
                revents: 0,
            };
            nfds += 1;
        }
        if err_open {
            idx_err = nfds;
            pfds[nfds] = libc::pollfd {
                fd: err_rd,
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

        if idx_in != usize::MAX && pfds[idx_in].revents != 0 {
            if stdin_pos >= stdin_bytes.len() {
                close_fd(in_wr);
                in_open = false;
            } else {
                let n = unsafe {
                    libc::write(
                        in_wr,
                        stdin_bytes[stdin_pos..].as_ptr() as *const libc::c_void,
                        stdin_bytes.len() - stdin_pos,
                    )
                };
                if n > 0 {
                    stdin_pos += n as usize;
                    if stdin_pos >= stdin_bytes.len() {
                        close_fd(in_wr);
                        in_open = false;
                    }
                } else if n == 0 || unsafe { *libc::__errno_location() } != libc::EAGAIN {
                    close_fd(in_wr);
                    in_open = false;
                }
            }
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

        if idx_err != usize::MAX && pfds[idx_err].revents != 0 {
            loop {
                let n = unsafe {
                    libc::read(err_rd, tmp.as_mut_ptr() as *mut libc::c_void, tmp.len())
                };
                if n > 0 {
                    let n = n as usize;
                    if err_buf.len() < max_output_bytes {
                        let take = n.min(max_output_bytes - err_buf.len());
                        err_buf.extend_from_slice(&tmp[..take]);
                    }
                } else if n == 0 {
                    err_open = false;
                    break;
                } else {
                    let err = unsafe { *libc::__errno_location() };
                    if err == libc::EAGAIN || err == libc::EWOULDBLOCK {
                        break;
                    }
                    err_open = false;
                    break;
                }
            }
        }
    }

    if in_open {
        close_fd(in_wr);
    }
    close_fd(out_rd);
    close_fd(err_rd);

    // Zero-sleep event-driven wait via pidfd until PID 1 exits or wall deadline fires.
    let mut wstatus: libc::c_int = 0;
    let mut rusage: libc::rusage = unsafe { std::mem::zeroed() };
    let mut reaped = false;

    if !timed_out {
        if pidfd >= 0 {
            loop {
                let now = Instant::now();
                if now >= deadline {
                    timed_out = true;
                    kill_box(cgroup);
                    break;
                }
                let rem_ms = (deadline - now).as_millis().min(i32::MAX as u128) as libc::c_int;
                let mut pfd = libc::pollfd {
                    fd: pidfd,
                    events: libc::POLLIN,
                    revents: 0,
                };
                let pr = unsafe { libc::poll(&mut pfd, 1, rem_ms) };
                if pr < 0 {
                    if unsafe { *libc::__errno_location() } == libc::EINTR {
                        continue;
                    }
                    timed_out = true;
                    kill_box(cgroup);
                    break;
                }
                if pr == 0 {
                    timed_out = true;
                    kill_box(cgroup);
                }
                break;
            }
        } else {
            loop {
                let r = unsafe { libc::wait4(child_pid, &mut wstatus, libc::WNOHANG, &mut rusage) };
                if r == child_pid {
                    reaped = true;
                    break;
                }
                if r < 0 {
                    reaped = true;
                    break;
                }
                if Instant::now() >= deadline {
                    timed_out = true;
                    kill_box(cgroup);
                    break;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    }

    if !reaped {
        unsafe {
            while libc::wait4(child_pid, &mut wstatus, 0, &mut rusage) < 0 {
                if *libc::__errno_location() != libc::EINTR {
                    break;
                }
            }
        }
    }
    close_fd(pidfd);

    // Read the 2-byte status packet from PID 1 / PID 2 (non-blocking; EOF immediately).
    set_nonblocking(meta_rd);
    let mut meta = [0u8; 2];
    let mut meta_len = 0usize;
    while meta_len < 2 {
        let n = unsafe {
            libc::read(
                meta_rd,
                meta[meta_len..].as_mut_ptr() as *mut libc::c_void,
                2 - meta_len,
            )
        };
        if n > 0 {
            meta_len += n as usize;
        } else {
            break;
        }
    }
    close_fd(meta_rd);

    let wall_secs = wall_start.elapsed().as_secs_f64();
    let cpu_secs = (rusage.ru_utime.tv_sec as f64)
        + (rusage.ru_utime.tv_usec as f64 / 1_000_000.0)
        + (rusage.ru_stime.tv_sec as f64)
        + (rusage.ru_stime.tv_usec as f64 / 1_000_000.0);
    let mut max_rss_kb = rusage.ru_maxrss.max(0) as u64;

    // Only touch cgroup sysfs on abnormal exit (SIGKILL, timeout, or PID 1 crash)
    // so clean exit-0 runs pay zero cgroup sysfs syscalls.
    let abnormal = timed_out
        || meta_len != 2
        || (meta_len == 2 && meta[0] == 1 && meta[1] == 9)
        || libc::WIFSIGNALED(wstatus);
    if abnormal {
        if let Some(cg) = cgroup {
            cg.kill_all();
            if cg.check_and_consume_oom() {
                let peak = cg.read_peak_kb();
                if peak > max_rss_kb {
                    max_rss_kb = peak;
                }
                return Ok(SandboxResult {
                    stdout: out_buf,
                    stderr: err_buf,
                    exit_code: None,
                    exit_signal: Some(9),
                    cpu_secs,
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
            cpu_secs: limits.cpu_time_limit,
            wall_secs,
            max_rss_kb,
            status_code: "TO",
            message: Some("Time limit exceeded (wall clock)".to_string()),
        });
    }

    if cpu_secs > limits.cpu_time_limit + 0.001 {
        return Ok(SandboxResult {
            stdout: out_buf,
            stderr: err_buf,
            exit_code: None,
            exit_signal: Some(9),
            cpu_secs,
            wall_secs,
            max_rss_kb,
            status_code: "TO",
            message: Some("Time limit exceeded".to_string()),
        });
    }

    if meta_len == 2 {
        let kind = meta[0];
        let val = meta[1] as i32;
        match kind {
            0 => {
                let status_code = if val == 0 { "OK" } else { "RE" };
                return Ok(SandboxResult {
                    stdout: out_buf,
                    stderr: err_buf,
                    exit_code: Some(val),
                    exit_signal: None,
                    cpu_secs,
                    wall_secs,
                    max_rss_kb,
                    status_code,
                    message: if val == 0 {
                        None
                    } else {
                        Some(format!("Exited with status {val}"))
                    },
                });
            }
            1 => {
                let (status_code, msg) = if val == libc::SIGXCPU {
                    ("TO", Some("Time limit exceeded".to_string()))
                } else {
                    ("SG", Some(format!("Caught fatal signal {val}")))
                };
                return Ok(SandboxResult {
                    stdout: out_buf,
                    stderr: err_buf,
                    exit_code: None,
                    exit_signal: Some(val),
                    cpu_secs,
                    wall_secs,
                    max_rss_kb,
                    status_code,
                    message: msg,
                });
            }
            3 => {
                let msg = match val {
                    201 => "execve(program): No such file or directory",
                    202 => "execve(program): Permission denied",
                    203 => "execve(program): Exec format error",
                    _ => "execve(program): Execution failed",
                };
                return Ok(SandboxResult {
                    stdout: out_buf,
                    stderr: err_buf,
                    exit_code: Some(val),
                    exit_signal: None,
                    cpu_secs,
                    wall_secs,
                    max_rss_kb,
                    status_code: "XX",
                    message: Some(msg.to_string()),
                });
            }
            _ => {
                return Ok(SandboxResult {
                    stdout: out_buf,
                    stderr: err_buf,
                    exit_code: Some(val),
                    exit_signal: None,
                    cpu_secs,
                    wall_secs,
                    max_rss_kb,
                    status_code: "XX",
                    message: Some(format!("sandbox setup failed (code={val})")),
                });
            }
        }
    }

    if libc::WIFSIGNALED(wstatus) {
        let sig = libc::WTERMSIG(wstatus);
        let (status_code, msg) = if sig == libc::SIGXCPU {
            ("TO", Some("Time limit exceeded".to_string()))
        } else {
            ("SG", Some(format!("Caught fatal signal {sig}")))
        };
        return Ok(SandboxResult {
            stdout: out_buf,
            stderr: err_buf,
            exit_code: None,
            exit_signal: Some(sig),
            cpu_secs,
            wall_secs,
            max_rss_kb,
            status_code,
            message: msg,
        });
    }

    Ok(SandboxResult {
        stdout: out_buf,
        stderr: err_buf,
        exit_code: None,
        exit_signal: None,
        cpu_secs,
        wall_secs,
        max_rss_kb,
        status_code: "XX",
        message: Some("sandbox child exited without status".to_string()),
    })
}

fn setup_child_fds(in_rd: RawFd, out_wr: RawFd, err_wr: RawFd, merge_stderr: bool) {
    unsafe {
        if in_rd >= 0 {
            if libc::dup2(in_rd, libc::STDIN_FILENO) < 0 {
                write_meta_and_exit(2, 213, 1);
            }
            libc::close(in_rd);
        } else {
            let devnull = libc::open(b"/dev/null\0".as_ptr() as *const libc::c_char, libc::O_RDONLY);
            if devnull < 0 {
                write_meta_and_exit(2, 213, 1);
            }
            if libc::dup2(devnull, libc::STDIN_FILENO) < 0 {
                write_meta_and_exit(2, 213, 1);
            }
            if devnull > 2 {
                libc::close(devnull);
            }
        }
        if libc::dup2(out_wr, libc::STDOUT_FILENO) < 0 {
            write_meta_and_exit(2, 213, 1);
        }
        if merge_stderr {
            if libc::dup2(out_wr, libc::STDERR_FILENO) < 0 {
                write_meta_and_exit(2, 213, 1);
            }
        } else if err_wr >= 0 {
            if libc::dup2(err_wr, libc::STDERR_FILENO) < 0 {
                write_meta_and_exit(2, 213, 1);
            }
            libc::close(err_wr);
        }
        libc::close(out_wr);
    }
}

unsafe fn drop_privs_and_set_nproc(uid: u32, max_procs: u32) {
    if max_procs > 0 {
        let rl = libc::rlimit {
            rlim_cur: max_procs as u64,
            rlim_max: max_procs as u64,
        };
        if libc::setrlimit(libc::RLIMIT_NPROC, &rl) != 0 {
            write_meta_and_exit(2, 213, 1);
        }
    }
    // Use raw Linux syscalls rather than glibc wrappers: after raw SYS_clone,
    // glibc's NPTL SETXID barrier would spin waiting for parent threads.
    if libc::syscall(libc::SYS_setgroups, 0usize, 0usize) != 0 {
        write_meta_and_exit(2, 213, 1);
    }
    if libc::syscall(libc::SYS_setresgid, uid, uid, uid) != 0
        || libc::syscall(libc::SYS_setresuid, uid, uid, uid) != 0
    {
        write_meta_and_exit(2, 213, 1);
    }
    if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
        write_meta_and_exit(2, 213, 1);
    }
}

unsafe fn apply_execution_rlimits(limits: &SandboxLimits) {
    let set_rl = |res: libc::__rlimit_resource_t, soft: u64, hard: u64| {
        let rl = libc::rlimit {
            rlim_cur: soft,
            rlim_max: hard,
        };
        libc::setrlimit(res, &rl);
    };

    let cpu_soft = limits.cpu_time_limit.ceil().max(1.0) as u64;
    let cpu_hard =
        (limits.cpu_time_limit + limits.cpu_extra_time).ceil().max(cpu_soft as f64) as u64 + 1;
    set_rl(libc::RLIMIT_CPU, cpu_soft, cpu_hard);

    if limits.memory_limit_kb > 0 {
        let bytes = limits.memory_limit_kb.saturating_mul(1024);
        set_rl(libc::RLIMIT_AS, bytes, bytes);
    }
    if limits.stack_limit_kb > 0 {
        let bytes = limits.stack_limit_kb.saturating_mul(1024);
        set_rl(libc::RLIMIT_STACK, bytes, bytes);
    }
    if limits.max_file_size_kb > 0 {
        let bytes = limits.max_file_size_kb.saturating_mul(1024);
        set_rl(libc::RLIMIT_FSIZE, bytes, bytes);
    }
    if limits.max_open_files > 0 {
        set_rl(libc::RLIMIT_NOFILE, limits.max_open_files, limits.max_open_files);
    }
    set_rl(libc::RLIMIT_CORE, 0, 0);
}

pub(crate) fn create_pipe() -> Result<(RawFd, RawFd), String> {
    let mut fds = [0i32; 2];
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(format!("pipe2 failed: {}", std::io::Error::last_os_error()));
    }
    Ok((fds[0], fds[1]))
}

pub(crate) fn set_nonblocking(fd: RawFd) {
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags >= 0 {
            libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
    }
}

pub(crate) fn close_fd(fd: RawFd) {
    if fd >= 0 {
        unsafe { libc::close(fd) };
    }
}
