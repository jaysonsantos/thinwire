// HTTP and web sockets, on one thread with one curl multi handle.
#include "th.h"

#include <arpa/inet.h>
#include <curl/curl.h>
#include <netinet/in.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <strings.h>
#include <sys/socket.h>
#include <unistd.h>

enum : size_t { MAX_HEADERS = 256 << 10, MAX_MESSAGE = 16 << 20, MAX_WAITING = 16 << 20, MAX_ERROR = 64 << 10 };
enum : long { CONNECT_MS = 15000, WS_CONNECT_MS = 30000, MAX_CONNECTIONS = 64 };

typedef struct Transfer {
    struct Transfer *next;
    Net *net;
    CURL *easy;
    uint32_t account;
    uint64_t id;
    bool socket, dead;
    // HTTP
    struct curl_slist *headers;
    curl_mime *mime;
    char *body, *save_as;
    size_t body_len, got;
    uint64_t max_bytes;
    Buf head, answer;
    Save save;
    bool saving, too_long, not_public, not_saved, public_only;
    // Web socket
    bool open, text;
    curl_socket_t fd;
    Buf in, out;
    size_t sent;
    // The frame lengths of `out`: one message after the other.
    size_t *lengths, first, count, cap;
} Transfer;

struct Net {
    Host *host;
    Thread thread;
    Inbox inbox;
    CURLM *multi;
    Transfer *transfers;
    char part[1 << 16];
};

void net_wake(Net *n) { curl_multi_wakeup(n->multi); }

void net_post(Net *n, Cmd *c) {
    if (!c) return;
    inbox_put(&n->inbox, c);
    net_wake(n);
}

// ---- public addresses

static bool is_public4(uint32_t ip) {
    static const struct {
        uint32_t base;
        int bits;
    } refused[] = {
        {0x00000000, 8}, {0x0A000000, 8}, {0x64400000, 10}, {0x7F000000, 8}, {0xA9FE0000, 16}, {0xAC100000, 12},
        {0xC0000000, 24}, {0xC0000200, 24}, {0xC0586300, 24}, {0xC0A80000, 16}, {0xC6120000, 15}, {0xC6336400, 24},
        {0xCB007100, 24}, {0xE0000000, 4}, {0xF0000000, 4},
    };
    for (size_t i = 0; i < sizeof refused / sizeof *refused; i++) {
        if ((ip ^ refused[i].base) >> (32 - refused[i].bits) == 0) return false;
    }
    return true;
}

static bool is_public6(const uint8_t b[16]) {
    static const uint8_t mapped[12] = {[10] = 0xFF, [11] = 0xFF};
    if (memcmp(b, mapped, 12) == 0) return is_public4((uint32_t)b[12] << 24 | b[13] << 16 | b[14] << 8 | b[15]);
    // Only 2000::/3 has public hosts, and in it these are tunnels, tests, and documentation.
    if (b[0] >> 5 != 1) return false;
    if (b[0] == 0x20 && b[1] == 0x01 && b[2] < 0x02) return false;                 // 2001::/23
    if (b[0] == 0x20 && b[1] == 0x01 && b[2] == 0x0D && b[3] == 0xB8) return false; // 2001:db8::/32
    if (b[0] == 0x20 && b[1] == 0x02) return false;                                 // 2002::/16
    return !(b[0] == 0x3F && b[1] == 0xFF && b[2] < 0x10);                          // 3fff::/20
}

// curl calls this with the address of each connection, after each lookup and each redirect.
static curl_socket_t open_socket(void *arg, curlsocktype, struct curl_sockaddr *at) {
    Transfer *t = arg;
    bool ok = false;
    if (at->family == AF_INET) ok = is_public4(ntohl(((struct sockaddr_in *)&at->addr)->sin_addr.s_addr));
    if (at->family == AF_INET6) ok = is_public6(((struct sockaddr_in6 *)&at->addr)->sin6_addr.s6_addr);
    if (!ok) {
        t->not_public = true;
        return CURL_SOCKET_BAD;
    }
    return socket(at->family, at->socktype | SOCK_CLOEXEC, at->protocol);
}

// ---- one transfer

static void transfer_free(Transfer *t) {
    if (t->easy) {
        // The lookup of a name can take many seconds, and the end of the app does not wait for it.
        if (atomic_load(&t->net->host->closing)) curl_easy_setopt(t->easy, CURLOPT_QUICK_EXIT, 1L);
        curl_multi_remove_handle(t->net->multi, t->easy);
        curl_easy_cleanup(t->easy);
    }
    curl_mime_free(t->mime);
    curl_slist_free_all(t->headers);
    if (t->body) explicit_bzero(t->body, t->body_len);
    free(t->body);
    free(t->save_as);
    if (t->saving) save_end(&t->save, false);
    buf_free(&t->head);
    buf_free(&t->answer);
    buf_free(&t->in);
    buf_free(&t->out);
    free(t->lengths);
    free(t);
}

static void failed(Transfer *t, const char *why) {
    t->dead = true;
    if (t->socket) return th_tell(t->net->host, EV_WS_CLOSED, t->account, t->id, 0);
    th_push(t->net->host, EV_HTTP_FAILED, t->account, t->id, 0, 0, why, strlen(why), nullptr, 0);
}

static size_t on_header(char *data, size_t, size_t len, void *arg) {
    Transfer *t = arg;
    // Each answer of a redirect starts with its status line: only the last one counts.
    if (len >= 5 && memcmp(data, "HTTP/", 5) == 0) {
        buf_free(&t->head);
        return len;
    }
    size_t text = len;
    while (text && (data[text - 1] == '\r' || data[text - 1] == '\n')) text--;
    if (text == 0) return len;
    if (t->head.len + text >= MAX_HEADERS || !buf_add(&t->head, data, text) || !buf_add(&t->head, "\n", 1)) {
        t->too_long = true;
        return 0;
    }
    return len;
}

static long status_of(Transfer *t) {
    long status = 0;
    curl_easy_getinfo(t->easy, CURLINFO_RESPONSE_CODE, &status);
    return status;
}

static bool save_starts(Transfer *t) {
    if (t->saving) return true;
    t->saving = save_begin(t->net->host, t->account, t->save_as, &t->save);
    t->not_saved = !t->saving;
    return t->saving;
}

static size_t on_body(char *data, size_t, size_t len, void *arg) {
    Transfer *t = arg;
    long status = status_of(t);
    bool to_file = t->save_as && status >= 200 && status < 300;
    uint64_t most = t->save_as && !to_file && t->max_bytes > MAX_ERROR ? MAX_ERROR : t->max_bytes;
    t->got += len;
    if (t->got > most) {
        t->too_long = true;
        return CURL_WRITEFUNC_ERROR;
    }
    if (!to_file) return buf_add(&t->answer, data, len) ? len : CURL_WRITEFUNC_ERROR;
    if (save_starts(t) && save_write(&t->save, data, len)) return len;
    t->not_saved = true;
    return CURL_WRITEFUNC_ERROR;
}

static Transfer *transfer_new(Net *n, Cmd *c) {
    Transfer *t = calloc(1, sizeof *t);
    if (!t) return nullptr;
    t->net = n;
    t->account = c->account;
    t->id = c->id;
    t->fd = CURL_SOCKET_BAD;
    t->easy = curl_easy_init();
    if (t->easy) {
        curl_easy_setopt(t->easy, CURLOPT_PRIVATE, t);
        curl_easy_setopt(t->easy, CURLOPT_NOSIGNAL, 1L);
        curl_easy_setopt(t->easy, CURLOPT_SSL_VERIFYPEER, 1L);
        curl_easy_setopt(t->easy, CURLOPT_SSL_VERIFYHOST, 2L);
        curl_easy_setopt(t->easy, CURLOPT_TCP_KEEPALIVE, 1L);
    }
    t->next = n->transfers;
    n->transfers = t;
    return t;
}

typedef struct {
    const uint8_t *at, *end;
    bool bad;
} Reader;

static uint64_t number(Reader *r, int bytes) {
    uint64_t out = 0;
    if (r->end - r->at < bytes) {
        r->bad = true;
        return 0;
    }
    for (int i = 0; i < bytes; i++) out |= (uint64_t)*r->at++ << (8 * i);
    return out;
}

// A text of the request, with a NUL after it. A text with a NUL inside is not valid here.
static char *text(Reader *r) {
    size_t len = number(r, 4);
    if (r->bad || (size_t)(r->end - r->at) < len || memchr(r->at, 0, len)) {
        r->bad = true;
        return nullptr;
    }
    char *out = strndup((const char *)r->at, len);
    r->at += len;
    if (!out) r->bad = true;
    return out;
}

static bool is_clean(const char *s) { return !strpbrk(s, "\r\n"); }

static bool add_header(Transfer *t, const char *name, const char *value) {
    if (!*name || !is_clean(name) || !is_clean(value) || strpbrk(name, ": ;")) return false;
    size_t len = strlen(name) + strlen(value) + 3;
    char *line = malloc(len);
    if (!line) return false;
    // curl sends a header with no value only when it ends with ";".
    snprintf(line, len, *value ? "%s: %s" : "%s;", name, value);
    struct curl_slist *list = curl_slist_append(t->headers, line);
    explicit_bzero(line, len);
    free(line);
    if (!list) return false;
    t->headers = list;
    return true;
}

// The parts come in the order of `pack_request` in host.blood. Gives the reason of a refusal.
static const char *http_setup(Transfer *t, Cmd *c) {
    Reader r = {(const uint8_t *)c->a, (const uint8_t *)c->a + c->alen, false};
    CURL *e = t->easy;
    t->max_bytes = number(&r, 8);
    long timeout = (long)number(&r, 4), redirects = (long)number(&r, 4);
    t->public_only = number(&r, 4);
    uint64_t headers = number(&r, 4), parts = number(&r, 4);
    char *method = text(&r), *url = text(&r);
    t->save_as = text(&r);
    const char *why = nullptr;
    if (r.bad || !*method || strspn(method, "ABCDEFGHIJKLMNOPQRSTUVWXYZ") != strlen(method)) why = "bad request";
    for (uint64_t i = 0; i < headers && !why; i++) {
        char *name = text(&r), *value = text(&r);
        if (r.bad || !add_header(t, name, value)) why = "bad header";
        free(name);
        if (value) explicit_bzero(value, strlen(value));
        free(value);
    }
    if (!why && parts) t->mime = curl_mime_init(e);
    for (uint64_t i = 0; i < parts && !why; i++) {
        char *name = text(&r), *value = text(&r), *path = text(&r), *filename = text(&r);
        curl_mimepart *part = r.bad ? nullptr : curl_mime_addpart(t->mime);
        if (!part || curl_mime_name(part, name) != CURLE_OK) why = "bad form";
        else if (*path && (access(path, R_OK) < 0 || curl_mime_filedata(part, path) != CURLE_OK)) why = "file not readable";
        else if (!*path && curl_mime_data(part, value, CURL_ZERO_TERMINATED) != CURLE_OK) why = "bad form";
        else if (*filename) curl_mime_filename(part, filename);
        free(name);
        free(value);
        free(path);
        free(filename);
    }
    if (!why && !add_header(t, "Expect", " ")) why = "no memory";
    if (!why) {
        if (t->save_as && !*t->save_as) {
            free(t->save_as);
            t->save_as = nullptr;
        }
        if (c->blen) {
            t->body = c->b; // The command gives its body away.
            t->body_len = c->blen;
            c->b = nullptr;
            c->blen = 0;
        }
        curl_easy_setopt(e, CURLOPT_URL, url);
        curl_easy_setopt(e, CURLOPT_PROTOCOLS_STR, "http,https");
        curl_easy_setopt(e, CURLOPT_REDIR_PROTOCOLS_STR, "http,https");
        curl_easy_setopt(e, CURLOPT_FOLLOWLOCATION, redirects ? 1L : 0L);
        curl_easy_setopt(e, CURLOPT_MAXREDIRS, redirects);
        curl_easy_setopt(e, CURLOPT_HTTPHEADER, t->headers);
        curl_easy_setopt(e, CURLOPT_ACCEPT_ENCODING, "");
        curl_easy_setopt(e, CURLOPT_TIMEOUT_MS, timeout ? timeout : 30000L);
        curl_easy_setopt(e, CURLOPT_CONNECTTIMEOUT_MS, (long)CONNECT_MS);
        curl_easy_setopt(e, CURLOPT_HEADERFUNCTION, on_header);
        curl_easy_setopt(e, CURLOPT_HEADERDATA, t);
        curl_easy_setopt(e, CURLOPT_WRITEFUNCTION, on_body);
        curl_easy_setopt(e, CURLOPT_WRITEDATA, t);
        if (t->mime) {
            curl_easy_setopt(e, CURLOPT_MIMEPOST, t->mime);
        } else if (t->body || strcmp(method, "POST") == 0) {
            curl_easy_setopt(e, CURLOPT_POST, 1L);
            curl_easy_setopt(e, CURLOPT_POSTFIELDSIZE_LARGE, (curl_off_t)t->body_len);
            curl_easy_setopt(e, CURLOPT_POSTFIELDS, t->body ? t->body : "");
        }
        if (strcmp(method, "HEAD") == 0) curl_easy_setopt(e, CURLOPT_NOBODY, 1L);
        else if (strcmp(method, "GET") != 0 && strcmp(method, "POST") != 0) curl_easy_setopt(e, CURLOPT_CUSTOMREQUEST, method);
        if (t->public_only) {
            // A connection of another request can go to an address that is not public, so none is used again.
            curl_easy_setopt(e, CURLOPT_PROXY, "");
            curl_easy_setopt(e, CURLOPT_FRESH_CONNECT, 1L);
            curl_easy_setopt(e, CURLOPT_FORBID_REUSE, 1L);
            curl_easy_setopt(e, CURLOPT_OPENSOCKETFUNCTION, open_socket);
            curl_easy_setopt(e, CURLOPT_OPENSOCKETDATA, t);
        }
    }
    free(method);
    free(url);
    return why;
}

static void http_start(Net *n, Cmd *c) {
    Transfer *t = transfer_new(n, c);
    if (!t) return;
    const char *why = t->easy ? http_setup(t, c) : "no memory";
    if (!why && curl_multi_add_handle(n->multi, t->easy) != CURLM_OK) why = "no memory";
    if (why) failed(t, why);
}

static const char *reason(Transfer *t, CURLcode code) {
    if (t->not_public) return "the address is not public";
    if (t->too_long) return "the answer is too long";
    if (t->not_saved) return "the file cannot be written";
    switch (code) {
    case CURLE_OPERATION_TIMEDOUT: return "timeout";
    case CURLE_COULDNT_RESOLVE_HOST: return "the name is not known";
    case CURLE_COULDNT_CONNECT: return "no connection";
    case CURLE_PEER_FAILED_VERIFICATION: case CURLE_SSL_CONNECT_ERROR: return "the certificate is not valid";
    case CURLE_TOO_MANY_REDIRECTS: return "too many redirects";
    case CURLE_UNSUPPORTED_PROTOCOL: case CURLE_URL_MALFORMAT: return "bad address";
    default: return "the connection failed";
    }
}

static void http_done(Transfer *t, CURLcode code) {
    long status = status_of(t);
    if (code != CURLE_OK) return failed(t, reason(t, code));
    if (t->save_as && status >= 200 && status < 300) {
        bool ok = save_starts(t);
        if (ok) ok = save_end(&t->save, true);
        t->saving = false;
        if (!ok) return failed(t, "the file cannot be written");
    }
    t->dead = true;
    th_push(t->net->host, EV_HTTP, t->account, t->id, status, 0, t->head.data, t->head.len, t->answer.data, t->answer.len);
}

// ---- web sockets

static Transfer *socket_of(Net *n, Cmd *c) {
    for (Transfer *t = n->transfers; t; t = t->next) {
        if (t->socket && !t->dead && t->account == c->account && t->id == c->id) return t;
    }
    return nullptr;
}

static void ws_close(Transfer *t) {
    size_t sent;
    if (t->open) (void)curl_ws_send(t->easy, "\x03\xE8", 2, &sent, 0, CURLWS_CLOSE);
    failed(t, "");
}

static void ws_start(Net *n, Cmd *c) {
    Transfer *old = socket_of(n, c);
    if (old) ws_close(old);
    Transfer *t = transfer_new(n, c);
    if (!t) return;
    t->socket = true;
    if (!t->easy) return failed(t, "");
    curl_easy_setopt(t->easy, CURLOPT_URL, c->a);
    curl_easy_setopt(t->easy, CURLOPT_PROTOCOLS_STR, "ws,wss");
    curl_easy_setopt(t->easy, CURLOPT_CONNECT_ONLY, 2L);
    curl_easy_setopt(t->easy, CURLOPT_TIMEOUT_MS, (long)WS_CONNECT_MS);
    if (strlen(c->a) != c->alen || curl_multi_add_handle(n->multi, t->easy) != CURLM_OK) failed(t, "");
}

static void ws_queue(Transfer *t, const char *data, size_t len) {
    if (t->first == t->count) t->first = t->count = 0;
    if (t->count == t->cap) {
        size_t cap = t->cap ? t->cap * 2 : 16;
        size_t *grown = realloc(t->lengths, cap * sizeof *grown);
        if (!grown) return ws_close(t);
        t->lengths = grown;
        t->cap = cap;
    }
    if (t->out.len - t->sent + len > MAX_WAITING || !buf_add(&t->out, data, len)) return ws_close(t);
    t->lengths[t->count++] = len;
}

static void ws_write(Transfer *t) {
    while (!t->dead && t->first < t->count) {
        size_t put = 0, len = t->lengths[t->first];
        CURLcode code = curl_ws_send(t->easy, t->out.data + t->sent, len, &put, 0, CURLWS_TEXT);
        t->sent += put;
        t->lengths[t->first] = len - put;
        if (code == CURLE_AGAIN) return;
        if (code != CURLE_OK) return ws_close(t);
        if (put == len) t->first++;
    }
    buf_free(&t->out);
    t->sent = 0;
}

static void ws_read(Transfer *t) {
    while (!t->dead) {
        size_t got = 0;
        const struct curl_ws_frame *frame = nullptr;
        CURLcode code = curl_ws_recv(t->easy, t->net->part, sizeof t->net->part, &got, &frame);
        if (code == CURLE_AGAIN) return;
        if (code != CURLE_OK || !frame || frame->flags & CURLWS_CLOSE) return ws_close(t);
        if (frame->flags & (CURLWS_PING | CURLWS_PONG)) continue;
        if (frame->flags & (CURLWS_TEXT | CURLWS_BINARY)) t->text = frame->flags & CURLWS_TEXT;
        if (t->in.len + got > MAX_MESSAGE || !buf_add(&t->in, t->net->part, got)) return ws_close(t);
        if (frame->bytesleft || frame->flags & CURLWS_CONT) continue;
        if (t->text) th_push(t->net->host, EV_WS_TEXT, t->account, t->id, 0, 0, t->in.data, t->in.len, nullptr, 0);
        buf_free(&t->in);
        if (atomic_load(&t->net->host->closing)) return;
    }
}

static void ws_opened(Transfer *t, CURLcode code) {
    if (code != CURLE_OK || curl_easy_getinfo(t->easy, CURLINFO_ACTIVESOCKET, &t->fd) != CURLE_OK
        || t->fd == CURL_SOCKET_BAD) {
        return failed(t, "");
    }
    t->open = true;
    th_tell(t->net->host, EV_WS_OPENED, t->account, t->id, 0);
}

// ---- the loop

static void command(Net *n, Cmd *c) {
    Transfer *t;
    switch (c->op) {
    case OP_HTTP:
        return http_start(n, c);
    case OP_WS_OPEN:
        return ws_start(n, c);
    case OP_WS_SEND:
        t = socket_of(n, c);
        if (t && t->open) ws_queue(t, c->a, c->alen);
        return;
    case OP_WS_CLOSE:
        t = socket_of(n, c);
        if (t) ws_close(t);
        return;
    case OP_STOP:
        for (t = n->transfers; t; t = t->next) {
            if (t->account == c->account) t->dead = true;
        }
        return;
    default:
        return;
    }
}

static void sweep(Net *n, bool all) {
    for (Transfer **at = &n->transfers; *at;) {
        Transfer *t = *at;
        if (!t->dead && !all) {
            at = &t->next;
            continue;
        }
        *at = t->next;
        transfer_free(t);
    }
}

static void *net_main(void *arg) {
    Net *n = arg;
    while (!atomic_load(&n->host->closing)) {
        for (Cmd *c = inbox_take_all(&n->inbox), *next; c; c = next) {
            next = c->next;
            command(n, c);
            cmd_free(c);
        }
        int running, left;
        curl_multi_perform(n->multi, &running);
        for (CURLMsg *m; (m = curl_multi_info_read(n->multi, &left));) {
            if (m->msg != CURLMSG_DONE) continue;
            Transfer *t;
            curl_easy_getinfo(m->easy_handle, CURLINFO_PRIVATE, &t);
            CURLcode code = m->data.result;
            if (t->dead) continue;
            if (t->socket) ws_opened(t, code);
            else http_done(t, code);
        }
        struct curl_waitfd waits[MAX_CONNECTIONS];
        unsigned count = 0;
        for (Transfer *t = n->transfers; t; t = t->next) {
            if (!t->open || t->dead) continue;
            ws_read(t);
            if (!t->dead) ws_write(t);
            if (t->dead || count == MAX_CONNECTIONS) continue;
            bool more = t->first < t->count;
            waits[count++] = (struct curl_waitfd){.fd = t->fd, .events = (short)(CURL_WAIT_POLLIN | (more ? CURL_WAIT_POLLOUT : 0))};
        }
        sweep(n, false);
        curl_multi_poll(n->multi, waits, count, 60000, nullptr);
    }
    for (Transfer *t = n->transfers; t; t = t->next) {
        if (t->open && !t->dead) ws_close(t);
    }
    sweep(n, true);
    return nullptr;
}

Net *net_new(Host *h) {
    Net *n = calloc(1, sizeof *n);
    if (!n) return nullptr;
    n->host = h;
    inbox_init(&n->inbox);
    n->multi = curl_multi_init();
    if (n->multi) {
        curl_multi_setopt(n->multi, CURLMOPT_MAX_TOTAL_CONNECTIONS, (long)MAX_CONNECTIONS);
        if (thread_start(&n->thread, net_main, n)) return n;
    }
    net_free(n);
    return nullptr;
}

bool net_join(Net *n) { return thread_join(&n->thread, n->host->deadline); }

void net_free(Net *n) {
    if (n->multi) curl_multi_cleanup(n->multi);
    inbox_free(&n->inbox);
    free(n);
}
