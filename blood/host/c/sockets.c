// The local sockets, on the io thread: the show and control endpoints beside the instance lock, and the
// listeners that take one browser redirect. The client side of the endpoints runs on the thread of Blood.
#include "th.h"

#include <errno.h>
#include <fcntl.h>
#include <netinet/in.h>
#include <poll.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/un.h>
#include <unistd.h>

enum { SHOW, CONTROL, REDIRECT, MAX_CONNECTIONS = 8 };
enum : size_t { MAX_SHOW = 32, MAX_REQUEST = 64 << 10, MAX_REPLY = 64 << 20, MAX_HTTP = 8 << 10 };
enum { SHOW_MS = 200, REQUEST_MS = 2000, ANSWER_MS = 10000, WRITE_MS = 10000, HTTP_MS = 5000, LINGER_MS = 1000 };

typedef struct Server {
    struct Server *next;
    Sockets *home;
    int kind, fd;
    uint32_t account;
    char *path; // of a Unix socket
    dev_t dev;
    ino_t ino;
    bool dead;
} Server;

enum Step { READING, WAITING, WRITING, LINGERING };

typedef struct Conn {
    struct Conn *next;
    Sockets *home;
    int kind, fd;
    uint32_t account;
    uint64_t id;
    enum Step step;
    Buf in, out;
    size_t sent;
    int64_t until;
    bool dead;
} Conn;

struct Sockets {
    Server *servers;
    Conn *conns;
    uint64_t last_id;
    bool closing;
};

Sockets *sockets_new(void) { return calloc(1, sizeof(Sockets)); }

static void server_free(Server *s) {
    close(s->fd);
    struct stat st;
    // Only the socket of this process: a later one can have the same path.
    if (s->path && lstat(s->path, &st) == 0 && st.st_dev == s->dev && st.st_ino == s->ino) unlink(s->path);
    free(s->path);
    free(s);
}

static void conn_free(Conn *c) {
    close(c->fd);
    buf_free(&c->in);
    buf_free(&c->out);
    free(c);
}

void sockets_free(Sockets *s) {
    for (Server *v = s->servers, *next; v; v = next) {
        next = v->next;
        server_free(v);
    }
    for (Conn *c = s->conns, *next; c; c = next) {
        next = c->next;
        conn_free(c);
    }
    free(s);
}

void sockets_closing(Sockets *s) {
    for (Server *v = s->servers; v; v = v->next) v->dead = true;
    for (Conn *c = s->conns; c; c = c->next) c->dead = true;
}

static bool unix_address(const char *path, size_t len, struct sockaddr_un *out) {
    *out = (struct sockaddr_un){.sun_family = AF_UNIX};
    if (len == 0 || len >= sizeof out->sun_path || memchr(path, 0, len)) return false;
    memcpy(out->sun_path, path, len);
    return true;
}

// Removes the socket of a process that ended with no clean up. Anything else at the path stays.
static bool remove_stale(const struct sockaddr_un *at) {
    struct stat st;
    if (lstat(at->sun_path, &st) < 0) return errno == ENOENT;
    if (!S_ISSOCK(st.st_mode)) return false;
    int fd = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC | SOCK_NONBLOCK, 0);
    if (fd < 0) return false;
    bool dead = connect(fd, (const struct sockaddr *)at, sizeof *at) < 0 && errno == ECONNREFUSED;
    close(fd);
    return dead && unlink(at->sun_path) == 0;
}

int sockets_serve(Host *h, uint32_t which) {
    char path[4096];
    struct sockaddr_un at;
    int len = snprintf(path, sizeof path, "%s/%s", h->data, which ? "instance.control" : "instance.show");
    if (len <= 0 || !unix_address(path, (size_t)len, &at) || !remove_stale(&at)) return 0;
    int fd = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC | SOCK_NONBLOCK, 0);
    if (fd < 0) return 0;
    // Nobody can connect before listen, so the mode is right before the first client.
    if (bind(fd, (struct sockaddr *)&at, sizeof at) < 0) {
        close(fd);
        return 0;
    }
    if (chmod(path, 0600) < 0 || listen(fd, MAX_CONNECTIONS) < 0) {
        unlink(path);
        close(fd);
        return 0;
    }
    Cmd *c = cmd_new(OP_SERVE, NO_ACCOUNT, (uint64_t)fd, which ? CONTROL : SHOW, path, (size_t)len, nullptr, 0);
    if (!c) {
        unlink(path);
        close(fd);
        return 0;
    }
    io_post(h->io, c);
    return 1;
}

static void add_server(Sockets *s, int kind, int fd, uint32_t account, const char *path) {
    Server *v = calloc(1, sizeof *v);
    if (!v) {
        close(fd);
        return;
    }
    *v = (Server){.next = s->servers, .home = s, .kind = kind, .fd = fd, .account = account, .path = path ? strdup(path) : nullptr};
    struct stat st;
    if (v->path && lstat(v->path, &st) == 0) {
        v->dev = st.st_dev;
        v->ino = st.st_ino;
    }
    s->servers = v;
}

// Only from a command: no watch of the loop points to a server then.
static void redirect_close(Sockets *s, uint32_t account) {
    for (Server **at = &s->servers; *at;) {
        Server *v = *at;
        if (v->kind != REDIRECT || v->account != account) {
            at = &v->next;
            continue;
        }
        *at = v->next;
        server_free(v);
    }
}

static void redirect_open(Io *io, Sockets *s, Cmd *c) {
    redirect_close(s, c->account);
    int fd = socket(AF_INET, SOCK_STREAM | SOCK_CLOEXEC | SOCK_NONBLOCK, 0);
    struct sockaddr_in at = {
        .sin_family = AF_INET, .sin_port = htons((uint16_t)c->n), .sin_addr.s_addr = htonl(INADDR_LOOPBACK)};
    if (fd >= 0) setsockopt(fd, SOL_SOCKET, SO_REUSEADDR, &(int){1}, sizeof(int));
    if (fd < 0 || c->n == 0 || c->n > 65535 || bind(fd, (struct sockaddr *)&at, sizeof at) < 0
        || listen(fd, MAX_CONNECTIONS) < 0) {
        if (fd >= 0) close(fd);
        return th_tell(io_host(io), EV_LOOPBACK_FAILED, c->account, 0, 0);
    }
    add_server(s, REDIRECT, fd, c->account, nullptr);
}

static void answer(Conn *c, const char *data, size_t len, int64_t limit) {
    buf_free(&c->in);
    if (!buf_add(&c->out, data, len)) c->dead = true;
    c->step = WRITING;
    c->until = now_ms() + limit;
}

void sockets_command(Io *io, Sockets *s, Cmd *c) {
    switch (c->op) {
    case OP_SERVE:
        return add_server(s, (int)c->n, (int)c->id, NO_ACCOUNT, c->a);
    case OP_LOOPBACK_OPEN:
        return redirect_open(io, s, c);
    case OP_LOOPBACK_CLOSE: case OP_STOP:
        redirect_close(s, c->account);
        for (Conn *k = s->conns; k; k = k->next) {
            if (k->kind == REDIRECT && k->account == c->account && k->step == READING) k->dead = true;
        }
        return;
    case OP_CLOSING:
        s->closing = true;
        return;
    case OP_REPLY:
        for (Conn *k = s->conns; k; k = k->next) {
            if (k->id != c->id || k->step != WAITING || k->dead) continue;
            if (c->alen > MAX_REPLY || memchr(c->a, '\n', c->alen)) {
                k->dead = true;
                return th_log("a control reply was refused");
            }
            answer(k, c->a, c->alen, WRITE_MS);
            if (!buf_add(&k->out, "\n", 1)) k->dead = true;
            return;
        }
        return;
    default:
        return;
    }
}

// ---- the connections

static size_t count_of(Sockets *s, int kind) {
    size_t n = 0;
    for (Conn *c = s->conns; c; c = c->next) n += c->kind == kind && !c->dead;
    return n;
}

static void on_door(Io *, void *owner, short) {
    Server *v = owner;
    Sockets *s = v->home;
    if (v->dead) return;
    int fd = accept4(v->fd, nullptr, nullptr, SOCK_CLOEXEC | SOCK_NONBLOCK);
    if (fd < 0) return;
    struct ucred who;
    socklen_t len = sizeof who;
    bool local = v->kind != REDIRECT;
    bool known = !local || (getsockopt(fd, SOL_SOCKET, SO_PEERCRED, &who, &len) == 0 && who.uid == getuid());
    Conn *c = known && count_of(s, v->kind) < MAX_CONNECTIONS ? calloc(1, sizeof *c) : nullptr;
    if (!c) {
        close(fd);
        return;
    }
    int limit = v->kind == SHOW ? SHOW_MS : v->kind == CONTROL ? REQUEST_MS : HTTP_MS;
    *c = (Conn){.next = s->conns, .home = s, .kind = v->kind, .fd = fd, .account = v->account,
                .id = ++s->last_id, .until = now_ms() + limit};
    s->conns = c;
}

static const char PAGE[] =
    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nCache-Control: no-store\r\nReferrer-Policy: "
    "no-referrer\r\nConnection: close\r\n\r\n<!doctype html><title>Thinwire</title><p>You can close this page and go "
    "back to Thinwire.</p>";
static const char NOT_FOUND[] =
    "HTTP/1.1 404 Not Found\r\nContent-Type: text/plain\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";

// A redirect of a login has a code or an error in its query. A browser also asks for an icon.
static bool is_redirect(const char *target, size_t len) {
    const char *query = memchr(target, '?', len);
    if (target[0] != '/' || !query) return false;
    for (const char *at = query, *end = target + len; at < end; at++) {
        if (*at != '?' && *at != '&') continue;
        size_t left = (size_t)(end - at - 1);
        if ((left >= 5 && memcmp(at + 1, "code=", 5) == 0) || (left >= 6 && memcmp(at + 1, "error=", 6) == 0)) return true;
    }
    return false;
}

static void take_http(Io *io, Sockets *s, Conn *c) {
    if (!memmem(c->in.data, c->in.len, "\r\n\r\n", 4)) {
        if (c->in.len >= MAX_HTTP) c->dead = true;
        return;
    }
    char *start = c->in.data, *end = memchr(start, '\r', c->in.len);
    char *target = start + 4, *space = memchr(start, ' ', (size_t)(end - start));
    char *after = space ? memchr(space + 1, ' ', (size_t)(end - space - 1)) : nullptr;
    bool get = space == start + 3 && memcmp(start, "GET ", 4) == 0 && after;
    Server *server = s->servers;
    while (server && !(server->kind == REDIRECT && server->account == c->account && !server->dead)) server = server->next;
    if (!get || !server || !is_redirect(target, (size_t)(after - target))) return answer(c, NOT_FOUND, sizeof NOT_FOUND - 1, HTTP_MS);
    server->dead = true;
    th_push(io_host(io), EV_LOOPBACK, c->account, 0, 0, 0, target, (size_t)(after - target), nullptr, 0);
    answer(c, PAGE, sizeof PAGE - 1, HTTP_MS);
}

static void take_request(Io *io, Sockets *s, Conn *c) {
    if (c->kind == REDIRECT) return take_http(io, s, c);
    char *nl = memchr(c->in.data, '\n', c->in.len);
    if (!nl) {
        if (c->in.len > (c->kind == SHOW ? MAX_SHOW : MAX_REQUEST)) c->dead = true;
        return;
    }
    size_t len = (size_t)(nl - c->in.data);
    if (c->kind == SHOW) {
        if (len != 4 || memcmp(c->in.data, "show", 4) != 0) {
            c->dead = true;
            return;
        }
        if (s->closing) return answer(c, "closing\n", 8, SHOW_MS);
        answer(c, "shown\n", 6, SHOW_MS);
        return th_tell(io_host(io), EV_SHOW, NO_ACCOUNT, 0, 0);
    }
    c->step = WAITING;
    c->until = now_ms() + ANSWER_MS;
    th_push(io_host(io), EV_CONTROL, NO_ACCOUNT, c->id, 0, 0, c->in.data, len, nullptr, 0);
    buf_free(&c->in);
}

static void on_client(Io *io, void *owner, short events) {
    Conn *c = owner;
    if (c->dead) return;
    if (c->step == WAITING) {
        c->dead = events & (POLLHUP | POLLERR);
        return;
    }
    if (c->step == WRITING) {
        ssize_t put = send(c->fd, c->out.data + c->sent, c->out.len - c->sent, MSG_NOSIGNAL);
        if (put < 0) {
            c->dead = errno != EAGAIN && errno != EINTR;
            return;
        }
        c->sent += (size_t)put;
        if (c->sent < c->out.len) return;
        shutdown(c->fd, SHUT_WR);
        // The client reads the answer first and closes. A close here can lose the answer of a TCP client.
        c->step = LINGERING;
        c->until = now_ms() + LINGER_MS;
        return;
    }
    char part[4096];
    ssize_t got = recv(c->fd, part, sizeof part, 0);
    if (got < 0 && (errno == EAGAIN || errno == EINTR)) return;
    if (got <= 0) {
        c->dead = true;
        return;
    }
    if (c->step == LINGERING) return;
    if (!buf_add(&c->in, part, (size_t)got)) c->dead = true;
    else take_request(io, c->home, c);
    explicit_bzero(part, sizeof part);
}

void sockets_prepare(Io *io, Sockets *s) {
    int64_t now = now_ms();
    for (Conn **at = &s->conns; *at;) {
        Conn *c = *at;
        if (!c->dead && now < c->until) {
            at = &c->next;
            continue;
        }
        *at = c->next;
        conn_free(c);
    }
    for (Server **at = &s->servers; *at;) {
        Server *v = *at;
        if (!v->dead) {
            at = &v->next;
            continue;
        }
        *at = v->next;
        server_free(v);
    }
    for (Server *v = s->servers; v; v = v->next) io_watch(io, v->fd, POLLIN, on_door, v);
    for (Conn *c = s->conns; c; c = c->next) {
        io_wake_at(io, c->until);
        io_watch(io, c->fd, c->step == WRITING ? POLLOUT : c->step == WAITING ? 0 : POLLIN, on_client, c);
    }
}

// ---- the client: `thinwire status` and a second launch

typedef struct Answer {
    struct Answer *next;
    uint64_t token;
    Buf text;
} Answer;

static pthread_mutex_t answers_mutex = PTHREAD_MUTEX_INITIALIZER;
static Answer *answers;
static uint64_t last_token;

static bool wait_for(int fd, short events, int64_t until) {
    for (;;) {
        int64_t left = until - now_ms();
        if (left <= 0) return false;
        int got = poll(&(struct pollfd){.fd = fd, .events = events}, 1, (int)left);
        if (got > 0) return true;
        if (got < 0 && errno != EINTR) return false;
    }
}

int32_t thinwire_host_ask(const char *path, size_t path_len, const char *line, size_t line_len, uint32_t limit_ms,
                          uint64_t *token, uint64_t *len) {
    struct sockaddr_un at;
    int64_t until = now_ms() + limit_ms;
    if (!unix_address(path, path_len, &at) || memchr(line, '\n', line_len)) return 1;
    int fd = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC | SOCK_NONBLOCK, 0);
    if (fd < 0) return 1;
    struct ucred who;
    socklen_t who_len = sizeof who;
    if (connect(fd, (struct sockaddr *)&at, sizeof at) < 0) {
        bool busy = errno == EAGAIN;
        close(fd);
        return busy ? 2 : 1;
    }
    Answer *a = calloc(1, sizeof *a);
    Buf request = {};
    bool ok = a && getsockopt(fd, SOL_SOCKET, SO_PEERCRED, &who, &who_len) == 0 && who.uid == getuid()
        && buf_add(&request, line, line_len) && buf_add(&request, "\n", 1);
    for (size_t sent = 0; ok && sent < request.len;) {
        ok = wait_for(fd, POLLOUT, until);
        ssize_t put = ok ? send(fd, request.data + sent, request.len - sent, MSG_NOSIGNAL) : 0;
        if (put > 0) sent += (size_t)put;
        else if (put < 0) ok = errno == EAGAIN || errno == EINTR;
    }
    buf_free(&request);
    bool complete = false;
    char *part = ok ? malloc(1 << 16) : nullptr;
    while (part && !complete && wait_for(fd, POLLIN, until)) {
        ssize_t got = recv(fd, part, 1 << 16, 0);
        if (got < 0 && (errno == EAGAIN || errno == EINTR)) continue;
        if (got <= 0) break;
        char *nl = memchr(part, '\n', (size_t)got);
        if (!buf_add(&a->text, part, nl ? (size_t)(nl - part) : (size_t)got) || a->text.len > MAX_REPLY) break;
        complete = nl;
    }
    free(part);
    close(fd);
    if (!complete) {
        if (a) buf_free(&a->text);
        free(a);
        return 2;
    }
    pthread_mutex_lock(&answers_mutex);
    a->token = *token = ++last_token;
    a->next = answers;
    answers = a;
    pthread_mutex_unlock(&answers_mutex);
    *len = a->text.len;
    return 0;
}

void thinwire_host_answer(uint64_t token, char *out, size_t len) {
    pthread_mutex_lock(&answers_mutex);
    Answer **at = &answers;
    while (*at && (*at)->token != token) at = &(*at)->next;
    Answer *a = *at;
    if (a) *at = a->next;
    pthread_mutex_unlock(&answers_mutex);
    if (!a) return;
    if (a->text.len) memcpy(out, a->text.data, len < a->text.len ? len : a->text.len);
    buf_free(&a->text);
    free(a);
}
