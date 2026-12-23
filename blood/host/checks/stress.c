// Threads that each own a host and use it hard: helpers, timers, requests, files, secrets, the control
// endpoint, and a close at any moment. Run it with the sanitizers: scripts/host-checks.sh.
#include "checks.h"

#include <arpa/inet.h>
#include <dirent.h>
#include <errno.h>
#include <netinet/in.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/wait.h>

enum { HOSTS = 4, HELPER_A = 256, HELPER_B = 4 * 256 + 1 };

static int rounds = 12;
static uint16_t port;
static char base[2048];

// An HTTP server that answers each request and closes. Some answers are slow or cut.
static void *serve(void *arg) {
    int server = (int)(intptr_t)arg;
    for (unsigned n = 0;; n++) {
        int c = accept(server, nullptr, nullptr);
        if (c < 0) return nullptr;
        char part[4096];
        struct timeval limit = {.tv_sec = 1};
        setsockopt(c, SOL_SOCKET, SO_RCVTIMEO, &limit, sizeof limit);
        (void)!recv(c, part, sizeof part, 0);
        static const char yes[] = "HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello";
        (void)!send(c, yes, n % 7 == 0 ? sizeof yes - 4 : sizeof yes - 1, MSG_NOSIGNAL);
        close(c);
    }
}

typedef struct {
    char path[4200];
    atomic_bool stop;
    atomic_int answers;
} Asker;

static void *ask(void *arg) {
    Asker *a = arg;
    while (!atomic_load(&a->stop)) {
        uint64_t token, len;
        if (thinwire_host_ask(a->path, strlen(a->path), "status", 6, 2000, &token, &len) == 0) {
            char *text = malloc(len + 1);
            thinwire_host_answer(token, text, len);
            CHECK(len == 2 && memcmp(text, "ok", 2) == 0);
            free(text);
            atomic_fetch_add(&a->answers, 1);
        }
        usleep(500);
    }
    return nullptr;
}

static void request(uint64_t h, uint32_t account, uint64_t id, bool save, const char *cache) {
    char pack[8192], *at = pack, url[64], path[4200] = "";
    snprintf(url, sizeof url, "http://127.0.0.1:%u/", port);
    if (save) snprintf(path, sizeof path, "%s/files/%lu", cache, id);
    memset(pack, 0, 28);
    *(uint64_t *)(void *)at = 1000;
    *(uint32_t *)(void *)(at + 8) = 3000;
    at += 28;
    for (int i = 0; i < 3; i++) {
        const char *text = (const char *[]){"GET", url, path}[i];
        uint32_t len = (uint32_t)strlen(text);
        memcpy(at, &len, 4);
        memcpy(at + 4, text, len);
        at += 4 + len;
    }
    thinwire_host_run(h, OP_HTTP, account, id, 0, pack, (size_t)(at - pack), "", 0);
}

static void *use(void *arg) {
    unsigned seed = (unsigned)(intptr_t)arg * 7919;
    char dir[4096];
    snprintf(dir, sizeof dir, "%s/%ld", base, (long)(intptr_t)arg);
    for (int round = 0; round < rounds; round++) {
        uint64_t h = open_at(dir, "memory", 1 + rand_r(&seed) % 40);
        char cache[4096] = "", data[4096] = "";
        thinwire_host_folder(h, HELPER_A, 1, cache, sizeof cache - 1);
        thinwire_host_folder(h, NO_ACCOUNT, 0, data, sizeof data - 1);
        CHECK(thinwire_host_lock(h) == 0 && thinwire_host_serve(h, 0) && thinwire_host_serve(h, 1));
        Asker asker = {};
        snprintf(asker.path, sizeof asker.path, "%s/instance.control", data);
        pthread_t asking;
        pthread_create(&asking, nullptr, ask, &asker);

        bool up[2] = {}, stopped = false;
        uint64_t next_line[2] = {}, seen_line[2] = {}, sent = 0, answered = 0;
        run(h, OP_HELPER_START, HELPER_A, 0, 0, "");
        run(h, OP_HELPER_START, HELPER_B, 0, 0, "");
        int64_t until = now_ms() + 300 + rand_r(&seed) % 300;
        while (now_ms() < until) {
            for (int i = 0; i < 2; i++) {
                if (!up[i] || next_line[i] - seen_line[i] > 200) continue;
                char line[64];
                snprintf(line, sizeof line, "%lu", next_line[i]++);
                run(h, OP_HELPER_LINE, i ? HELPER_B : HELPER_A, 0, 0, line);
            }
            switch (rand_r(&seed) % 40) {
            case 0: run(h, OP_TIMER, 3 * 256, rand_r(&seed) % 5, rand_r(&seed) % 20, ""); break;
            case 1: request(h, 3 * 256, ++sent, rand_r(&seed) % 2, cache); break;
            case 2: thinwire_host_run(h, OP_SECRET_SET, HELPER_A, 0, 0, "key", 3, "value", 5); break;
            case 3: run(h, OP_SECRET_GET, HELPER_A, 0, 0, "key"); break;
            case 4: run(h, OP_DELETE, HELPER_A, 0, 0, cache); break;
            case 5:
                if (rand_r(&seed) % 8) break;
                // Nothing of this helper comes after the stop, and then it starts again.
                run(h, OP_STOP, HELPER_B, 0, 0, "");
                up[1] = false;
                next_line[1] = seen_line[1] = 0;
                stopped = true;
                run(h, OP_HELPER_START, HELPER_B, 0, 0, "");
                break;
            default: break;
            }
            Head head;
            for (int n = 0; n < 50 && thinwire_host_next(h, &head); n++) {
                char *text = calloc(1, head.len + 1);
                thinwire_host_take(h, text, head.len);
                int i = head.account == HELPER_B;
                switch (head.kind) {
                case EV_HELPER_STARTED: CHECK(!up[i]); up[i] = true; break;
                case EV_HELPER_LINE: CHECK(up[i] && strtoul(text, nullptr, 10) == seen_line[i]); seen_line[i]++; break;
                case EV_HTTP: case EV_HTTP_FAILED: answered++; break;
                case EV_CONTROL: CHECK(strcmp(text, "status") == 0); run(h, OP_REPLY, NO_ACCOUNT, head.id, 0, "ok"); break;
                case EV_SECRET: CHECK(head.a != 1 || strcmp(text, "keyvalue") == 0); break;
                case EV_HELPER_EXITED: CHECK(!"a helper ended"); break;
                default: break;
                }
                free(text);
            }
            if (rand_r(&seed) % 4 == 0) thinwire_host_wait(h, 1);
        }
        CHECK(answered <= sent);
        int64_t start = now_ms();
        thinwire_host_close(h);
        CHECK(now_ms() - start < 5000);
        atomic_store(&asker.stop, true);
        pthread_join(asking, nullptr);
        CHECK(seen_line[0] > 0 && (stopped || seen_line[1] > 0));
    }
    return nullptr;
}

static int open_files(void) {
    int n = 0;
    DIR *d = opendir("/proc/self/fd");
    while (readdir(d)) n++;
    closedir(d);
    return n;
}

int main(int argc, char **argv) {
    CHECK(argc >= 2);
    if (argc > 2) rounds = atoi(argv[2]);
    snprintf(base, sizeof base, "%s", argv[1]);
    for (long i = 0; i < HOSTS; i++) {
        char path[4096];
        snprintf(path, sizeof path, "%s/%ld", base, i);
        mkdir(path, 0700);
        snprintf(path, sizeof path, "%s/%ld/bin", base, i);
        mkdir(path, 0700);
        for (int k = 0; k < 2; k++) {
            snprintf(path, sizeof path, "%s/%ld/bin/thinwire-%s-helper", base, i, k ? "signal" : "whatsapp");
            FILE *f = fopen(path, "w");
            CHECK(f);
            fputs("#!/bin/sh\necho 'noise' >&2\nexec /bin/cat\n", f);
            fclose(f);
            chmod(path, 0700);
        }
    }
    int server = socket(AF_INET, SOCK_STREAM | SOCK_CLOEXEC, 0);
    struct sockaddr_in at = {.sin_family = AF_INET, .sin_addr.s_addr = htonl(INADDR_LOOPBACK)};
    socklen_t len = sizeof at;
    CHECK(bind(server, (struct sockaddr *)&at, sizeof at) == 0 && listen(server, 64) == 0);
    getsockname(server, (struct sockaddr *)&at, &len);
    port = ntohs(at.sin_port);
    pthread_t serving, users[HOSTS];
    pthread_create(&serving, nullptr, serve, (void *)(intptr_t)server);
    int before = open_files();
    for (long i = 0; i < HOSTS; i++) pthread_create(&users[i], nullptr, use, (void *)i);
    for (int i = 0; i < HOSTS; i++) pthread_join(users[i], nullptr);
    shutdown(server, SHUT_RDWR);
    pthread_join(serving, nullptr);
    CHECK(open_files() <= before + 1);
    CHECK(waitpid(-1, nullptr, WNOHANG) < 0 && errno == ECHILD);
    close(server);
    printf("stress: %d hosts, %d rounds each: ok\n", HOSTS, rounds);
}
