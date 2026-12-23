// The desktop services against the stand-in desktop of desktop.py.
#include "checks.h"

static char *log_path;

static bool logged(const char *line) {
    for (int i = 0; i < 100; i++) {
        char *text = nullptr;
        g_file_get_contents(log_path, &text, nullptr, nullptr);
        bool found = text && strstr(text, line);
        g_free(text);
        if (found) return true;
        usleep(50000);
    }
    fprintf(stderr, "not in the log: %s\n", line);
    return false;
}

static void note(uint64_t h, uint32_t op, const char *token, const char *title, const char *body, const char *image) {
    char a[1024];
    int len = snprintf(a, sizeof a, "%s%c%s%c%s%c%s%c", token, 0, title, 0, body, 0, image, 0);
    thinwire_host_run(h, op, NO_ACCOUNT, 0, 0, a, (size_t)len, "", 0);
}

static void picked(uint64_t h, uint32_t op, uint64_t id, const char *title, int64_t failed, const char *first, const char *second) {
    Head head;
    thinwire_host_run(h, op, NO_ACCOUNT, id, 0, title, strlen(title), "new.txt", op == OP_PICK_SAVE ? 7 : 0);
    char *text = wait_event(h, EV_PICKED, &head, 5000);
    CHECK(text && head.id == id && head.a == failed);
    CHECK(strcmp(text, first) == 0);
    CHECK(!second || strcmp(text + strlen(first) + 1, second) == 0);
    free(text);
}

int main(int, char **argv) {
    log_path = g_strdup_printf("%s/desktop.log", argv[1]);
    uint64_t h = open_at(argv[1], "memory", 256);
    Head head;
    char *text;

    note(h, OP_NOTIFY, "chat-1", "Ada", "1 < 2 & 3", "/tmp/x.png");
    CHECK(logged("notify thinwire 0 [Ada] [1 &lt; 2 &amp; 3] default,Open /tmp/x.png 1\n"));
    note(h, OP_NOTIFY, "chat-1", "Ada 2", "more", "");
    CHECK(logged("notify thinwire 1 [Ada 2] [more] default,Open None 1\n"));
    note(h, OP_NOTIFY_UPDATE, "chat-9", "never", "", "");
    note(h, OP_NOTIFY, "chat-2", "click", "", "");
    text = wait_event(h, EV_CLICKED, &head, 5000);
    CHECK(text && strcmp(text, "chat-2") == 0);
    free(text);
    // The server gave another number for the replace, so both close.
    note(h, OP_NOTIFY, "chat-1", "forgets", "", "");
    CHECK(logged("notify thinwire 1 [forgets]"));
    note(h, OP_DISMISS, "chat-1", "", "", "");
    CHECK(logged("close 3\n") && logged("close 1\n"));
    note(h, OP_NOTIFY, "chat-3", "gone", "", "");
    CHECK(logged("[gone]"));
    usleep(100000);
    note(h, OP_NOTIFY, "chat-3", "again", "", "");
    CHECK(logged("notify thinwire 0 [again]"));
    // One failure costs one second, and the next one shows.
    note(h, OP_NOTIFY, "chat-4", "fail", "", "");
    note(h, OP_NOTIFY, "chat-5", "after", "", "");
    CHECK(logged("notify thinwire 0 [after]"));

    run(h, OP_WATCH, NO_ACCOUNT, 0, 0, "");
    bool scheme = false, motion = false, cost = false;
    for (int64_t until = now_ms() + 5000; now_ms() < until && !(scheme && motion && cost);) {
        if (!thinwire_host_wait(h, 100) || !thinwire_host_next(h, &head)) continue;
        if (head.kind == EV_COLOR_SCHEME) scheme = head.a == 1;
        if (head.kind == EV_REDUCE_MOTION) motion = head.a == 0;
        if (head.kind == EV_NETWORK) cost = head.a == 2;
    }
    CHECK(scheme && motion && cost);
    note(h, OP_NOTIFY, "chat-6", "change", "", "");
    scheme = motion = cost = false;
    for (int64_t until = now_ms() + 5000; now_ms() < until && !(scheme && motion && cost);) {
        if (!thinwire_host_wait(h, 100) || !thinwire_host_next(h, &head)) continue;
        if (head.kind == EV_COLOR_SCHEME) scheme = head.a == 2;
        if (head.kind == EV_REDUCE_MOTION) motion = head.a == 1;
        if (head.kind == EV_NETWORK) cost = head.a == 1;
    }
    CHECK(scheme && motion && cost);

    for (int i = 0; i < 3; i++) {
        picked(h, OP_PICK, 10 + (uint64_t)i, (const char *[]){"pictures", "fast", "old portal"}[i], 0, "/tmp/a b.png", "/tmp/é.mp4");
    }
    CHECK(logged("OpenFile [] [pictures] True None [('Images and videos', [(1, 'image/*'), (1, 'video/*')])]"));
    picked(h, OP_PICK, 20, "cancel", 0, "", nullptr);
    picked(h, OP_PICK, 21, "fail", 1, "", nullptr);
    picked(h, OP_PICK_SAVE, 22, "save", 0, "/tmp/new.txt", nullptr);
    run(h, OP_PICK, NO_ACCOUNT, 30, 0, "open");
    CHECK(logged("[open]"));

    run(h, OP_BADGE, NO_ACCOUNT, 0, 5, "");
    CHECK(logged("count /com/thinwire/LauncherEntry ('application://thinwire.desktop', {'count': 5, 'count-visible': True})"));

    run(h, OP_OPEN_URL, NO_ACCOUNT, 0, 0, "https://example.com/?a=$(id)&b='c'");
    run(h, OP_OPEN_URL, NO_ACCOUNT, 0, 0, "file:///etc/passwd");
    run(h, OP_OPEN_URL, NO_ACCOUNT, 0, 0, "--help");
    run(h, OP_OPEN_FILE, NO_ACCOUNT, 0, 0, "/tmp/a b.pdf");
    CHECK(logged("open 1 https://example.com/?a=$(id)&b='c'\n") && logged("open 1 /tmp/a b.pdf\n"));
    g_file_get_contents(log_path, &text, nullptr, nullptr);
    CHECK(!strstr(text, "passwd") && !strstr(text, "--help"));
    CHECK(!strstr(text, "[never]")); // An update shows no new notification.
    g_free(text);
    run(h, OP_CLIPBOARD, NO_ACCOUNT, 7, 0, "");
    text = wait_event(h, EV_CLIPBOARD, &head, 5000);
    CHECK(text && head.id == 7 && head.len == 9 && memcmp(text, "PNG\0BYTES", 9) == 0);
    free(text);

    int64_t start = now_ms();
    thinwire_host_close(h);
    CHECK(now_ms() - start < 1000);
    CHECK(logged("{'count': 0, 'count-visible': False}"));

    // With no server at all, nothing hangs.
    unsetenv("DBUS_SESSION_BUS_ADDRESS");
    unsetenv("XDG_RUNTIME_DIR");
    unsetenv("DBUS_SYSTEM_BUS_ADDRESS");
    setenv("DBUS_SYSTEM_BUS_ADDRESS", "unix:path=/nowhere", 1);
    h = open_at(argv[1], "memory", 256);
    note(h, OP_NOTIFY, "chat-1", "Ada", "", "");
    run(h, OP_WATCH, NO_ACCOUNT, 0, 0, "");
    picked(h, OP_PICK, 1, "x", 1, "", nullptr);
    run(h, OP_BADGE, NO_ACCOUNT, 0, 5, "");
    thinwire_host_close(h);
    g_free(log_path);
    puts("desktop: ok");
}
