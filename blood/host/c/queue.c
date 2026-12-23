// The one queue to Blood, and the byte buffers and commands of every thread.
#include "th.h"

#include <stdlib.h>
#include <string.h>
#include <sys/eventfd.h>
#include <unistd.h>

enum : size_t { MAX_BYTES = 64 << 20 };

bool buf_add(Buf *b, const void *data, size_t len) {
    if (len > SIZE_MAX / 4 - b->len) return false;
    if (b->len + len > b->cap) {
        size_t cap = b->cap ? b->cap : 256;
        while (cap < b->len + len) cap *= 2;
        // No realloc: it would leave the old bytes in freed memory.
        char *grown = malloc(cap);
        if (!grown) return false;
        if (b->len) memcpy(grown, b->data, b->len);
        if (b->data) explicit_bzero(b->data, b->len);
        free(b->data);
        b->data = grown;
        b->cap = cap;
    }
    if (len) memcpy(b->data + b->len, data, len);
    b->len += len;
    return true;
}

void buf_cut(Buf *b, size_t len) {
    if (!len) return;
    memmove(b->data, b->data + len, b->len - len);
    b->len -= len;
    if (b->len == 0 && b->cap > 1 << 16) buf_free(b);
}

void buf_free(Buf *b) {
    if (b->data) explicit_bzero(b->data, b->cap);
    free(b->data);
    *b = (Buf){};
}

static char *copy(const void *data, size_t len) {
    char *out = malloc(len + 1);
    if (!out) return nullptr;
    if (len) memcpy(out, data, len);
    out[len] = 0;
    return out;
}

Cmd *cmd_new(uint32_t op, uint32_t account, uint64_t id, uint64_t n, const void *a, size_t alen,
             const void *b, size_t blen) {
    Cmd *c = malloc(sizeof *c);
    if (!c) return nullptr;
    *c = (Cmd){.op = op, .account = account, .id = id, .n = n, .alen = alen, .blen = blen,
               .a = copy(a, alen), .b = copy(b, blen)};
    if (c->a && c->b) return c;
    c->alen = c->blen = 0;
    cmd_free(c);
    return nullptr;
}

void cmd_free(Cmd *c) {
    if (!c) return;
    if (c->a) explicit_bzero(c->a, c->alen);
    if (c->b) explicit_bzero(c->b, c->blen);
    free(c->a);
    free(c->b);
    free(c);
}

void inbox_init(Inbox *in) {
    pthread_mutex_init(&in->mutex, nullptr);
    in->first = nullptr;
    in->last = &in->first;
}

void inbox_put(Inbox *in, Cmd *c) {
    c->next = nullptr;
    pthread_mutex_lock(&in->mutex);
    *in->last = c;
    in->last = &c->next;
    pthread_mutex_unlock(&in->mutex);
}

Cmd *inbox_take_all(Inbox *in) {
    pthread_mutex_lock(&in->mutex);
    Cmd *all = in->first;
    in->first = nullptr;
    in->last = &in->first;
    pthread_mutex_unlock(&in->mutex);
    return all;
}

void inbox_free(Inbox *in) {
    for (Cmd *c = in->first, *next; c; c = next) {
        next = c->next;
        cmd_free(c);
    }
    pthread_mutex_destroy(&in->mutex);
}

bool queue_init(Queue *q, size_t capacity) {
    *q = (Queue){.capacity = capacity ? capacity : 1};
    q->last = &q->first;
    q->fd = eventfd(0, EFD_CLOEXEC | EFD_NONBLOCK);
    if (q->fd < 0) return false;
    pthread_mutex_init(&q->mutex, nullptr);
    pthread_cond_init(&q->room, nullptr);
    return true;
}

static void event_free(Event *e) {
    if (!e) return;
    explicit_bzero(e->data, e->len);
    free(e);
}

// The descriptor is readable exactly while the queue has an event. Call both with the mutex.
static void set_readable(Queue *q) { (void)!write(q->fd, &(uint64_t){1}, 8); }
static void clear_readable(Queue *q) { (void)!read(q->fd, &(uint64_t){}, 8); }

void queue_close(Queue *q) {
    pthread_mutex_lock(&q->mutex);
    q->closing = true;
    pthread_cond_broadcast(&q->room);
    pthread_mutex_unlock(&q->mutex);
}

void queue_free(Queue *q) {
    for (Event *e = q->first, *next; e; e = next) {
        next = e->next;
        event_free(e);
    }
    event_free(q->taken);
    close(q->fd);
    pthread_cond_destroy(&q->room);
    pthread_mutex_destroy(&q->mutex);
}

uint32_t queue_account(Queue *q, uint32_t word) {
    if (word >= ACCOUNTS) return word;
    pthread_mutex_lock(&q->mutex);
    uint32_t account = (uint32_t)q->age[word] << 16 | word;
    pthread_mutex_unlock(&q->mutex);
    return account;
}

static bool is_old(Queue *q, uint32_t account) {
    uint32_t word = account & 0xFFFF;
    return word < ACCOUNTS && q->age[word] != account >> 16;
}

// Removes the events that `drop` names. Call it with the mutex.
static void sweep(Queue *q, bool (*drop)(Queue *, Event *, uint64_t), uint32_t account, uint64_t id) {
    bool had = q->first;
    for (Event **at = &q->first; *at;) {
        Event *e = *at;
        if ((account != UINT32_MAX && e->account != account) || !drop(q, e, id)) {
            at = &e->next;
            continue;
        }
        *at = e->next;
        q->count--;
        q->bytes -= e->len;
        event_free(e);
    }
    q->last = &q->first;
    while (*q->last) q->last = &(*q->last)->next;
    if (had && !q->first) clear_readable(q);
    pthread_cond_broadcast(&q->room);
}

static bool drop_old(Queue *q, Event *e, uint64_t) { return is_old(q, e->account); }
static bool drop_timer(Queue *, Event *e, uint64_t id) { return e->kind == EV_TIMER && e->id == id; }

void queue_forget_account(Queue *q, uint32_t account) {
    uint32_t word = account & 0xFFFF;
    if (word >= ACCOUNTS) return;
    pthread_mutex_lock(&q->mutex);
    q->age[word]++;
    sweep(q, drop_old, UINT32_MAX, 0);
    pthread_mutex_unlock(&q->mutex);
}

void queue_forget_timer(Queue *q, uint32_t account, uint64_t id) {
    pthread_mutex_lock(&q->mutex);
    sweep(q, drop_timer, account, id);
    pthread_mutex_unlock(&q->mutex);
}

void th_push(Host *h, enum Kind kind, uint32_t account, uint64_t id, int64_t a, int64_t b,
             const void *x, size_t xlen, const void *y, size_t ylen) {
    Queue *q = &h->queue;
    Event *e = malloc(sizeof *e + xlen + ylen);
    if (!e) {
        th_log("an event was lost: no memory");
        return;
    }
    *e = (Event){.kind = kind, .account = account, .id = id, .a = a, .b = b, .len = xlen + ylen, .split = xlen};
    if (xlen) memcpy(e->data, x, xlen);
    if (ylen) memcpy(e->data + xlen, y, ylen);

    pthread_mutex_lock(&q->mutex);
    while (!q->closing && !is_old(q, account) && (q->count >= q->capacity || q->bytes >= MAX_BYTES))
        pthread_cond_wait(&q->room, &q->mutex);
    if (q->closing || is_old(q, account)) {
        pthread_mutex_unlock(&q->mutex);
        event_free(e);
        return;
    }
    if (!q->first) set_readable(q);
    *q->last = e;
    q->last = &e->next;
    q->count++;
    q->bytes += e->len;
    pthread_mutex_unlock(&q->mutex);
}

void th_tell(Host *h, enum Kind kind, uint32_t account, uint64_t id, int64_t a) {
    th_push(h, kind, account, id, a, 0, nullptr, 0, nullptr, 0);
}
