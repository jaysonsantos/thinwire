// Notifications on org.freedesktop.Notifications, on the thread of the bus. One call runs at a time, so
// a dismiss never overtakes the notification that it closes.
#include "th.h"

#include <stdlib.h>
#include <string.h>

#define SERVER "org.freedesktop.Notifications"
#define SERVER_PATH "/org/freedesktop/Notifications"

enum { MAX_WAITING = 64, MAX_FAILURES = 5, MAX_DISMISSALS = 3, FIRST_PAUSE_MS = 1000, LAST_PAUSE_MS = 30000 };

typedef struct Job {
    struct Job *next;
    uint32_t op;
    char *token, *title, *body, *image;
    int tries;
} Job;

// A notification of this run that the server still shows. The newest one is first.
typedef struct Shown {
    struct Shown *next;
    uint32_t id;
    char *token;
} Shown;

struct Notify {
    Bus *bus;
    GDBusConnection *session; // the one that has our signals
    guint signals[2], name;
    Job *jobs, *now;
    Shown *shown;
    bool asked, markup, paused, off;
    int failures;
    uint32_t closing;
};

static void next_job(Notify *n);

static void job_free(Job *j) {
    if (!j) return;
    for (int i = 0; i < 4; i++) {
        char *text = (char *[]){j->token, j->title, j->body, j->image}[i];
        if (text) explicit_bzero(text, strlen(text));
        g_free(text);
    }
    g_free(j);
}

static Shown *find(Notify *n, const char *token) {
    Shown *s = n->shown;
    while (s && strcmp(s->token, token) != 0) s = s->next;
    return s;
}

static void forget(Notify *n, uint32_t id) {
    for (Shown **at = &n->shown; *at; at = &(*at)->next) {
        Shown *s = *at;
        if (s->id != id) continue;
        *at = s->next;
        g_free(s->token);
        g_free(s);
        return;
    }
}

// ---- signals

static void on_click(GDBusConnection *, const char *, const char *, const char *, const char *, GVariant *args, void *arg) {
    Notify *n = arg;
    uint32_t id;
    const char *action;
    if (!g_variant_is_of_type(args, G_VARIANT_TYPE("(us)"))) return;
    g_variant_get(args, "(u&s)", &id, &action);
    for (Shown *s = n->shown; s; s = s->next) {
        if (s->id != id) continue;
        return th_push(bus_host(n->bus), EV_CLICKED, NO_ACCOUNT, 0, 0, 0, s->token, strlen(s->token), nullptr, 0);
    }
}

static void on_closed(GDBusConnection *, const char *, const char *, const char *, const char *, GVariant *args, void *arg) {
    uint32_t id;
    if (!g_variant_is_of_type(args, G_VARIANT_TYPE("(uu)"))) return;
    g_variant_get(args, "(uu)", &id, nullptr);
    forget(arg, id);
}

// A new server knows none of the old numbers, and it can give them to other programs.
static void on_server_gone(GDBusConnection *, const char *, void *arg) {
    Notify *n = arg;
    while (n->shown) forget(n, n->shown->id);
    n->asked = false;
}

static bool attach(Notify *n) {
    GDBusConnection *c = bus_session(n->bus);
    if (!c) return false;
    if (n->session == c) return true;
    if (n->name) g_bus_unwatch_name(n->name);
    on_server_gone(nullptr, nullptr, n);
    g_clear_object(&n->session);
    n->session = g_object_ref(c);
    n->signals[0] = g_dbus_connection_signal_subscribe(c, SERVER, SERVER, "ActionInvoked", SERVER_PATH, nullptr,
                                                       G_DBUS_SIGNAL_FLAGS_NONE, on_click, n, nullptr);
    n->signals[1] = g_dbus_connection_signal_subscribe(c, SERVER, SERVER, "NotificationClosed", SERVER_PATH, nullptr,
                                                       G_DBUS_SIGNAL_FLAGS_NONE, on_closed, n, nullptr);
    n->name = g_bus_watch_name_on_connection(c, SERVER, G_BUS_NAME_WATCHER_FLAGS_NONE, nullptr, on_server_gone, n, nullptr);
    return true;
}

// ---- calls

static gboolean on_pause_end(void *arg) {
    Notify *n = arg;
    n->paused = false;
    next_job(n);
    return G_SOURCE_REMOVE;
}

static void job_done(Notify *n, bool ok) {
    Job *j = n->now;
    n->now = nullptr;
    n->failures = ok ? 0 : n->failures + 1;
    if (!ok && j->op == OP_DISMISS && ++j->tries < MAX_DISMISSALS) {
        j->next = n->jobs;
        n->jobs = j;
        j = nullptr;
    }
    job_free(j);
    if (n->failures >= MAX_FAILURES) {
        n->off = true;
        th_log("notifications are off: the server does not answer");
        for (Job *next; (j = n->jobs); n->jobs = next) {
            next = j->next;
            job_free(j);
        }
        return;
    }
    if (!ok) {
        int pause = FIRST_PAUSE_MS << (n->failures - 1);
        n->paused = true;
        return bus_later(n->bus, pause > LAST_PAUSE_MS ? LAST_PAUSE_MS : (unsigned)pause, on_pause_end, n);
    }
    next_job(n);
}

static void on_shown(Bus *, GVariant *reply, void *arg) {
    Notify *n = arg;
    if (reply) {
        uint32_t id;
        g_variant_get(reply, "(u)", &id);
        forget(n, id);
        Shown *s = g_new(Shown, 1);
        *s = (Shown){n->shown, id, g_strdup(n->now->token)};
        n->shown = s;
    }
    job_done(n, reply);
}

static void on_dismissed(Bus *, GVariant *reply, void *arg);

static void dismiss(Notify *n, uint32_t id) {
    n->closing = id;
    bus_call(n->bus, n->session, SERVER, SERVER_PATH, SERVER, "CloseNotification", g_variant_new("(u)", id), nullptr,
             on_dismissed, n);
}

static void on_dismissed(Bus *, GVariant *reply, void *arg) {
    Notify *n = arg;
    // A server says an error for a notification that it no longer has, so the last try forgets it too.
    if (reply || n->now->tries == MAX_DISMISSALS - 1) forget(n, n->closing);
    Shown *more = reply ? find(n, n->now->token) : nullptr;
    // A server that did not replace shows two of them.
    if (more) return dismiss(n, more->id);
    job_done(n, reply);
}

static void show(Notify *n, Job *j) {
    Shown *old = find(n, j->token);
    char *body = n->markup ? g_markup_escape_text(j->body, -1) : g_strdup(j->body);
    const char *const actions[] = {"default", "Open", nullptr};
    GVariantBuilder hints;
    g_variant_builder_init(&hints, G_VARIANT_TYPE("a{sv}"));
    g_variant_builder_add(&hints, "{sv}", "urgency", g_variant_new_byte(1));
    if (*j->image) g_variant_builder_add(&hints, "{sv}", "image-path", g_variant_new_string(j->image));
    bus_call(n->bus, n->session, SERVER, SERVER_PATH, SERVER, "Notify",
             g_variant_new("(susss^asa{sv}i)", "thinwire", old ? old->id : 0, "", j->title, body, actions, &hints, -1), "(u)",
             on_shown, n);
    explicit_bzero(body, strlen(body));
    g_free(body);
}

static void on_abilities(Bus *, GVariant *reply, void *arg) {
    Notify *n = arg;
    n->markup = false;
    if (reply) {
        const char **list;
        g_variant_get(reply, "(^a&s)", &list);
        n->markup = g_strv_contains(list, "body-markup");
        g_free(list);
    }
    Job *j = n->now;
    n->now = nullptr;
    j->next = n->jobs;
    n->jobs = j;
    next_job(n);
}

static void next_job(Notify *n) {
    while (!n->now && !n->paused && n->jobs) {
        Job *j = n->now = n->jobs;
        n->jobs = j->next;
        j->next = nullptr;
        if (!attach(n)) return job_done(n, false);
        if (!n->asked && j->op != OP_DISMISS) {
            n->asked = true;
            return bus_call(n->bus, n->session, SERVER, SERVER_PATH, SERVER, "GetCapabilities", nullptr, "(as)", on_abilities, n);
        }
        Shown *s = find(n, j->token);
        if (j->op == OP_NOTIFY || (j->op == OP_NOTIFY_UPDATE && s)) return show(n, j);
        if (j->op == OP_DISMISS && s) return dismiss(n, s->id);
        job_free(j);
        n->now = nullptr;
    }
}

static char *text(const char **at, const char *end) {
    const char *start = *at;
    size_t len = start < end ? strnlen(start, (size_t)(end - start)) : 0;
    *at = start + len + 1;
    return g_utf8_make_valid(start < end ? start : "", (gssize)len);
}

void notify_command(Notify *n, Cmd *c) {
    if (n->off) return;
    const char *at = c->a, *end = c->a + c->alen;
    Job *j = g_new0(Job, 1);
    j->op = c->op;
    j->token = text(&at, end);
    j->title = text(&at, end);
    j->body = text(&at, end);
    j->image = text(&at, end);
    // Only the newest state of a chat matters, so its older jobs that still wait go away.
    size_t waiting = 0;
    Job **last = &n->jobs;
    while (*last) {
        Job *old = *last;
        if (strcmp(old->token, j->token) != 0 || (j->op != OP_DISMISS && old->op == OP_DISMISS)) {
            waiting++;
            last = &old->next;
            continue;
        }
        if (old->op == OP_NOTIFY && j->op == OP_NOTIFY_UPDATE) j->op = OP_NOTIFY;
        *last = old->next;
        job_free(old);
    }
    if (waiting >= MAX_WAITING && j->op != OP_DISMISS) return job_free(j);
    *last = j;
    next_job(n);
}

Notify *notify_new(Bus *b) {
    Notify *n = g_new0(Notify, 1);
    n->bus = b;
    return n;
}

void notify_free(Notify *n) {
    for (int i = 0; i < 2 && n->session; i++) g_dbus_connection_signal_unsubscribe(n->session, n->signals[i]);
    if (n->name) g_bus_unwatch_name(n->name);
    while (n->shown) forget(n, n->shown->id);
    for (Job *j; (j = n->jobs);) {
        n->jobs = j->next;
        job_free(j);
    }
    job_free(n->now);
    g_clear_object(&n->session);
    g_free(n);
}
