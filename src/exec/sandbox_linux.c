#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <linux/audit.h>
#include <linux/filter.h>
#include <linux/if.h>
#include <linux/seccomp.h>
#include <poll.h>
#include <sched.h>
#include <signal.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/prctl.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#ifndef __NR_landlock_create_ruleset
#define __NR_landlock_create_ruleset 444
#endif
#ifndef __NR_landlock_add_rule
#define __NR_landlock_add_rule 445
#endif
#ifndef __NR_landlock_restrict_self
#define __NR_landlock_restrict_self 446
#endif
#ifndef SECCOMP_RET_KILL_PROCESS
#define SECCOMP_RET_KILL_PROCESS 0x80000000U
#endif

#if defined(__x86_64__)
#define WELD_AUDIT_ARCH AUDIT_ARCH_X86_64
#elif defined(__aarch64__)
#define WELD_AUDIT_ARCH AUDIT_ARCH_AARCH64
#else
#error "unsupported Linux architecture"
#endif

#define LL_CREATE_VERSION (1U << 0)
#define LL_RULE_PATH_BENEATH 1
#define LL_FS_EXECUTE     (1ULL << 0)
#define LL_FS_WRITE_FILE  (1ULL << 1)
#define LL_FS_READ_FILE   (1ULL << 2)
#define LL_FS_READ_DIR    (1ULL << 3)
#define LL_FS_REFER       (1ULL << 13)
#define LL_FS_TRUNCATE    (1ULL << 14)
#define LL_FS_IOCTL_DEV   (1ULL << 15)
#define LL_FS_V1_ALL      ((1ULL << 13) - 1)
#define LL_FS_FILE_ONLY   (LL_FS_EXECUTE | LL_FS_WRITE_FILE | LL_FS_READ_FILE | LL_FS_TRUNCATE | LL_FS_IOCTL_DEV)
#define LL_SCOPE_ALL      ((1ULL << 0) | (1ULL << 1))
#define MAX_STREAM_BYTES  (134217728ULL)

enum {
    STAGE_RULESET = 1,
    STAGE_RULE = 2,
    STAGE_PIPE = 3,
    STAGE_FORK = 4,
    STAGE_ALLOC = 5,
    STAGE_UNSHARE = 6,
    STAGE_UIDMAP = 7,
    STAGE_LOOPBACK = 8,
    STAGE_NNP = 9,
    STAGE_SECCOMP = 10,
    STAGE_RESTRICT = 11,
    STAGE_STDIO = 12,
    STAGE_CHDIR = 13,
    STAGE_EXEC = 14,
};

struct ll_ruleset_attr {
    uint64_t handled_access_fs;
    uint64_t handled_access_net;
    uint64_t scoped;
};

struct ll_path_beneath_attr {
    uint64_t allowed_access;
    int32_t parent_fd;
} __attribute__((packed));

struct weld_sandbox_out {
    int32_t exit_kind;
    int32_t exit_code;
    int32_t err_stage;
    int32_t err_no;
    uint64_t stdout_len;
    uint64_t stderr_len;
};

struct child_err {
    int32_t stage;
    int32_t err_no;
};

struct overflow_buf {
    uint8_t *out;
    size_t out_len;
    uint8_t *err;
    size_t err_len;
};

struct stream_buf {
    uint8_t *inline_ptr;
    size_t inline_cap;
    uint8_t *heap;
    size_t heap_cap;
    size_t len;
};

static long ll_abi_fs(uint64_t *fs_out, uint64_t *scoped_out, size_t *sz_out) {
    long abi = syscall(__NR_landlock_create_ruleset, NULL, 0, LL_CREATE_VERSION);
    if (abi < 1) return -1;
    uint64_t fs = LL_FS_V1_ALL;
    if (abi >= 2) fs |= LL_FS_REFER;
    if (abi >= 3) fs |= LL_FS_TRUNCATE;
    if (abi >= 5) fs |= LL_FS_IOCTL_DEV;
    *fs_out = fs;
    *scoped_out = (abi >= 6) ? LL_SCOPE_ALL : 0;
    *sz_out = (abi >= 6) ? 24 : 16;
    return abi;
}

static int add_rule(int rs_fd, const char *path, uint64_t access, uint64_t abi_fs) {
    int fd = open(path, O_PATH | O_CLOEXEC);
    if (fd < 0) return (errno == ENOENT || errno == ENOTDIR || errno == ENXIO) ? 0 : -1;
    struct stat st;
    if (fstat(fd, &st) != 0) {
        int e = errno;
        close(fd);
        errno = e;
        return -1;
    }
    if (!S_ISDIR(st.st_mode) && !S_ISREG(st.st_mode) && !S_ISCHR(st.st_mode) && !S_ISBLK(st.st_mode)) {
        close(fd);
        return 0;
    }
    uint64_t rights = access & abi_fs;
    if (!S_ISDIR(st.st_mode)) rights &= LL_FS_FILE_ONLY;
    int rc = 0;
    if (rights != 0) {
        struct ll_path_beneath_attr attr = { .allowed_access = rights, .parent_fd = fd };
        rc = (int)syscall(__NR_landlock_add_rule, rs_fd, LL_RULE_PATH_BENEATH, &attr, 0);
    }
    int e = errno;
    close(fd);
    errno = e;
    return rc;
}

static int add_rules_buf(int rs_fd, const uint8_t *buf, size_t len, uint64_t access, uint64_t abi_fs) {
    size_t i = 0;
    while (i < len) {
        const char *p = (const char *)(buf + i);
        size_t n = strnlen(p, len - i);
        if (n > 0 && add_rule(rs_fd, p, access, abi_fs) != 0) return -1;
        i += n + 1;
    }
    return 0;
}

static char **parse_nul_vec(const uint8_t *buf, size_t len) {
    if (len > 0 && (!buf || buf[len - 1] != 0)) return NULL;
    size_t count = 0;
    for (size_t i = 0; i < len; i++) {
        if (buf[i] == 0) count++;
    }
    char **vec = (char **)malloc((count + 1) * sizeof(char *));
    if (!vec) return NULL;
    size_t idx = 0;
    size_t i = 0;
    while (i < len) {
        char *p = (char *)(buf + i);
        size_t n = strnlen(p, len - i);
        vec[idx++] = p;
        i += n + 1;
    }
    vec[idx] = NULL;
    return vec;
}

static int write_proc_file(const char *path, const char *data, size_t len) {
    int fd = open(path, O_WRONLY | O_CLOEXEC);
    if (fd < 0) return -1;
    ssize_t n = write(fd, data, len);
    int e = errno;
    close(fd);
    errno = e;
    return (n == (ssize_t)len) ? 0 : -1;
}

static int setup_userns(const char *uid_buf, size_t uid_len, const char *gid_buf, size_t gid_len) {
    if (write_proc_file("/proc/self/setgroups", "deny\n", 5) != 0 && errno != ENOENT) return -1;
    if (write_proc_file("/proc/self/uid_map", uid_buf, uid_len) != 0) return -1;
    if (write_proc_file("/proc/self/gid_map", gid_buf, gid_len) != 0) return -1;
    return 0;
}

static int bring_up_lo(void) {
    int s = socket(AF_INET, SOCK_DGRAM | SOCK_CLOEXEC, 0);
    if (s < 0) return -1;
    struct ifreq ifr;
    memset(&ifr, 0, sizeof(ifr));
    ifr.ifr_name[0] = 'l';
    ifr.ifr_name[1] = 'o';
    int rc = ioctl(s, SIOCGIFFLAGS, &ifr);
    if (rc == 0) {
        ifr.ifr_flags |= (IFF_UP | IFF_RUNNING);
        rc = ioctl(s, SIOCSIFFLAGS, &ifr);
    }
    int e = errno;
    close(s);
    errno = e;
    return rc;
}

static int install_seccomp(void) {
    struct sock_filter filter[] = {
        BPF_STMT(BPF_LD | BPF_W | BPF_ABS, (uint32_t)offsetof(struct seccomp_data, arch)),
        BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, WELD_AUDIT_ARCH, 1, 0),
        BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_KILL_PROCESS),
        BPF_STMT(BPF_LD | BPF_W | BPF_ABS, (uint32_t)offsetof(struct seccomp_data, nr)),
        BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, __NR_socket, 0, 4),
        BPF_STMT(BPF_LD | BPF_W | BPF_ABS, (uint32_t)offsetof(struct seccomp_data, args[0])),
        BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, AF_UNIX, 2, 0),
        BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, AF_NETLINK, 1, 0),
        BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ERRNO | EACCES),
        BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ALLOW),
    };
    struct sock_fprog prog = { .len = (unsigned short)(sizeof(filter) / sizeof(filter[0])), .filter = filter };
    return prctl(PR_SET_SECCOMP, SECCOMP_MODE_FILTER, &prog);
}

static void child_fail(int err_fd, int32_t stage, int32_t err_no) {
    struct child_err ce = { stage, err_no };
    ssize_t unused = write(err_fd, &ce, sizeof(ce));
    (void)unused;
    _exit(127);
}

static uint64_t mono_ns(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (uint64_t)ts.tv_sec * 1000000000ULL + (uint64_t)ts.tv_nsec;
}

static void stream_append(struct stream_buf *sb, const uint8_t *data, size_t n) {
    if (sb->len >= MAX_STREAM_BYTES) return;
    size_t keep = (size_t)(MAX_STREAM_BYTES - sb->len);
    if (n > keep) n = keep;
    if (!sb->heap && sb->len + n <= sb->inline_cap) {
        memcpy(sb->inline_ptr + sb->len, data, n);
        sb->len += n;
        return;
    }
    size_t need = sb->len + n;
    if (need > sb->heap_cap) {
        size_t cap = sb->heap_cap ? sb->heap_cap : 8192;
        while (cap < need) cap = (cap > MAX_STREAM_BYTES / 2) ? (size_t)MAX_STREAM_BYTES : cap * 2;
        uint8_t *next = (uint8_t *)realloc(sb->heap, cap);
        if (!next) return;
        if (!sb->heap && sb->len > 0) memcpy(next, sb->inline_ptr, sb->len);
        sb->heap = next;
        sb->heap_cap = cap;
    }
    memcpy(sb->heap + sb->len, data, n);
    sb->len += n;
}

static int drain_fd(int fd, struct stream_buf *sb) {
    uint8_t tmp[4096];
    for (;;) {
        ssize_t n = read(fd, tmp, sizeof(tmp));
        if (n > 0) {
            stream_append(sb, tmp, (size_t)n);
        } else if (n == 0) {
            return 1;
        } else if (errno == EAGAIN || errno == EWOULDBLOCK) {
            return 0;
        } else if (errno != EINTR) {
            return 1;
        }
    }
}

static uint64_t fail_out(struct weld_sandbox_out *out, int32_t stage, int32_t err_no) {
    out->exit_kind = 3;
    out->err_stage = stage;
    out->err_no = err_no;
    return 0;
}

int32_t weld_sandbox_probe(void) {
    char uid_buf[64], gid_buf[64];
    int uid_len = snprintf(uid_buf, sizeof(uid_buf), "%u %u 1\n", (unsigned)geteuid(), (unsigned)geteuid());
    int gid_len = snprintf(gid_buf, sizeof(gid_buf), "%u %u 1\n", (unsigned)getegid(), (unsigned)getegid());
    pid_t pid = fork();
    if (pid < 0) return 0;
    if (pid == 0) {
        int bits = 0;
        if (unshare(CLONE_NEWUSER | CLONE_NEWNET | CLONE_NEWIPC | CLONE_NEWUTS) == 0 &&
            setup_userns(uid_buf, (size_t)uid_len, gid_buf, (size_t)gid_len) == 0 &&
            bring_up_lo() == 0) {
            bits |= 2;
        }
        uint64_t fs = 0, scoped = 0;
        size_t sz = 0;
        if (ll_abi_fs(&fs, &scoped, &sz) >= 1 && prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) == 0) {
            struct ll_ruleset_attr attr = { fs, 0, scoped };
            int rs = (int)syscall(__NR_landlock_create_ruleset, &attr, sz, 0);
            if (rs >= 0) {
                if (install_seccomp() == 0 && syscall(__NR_landlock_restrict_self, rs, 0) == 0) bits |= 1;
                close(rs);
            }
        }
        _exit(bits);
    }
    int status = 0;
    while (waitpid(pid, &status, 0) < 0 && errno == EINTR) {}
    return WIFEXITED(status) ? WEXITSTATUS(status) : 0;
}

uint64_t weld_sandbox_run(
    const uint8_t *prog_ptr, size_t prog_len,
    const uint8_t *cwd_ptr, size_t cwd_len,
    const uint8_t *argv_ptr, size_t argv_len,
    const uint8_t *envp_ptr, size_t envp_len,
    const uint8_t *ro_exec_ptr, size_t ro_exec_len,
    const uint8_t *ro_ptr, size_t ro_len,
    const uint8_t *dev_rw_ptr, size_t dev_rw_len,
    const uint8_t *rw_exec_ptr, size_t rw_exec_len,
    uint64_t timeout_ns,
    int32_t loopback,
    uint8_t *inline_out, size_t inline_out_cap,
    uint8_t *inline_err, size_t inline_err_cap,
    struct weld_sandbox_out *out
) {
    memset(out, 0, sizeof(*out));
    if (!prog_ptr || prog_len == 0 || prog_ptr[prog_len - 1] != 0 || !cwd_ptr || cwd_len == 0 || cwd_ptr[cwd_len - 1] != 0) {
        return fail_out(out, STAGE_ALLOC, EINVAL);
    }
    uint64_t abi_fs = 0, scoped = 0;
    size_t attr_sz = 0;
    if (ll_abi_fs(&abi_fs, &scoped, &attr_sz) < 1) return fail_out(out, STAGE_RULESET, errno ? errno : ENOSYS);
    struct ll_ruleset_attr attr = { abi_fs, 0, scoped };
    int rs_fd = (int)syscall(__NR_landlock_create_ruleset, &attr, attr_sz, 0);
    if (rs_fd < 0) return fail_out(out, STAGE_RULESET, errno);
    fcntl(rs_fd, F_SETFD, FD_CLOEXEC);
    uint64_t ro_exec_m = LL_FS_READ_FILE | LL_FS_READ_DIR | LL_FS_EXECUTE;
    uint64_t ro_m = LL_FS_READ_FILE | LL_FS_READ_DIR;
    uint64_t dev_m = LL_FS_READ_FILE | LL_FS_WRITE_FILE | LL_FS_IOCTL_DEV;
    if (add_rules_buf(rs_fd, ro_exec_ptr, ro_exec_len, ro_exec_m, abi_fs) != 0 ||
        add_rules_buf(rs_fd, ro_ptr, ro_len, ro_m, abi_fs) != 0 ||
        add_rules_buf(rs_fd, dev_rw_ptr, dev_rw_len, dev_m, abi_fs) != 0 ||
        add_rules_buf(rs_fd, rw_exec_ptr, rw_exec_len, abi_fs, abi_fs) != 0) {
        int e = errno;
        close(rs_fd);
        return fail_out(out, STAGE_RULE, e);
    }
    char **argv = parse_nul_vec(argv_ptr, argv_len);
    char **envp = parse_nul_vec(envp_ptr, envp_len);
    if (!argv || !envp) {
        free(argv);
        free(envp);
        close(rs_fd);
        return fail_out(out, STAGE_ALLOC, ENOMEM);
    }
    int out_p[2] = {-1, -1}, err_p[2] = {-1, -1}, ctl_p[2] = {-1, -1};
    if (pipe2(out_p, O_CLOEXEC) != 0 || pipe2(err_p, O_CLOEXEC) != 0 || pipe2(ctl_p, O_CLOEXEC) != 0) {
        int e = errno;
        if (out_p[0] >= 0) { close(out_p[0]); close(out_p[1]); }
        if (err_p[0] >= 0) { close(err_p[0]); close(err_p[1]); }
        free(argv);
        free(envp);
        close(rs_fd);
        return fail_out(out, STAGE_PIPE, e);
    }
    char uid_buf[64], gid_buf[64];
    int uid_len = snprintf(uid_buf, sizeof(uid_buf), "%u %u 1\n", (unsigned)geteuid(), (unsigned)geteuid());
    int gid_len = snprintf(gid_buf, sizeof(gid_buf), "%u %u 1\n", (unsigned)getegid(), (unsigned)getegid());
    pid_t parent_pid = getpid();
    pid_t pid = fork();
    if (pid < 0) {
        int e = errno;
        close(out_p[0]); close(out_p[1]); close(err_p[0]); close(err_p[1]); close(ctl_p[0]); close(ctl_p[1]);
        free(argv); free(envp); close(rs_fd);
        return fail_out(out, STAGE_FORK, e);
    }
    if (pid == 0) {
        prctl(PR_SET_PDEATHSIG, SIGKILL);
        if (getppid() != parent_pid) _exit(127);
        setsid();
        int dn = open("/dev/null", O_RDONLY);
        if (dn < 0) child_fail(ctl_p[1], STAGE_STDIO, errno);
        if (dup2(dn, 0) < 0 || dup2(out_p[1], 1) < 0 || dup2(err_p[1], 2) < 0) child_fail(ctl_p[1], STAGE_STDIO, errno);
        if (dn > 2) close(dn);
        if (out_p[1] > 2) close(out_p[1]);
        if (err_p[1] > 2) close(err_p[1]);
        if (loopback) {
            if (unshare(CLONE_NEWUSER | CLONE_NEWNET | CLONE_NEWIPC | CLONE_NEWUTS) != 0) child_fail(ctl_p[1], STAGE_UNSHARE, errno);
            if (setup_userns(uid_buf, (size_t)uid_len, gid_buf, (size_t)gid_len) != 0) child_fail(ctl_p[1], STAGE_UIDMAP, errno);
            if (bring_up_lo() != 0) child_fail(ctl_p[1], STAGE_LOOPBACK, errno);
        }
        if (prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0) child_fail(ctl_p[1], STAGE_NNP, errno);
        if (!loopback && install_seccomp() != 0) child_fail(ctl_p[1], STAGE_SECCOMP, errno);
        if (syscall(__NR_landlock_restrict_self, rs_fd, 0) != 0) child_fail(ctl_p[1], STAGE_RESTRICT, errno);
        if (chdir((const char *)cwd_ptr) != 0) child_fail(ctl_p[1], STAGE_CHDIR, errno);
        execve((const char *)prog_ptr, argv, envp);
        child_fail(ctl_p[1], STAGE_EXEC, errno);
    }
    close(rs_fd);
    close(out_p[1]);
    close(err_p[1]);
    close(ctl_p[1]);
    free(argv);
    free(envp);
    struct child_err ce;
    size_t ce_got = 0;
    while (ce_got < sizeof(ce)) {
        ssize_t n = read(ctl_p[0], ((uint8_t *)&ce) + ce_got, sizeof(ce) - ce_got);
        if (n > 0) ce_got += (size_t)n;
        else if (n == 0) break;
        else if (errno != EINTR) break;
    }
    close(ctl_p[0]);
    if (ce_got == sizeof(ce)) {
        close(out_p[0]);
        close(err_p[0]);
        int st = 0;
        while (waitpid(pid, &st, 0) < 0 && errno == EINTR) {}
        return fail_out(out, ce.stage, ce.err_no);
    }
    fcntl(out_p[0], F_SETFL, O_NONBLOCK);
    fcntl(err_p[0], F_SETFL, O_NONBLOCK);
    struct stream_buf sb_out = { inline_out, inline_out_cap, NULL, 0, 0 };
    struct stream_buf sb_err = { inline_err, inline_err_cap, NULL, 0, 0 };
    uint64_t deadline = timeout_ns ? (mono_ns() + timeout_ns) : 0;
    int open_cnt = 2, timed_out = 0;
    struct pollfd pfds[2] = { { out_p[0], POLLIN, 0 }, { err_p[0], POLLIN, 0 } };
    while (open_cnt > 0) {
        int wait_ms = -1;
        if (timeout_ns) {
            uint64_t now = mono_ns();
            if (now >= deadline) {
                kill(-pid, SIGKILL);
                timed_out = 1;
                break;
            }
            uint64_t rem = (deadline - now + 999999ULL) / 1000000ULL;
            wait_ms = (rem > (uint64_t)INT32_MAX) ? INT32_MAX : (int)rem;
        }
        int pr = poll(pfds, 2, wait_ms);
        if (pr < 0) {
            if (errno == EINTR) continue;
            break;
        }
        if (pr == 0 && timeout_ns) {
            kill(-pid, SIGKILL);
            timed_out = 1;
            break;
        }
        for (int i = 0; i < 2; i++) {
            if (pfds[i].fd < 0 || !pfds[i].revents) continue;
            if (drain_fd(pfds[i].fd, i == 0 ? &sb_out : &sb_err)) {
                close(pfds[i].fd);
                pfds[i].fd = -1;
                open_cnt--;
            }
        }
    }
    if (pfds[0].fd >= 0) close(pfds[0].fd);
    if (pfds[1].fd >= 0) close(pfds[1].fd);
    int status = 0;
    while (waitpid(pid, &status, 0) < 0 && errno == EINTR) {}
    if (timed_out) {
        out->exit_kind = 2;
        out->exit_code = SIGKILL;
    } else if (WIFEXITED(status)) {
        out->exit_kind = 0;
        out->exit_code = WEXITSTATUS(status);
    } else if (WIFSIGNALED(status)) {
        out->exit_kind = 1;
        out->exit_code = WTERMSIG(status);
    } else {
        out->exit_kind = 3;
    }
    out->stdout_len = sb_out.len;
    out->stderr_len = sb_err.len;
    if (!sb_out.heap && !sb_err.heap) return 0;
    struct overflow_buf *ov = (struct overflow_buf *)malloc(sizeof(*ov));
    if (!ov) {
        free(sb_out.heap);
        free(sb_err.heap);
        out->stdout_len = 0;
        out->stderr_len = 0;
        return fail_out(out, STAGE_ALLOC, ENOMEM);
    }
    ov->out = sb_out.heap;
    ov->out_len = sb_out.len;
    ov->err = sb_err.heap;
    ov->err_len = sb_err.len;
    return (uint64_t)(uintptr_t)ov;
}

void weld_sandbox_take(uint64_t handle, uint8_t *out_buf, size_t out_cap, uint8_t *err_buf, size_t err_cap) {
    struct overflow_buf *ov = (struct overflow_buf *)(uintptr_t)handle;
    if (!ov) return;
    if (ov->out && out_buf && out_cap >= ov->out_len) memcpy(out_buf, ov->out, ov->out_len);
    if (ov->err && err_buf && err_cap >= ov->err_len) memcpy(err_buf, ov->err, ov->err_len);
    free(ov->out);
    free(ov->err);
    free(ov);
}

void weld_sandbox_free(uint64_t handle) {
    struct overflow_buf *ov = (struct overflow_buf *)(uintptr_t)handle;
    if (!ov) return;
    free(ov->out);
    free(ov->err);
    free(ov);
}
