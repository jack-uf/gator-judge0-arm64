// gator-boxd.c
// Minimal persistent PID-1 per-box exec helper for gator-judge0-rs.
//
// Spawned lazily once per sandbox box inside its persistent mount/net/IPC/PID
// namespaces, cgroup v2, unprivileged UID, PR_SET_DUMPABLE=0, PR_SET_NO_NEW_PRIVS,
// and pre-installed seccomp-bpf filter.
//
// Every subsequent student execution inherits the already-JIT-compiled seccomp-bpf
// filter across clone(SIGCHLD) with 0 us of kernel BPF verification or JIT overhead,
// and skips per-run setns/chdir/uid-drop/CLONE_NEWPID setup.

#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <sched.h>
#include <signal.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <sys/prctl.h>
#include <sys/resource.h>
#include <sys/socket.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#define SOCK_FD 3
#define MAX_PAYLOAD 65536
#define MAX_ARGS 256
#define MAX_ENVS 256

struct __attribute__((packed)) BoxdReqHeader {
    uint32_t cpu_soft_secs;
    uint32_t cpu_hard_secs;
    uint32_t max_procs;
    uint8_t has_stdin;
    uint8_t merge_stderr;
    uint16_t argc;
    uint16_t envc;
    uint16_t reserved;
    uint64_t memory_limit_kb;
    uint64_t stack_limit_kb;
    uint64_t max_file_size_kb;
    uint64_t max_open_files;
};

struct __attribute__((packed)) BoxdReply {
    uint8_t kind;        // 0 = exited, 1 = signaled, 2 = setup err, 3 = exec err
    uint8_t code_or_sig;
    uint16_t reserved;
    uint32_t reserved2;
    uint64_t cpu_us;
    uint64_t max_rss_kb;
};

static void set_rl(int resource, uint64_t soft, uint64_t hard) {
    struct rlimit rl;
    rl.rlim_cur = (rlim_t)soft;
    rl.rlim_max = (rlim_t)hard;
    syscall(SYS_prlimit64, 0, resource, &rl, NULL);
}

static void apply_limits(const struct BoxdReqHeader *h) {
    uint64_t cpu_s = h->cpu_soft_secs > 0 ? h->cpu_soft_secs : 1;
    uint64_t cpu_h = h->cpu_hard_secs > cpu_s ? h->cpu_hard_secs : (cpu_s + 1);
    set_rl(RLIMIT_CPU, cpu_s, cpu_h);

    if (h->memory_limit_kb > 0) {
        uint64_t bytes = h->memory_limit_kb * 1024ULL;
        set_rl(RLIMIT_AS, bytes, bytes);
    }
    if (h->stack_limit_kb > 0) {
        uint64_t bytes = h->stack_limit_kb * 1024ULL;
        set_rl(RLIMIT_STACK, bytes, bytes);
    }
    if (h->max_file_size_kb > 0) {
        uint64_t bytes = h->max_file_size_kb * 1024ULL;
        set_rl(RLIMIT_FSIZE, bytes, bytes);
    }
    if (h->max_open_files > 0) {
        set_rl(RLIMIT_NOFILE, h->max_open_files, h->max_open_files);
    }
    if (h->max_procs > 0) {
        // Reserve 1 slot for this sleeping PID 1 helper (same UID) so student
        // processes get the requested max_procs concurrency.
        uint64_t nproc = (uint64_t)h->max_procs + 1ULL;
        set_rl(RLIMIT_NPROC, nproc, nproc);
    }
    set_rl(RLIMIT_CORE, 0, 0);
}

static int parse_strings(char *buf, size_t len, size_t *off, uint16_t count, char **out, size_t max_out) {
    if (count > max_out) return -1;
    for (uint16_t i = 0; i < count; ++i) {
        if (*off >= len) return -1;
        out[i] = buf + *off;
        void *nul = memchr(buf + *off, '\0', len - *off);
        if (!nul) return -1;
        *off = (size_t)((char *)nul - buf) + 1;
    }
    out[count] = NULL;
    return 0;
}

int main(void) {
    // Prevent same-UID student processes from inspecting PID 1 even if /proc existed.
    prctl(PR_SET_DUMPABLE, 0, 0, 0, 0);
    signal(SIGPIPE, SIG_IGN);

    // Ensure SOCK_FD is CLOEXEC so student PID 2 never inherits the control socket.
    fcntl(SOCK_FD, F_SETFD, FD_CLOEXEC);

    int devnull_fd = open("/dev/null", O_RDONLY | O_CLOEXEC);
    if (devnull_fd < 0) _exit(213);

    static unsigned char msg_buf[sizeof(struct BoxdReqHeader) + MAX_PAYLOAD];
    char *argv_ptrs[MAX_ARGS + 1];
    char *env_ptrs[MAX_ENVS + 1];

    // Signal readiness to parent gator-judge0-rs.
    uint8_t ready = 1;
    if (write(SOCK_FD, &ready, 1) != 1) _exit(213);

    for (;;) {
        struct iovec iov;
        iov.iov_base = msg_buf;
        iov.iov_len = sizeof(msg_buf);

        union {
            struct cmsghdr align;
            char buf[CMSG_SPACE(sizeof(int) * 3)];
        } cbuf;
        memset(&cbuf, 0, sizeof(cbuf));

        struct msghdr msg;
        memset(&msg, 0, sizeof(msg));
        msg.msg_iov = &iov;
        msg.msg_iovlen = 1;
        msg.msg_control = cbuf.buf;
        msg.msg_controllen = sizeof(cbuf.buf);

        ssize_t n = recvmsg(SOCK_FD, &msg, MSG_CMSG_CLOEXEC);
        if (n <= 0) {
            if (n < 0 && errno == EINTR) continue;
            break;
        }

        int fds[3] = {-1, -1, -1};
        int nfds = 0;
        for (struct cmsghdr *cm = CMSG_FIRSTHDR(&msg); cm != NULL; cm = CMSG_NXTHDR(&msg, cm)) {
            if (cm->cmsg_level == SOL_SOCKET && cm->cmsg_type == SCM_RIGHTS) {
                size_t cnt = (cm->cmsg_len - CMSG_LEN(0)) / sizeof(int);
                int *data = (int *)CMSG_DATA(cm);
                for (size_t i = 0; i < cnt && nfds < 3; ++i) {
                    fds[nfds++] = data[i];
                }
            }
        }

        struct BoxdReply rep;
        memset(&rep, 0, sizeof(rep));

        if ((size_t)n < sizeof(struct BoxdReqHeader)) {
            for (int i = 0; i < nfds; ++i) close(fds[i]);
            rep.kind = 2;
            rep.code_or_sig = 213;
            ssize_t _ = write(SOCK_FD, &rep, sizeof(rep));
            (void)_;
            continue;
        }

        struct BoxdReqHeader hdr;
        memcpy(&hdr, msg_buf, sizeof(hdr));

        int expected_fds = 1 + (hdr.has_stdin ? 1 : 0) + (hdr.merge_stderr ? 0 : 1);
        if (nfds != expected_fds || hdr.argc == 0 || hdr.argc > MAX_ARGS || hdr.envc > MAX_ENVS) {
            for (int i = 0; i < nfds; ++i) close(fds[i]);
            rep.kind = 2;
            rep.code_or_sig = 213;
            ssize_t _ = write(SOCK_FD, &rep, sizeof(rep));
            (void)_;
            continue;
        }

        int fi = 0;
        int in_fd = hdr.has_stdin ? fds[fi++] : devnull_fd;
        int out_fd = fds[fi++];
        int err_fd = hdr.merge_stderr ? out_fd : fds[fi++];

        char *payload = (char *)(msg_buf + sizeof(hdr));
        size_t payload_len = (size_t)n - sizeof(hdr);
        size_t off = 0;
        if (parse_strings(payload, payload_len, &off, hdr.argc, argv_ptrs, MAX_ARGS) != 0 ||
            parse_strings(payload, payload_len, &off, hdr.envc, env_ptrs, MAX_ENVS) != 0) {
            for (int i = 0; i < nfds; ++i) close(fds[i]);
            rep.kind = 2;
            rep.code_or_sig = 213;
            ssize_t _ = write(SOCK_FD, &rep, sizeof(rep));
            (void)_;
            continue;
        }

        // Internal tiny pipe to report execve() errno accurately without colliding
        // with student exit codes (0..255).
        int exec_pipe[2] = {-1, -1};
        if (pipe2(exec_pipe, O_CLOEXEC) != 0) {
            for (int i = 0; i < nfds; ++i) close(fds[i]);
            rep.kind = 2;
            rep.code_or_sig = 214;
            ssize_t _ = write(SOCK_FD, &rep, sizeof(rep));
            (void)_;
            continue;
        }

        pid_t pid = (pid_t)syscall(SYS_clone, (long)SIGCHLD, 0, 0, 0, 0);
        if (pid < 0) {
            close(exec_pipe[0]);
            close(exec_pipe[1]);
            for (int i = 0; i < nfds; ++i) close(fds[i]);
            rep.kind = 2;
            rep.code_or_sig = 214;
            ssize_t _ = write(SOCK_FD, &rep, sizeof(rep));
            (void)_;
            continue;
        }

        if (pid == 0) {
            // === PID 2 (student process) ===
            // Already inside mount/net/IPC/PID namespaces, cgroup v2, dropped UID,
            // PR_SET_NO_NEW_PRIVS, and inherited pre-JIT-compiled seccomp-bpf filter!
            if (dup2(in_fd, STDIN_FILENO) < 0 ||
                dup2(out_fd, STDOUT_FILENO) < 0 ||
                dup2(err_fd, STDERR_FILENO) < 0) {
                uint8_t err_code = 213;
                ssize_t _ = write(exec_pipe[1], &err_code, 1);
                (void)_;
                _exit(127);
            }
            // All control/pipe FDs >= 3 have CLOEXEC; close received pipe FDs eagerly
            // so student code starts with clean FDs 0, 1, 2 only.
            for (int i = 0; i < nfds; ++i) {
                if (fds[i] > 2) close(fds[i]);
            }
            close(exec_pipe[0]);

            apply_limits(&hdr);
            signal(SIGPIPE, SIG_DFL);

            for (int attempt = 0; attempt < 32; ++attempt) {
                execve(argv_ptrs[0], argv_ptrs, env_ptrs);
                int e = errno;
                if (e == ETXTBSY) {
                    if (attempt < 8) {
                        sched_yield();
                    } else {
                        struct timespec ts = {0, 50000};
                        nanosleep(&ts, NULL);
                    }
                    continue;
                }
                uint8_t code = (e == ENOENT) ? 201 :
                               (e == EACCES) ? 202 :
                               (e == ENOEXEC) ? 203 : 204;
                ssize_t _ = write(exec_pipe[1], &code, 1);
                (void)_;
                _exit(127);
            }
            uint8_t code = 204;
            ssize_t _ = write(exec_pipe[1], &code, 1);
            (void)_;
            _exit(127);
        }

        // Parent (PID 1): immediately close transferred stdio pipe FDs so the host
        // sees EOF the instant PID 2 exits, and close exec_pipe write end.
        for (int i = 0; i < nfds; ++i) close(fds[i]);
        close(exec_pipe[1]);

        uint8_t exec_err = 0;
        ssize_t en = read(exec_pipe[0], &exec_err, 1);
        close(exec_pipe[0]);

        int st = 0;
        struct rusage ru;
        memset(&ru, 0, sizeof(ru));
        while (wait4(pid, &st, 0, &ru) < 0 && errno == EINTR) {}

        // Deterministically kill and synchronously reap any detached grandchildren left
        // inside this PID namespace (kill(-1, SIGKILL) never kills PID 1; waitpid(-1, 0)
        // returns ECHILD immediately when no orphans exist).
        kill(-1, SIGKILL);
        for (;;) {
            pid_t r = waitpid(-1, NULL, 0);
            if (r > 0) continue;
            if (r < 0 && errno == EINTR) continue;
            break;
        }

        rep.cpu_us = (uint64_t)ru.ru_utime.tv_sec * 1000000ULL + (uint64_t)ru.ru_utime.tv_usec +
                     (uint64_t)ru.ru_stime.tv_sec * 1000000ULL + (uint64_t)ru.ru_stime.tv_usec;
        rep.max_rss_kb = ru.ru_maxrss > 0 ? (uint64_t)ru.ru_maxrss : 0;

        if (en == 1 && exec_err != 0) {
            rep.kind = (exec_err == 213) ? 2 : 3;
            rep.code_or_sig = exec_err;
        } else if (WIFSIGNALED(st)) {
            rep.kind = 1;
            rep.code_or_sig = (uint8_t)WTERMSIG(st);
        } else if (WIFEXITED(st)) {
            rep.kind = 0;
            rep.code_or_sig = (uint8_t)WEXITSTATUS(st);
        } else {
            rep.kind = 2;
            rep.code_or_sig = 214;
        }

        if (write(SOCK_FD, &rep, sizeof(rep)) != (ssize_t)sizeof(rep)) {
            break;
        }
    }

    kill(-1, SIGKILL);
    close(devnull_fd);
    close(SOCK_FD);
    _exit(0);
}
