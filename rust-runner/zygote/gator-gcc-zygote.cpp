// gator-gcc-zygote.cpp
// Pure GCC 13 persistent fork-zygote plugin for gator-judge0-rs.
//
// Loaded into real `cc1plus` via `-fplugin=/usr/local/lib/gator_gcc_zygote.so`.
// `cc1plus` starts once, maps/relocates its precompiled header (.gch), initializes
// the RTL backend (`target_reinit()`), and parks inside `#pragma gator_zygote_fork`
// serving concurrent cold compiles over AF_UNIX SOCK_SEQPACKET (FD 3) via SCM_RIGHTS.
//
// Every compilation runs inside a freshly cloned PID/mount/net/IPC namespace under
// an unprivileged sandbox UID with PR_SET_NO_NEW_PRIVS and full RLIMITs, executing
// genuine GCC 13 `cc1plus | as && mold` with zero Clang differences and zero per-request
// `cc1plus` startup or PCH heap reload cost.

#include "gcc-plugin.h"
#include "plugin-version.h"
#include "c-family/c-common.h"
#include "c-family/c-pragma.h"
#include "cpplib.h"
#include "diagnostic-core.h"
#include "output.h"

#include <cerrno>
#include <chrono>
#include <csignal>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <fcntl.h>
#include <poll.h>
#include <sched.h>
#include <string>
#include <sys/prctl.h>
#include <sys/resource.h>
#include <sys/signalfd.h>
#include <sys/socket.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>
#include <vector>

int plugin_is_GPL_compatible;

extern void target_reinit(void);
extern "C" int malloc_trim(size_t);

#ifndef SYS_close_range
#define SYS_close_range 436
#endif

static constexpr int REQ_SOCK_FD = 3;

struct __attribute__((packed)) ZygoteRequest {
    uint32_t uid;
    uint8_t use_gator_stl; // 0 or 1
    uint8_t reserved1;
    uint16_t reserved2;
    uint32_t cpu_soft_secs;
    uint32_t cpu_hard_secs;
    uint32_t wall_ms;
    uint32_t max_procs;
    uint64_t memory_limit_kb;
    uint64_t stack_limit_kb;
    uint64_t max_file_size_kb;
    uint64_t max_open_files;
};

struct __attribute__((packed)) ZygoteReply {
    uint8_t status_kind; // 0 = exited, 1 = signaled, 2 = wall timeout, 3 = setup error
    uint8_t code_or_sig;
    uint16_t reserved;
    uint32_t reserved2;
    uint64_t cpu_us;
    uint64_t max_rss_kb;
};

struct ActiveJob {
    pid_t pid;
    int reply_fd;
    std::chrono::steady_clock::time_point deadline;
    bool timed_out;
};

struct LinkConfig {
    std::vector<std::string> as_args;
    std::vector<std::string> mold_prefix;
    std::vector<std::string> mold_suffix;
    bool has_gator_stl = false;
};

static bool g_in_worker = false;

static std::string run_cmd_trim(const char* cmd) {
    FILE* fp = popen(cmd, "r");
    if (!fp) return {};
    std::string out;
    char buf[1024];
    while (size_t n = fread(buf, 1, sizeof(buf), fp)) out.append(buf, n);
    pclose(fp);
    while (!out.empty() && (out.back() == '\n' || out.back() == '\r' || out.back() == ' ')) {
        out.pop_back();
    }
    return out;
}

static bool probe_link_config(LinkConfig& lc) {
    std::string libgcc = run_cmd_trim("/usr/bin/g++ -print-libgcc-file-name 2>/dev/null");
    std::string multiarch = run_cmd_trim("/usr/bin/g++ -print-multiarch 2>/dev/null");
    if (libgcc.empty() || multiarch.empty()) return false;
    size_t slash = libgcc.rfind('/');
    if (slash == std::string::npos) return false;
    std::string gcc_lib_dir = libgcc.substr(0, slash);
    std::string sys_lib_dir = "/usr/lib/" + multiarch;

#if defined(__aarch64__)
    std::string dyn_linker = "/lib/ld-linux-aarch64.so.1";
    lc.as_args = {"/usr/bin/as", "-EL", "-mabi=lp64", "-o", "/tmp/main.o"};
#elif defined(__x86_64__)
    std::string dyn_linker = "/lib64/ld-linux-x86-64.so.2";
    lc.as_args = {"/usr/bin/as", "--64", "-o", "/tmp/main.o"};
#else
    return false;
#endif

    lc.has_gator_stl = (access("/usr/local/lib/libgator_stl.so", R_OK) == 0);
    lc.mold_prefix = {
        "/usr/bin/mold",
        "--threads=1",
        "--build-id=none",
        "-z", "norelro",
        "--no-rosegment",
        "-dynamic-linker", dyn_linker,
        sys_lib_dir + "/crt1.o",
        sys_lib_dir + "/crti.o",
        gcc_lib_dir + "/crtbegin.o",
        "-L" + gcc_lib_dir,
        "-L" + sys_lib_dir,
        "/tmp/main.o",
    };
    lc.mold_suffix = {
        "-lstdc++",
        "-lm",
        "-lgcc_s",
        "-lgcc",
        "-lc",
        gcc_lib_dir + "/crtend.o",
        sys_lib_dir + "/crtn.o",
        "-o", "/box/a.out",
    };
    return true;
}

static void apply_rlimits(const ZygoteRequest& req) {
    auto set_rl = [](int res, uint64_t soft, uint64_t hard) {
        struct rlimit rl { soft, hard };
        setrlimit(res, &rl);
    };
    uint64_t cpu_s = req.cpu_soft_secs > 0 ? req.cpu_soft_secs : 15;
    uint64_t cpu_h = req.cpu_hard_secs > cpu_s ? req.cpu_hard_secs : (cpu_s + 1);
    set_rl(RLIMIT_CPU, cpu_s, cpu_h);
    if (req.memory_limit_kb > 0) {
        uint64_t bytes = req.memory_limit_kb * 1024ULL;
        set_rl(RLIMIT_AS, bytes, bytes);
    }
    if (req.stack_limit_kb > 0) {
        uint64_t bytes = req.stack_limit_kb * 1024ULL;
        set_rl(RLIMIT_STACK, bytes, bytes);
    }
    if (req.max_file_size_kb > 0) {
        uint64_t bytes = req.max_file_size_kb * 1024ULL;
        set_rl(RLIMIT_FSIZE, bytes, bytes);
    }
    if (req.max_open_files > 0) {
        set_rl(RLIMIT_NOFILE, req.max_open_files, req.max_open_files);
    }
    set_rl(RLIMIT_CORE, 0, 0);
}

static bool recv_request(int sock_fd, ZygoteRequest& req, int fds_out[5]) {
    struct iovec iov {};
    iov.iov_base = &req;
    iov.iov_len = sizeof(req);

    alignas(struct cmsghdr) char cbuf[CMSG_SPACE(sizeof(int) * 5)];
    std::memset(cbuf, 0, sizeof(cbuf));

    struct msghdr msg {};
    msg.msg_iov = &iov;
    msg.msg_iovlen = 1;
    msg.msg_control = cbuf;
    msg.msg_controllen = sizeof(cbuf);

    ssize_t n = recvmsg(sock_fd, &msg, MSG_CMSG_CLOEXEC);
    if (n <= 0 || (size_t)n != sizeof(req)) return false;

    int found = 0;
    for (struct cmsghdr* cm = CMSG_FIRSTHDR(&msg); cm; cm = CMSG_NXTHDR(&msg, cm)) {
        if (cm->cmsg_level == SOL_SOCKET && cm->cmsg_type == SCM_RIGHTS) {
            size_t cnt = (cm->cmsg_len - CMSG_LEN(0)) / sizeof(int);
            int* data = reinterpret_cast<int*>(CMSG_DATA(cm));
            for (size_t i = 0; i < cnt && found < 5; ++i) {
                fds_out[found++] = data[i];
            }
        }
    }
    if (found != 5) {
        for (int i = 0; i < found; ++i) close(fds_out[i]);
        return false;
    }
    return true;
}

static void send_reply_and_close(int reply_fd, const ZygoteReply& rep) {
    ssize_t _ = write(reply_fd, &rep, sizeof(rep));
    (void)_;
    close(reply_fd);
}

static void on_finish(void*, void*) {
    if (!g_in_worker) return;
    if (asm_out_file) {
        fflush(asm_out_file);
        fclose(asm_out_file);
        asm_out_file = nullptr;
    }
    fflush(stdout);
    fflush(stderr);
    int rc = seen_error() ? 1 : 0;
    _exit(rc);
}

static void handle_zygote_fork(cpp_reader* /*pfile*/) {
    static LinkConfig lc;
    if (!probe_link_config(lc)) {
        fprintf(stderr, "[gcc-zygote] failed to probe linker paths\n");
        _exit(2);
    }

    // Pre-initialize GCC RTL backend ONCE before fork() so every child skips ~6-8ms
    // of lazy initialize_rtl work, then release unused init heap pages back to OS.
    target_reinit();
    malloc_trim(0);

    // Signal readiness to gator-judge0-rs over REQ_SOCK_FD (FD 3).
    uint8_t ready = 1;
    if (write(REQ_SOCK_FD, &ready, 1) != 1) {
        _exit(3);
    }

    sigset_t mask;
    sigemptyset(&mask);
    sigaddset(&mask, SIGCHLD);
    sigprocmask(SIG_BLOCK, &mask, nullptr);
    signal(SIGPIPE, SIG_IGN);

    int sfd = signalfd(-1, &mask, SFD_NONBLOCK | SFD_CLOEXEC);
    if (sfd < 0) _exit(4);

    std::vector<ActiveJob> active;
    active.reserve(32);

    while (true) {
        int timeout_ms = -1;
        auto now = std::chrono::steady_clock::now();
        for (auto& job : active) {
            if (!job.timed_out) {
                auto rem = std::chrono::duration_cast<std::chrono::milliseconds>(job.deadline - now).count();
                if (rem <= 0) {
                    job.timed_out = true;
                    kill(job.pid, SIGKILL);
                    timeout_ms = 5;
                } else if (timeout_ms < 0 || rem < timeout_ms) {
                    timeout_ms = (int)rem;
                }
            }
        }

        struct pollfd pfds[2] = {
            {REQ_SOCK_FD, POLLIN, 0},
            {sfd, POLLIN, 0},
        };
        int pr = poll(pfds, 2, timeout_ms);
        if (pr < 0) {
            if (errno == EINTR) continue;
            break;
        }

        if (pfds[1].revents & POLLIN) {
            struct signalfd_siginfo info {};
            while (read(sfd, &info, sizeof(info)) > 0) {}
        }

        while (!active.empty()) {
            int wstatus = 0;
            struct rusage ru {};
            pid_t pid = wait4(-1, &wstatus, WNOHANG, &ru);
            if (pid <= 0) break;

            for (size_t i = 0; i < active.size(); ++i) {
                if (active[i].pid != pid) continue;
                ActiveJob job = active[i];
                active.erase(active.begin() + (ptrdiff_t)i);

                ZygoteReply rep {};
                rep.cpu_us = (uint64_t)ru.ru_utime.tv_sec * 1000000ULL + (uint64_t)ru.ru_utime.tv_usec +
                             (uint64_t)ru.ru_stime.tv_sec * 1000000ULL + (uint64_t)ru.ru_stime.tv_usec;
                rep.max_rss_kb = ru.ru_maxrss > 0 ? (uint64_t)ru.ru_maxrss : 0;

                if (job.timed_out) {
                    rep.status_kind = 2;
                    rep.code_or_sig = 9;
                } else if (WIFSIGNALED(wstatus)) {
                    rep.status_kind = 1;
                    rep.code_or_sig = (uint8_t)WTERMSIG(wstatus);
                } else if (WIFEXITED(wstatus)) {
                    int code = WEXITSTATUS(wstatus);
                    if (code >= 210 && code <= 214) {
                        rep.status_kind = 3;
                        rep.code_or_sig = (uint8_t)code;
                    } else if (code > 128) {
                        rep.status_kind = 1;
                        rep.code_or_sig = (uint8_t)(code - 128);
                    } else {
                        rep.status_kind = 0;
                        rep.code_or_sig = (uint8_t)code;
                    }
                } else {
                    rep.status_kind = 3;
                    rep.code_or_sig = 214;
                }
                send_reply_and_close(job.reply_fd, rep);
                break;
            }
        }

        if (pfds[0].revents & (POLLHUP | POLLERR)) {
            break;
        }
        if (pfds[0].revents & POLLIN) {
            ZygoteRequest req {};
            int fds[5] = {-1, -1, -1, -1, -1};
            if (!recv_request(REQ_SOCK_FD, req, fds)) {
                break;
            }
            int mntns_fd = fds[0];
            int netns_fd = fds[1];
            int ipcns_fd = fds[2];
            int out_wr = fds[3];
            int reply_wr = fds[4];

            pid_t child_pid = (pid_t)syscall(SYS_clone, (long)(CLONE_NEWPID | SIGCHLD), 0, 0, 0, 0);
            if (child_pid < 0) {
                close(mntns_fd);
                close(netns_fd);
                close(ipcns_fd);
                close(out_wr);
                ZygoteReply rep {};
                rep.status_kind = 3;
                rep.code_or_sig = 214;
                send_reply_and_close(reply_wr, rep);
                continue;
            }

            if (child_pid == 0) {
                // === PID 1 inside fresh sandbox PID namespace ===
                auto lift = [](int fd) -> int {
                    if (fd < 0) return -1;
                    if (fd < 16) {
                        int d = fcntl(fd, F_DUPFD, 16);
                        if (d < 0) _exit(213);
                        return d;
                    }
                    return fd;
                };
                int m = lift(mntns_fd);
                int n = lift(netns_fd);
                int p = lift(ipcns_fd);
                int o = lift(out_wr);

                if (dup2(m, 3) < 0 || dup2(n, 4) < 0 || dup2(p, 5) < 0 || dup2(o, 6) < 0) {
                    _exit(213);
                }

                // Close ALL inherited FDs >= 7 (including req_sock, sfd, dummy asm_out_file,
                // and any other active jobs' reply_wr FDs).
                if (syscall(SYS_close_range, 7U, ~0U, 0U) != 0) {
                    struct rlimit rl { 4096, 4096 };
                    getrlimit(RLIMIT_NOFILE, &rl);
                    int upper = rl.rlim_cur > 65536 ? 65536 : (int)rl.rlim_cur;
                    for (int fd = 7; fd < upper; ++fd) close(fd);
                }

                if (setns(3, CLONE_NEWNS) != 0) _exit(210);
                close(3);
                if (setns(4, CLONE_NEWNET) != 0) _exit(211);
                close(4);
                if (setns(5, CLONE_NEWIPC) != 0) _exit(212);
                close(5);

                if (chdir("/box") != 0) _exit(213);

                int devnull = open("/dev/null", O_RDONLY);
                if (devnull < 0) _exit(213);
                if (dup2(devnull, STDIN_FILENO) < 0) _exit(213);
                if (devnull > 2) close(devnull);
                if (dup2(6, STDOUT_FILENO) < 0 || dup2(6, STDERR_FILENO) < 0) _exit(213);
                close(6);

                sigset_t empty;
                sigemptyset(&empty);
                sigprocmask(SIG_SETMASK, &empty, nullptr);
                signal(SIGCHLD, SIG_DFL);
                signal(SIGPIPE, SIG_DFL);

                if (req.max_procs > 0) {
                    struct rlimit rl { (uint64_t)req.max_procs + 4ULL, (uint64_t)req.max_procs + 4ULL };
                    if (setrlimit(RLIMIT_NPROC, &rl) != 0) _exit(213);
                }
                if (syscall(SYS_setgroups, 0, nullptr) != 0) _exit(213);
                if (syscall(SYS_setresgid, req.uid, req.uid, req.uid) != 0 ||
                    syscall(SYS_setresuid, req.uid, req.uid, req.uid) != 0) {
                    _exit(213);
                }
                if (prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0) _exit(213);

                // Overlap real GCC 13 `cc1plus` -> pipe -> GNU `as` inside the sandbox!
                int asm_pipe[2];
                if (pipe(asm_pipe) != 0) _exit(214);

                const char* child_env[] = {
                    "HOME=/tmp",
                    "TMPDIR=/tmp",
                    "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
                    "LANG=C.UTF-8",
                    nullptr,
                };

                pid_t as_pid = (pid_t)syscall(SYS_clone, (long)SIGCHLD, 0, 0, 0, 0);
                if (as_pid < 0) _exit(214);
                if (as_pid == 0) {
                    apply_rlimits(req);
                    close(asm_pipe[1]);
                    dup2(asm_pipe[0], STDIN_FILENO);
                    close(asm_pipe[0]);
                    std::vector<char*> argv;
                    for (auto& s : lc.as_args) argv.push_back(const_cast<char*>(s.c_str()));
                    argv.push_back(nullptr);
                    execve(argv[0], argv.data(), const_cast<char* const*>(child_env));
                    _exit(127);
                }

                pid_t cc1_pid = (pid_t)syscall(SYS_clone, (long)SIGCHLD, 0, 0, 0, 0);
                if (cc1_pid < 0) {
                    kill(as_pid, SIGKILL);
                    _exit(214);
                }
                if (cc1_pid == 0) {
                    apply_rlimits(req);
                    close(asm_pipe[0]);
                    FILE* nf = fdopen(asm_pipe[1], "w");
                    if (!nf) _exit(214);
                    // Replace closed dummy asm_out_file with live pipe straight to `as`!
                    asm_out_file = nf;
                    g_in_worker = true;
                    // Return directly into GCC 13's parser to compile `#include "main.cpp"`!
                    return;
                }

                close(asm_pipe[0]);
                close(asm_pipe[1]);

                int cc1_st = 0, as_st = 0;
                while (waitpid(cc1_pid, &cc1_st, 0) < 0 && errno == EINTR) {}
                while (waitpid(as_pid, &as_st, 0) < 0 && errno == EINTR) {}

                if (WIFSIGNALED(cc1_st)) _exit(128 + (WTERMSIG(cc1_st) & 0x7f));
                if (!WIFEXITED(cc1_st) || WEXITSTATUS(cc1_st) != 0) {
                    _exit(WIFEXITED(cc1_st) ? (WEXITSTATUS(cc1_st) & 0x7f) : 1);
                }
                if (WIFSIGNALED(as_st)) _exit(128 + (WTERMSIG(as_st) & 0x7f));
                if (!WIFEXITED(as_st) || WEXITSTATUS(as_st) != 0) {
                    _exit(WIFEXITED(as_st) ? (WEXITSTATUS(as_st) & 0x7f) : 1);
                }

                // Link `/tmp/main.o` -> `/box/a.out` via `mold` (PID 4).
                pid_t mold_pid = (pid_t)syscall(SYS_clone, (long)SIGCHLD, 0, 0, 0, 0);
                if (mold_pid < 0) _exit(214);
                if (mold_pid == 0) {
                    apply_rlimits(req);
                    std::vector<char*> argv;
                    for (auto& s : lc.mold_prefix) argv.push_back(const_cast<char*>(s.c_str()));
                    if (req.use_gator_stl && lc.has_gator_stl) {
                        argv.push_back(const_cast<char*>("-L/usr/local/lib"));
                        argv.push_back(const_cast<char*>("-lgator_stl"));
                    }
                    for (auto& s : lc.mold_suffix) argv.push_back(const_cast<char*>(s.c_str()));
                    argv.push_back(nullptr);
                    execve(argv[0], argv.data(), const_cast<char* const*>(child_env));
                    _exit(127);
                }

                close(STDIN_FILENO);
                close(STDOUT_FILENO);
                close(STDERR_FILENO);

                int mold_st = 0;
                while (waitpid(mold_pid, &mold_st, 0) < 0 && errno == EINTR) {}
                if (WIFSIGNALED(mold_st)) _exit(128 + (WTERMSIG(mold_st) & 0x7f));
                if (WIFEXITED(mold_st)) _exit(WEXITSTATUS(mold_st) & 0x7f);
                _exit(1);
            }

            close(mntns_fd);
            close(netns_fd);
            close(ipcns_fd);
            close(out_wr);
            uint32_t wall = req.wall_ms < 200 ? 200 : req.wall_ms;
            active.push_back(ActiveJob{
                child_pid,
                reply_wr,
                std::chrono::steady_clock::now() + std::chrono::milliseconds(wall),
                false,
            });
        }
    }

    for (auto& job : active) {
        kill(job.pid, SIGKILL);
        close(job.reply_fd);
    }
    close(sfd);
    _exit(0);
}

static void register_my_pragmas(void*, void*) {
    // Register as an IMMEDIATE preprocessor pragma (not deferred) so libcpp
    // pauses and forks on line 1 BEFORE preprocessing line 2 (`#include "main.cpp"`).
    cpp_register_pragma(parse_in, nullptr, "gator_zygote_fork", handle_zygote_fork, false);
}

int plugin_init(struct plugin_name_args*, struct plugin_gcc_version* version) {
    if (!plugin_default_version_check(version, &gcc_version)) {
        return 1;
    }
    register_callback("gator_gcc_zygote", PLUGIN_PRAGMAS, register_my_pragmas, nullptr);
    register_callback("gator_gcc_zygote", PLUGIN_FINISH, on_finish, nullptr);
    return 0;
}
