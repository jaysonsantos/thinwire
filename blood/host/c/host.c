// The functions that Blood calls, and the start and the end of every thread.
#include "th.h"

#include <curl/curl.h>
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/file.h>
#include <sys/stat.h>
#include <time.h>
#include <unistd.h>

enum { CLOSE_MS = 4500, MAX_HOSTS = 64, MAX_PATH = 4096 };

// ---- small things

static int64_t clock_ms(clockid_t which) {
    struct timespec t;
    clock_gettime(which, &t);
    return (int64_t)t.tv_sec * 1000 + t.tv_nsec / 1000000;
}

int64_t now_ms(void) { return clock_ms(CLOCK_MONOTONIC); }

void th_log(const char *text) { fprintf(stderr, "thinwire: %s\n", text); }

bool thread_start(Thread *t, void *(*main)(void *), void *arg) {
    sigset_t all, before;
    sigfillset(&all);
    pthread_sigmask(SIG_SETMASK, &all, &before);
    t->started = pthread_create(&t->thread, nullptr, main, arg) == 0;
    pthread_sigmask(SIG_SETMASK, &before, nullptr);
    return t->started;
}

bool thread_join(Thread *t, int64_t deadline) {
    if (!t->started) return true;
#if __has_feature(thread_sanitizer)
    // The sanitizer does not know the join below, and says that memory is shared after it.
    deadline += clock_ms(CLOCK_REALTIME) - now_ms();
#define pthread_clockjoin_np(thread, out, clock, until) pthread_timedjoin_np(thread, out, until)
#endif
    struct timespec until = {.tv_sec = deadline / 1000, .tv_nsec = deadline % 1000 * 1000000};
    if (pthread_clockjoin_np(t->thread, nullptr, CLOCK_MONOTONIC, &until) != 0) return false;
    t->started = false;
    return true;
}

static void *worker_main(void *arg) {
    Worker *w = arg;
    for (;;) {
        pthread_mutex_lock(&w->mutex);
        while (!w->first && !w->ending) pthread_cond_wait(&w->cond, &w->mutex);
        Cmd *c = w->first;
        if (c) w->first = c->next;
        if (!w->first) w->last = &w->first;
        pthread_mutex_unlock(&w->mutex);
        if (!c) break;
        w->work(w->host, c);
        cmd_free(c);
    }
    return nullptr;
}

bool worker_start(Worker *w, Host *h, void (*work)(Host *, Cmd *)) {
    *w = (Worker){.host = h, .work = work};
    w->last = &w->first;
    pthread_mutex_init(&w->mutex, nullptr);
    pthread_cond_init(&w->cond, nullptr);
    return thread_start(&w->thread, worker_main, w);
}

void worker_post(Worker *w, Cmd *c) {
    c->next = nullptr;
    pthread_mutex_lock(&w->mutex);
    *w->last = c;
    w->last = &c->next;
    pthread_cond_signal(&w->cond);
    pthread_mutex_unlock(&w->mutex);
}

void worker_end(Worker *w) {
    pthread_mutex_lock(&w->mutex);
    w->ending = true;
    pthread_cond_signal(&w->cond);
    pthread_mutex_unlock(&w->mutex);
}

void worker_free(Worker *w) {
    for (Cmd *c = w->first, *next; c; c = next) {
        next = c->next;
        cmd_free(c);
    }
    pthread_cond_destroy(&w->cond);
    pthread_mutex_destroy(&w->mutex);
}

// ---- folders

// Makes a folder and the folders above it. An old one must belong to this user, and its mode becomes 0700.
static bool make_dir(const char *path) {
    char part[MAX_PATH];
    size_t len = strlen(path);
    if (len == 0 || len >= sizeof part || path[0] != '/') return false;
    memcpy(part, path, len + 1);
    for (size_t i = 1; i < len; i++) {
        if (part[i] != '/') continue;
        part[i] = 0;
        if (mkdir(part, 0700) < 0 && errno != EEXIST) return false;
        part[i] = '/';
    }
    if (mkdir(part, 0700) < 0 && errno != EEXIST) return false;
    struct stat st;
    if (stat(part, &st) < 0 || !S_ISDIR(st.st_mode) || st.st_uid != getuid()) return false;
    return (st.st_mode & 0777) == 0700 || chmod(part, 0700) == 0;
}

static char *app_dir(const char *given, const char *variable, const char *below_home) {
    char path[MAX_PATH];
    const char *base = getenv(variable), *home = getenv("HOME");
    int len;
    if (*given) len = snprintf(path, sizeof path, "%s", given);
    else if (base && base[0] == '/') len = snprintf(path, sizeof path, "%s/thinwire-blood", base);
    else if (home && home[0] == '/') len = snprintf(path, sizeof path, "%s/%s/thinwire-blood", home, below_home);
    else return nullptr;
    if (len <= 0 || (size_t)len >= sizeof path) return nullptr;
    while (len > 1 && path[len - 1] == '/') path[--len] = 0;
    return make_dir(path) ? strdup(path) : nullptr;
}

char *account_dir(Host *h, uint32_t account, int which) {
    static const char *const names[KINDS] = {"telegram", "whatsapp", "discord", "slack", "signal"};
    uint32_t word = account & 0xFFFF, slot = word % 256;
    if (word == NO_ACCOUNT) return strdup(which == DIR_DATA ? h->data : which == DIR_CACHE ? h->cache : h->config);
    if (word >= ACCOUNTS) return nullptr;
    char path[MAX_PATH], suffix[8] = "";
    if (slot) snprintf(suffix, sizeof suffix, "-%u", slot);
    // All folders of an account are below its data folder: an adapter may delete nothing outside it.
    const char *below = which == DIR_DATA ? "" : which == DIR_CACHE ? "/cache" : "/config";
    int len = snprintf(path, sizeof path, "%s/%s%s%s", h->data, names[word / 256], suffix, below);
    if (len <= 0 || (size_t)len >= sizeof path || !make_dir(path)) return nullptr;
    return strdup(path);
}

char *program_dir(void) {
    char path[MAX_PATH];
    ssize_t len = readlink("/proc/self/exe", path, sizeof path - 1);
    if (len <= 0) return nullptr;
    path[len] = 0;
    char *slash = strrchr(path, '/');
    if (!slash) return nullptr;
    *slash = 0;
    return strdup(path);
}

// ---- handles. Blood keeps a number, so a closed host is a number with no host.

static pthread_mutex_t hosts_mutex = PTHREAD_MUTEX_INITIALIZER;
static struct {
    Host *host;
    uint32_t age;
} hosts[MAX_HOSTS];

static Host *find(uint64_t handle) {
    uint32_t at = handle & 0xFFFFFFFF, age = (uint32_t)(handle >> 32);
    if (at == 0 || at > MAX_HOSTS) return nullptr;
    pthread_mutex_lock(&hosts_mutex);
    Host *h = hosts[at - 1].age == age ? hosts[at - 1].host : nullptr;
    pthread_mutex_unlock(&hosts_mutex);
    return h;
}

static uint64_t keep(Host *h) {
    uint64_t handle = 0;
    pthread_mutex_lock(&hosts_mutex);
    for (uint32_t i = 0; i < MAX_HOSTS && !handle; i++) {
        if (hosts[i].host) continue;
        hosts[i].host = h;
        handle = (uint64_t)++hosts[i].age << 32 | (i + 1);
    }
    pthread_mutex_unlock(&hosts_mutex);
    return handle;
}

static void forget(uint64_t handle) {
    pthread_mutex_lock(&hosts_mutex);
    hosts[(handle & 0xFFFFFFFF) - 1].host = nullptr;
    pthread_mutex_unlock(&hosts_mutex);
}

// ---- open and close

// Ends the threads. Every module gets its end at the same time, so one slow one does not make the others late.
static void shut(Host *h) {
    h->deadline = now_ms() + CLOSE_MS;
    if (h->disk.host) worker_end(&h->disk);
    queue_close(&h->queue);
    atomic_store(&h->closing, true);
    if (h->io) io_wake(h->io);
    if (h->net) net_wake(h->net);
    if (h->td) td_close(h->td);
    if (h->keys) keys_close(h->keys);
    if (h->bus) bus_close(h->bus);
    if (h->media) media_close(h->media);

    bool ended = true;
    if (h->io) ended &= io_join(h->io);
    if (h->net) ended &= net_join(h->net);
    if (h->td) ended &= td_join(h->td);
    if (h->keys) ended &= keys_join(h->keys);
    if (h->bus) ended &= bus_join(h->bus);
    if (h->media) ended &= media_join(h->media);
    if (h->disk.host) ended &= thread_join(&h->disk.thread, h->deadline);
    if (h->lock_fd >= 0) {
        // A child between fork and exec has the file too, and only this ends the lock at once.
        flock(h->lock_fd, LOCK_UN);
        close(h->lock_fd);
    }
    if (!ended) {
        // A thread still uses the host, so its memory stays until the process ends.
        th_log("a thread did not end in time");
        return;
    }
    if (h->io) io_free(h->io);
    if (h->net) net_free(h->net);
    if (h->td) td_free(h->td);
    if (h->keys) keys_free(h->keys);
    if (h->bus) bus_free(h->bus);
    if (h->media) media_free(h->media);
    if (h->disk.host) worker_free(&h->disk);
    queue_free(&h->queue);
    free(h->data);
    free(h->cache);
    free(h->config);
    free(h->helpers);
    free(h);
}

static void init_once(void) { curl_global_init(CURL_GLOBAL_DEFAULT); }

uint64_t thinwire_host_open(const char *folders, size_t len, uint64_t capacity, int32_t *error) {
    static pthread_once_t once = PTHREAD_ONCE_INIT;
    pthread_once(&once, init_once);
    // The three folders, the folder of the helpers, and "memory" for a keychain in memory.
    const char *part[5] = {folders};
    const char *end = folders + len;
    *error = 1;
    for (int i = 0; i < 5; i++) {
        const char *nul = part[i] < end ? memchr(part[i], 0, end - part[i]) : nullptr;
        if (!nul) return 0;
        if (i < 4) part[i + 1] = nul + 1;
    }
    Host *h = calloc(1, sizeof *h);
    if (!h) return 0;
    h->lock_fd = -1;
    h->data = app_dir(part[0], "XDG_DATA_HOME", ".local/share");
    h->cache = app_dir(part[1], "XDG_CACHE_HOME", ".cache");
    h->config = app_dir(part[2], "XDG_CONFIG_HOME", ".config");
    const char *helpers = *part[3] ? part[3] : getenv("THINWIRE_HELPER_DIR"), *keyring = getenv("THINWIRE_KEYRING");
    h->helpers = strdup(helpers ? helpers : "");
    h->memory_keys = *part[4] || (keyring && strcmp(keyring, "memory") == 0);
    bool folders_ok = h->data && h->cache && h->config && h->helpers;
    if (!folders_ok || !queue_init(&h->queue, capacity)) {
        *error = folders_ok ? 2 : 1;
        free(h->data);
        free(h->cache);
        free(h->config);
        free(h->helpers);
        free(h);
        return 0;
    }
    *error = 2;
    bool ok = worker_start(&h->disk, h, disk_work) && (h->io = io_new(h)) && (h->net = net_new(h))
        && (h->td = td_new(h)) && (h->keys = keys_new(h)) && (h->bus = bus_new(h)) && (h->media = media_new(h));
    uint64_t handle = ok ? keep(h) : 0;
    if (!handle) shut(h);
    return handle;
}

void thinwire_host_close(uint64_t handle) {
    Host *h = find(handle);
    if (!h) return;
    forget(handle);
    shut(h);
}

// ---- the queue

int32_t thinwire_host_fd(uint64_t handle) {
    Host *h = find(handle);
    return h ? h->queue.fd : -1;
}

int32_t thinwire_host_wait(uint64_t handle, uint32_t limit_ms) {
    Host *h = find(handle);
    if (!h) return 0;
    int64_t until = now_ms() + limit_ms;
    for (;;) {
        int64_t left = until - now_ms();
        struct pollfd p = {.fd = h->queue.fd, .events = POLLIN};
        int got = poll(&p, 1, left > INT32_MAX ? INT32_MAX : left < 0 ? 0 : (int)left);
        if (got > 0) return 1;
        if (got == 0 && now_ms() >= until) return 0;
    }
}

typedef struct {
    uint32_t kind, account;
    uint64_t id;
    int64_t a, b;
    uint64_t len, split;
} Head;

int32_t thinwire_host_next(uint64_t handle, Head *head) {
    Host *h = find(handle);
    if (!h) return 0;
    Queue *q = &h->queue;
    pthread_mutex_lock(&q->mutex);
    Event *e = q->first, *before = q->taken;
    q->taken = e;
    if (e) {
        q->first = e->next;
        if (!q->first) {
            q->last = &q->first;
            (void)!read(q->fd, &(uint64_t){}, 8);
        }
        q->count--;
        q->bytes -= e->len;
        pthread_cond_signal(&q->room);
    }
    pthread_mutex_unlock(&q->mutex);
    free(before);
    if (!e) return 0;
    *head = (Head){e->kind, e->account & 0xFFFF, e->id, e->a, e->b, e->len, e->split};
    return 1;
}

void thinwire_host_take(uint64_t handle, char *out, size_t len) {
    Host *h = find(handle);
    if (!h || !h->queue.taken) return;
    Event *e = h->queue.taken;
    h->queue.taken = nullptr;
    if (e->len) memcpy(out, e->data, len < e->len ? len : e->len);
    explicit_bzero(e->data, e->len);
    free(e);
}

// ---- commands

int32_t thinwire_host_run(uint64_t handle, uint32_t op, uint32_t word, uint64_t id, uint64_t n,
                          const char *a, size_t alen, const char *b, size_t blen) {
    Host *h = find(handle);
    if (!h) return 0;
    if (op == OP_OPEN_FILE) {
        char *path = strndup(a, alen);
        bool safe = path && strlen(path) == alen && can_open_file(path);
        free(path);
        if (!safe) return 0;
    }
    uint32_t account = queue_account(&h->queue, word);
    if (op == OP_STOP) {
        // The modules get the old number of the account, and the queue refuses it from now on.
        queue_forget_account(&h->queue, account);
        io_post(h->io, cmd_new(op, account, 0, 0, nullptr, 0, nullptr, 0));
        net_post(h->net, cmd_new(op, account, 0, 0, nullptr, 0, nullptr, 0));
        td_post(h->td, cmd_new(op, account, 0, 0, nullptr, 0, nullptr, 0));
        return 1;
    }
    Cmd *c = cmd_new(op, account, id, n, a, alen, b, blen);
    if (!c) {
        th_log("a command was lost: no memory");
        return 0;
    }
    switch ((enum Op)op) {
    case OP_TD_OPEN: case OP_TD_SEND:
        td_post(h->td, c);
        break;
    case OP_HTTP: case OP_WS_OPEN: case OP_WS_SEND: case OP_WS_CLOSE:
        net_post(h->net, c);
        break;
    case OP_HELPER_START: case OP_HELPER_LINE: case OP_HELPER_CLOSE: case OP_HELPER_KILL: case OP_TIMER:
    case OP_LOOPBACK_OPEN: case OP_LOOPBACK_CLOSE: case OP_OPEN_URL: case OP_OPEN_FILE: case OP_CLIPBOARD:
    case OP_REPLY: case OP_CLOSING:
        io_post(h->io, c);
        break;
    case OP_SECRET_GET: case OP_SECRET_SET: case OP_SECRET_DELETE: case OP_SECRET_MAKE:
        keys_post(h->keys, c);
        break;
    case OP_START: case OP_DELETE: case OP_RENAME: case OP_COPY: case OP_TAKE_FILE:
        worker_post(&h->disk, c);
        break;
    case OP_WATCH: case OP_NOTIFY: case OP_NOTIFY_UPDATE: case OP_DISMISS: case OP_BADGE: case OP_PICK:
    case OP_PICK_SAVE:
        bus_post(h->bus, c);
        break;
    case OP_PLAY: case OP_PAUSE: case OP_RESUME: case OP_SEEK: case OP_RATE: case OP_VOLUME: case OP_STOP_PLAYER:
        media_post(h->media, c);
        break;
    default:
        cmd_free(c);
        return 0;
    }
    return 1;
}

uint64_t thinwire_host_folder(uint64_t handle, uint32_t word, uint32_t which, char *out, size_t cap) {
    Host *h = find(handle);
    char *path = h ? account_dir(h, word, (int)which) : nullptr;
    size_t len = path ? strlen(path) : 0;
    if (len > cap) len = 0;
    if (len) memcpy(out, path, len);
    free(path);
    return len;
}

int64_t thinwire_host_clock(uint32_t which) { return clock_ms(which ? CLOCK_MONOTONIC : CLOCK_REALTIME); }

// ---- the instance lock

int32_t thinwire_host_lock(uint64_t handle) {
    Host *h = find(handle);
    if (!h) return 2;
    if (h->lock_fd >= 0) return 0;
    char path[MAX_PATH];
    if (snprintf(path, sizeof path, "%s/instance.lock", h->data) >= (int)sizeof path) return 2;
    int fd = open(path, O_RDWR | O_CREAT | O_CLOEXEC | O_NOFOLLOW, 0600);
    if (fd < 0) return 2;
    if (flock(fd, LOCK_EX | LOCK_NB) < 0) {
        int held = errno == EWOULDBLOCK;
        close(fd);
        return held ? 1 : 2;
    }
    h->lock_fd = fd;
    return 0;
}

int32_t thinwire_host_serve(uint64_t handle, uint32_t which) {
    Host *h = find(handle);
    return h && h->lock_fd >= 0 ? sockets_serve(h, which) : 0;
}

// ---- players

int32_t thinwire_host_progress(uint64_t handle, uint64_t player, RawProgress *out) {
    Host *h = find(handle);
    return h ? media_progress(h->media, player, out) : 0;
}

int32_t thinwire_host_frame(uint64_t handle, uint64_t player, uint64_t after, RawFrame *out) {
    Host *h = find(handle);
    return h ? media_frame(h->media, player, after, out) : 0;
}

int32_t thinwire_host_pixels(uint64_t handle, uint64_t player, void *out, size_t len) {
    Host *h = find(handle);
    return h ? media_pixels(h->media, player, out, len) : 0;
}
