// One thread with a poll loop: timers, helper programs, and the small programs that open pages and read
// the clipboard. The sockets of sockets.c use the same loop.
#include "th.h"

#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/eventfd.h>
#include <sys/prctl.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

extern char **environ;

enum : size_t {
    MAX_LINE = 1 << 20,
    MAX_WAITING = 16 << 20, // of lines that a helper did not read yet
    MAX_PICTURE = 32 << 20,
    MAX_LOG_LINE = 4096,
    PART = 1 << 16,
};
enum { DRAIN_MS = 500, GRACE_MS = 5000, CLIPBOARD_MS = 5000 };

enum Role { HELPER, CLIPBOARD, OPENER };

typedef struct Child {
    struct Child *next;
    enum Role role;
    uint32_t account;
    uint64_t id;
    pid_t pid;
    int pidfd, in, out, err;
    Buf to, from, log;
    size_t sent, looked;
    bool ending;   // stdin closes after its last byte, and no new line goes in
    bool skipping; // a log line that is too long
    bool exited, dead;
    bool again; // start for `next_account` after the end
    uint32_t next_account;
    int code;
    int64_t kill_at, drain_until;
} Child;

typedef struct {
    uint32_t account;
    uint64_t id;
    int64_t at;
} Timer;

typedef struct {
    Ready ready;
    void *owner;
} Watch;

struct Io {
    Host *host;
    Thread thread;
    Inbox inbox;
    int wake_fd;
    struct pollfd *polls;
    Watch *watches;
    size_t count, cap;
    int64_t wake_at;
    Child *children;
    Timer *timers;
    size_t timer_count, timer_cap;
    Sockets *sockets;
    char part[PART];
};

Host *io_host(Io *io) { return io->host; }

void io_wake(Io *io) { (void)!write(io->wake_fd, &(uint64_t){1}, 8); }

void io_post(Io *io, Cmd *c) {
    if (!c) return;
    inbox_put(&io->inbox, c);
    io_wake(io);
}

void io_wake_at(Io *io, int64_t ms) {
    if (ms < io->wake_at) io->wake_at = ms;
}

void io_watch(Io *io, int fd, short events, Ready ready, void *owner) {
    if (io->count == io->cap) {
        size_t cap = io->cap ? io->cap * 2 : 32;
        struct pollfd *polls = realloc(io->polls, cap * sizeof *polls);
        if (polls) io->polls = polls;
        Watch *watches = realloc(io->watches, cap * sizeof *watches);
        if (watches) io->watches = watches;
        if (!polls || !watches) return io_wake_at(io, now_ms() + 1000);
        io->cap = cap;
    }
    io->polls[io->count] = (struct pollfd){.fd = fd, .events = events};
    io->watches[io->count++] = (Watch){ready, owner};
}

static void close_fd(int *fd) {
    if (*fd >= 0) close(*fd);
    *fd = -1;
}

// ---- timers

static void timer_drop(Io *io, size_t at) { io->timers[at] = io->timers[--io->timer_count]; }

static void timer_set(Io *io, uint32_t account, uint64_t id, uint64_t after) {
    queue_forget_timer(&io->host->queue, account, id);
    for (size_t i = 0; i < io->timer_count; i++) {
        if (io->timers[i].account == account && io->timers[i].id == id) timer_drop(io, i--);
    }
    if (io->timer_count == io->timer_cap) {
        size_t cap = io->timer_cap ? io->timer_cap * 2 : 32;
        Timer *grown = realloc(io->timers, cap * sizeof *grown);
        if (!grown) return;
        io->timers = grown;
        io->timer_cap = cap;
    }
    int64_t limit = INT64_C(1) << 50; // longer than any clock runs
    int64_t at = now_ms() + (after > (uint64_t)limit ? limit : (int64_t)after);
    io->timers[io->timer_count++] = (Timer){account, id, at};
}

static void timers_prepare(Io *io) {
    int64_t now = now_ms();
    for (;;) {
        size_t next = SIZE_MAX;
        for (size_t i = 0; i < io->timer_count; i++) {
            if (next == SIZE_MAX || io->timers[i].at < io->timers[next].at) next = i;
        }
        if (next == SIZE_MAX) return;
        Timer t = io->timers[next];
        if (t.at > now) return io_wake_at(io, t.at);
        timer_drop(io, next);
        th_tell(io->host, EV_TIMER, t.account, t.id, 0);
    }
}

// ---- programs

static int raise_fd(int fd) {
    if (fd < 0 || fd > 2) return fd;
    int high = fcntl(fd, F_DUPFD_CLOEXEC, 3);
    close(fd);
    return high;
}

static bool make_pipe(int ends[2]) {
    if (pipe2(ends, O_CLOEXEC) < 0) {
        ends[0] = ends[1] = -1;
        return false;
    }
    ends[0] = raise_fd(ends[0]);
    ends[1] = raise_fd(ends[1]);
    return ends[0] >= 0 && ends[1] >= 0;
}

// Between fork and exec only system calls are safe, so everything is ready before.
[[noreturn]] static void become(const char *path, char *const argv[], char *const env[], const int fds[3],
                                int report, bool dies_with_us, pid_t parent) {
    if (dies_with_us) {
        prctl(PR_SET_PDEATHSIG, SIGKILL);
        if (getppid() != parent) _exit(126);
    } else {
        setsid();
    }
    for (int s = 1; s < NSIG; s++) signal(s, SIG_DFL);
    sigset_t none;
    sigemptyset(&none);
    sigprocmask(SIG_SETMASK, &none, nullptr);
    if (dup2(fds[0], 0) == 0 && dup2(fds[1], 1) == 1 && dup2(fds[2], 2) == 2
        && close_range(3, ~0U, CLOSE_RANGE_CLOEXEC) == 0) {
        execve(path, argv, env);
    }
    int error = errno;
    (void)!write(report, &error, sizeof error);
    _exit(127);
}

static bool spawn(Child *c, const char *path, char *const argv[], char *const env[], bool piped) {
    int in[2] = {-1, -1}, out[2] = {-1, -1}, err[2] = {-1, -1}, report[2] = {-1, -1};
    int null = raise_fd(open("/dev/null", O_RDWR | O_CLOEXEC));
    c->pid = -1;
    c->pidfd = c->in = c->out = c->err = -1;
    bool ok = null >= 0 && make_pipe(report);
    if (ok && piped) ok = make_pipe(in) && make_pipe(out) && make_pipe(err);
    if (ok) {
        int fds[3] = {piped ? in[0] : null, piped ? out[1] : null, piped ? err[1] : null};
        pid_t parent = getpid();
        c->pid = fork();
        if (c->pid == 0) become(path, argv, env, fds, report[1], piped, parent);
    }
    close_fd(&in[0]);
    close_fd(&out[1]);
    close_fd(&err[1]);
    close_fd(&report[1]);
    close_fd(&null);
    int error = 0;
    ssize_t got = -1;
    while (c->pid > 0 && (got = read(report[0], &error, sizeof error)) < 0 && errno == EINTR) {}
    close_fd(&report[0]);
    if (c->pid > 0 && got == 0) c->pidfd = (int)syscall(SYS_pidfd_open, c->pid, 0);
    if (c->pidfd < 0) {
        if (c->pid > 0) {
            kill(c->pid, SIGKILL);
            waitpid(c->pid, nullptr, 0);
        }
        close_fd(&in[1]);
        close_fd(&out[0]);
        close_fd(&err[0]);
        return false;
    }
    c->in = in[1];
    c->out = out[0];
    c->err = err[0];
    for (int i = 0; i < 3; i++) {
        int fd = (int[]){c->in, c->out, c->err}[i];
        if (fd >= 0) fcntl(fd, F_SETFL, fcntl(fd, F_GETFL) | O_NONBLOCK);
    }
    return true;
}

static bool find_in(const char *folders, const char *name, char *out, size_t cap) {
    for (const char *at = folders; *at; at += *at == ':') {
        size_t len = strcspn(at, ":");
        if (len && snprintf(out, cap, "%.*s/%s", (int)len, at, name) < (int)cap && access(out, X_OK) == 0) return true;
        at += len;
    }
    return false;
}

static void child_free(Child *c) {
    close_fd(&c->pidfd);
    close_fd(&c->in);
    close_fd(&c->out);
    close_fd(&c->err);
    buf_free(&c->to);
    buf_free(&c->from);
    buf_free(&c->log);
    free(c);
}

static void child_kill(Child *c) {
    if (!c->exited) kill(c->pid, SIGKILL);
    c->ending = true;
    c->kill_at = 0;
}

// The environment of this program, with other folders: a helper keeps its session below them.
static char **helper_env(const char *base, char folders[3][4200]) {
    static const char *const names[3] = {"XDG_DATA_HOME=", "XDG_CONFIG_HOME=", "XDG_CACHE_HOME="};
    static const char *const below[3] = {"data", "config", "cache"};
    size_t count = 0, at = 0;
    while (environ[count]) count++;
    char **env = calloc(count + 4, sizeof *env);
    if (!env) return nullptr;
    for (size_t i = 0; i < count; i++) {
        bool ours = false;
        for (int k = 0; k < 3; k++) ours |= strncmp(environ[i], names[k], strlen(names[k])) == 0;
        if (!ours) env[at++] = environ[i];
    }
    for (int k = 0; k < 3; k++) {
        snprintf(folders[k], sizeof folders[k], "%s%s/%s", names[k], base, below[k]);
        (void)mkdir(folders[k] + strlen(names[k]), 0700);
        env[at++] = folders[k];
    }
    return env;
}

static void helper_start(Io *io, uint32_t account) {
    uint32_t word = account & 0xFFFF, kind = word / 256;
    const char *name = kind == 1 ? "thinwire-whatsapp-helper" : kind == 4 ? "thinwire-signal-helper" : nullptr;
    if (word >= ACCOUNTS || !name) return;
    const char *given = io->host->helpers;
    char *own = program_dir(), *base = account_dir(io->host, account, DIR_DATA);
    char path[4096], slot[8], folders[3][4200];
    bool found = *given
        ? find_in(given, name, path, sizeof path)
        : (own && find_in(own, name, path, sizeof path)) || find_in("/usr/lib/thinwire", name, path, sizeof path);
    snprintf(slot, sizeof slot, "%u", word % 256);
    char *argv[] = {path, word % 256 ? "--account" : nullptr, slot, nullptr};
    char **env = found && base ? helper_env(base, folders) : nullptr;
    Child *c = env ? calloc(1, sizeof *c) : nullptr;
    if (c && spawn(c, path, argv, env, true)) {
        c->role = HELPER;
        c->account = account;
        c->next = io->children;
        io->children = c;
        th_tell(io->host, EV_HELPER_STARTED, account, 0, 0);
    } else {
        free(c);
        th_tell(io->host, EV_HELPER_MISSING, account, 0, 0);
    }
    free(env);
    free(base);
    free(own);
}

static Child *helper_of(Io *io, uint32_t account) {
    for (Child *c = io->children; c; c = c->next) {
        if (c->role == HELPER && !c->dead && (c->account & 0xFFFF) == (account & 0xFFFF)) return c;
    }
    return nullptr;
}

static void helper_command(Io *io, Cmd *cmd) {
    Child *c = helper_of(io, cmd->account);
    if (cmd->op == OP_HELPER_START) {
        if (!c) return helper_start(io, cmd->account);
        // Two helpers of one account never run together: the session folder has a lock.
        if (c->ending || c->exited) {
            c->again = true;
            c->next_account = cmd->account;
        }
        return;
    }
    if (!c) return;
    if (cmd->op == OP_HELPER_KILL) {
        c->again = false;
        return child_kill(c);
    }
    if (c->account != cmd->account || c->ending) return;
    if (cmd->op == OP_HELPER_CLOSE) {
        c->ending = true;
        c->kill_at = now_ms() + GRACE_MS;
        return;
    }
    if (cmd->alen > MAX_LINE || memchr(cmd->a, '\n', cmd->alen)) return th_log("a helper line was refused");
    if (c->to.len - c->sent + cmd->alen > MAX_WAITING || !buf_add(&c->to, cmd->a, cmd->alen) || !buf_add(&c->to, "\n", 1)) {
        th_log("a helper does not read its input");
        child_kill(c);
    }
}

// Opens a page or a file with the program of the desktop, with no shell for the address.
static void open_outside(Cmd *cmd) {
    bool page = cmd->op == OP_OPEN_URL;
    if (strlen(cmd->a) != cmd->alen || cmd->alen > 1 << 16) return;
    if (page && strncasecmp(cmd->a, "https://", 8) != 0 && strncasecmp(cmd->a, "http://", 7) != 0) return;
    for (const char *at = cmd->a; page && *at; at++) {
        if ((unsigned char)*at <= ' ' || *at == 0x7F) return;
    }
    char path[4096];
    const char *folders = getenv("PATH");
    if (!folders || !find_in(folders, "xdg-open", path, sizeof path)) return th_log("xdg-open is not installed");
    Child c = {};
    char *argv[] = {path, cmd->a, nullptr};
    // The program goes to init, so it can live longer than the app and leaves no zombie.
    pid_t middle = fork();
    if (middle == 0) _exit(spawn(&c, path, argv, environ, false) ? 0 : 1);
    if (middle > 0) waitpid(middle, nullptr, 0);
}

static void clipboard_start(Io *io, Cmd *cmd) {
    char path[4096];
    const char *folders = getenv("PATH");
    bool wayland = getenv("WAYLAND_DISPLAY");
    char *wl[] = {path, "--no-newline", "--type", "image/png", nullptr};
    char *x11[] = {path, "-selection", "clipboard", "-t", "image/png", "-o", nullptr};
    Child *c = calloc(1, sizeof *c);
    if (c && folders && find_in(folders, wayland ? "wl-paste" : "xclip", path, sizeof path)
        && spawn(c, path, wayland ? wl : x11, environ, true)) {
        c->role = CLIPBOARD;
        c->account = cmd->account;
        c->id = cmd->id;
        c->ending = true;
        c->kill_at = now_ms() + CLIPBOARD_MS;
        c->next = io->children;
        io->children = c;
        return;
    }
    free(c);
    th_tell(io->host, EV_CLIPBOARD, cmd->account, cmd->id, 0);
}

// ---- what the programs write

static void take_lines(Io *io, Child *c) {
    size_t start = 0;
    while (c->looked < c->from.len) {
        char *nl = memchr(c->from.data + c->looked, '\n', c->from.len - c->looked);
        size_t end = nl ? (size_t)(nl - c->from.data) : c->from.len;
        if (end - start > MAX_LINE) {
            th_log("a helper line is too long");
            child_kill(c);
            buf_free(&c->from);
            c->looked = 0;
            close_fd(&c->out);
            return;
        }
        c->looked = end + (nl ? 1 : 0);
        if (!nl) break;
        if (end > start) th_push(io->host, EV_HELPER_LINE, c->account, 0, 0, 0, c->from.data + start, end - start, nullptr, 0);
        start = end + 1;
    }
    buf_cut(&c->from, start);
    c->looked = c->from.len;
}

static void on_out(Io *io, void *owner, short) {
    Child *c = owner;
    if (c->out < 0) return;
    ssize_t got = read(c->out, io->part, sizeof io->part);
    if (got < 0 && (errno == EAGAIN || errno == EINTR)) return;
    if (got <= 0) return close_fd(&c->out);
    if (!buf_add(&c->from, io->part, (size_t)got) || (c->role == CLIPBOARD && c->from.len > MAX_PICTURE)) {
        buf_free(&c->from);
        close_fd(&c->out);
        return child_kill(c);
    }
    if (c->role == HELPER) take_lines(io, c);
}

// "2026-01-01T00:00:00Z  INFO thinwire_signal::live: text". Only lines of our own code go on: the
// libraries of a helper can log user data.
static void log_line(const char *line, size_t len) {
    char text[MAX_LOG_LINE + 1];
    memcpy(text, line, len);
    text[len] = 0;
    char *target = text;
    for (int skip = 0; skip < 2; skip++) {
        target += strcspn(target, " ");
        target += strspn(target, " ");
    }
    if (strncmp(target, "thinwire", 8) == 0) th_log(text);
}

static void on_err(Io *io, void *owner, short) {
    Child *c = owner;
    if (c->err < 0) return;
    ssize_t got = read(c->err, io->part, sizeof io->part);
    if (got < 0 && (errno == EAGAIN || errno == EINTR)) return;
    if (got <= 0) return close_fd(&c->err);
    if (c->role != HELPER) return;
    for (const char *at = io->part, *end = at + got; at < end;) {
        const char *nl = memchr(at, '\n', (size_t)(end - at));
        size_t len = (size_t)((nl ? nl : end) - at);
        if (c->log.len + len > MAX_LOG_LINE) c->skipping = true;
        if (!c->skipping) (void)buf_add(&c->log, at, len);
        if (nl) {
            if (!c->skipping && c->log.len) log_line(c->log.data, c->log.len);
            buf_free(&c->log);
            c->skipping = false;
        }
        at += len + 1;
    }
}

static void on_in(Io *, void *owner, short events) {
    Child *c = owner;
    if (c->in < 0) return;
    if (events & (POLLERR | POLLNVAL)) return close_fd(&c->in);
    ssize_t put = write(c->in, c->to.data + c->sent, c->to.len - c->sent);
    if (put < 0 && errno != EAGAIN && errno != EINTR) return close_fd(&c->in);
    if (put > 0) c->sent += (size_t)put;
    if (c->sent == c->to.len) {
        buf_free(&c->to);
        c->sent = 0;
    }
}

static void on_exit_of(Io *, void *owner, short) {
    Child *c = owner;
    siginfo_t info = {};
    if (c->exited || waitid(P_PIDFD, (id_t)c->pidfd, &info, WEXITED | WNOHANG) < 0 || info.si_pid == 0) return;
    c->exited = true;
    c->code = info.si_code == CLD_EXITED ? info.si_status : 128 + info.si_status;
    c->drain_until = now_ms() + DRAIN_MS;
    close_fd(&c->pidfd);
    close_fd(&c->in);
}

static void child_done(Io *io, Child *c) {
    c->dead = true;
    if (c->role == HELPER) return th_tell(io->host, EV_HELPER_EXITED, c->account, 0, c->code);
    bool ok = c->code == 0;
    th_push(io->host, EV_CLIPBOARD, c->account, c->id, 0, 0, c->from.data, ok ? c->from.len : 0, nullptr, 0);
}

static void children_prepare(Io *io) {
    int64_t now = now_ms();
    for (Child *c = io->children; c; c = c->next) {
        if (c->exited && ((c->out < 0 && c->err < 0) || now >= c->drain_until)) child_done(io, c);
        if (c->dead) continue;
        if (c->exited) io_wake_at(io, c->drain_until);
        if (c->ending && c->in >= 0 && c->to.len == 0) close_fd(&c->in);
        if (c->kill_at && !c->exited) {
            if (now >= c->kill_at) child_kill(c);
            else io_wake_at(io, c->kill_at);
        }
    }
    uint32_t again[KINDS * 9];
    size_t starts = 0;
    for (Child **at = &io->children; *at;) {
        Child *c = *at;
        if (!c->dead) {
            at = &c->next;
            continue;
        }
        *at = c->next;
        if (c->again && starts < sizeof again / sizeof *again) again[starts++] = c->next_account;
        child_free(c);
    }
    for (size_t i = 0; i < starts; i++) helper_start(io, again[i]);
    for (Child *c = io->children; c; c = c->next) {
        if (c->pidfd >= 0) io_watch(io, c->pidfd, POLLIN, on_exit_of, c);
        if (c->out >= 0) io_watch(io, c->out, POLLIN, on_out, c);
        if (c->err >= 0) io_watch(io, c->err, POLLIN, on_err, c);
        if (c->in >= 0) io_watch(io, c->in, c->to.len ? POLLOUT : 0, on_in, c);
    }
}

// ---- the loop

static void command(Io *io, Cmd *c) {
    switch (c->op) {
    case OP_TIMER:
        return timer_set(io, c->account, c->id, c->n);
    case OP_HELPER_START: case OP_HELPER_LINE: case OP_HELPER_CLOSE: case OP_HELPER_KILL:
        return helper_command(io, c);
    case OP_OPEN_URL: case OP_OPEN_FILE:
        return open_outside(c);
    case OP_CLIPBOARD:
        return clipboard_start(io, c);
    case OP_STOP:
        for (size_t i = io->timer_count; i--;) {
            if (io->timers[i].account == c->account) timer_drop(io, i);
        }
        for (Child *k = io->children; k; k = k->next) {
            if (k->account != c->account) continue;
            k->ending = true;
            k->again = false;
            k->kill_at = now_ms() + GRACE_MS;
        }
        break;
    default:
        break;
    }
    sockets_command(io, io->sockets, c);
}

static void on_wake(Io *io, void *, short) { (void)!read(io->wake_fd, &(uint64_t){}, 8); }

static void *io_main(void *arg) {
    Io *io = arg;
    bool closing = false;
    for (;;) {
        for (Cmd *c = inbox_take_all(&io->inbox), *next; c; c = next) {
            next = c->next;
            if (!atomic_load(&io->host->closing)) command(io, c);
            cmd_free(c);
        }
        if (!closing && atomic_load(&io->host->closing)) {
            closing = true;
            io->timer_count = 0;
            sockets_closing(io->sockets);
            for (Child *c = io->children; c; c = c->next) {
                c->ending = true;
                c->again = false;
                c->kill_at = c->role == HELPER ? io->host->deadline - 1500 : now_ms();
            }
        }
        io->count = 0;
        io->wake_at = INT64_MAX;
        io_watch(io, io->wake_fd, POLLIN, on_wake, nullptr);
        timers_prepare(io);
        children_prepare(io);
        sockets_prepare(io, io->sockets);
        if (closing && (!io->children || now_ms() >= io->host->deadline - 300)) return nullptr;
        if (closing) io_wake_at(io, io->host->deadline - 300);
        int64_t left = io->wake_at == INT64_MAX ? -1 : io->wake_at - now_ms();
        int limit = left < 0 ? (io->wake_at == INT64_MAX ? -1 : 0) : left > 1 << 30 ? 1 << 30 : (int)left;
        size_t count = io->count;
        if (poll(io->polls, count, limit) <= 0) continue;
        for (size_t i = 0; i < count; i++) {
            if (io->polls[i].revents) io->watches[i].ready(io, io->watches[i].owner, io->polls[i].revents);
        }
    }
}

Io *io_new(Host *h) {
    Io *io = calloc(1, sizeof *io);
    if (!io) return nullptr;
    io->host = h;
    inbox_init(&io->inbox);
    io->wake_fd = eventfd(0, EFD_CLOEXEC | EFD_NONBLOCK);
    io->sockets = sockets_new();
    if (io->wake_fd >= 0 && io->sockets && thread_start(&io->thread, io_main, io)) return io;
    io_free(io);
    return nullptr;
}

bool io_join(Io *io) { return thread_join(&io->thread, io->host->deadline); }

void io_free(Io *io) {
    for (Child *c = io->children, *next; c; c = next) {
        next = c->next;
        child_free(c);
    }
    if (io->sockets) sockets_free(io->sockets);
    inbox_free(&io->inbox);
    if (io->wake_fd >= 0) close(io->wake_fd);
    free(io->polls);
    free(io->watches);
    free(io->timers);
    free(io);
}
