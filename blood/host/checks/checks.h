// The functions that Blood calls, for the check programs in C.
#pragma once

#include "th.h"

#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

typedef struct {
    uint32_t kind, account;
    uint64_t id;
    int64_t a, b;
    uint64_t len, split;
} Head;

uint64_t thinwire_host_open(const char *texts, size_t len, uint64_t capacity, int32_t *error);
void thinwire_host_close(uint64_t h);
int32_t thinwire_host_fd(uint64_t h);
int32_t thinwire_host_wait(uint64_t h, uint32_t limit_ms);
int32_t thinwire_host_next(uint64_t h, Head *head);
void thinwire_host_take(uint64_t h, char *out, size_t len);
int32_t thinwire_host_run(uint64_t h, uint32_t op, uint32_t word, uint64_t id, uint64_t n, const char *a, size_t alen,
                          const char *b, size_t blen);
uint64_t thinwire_host_folder(uint64_t h, uint32_t word, uint32_t which, char *out, size_t cap);
int32_t thinwire_host_lock(uint64_t h);
int32_t thinwire_host_serve(uint64_t h, uint32_t which);
int32_t thinwire_host_ask(const char *path, size_t path_len, const char *line, size_t line_len, uint32_t limit_ms,
                          uint64_t *token, uint64_t *len);
void thinwire_host_answer(uint64_t token, char *out, size_t len);
int32_t thinwire_host_progress(uint64_t h, uint64_t player, RawProgress *out);
int32_t thinwire_host_frame(uint64_t h, uint64_t player, uint64_t after, RawFrame *out);
int32_t thinwire_host_pixels(uint64_t h, uint64_t player, void *out, size_t len);

#define CHECK(what) \
    do { \
        if (!(what)) { \
            fprintf(stderr, "%s:%d: %s\n", __FILE__, __LINE__, #what); \
            abort(); \
        } \
    } while (0)

// Opens a host below `dir`. `keys` is "memory" or empty.
static inline uint64_t open_at(const char *dir, const char *keys, uint64_t capacity) {
    char texts[4096];
    int32_t error;
    int len = snprintf(texts, sizeof texts, "%s/data%c%s/cache%c%s/config%c%s/bin%c%s%c", dir, 0, dir, 0, dir, 0, dir, 0, keys, 0);
    uint64_t h = thinwire_host_open(texts, (size_t)len, capacity, &error);
    CHECK(h);
    return h;
}

static inline void run(uint64_t h, uint32_t op, uint32_t account, uint64_t id, uint64_t n, const char *a) {
    thinwire_host_run(h, op, account, id, n, a, strlen(a), "", 0);
}

// The next event of this kind, in `limit_ms` at most. The others go away. Free the text.
static inline char *wait_event(uint64_t h, uint32_t kind, Head *head, int64_t limit_ms) {
    int64_t until = now_ms() + limit_ms;
    while (now_ms() < until) {
        thinwire_host_wait(h, 100);
        if (!thinwire_host_next(h, head)) continue;
        char *text = calloc(1, head->len + 1);
        thinwire_host_take(h, text, head->len);
        if (head->kind == kind) return text;
        free(text);
    }
    return nullptr;
}
