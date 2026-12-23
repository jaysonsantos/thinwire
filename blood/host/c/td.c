// TDLib. The program does not link it: it opens libtdjson.so when the first account needs it.
// TDLib has one receive call for the whole process, so its thread and the clients are not in a Host.
#include "th.h"

#include <dlfcn.h>
#include <errno.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

typedef struct Client {
    struct Client *next;
    int id;
    Td *td;
    uint32_t account;
} Client;

struct Td {
    Host *host;
    Worker worker;
    int busy; // lines of this host that the receive thread passes on now
};

static struct {
    int (*create)(void);
    void (*send)(int, const char *);
    const char *(*receive)(double);
    const char *(*execute)(const char *);
    atomic_bool loaded;
} lib;

// `mutex` guards everything below it. Nobody holds it during th_push or td_receive.
static pthread_mutex_t mutex = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t changed;
static Client *clients;
static bool receiving;

// Opens the library, and first the C++ libraries that a release has beside it: the system may not have them.
static void *open_library(const char *path) {
    static const char *const needs[] = {"libunwind.so.1", "libc++abi.so.1", "libc++.so.1"};
    const char *slash = strrchr(path, '/');
    char beside[4200];
    if (slash && access(path, R_OK) < 0) return nullptr;
    for (size_t i = 0; slash && i < sizeof needs / sizeof *needs; i++) {
        if (snprintf(beside, sizeof beside, "%.*s/%s", (int)(slash - path), path, needs[i]) < (int)sizeof beside) {
            (void)dlopen(beside, RTLD_NOW | RTLD_LOCAL);
        }
    }
    return dlopen(path, RTLD_NOW | RTLD_LOCAL);
}

static void load(void) {
    char *own = program_dir(), path[4200];
    const char *given = getenv("THINWIRE_TDJSON");
    void *so = nullptr;
    pthread_condattr_t clock;
    pthread_condattr_init(&clock);
    pthread_condattr_setclock(&clock, CLOCK_MONOTONIC);
    pthread_cond_init(&changed, &clock);
    if (given && *given) {
        so = open_library(given);
    } else {
        if (own && snprintf(path, sizeof path, "%s/libtdjson.so", own) < (int)sizeof path) so = open_library(path);
        if (!so) so = open_library("/usr/lib/thinwire/libtdjson.so");
        if (!so) so = open_library("libtdjson.so");
    }
    free(own);
    if (!so) return;
    *(void **)&lib.create = dlsym(so, "td_create_client_id");
    *(void **)&lib.send = dlsym(so, "td_send");
    *(void **)&lib.receive = dlsym(so, "td_receive");
    *(void **)&lib.execute = dlsym(so, "td_execute");
    if (!lib.create || !lib.send || !lib.receive || !lib.execute) return;
    // Its log can hold message text: only what ends the process, and to no file.
    lib.execute("{\"@type\":\"setLogVerbosityLevel\",\"new_verbosity_level\":0}");
    lib.execute("{\"@type\":\"setLogStream\",\"log_stream\":{\"@type\":\"logStreamEmpty\"}}");
    lib.loaded = true;
}

static bool is_loaded(void) {
    static pthread_once_t once = PTHREAD_ONCE_INIT;
    pthread_once(&once, load);
    return lib.loaded;
}

// The client of a line. A quote inside a text has a backslash before it, so a match after "{" or ","
// is a key. TDLib puts it at the end.
static int client_of(const char *line, size_t len) {
    static const char key[] = "\"@client_id\":";
    size_t size = sizeof key - 1;
    for (size_t at = len; at-- > 1;) {
        if (line[at] != '"' || (line[at - 1] != ',' && line[at - 1] != '{')) continue;
        if (len - at > size && memcmp(line + at, key, size) == 0) return atoi(line + at + size);
    }
    return 0;
}

static bool is_closed(const char *line) {
    static const char start[] =
        "{\"@type\":\"updateAuthorizationState\",\"authorization_state\":{\"@type\":\"authorizationStateClosed\"";
    return strncmp(line, start, sizeof start - 1) == 0;
}

static void *receive_main(void *) {
    for (;;) {
        const char *line = lib.receive(10.0);
        size_t len = line ? strlen(line) : 0;
        int id = line ? client_of(line, len) : 0;
        Td *td = nullptr;
        uint32_t account = 0;
        pthread_mutex_lock(&mutex);
        for (Client **at = &clients; *at; at = &(*at)->next) {
            Client *c = *at;
            if (c->id != id) continue;
            td = c->td;
            account = c->account;
            if (td) td->busy++;
            // Before the event: the adapter can open the next client when it reads it.
            if (is_closed(line)) {
                *at = c->next;
                free(c);
                pthread_cond_broadcast(&changed);
            }
            break;
        }
        pthread_mutex_unlock(&mutex);
        if (td) th_push(td->host, EV_TD, account, 0, 0, 0, line, len, nullptr, 0);
        pthread_mutex_lock(&mutex);
        if (td) {
            td->busy--;
            pthread_cond_broadcast(&changed);
        }
        bool more = receiving = clients;
        pthread_mutex_unlock(&mutex);
        if (!more) return nullptr;
    }
}

// Waits for a change, until `until`. Call it with the mutex.
static bool wait_change(int64_t until) {
    struct timespec t = {.tv_sec = until / 1000, .tv_nsec = until % 1000 * 1000000};
    return pthread_cond_timedwait(&changed, &mutex, &t) != ETIMEDOUT;
}

static Client *client_for(Td *td, uint32_t account) {
    for (Client *c = clients; c; c = c->next) {
        if (c->td == td && (c->account & 0xFFFF) == (account & 0xFFFF)) return c;
    }
    return nullptr;
}

static void open_client(Td *td, uint32_t account) {
    if (!is_loaded()) {
        static const char none[] = "{\"@type\":\"error\",\"code\":500,\"message\":\"TDLib is not installed\"}";
        return th_push(td->host, EV_TD, account, 0, 0, 0, none, sizeof none - 1, nullptr, 0);
    }
    pthread_mutex_lock(&mutex);
    // The client of a stopped account closes its database first.
    int64_t until = now_ms() + 15000;
    Client *old;
    while ((old = client_for(td, account)) && old->account != account && !atomic_load(&td->host->closing)) {
        if (!wait_change(until)) break;
    }
    Client *c = !old && !atomic_load(&td->host->closing) ? calloc(1, sizeof *c) : nullptr;
    if (c) {
        *c = (Client){.next = clients, .id = lib.create(), .td = td, .account = account};
        clients = c;
        // The first request starts the client, and an adapter waits for its first update.
        lib.send(c->id, "{\"@type\":\"getOption\",\"name\":\"version\"}");
        Thread t = {};
        if (!receiving && thread_start(&t, receive_main, nullptr)) {
            receiving = true;
            pthread_detach(t.thread);
        }
    }
    pthread_mutex_unlock(&mutex);
}

static void work(Host *h, Cmd *cmd) {
    if (atomic_load(&h->closing)) return;
    if (cmd->op == OP_TD_OPEN) return open_client(h->td, cmd->account);
    pthread_mutex_lock(&mutex);
    Client *c = client_for(h->td, cmd->account);
    if (c && c->account == cmd->account) {
        if (cmd->op == OP_TD_SEND && strlen(cmd->a) == cmd->alen) lib.send(c->id, cmd->a);
        if (cmd->op == OP_STOP) lib.send(c->id, "{\"@type\":\"close\"}");
    }
    pthread_mutex_unlock(&mutex);
}

Td *td_new(Host *h) {
    Td *td = calloc(1, sizeof *td);
    if (!td) return nullptr;
    td->host = h;
    h->td = td; // The worker reads it.
    if (worker_start(&td->worker, h, work)) return td;
    h->td = nullptr;
    worker_free(&td->worker);
    free(td);
    return nullptr;
}

void td_post(Td *td, Cmd *c) {
    if (c) worker_post(&td->worker, c);
}

void td_close(Td *td) {
    pthread_mutex_lock(&mutex);
    for (Client *c = clients; c; c = c->next) {
        if (c->td == td) lib.send(c->id, "{\"@type\":\"close\"}");
    }
    if (lib.loaded) pthread_cond_broadcast(&changed);
    pthread_mutex_unlock(&mutex);
    worker_end(&td->worker);
}

static bool has_client(Td *td) {
    for (Client *c = clients; c; c = c->next) {
        if (c->td == td) return true;
    }
    return false;
}

bool td_join(Td *td) {
    if (!thread_join(&td->worker.thread, td->host->deadline)) return false;
    pthread_mutex_lock(&mutex);
    while (has_client(td) && wait_change(td->host->deadline)) {}
    for (Client *c = clients; c; c = c->next) {
        if (c->td == td) c->td = nullptr;
    }
    while (td->busy && wait_change(td->host->deadline + 200)) {}
    bool ended = td->busy == 0;
    pthread_mutex_unlock(&mutex);
    return ended;
}

void td_free(Td *td) {
    worker_free(&td->worker);
    free(td);
}
