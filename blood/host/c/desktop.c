// The services of the desktop on D-Bus: the settings portal, file dialogs, the launcher count, and the
// cost of the network. One thread with a GLib loop, which starts with the first command.
#include "th.h"

#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <strings.h>
#include <sys/stat.h>
#include <unistd.h>

#define PORTAL "org.freedesktop.portal.Desktop"
#define PORTAL_PATH "/org/freedesktop/portal/desktop"
#define NETWORK "org.freedesktop.NetworkManager"
#define NETWORK_PATH "/org/freedesktop/NetworkManager"

enum { CALL_MS = 10000 };
enum { SCHEME, MOTION_PORTAL, MOTION_GNOME, ANIMATIONS, SETTINGS };

typedef struct Dialog {
    struct Dialog *next;
    Bus *bus;
    uint64_t id;
    char *path; // of the request object
    guint signal;
} Dialog;

struct Bus {
    Host *host;
    Thread thread;
    GMainContext *context;
    GMainLoop *loop;
    GCancellable *cancel;
    GDBusConnection *session, *system;
    int64_t tried;
    Notify *notify;
    int calls; // replies to come
    bool closing;
    // Settings
    bool watching, on[SETTINGS];
    int unread, scheme, motion;
    // Network
    guint network_name;
    int cost;
    // Dialogs and count
    Dialog *dialogs;
    unsigned last_dialog;
    bool counted;
};

Host *bus_host(Bus *b) { return b->host; }

static void end_when_quiet(Bus *b) {
    if (b->closing && b->calls == 0) g_main_loop_quit(b->loop);
}

// ---- connections and calls

static GDBusConnection *connect_to(Bus *b, GBusType type) {
    char *address = nullptr;
    if (type == G_BUS_TYPE_SESSION && !getenv("DBUS_SESSION_BUS_ADDRESS")) {
        // GLib starts a new bus when there is none. That bus has no desktop on it.
        char path[4096];
        const char *dir = getenv("XDG_RUNTIME_DIR");
        if (!dir || snprintf(path, sizeof path, "%s/bus", dir) >= (int)sizeof path || access(path, F_OK) < 0) return nullptr;
    }
    address = g_dbus_address_get_for_bus_sync(type, b->cancel, nullptr);
    if (!address) return nullptr;
    // Not the shared connection of GLib: that one ends the process when the bus ends.
    GDBusConnection *c = g_dbus_connection_new_for_address_sync(
        address, G_DBUS_CONNECTION_FLAGS_AUTHENTICATION_CLIENT | G_DBUS_CONNECTION_FLAGS_MESSAGE_BUS_CONNECTION, nullptr,
        b->cancel, nullptr);
    g_free(address);
    return c;
}

GDBusConnection *bus_session(Bus *b) {
    if (b->session && !g_dbus_connection_is_closed(b->session)) return b->session;
    int64_t now = now_ms();
    if (b->closing || (b->tried && now - b->tried < 5000)) return nullptr;
    b->tried = now;
    g_clear_object(&b->session);
    return b->session = connect_to(b, G_BUS_TYPE_SESSION);
}

typedef struct {
    Bus *bus;
    Replied then;
    void *arg;
} Call;

static void on_reply(GObject *source, GAsyncResult *result, void *arg) {
    Call *call = arg;
    Bus *b = call->bus;
    GVariant *reply = g_dbus_connection_call_finish(G_DBUS_CONNECTION(source), result, nullptr);
    call->then(b, reply, call->arg);
    if (reply) g_variant_unref(reply);
    g_free(call);
    b->calls--;
    end_when_quiet(b);
}

void bus_call(Bus *b, GDBusConnection *to, const char *name, const char *path, const char *interface,
              const char *method, GVariant *args, const char *type, Replied then, void *arg) {
    Call *call = g_new(Call, 1);
    *call = (Call){b, then, arg};
    b->calls++;
    g_dbus_connection_call(to, name, path, interface, method, args, type ? G_VARIANT_TYPE(type) : nullptr,
                           G_DBUS_CALL_FLAGS_NONE, CALL_MS, b->cancel, on_reply, call);
}

void bus_later(Bus *b, unsigned ms, GSourceFunc then, void *arg) {
    GSource *s = g_timeout_source_new(ms);
    g_source_set_callback(s, then, arg, nullptr);
    g_source_attach(s, b->context);
    g_source_unref(s);
}

// ---- the settings of the desktop

static const struct {
    const char *space, *key;
} settings[SETTINGS] = {
    [SCHEME] = {"org.freedesktop.appearance", "color-scheme"},
    [MOTION_PORTAL] = {"org.freedesktop.appearance", "reduced-motion"},
    [MOTION_GNOME] = {"org.gnome.desktop.a11y.interface", "reduced-motion"},
    [ANIMATIONS] = {"org.gnome.desktop.interface", "enable-animations"},
};

// KDE has the choice in a file of its own: a speed of 0 is "instant".
static bool kde_is_instant(void) {
    char path[4096];
    const char *config = getenv("XDG_CONFIG_HOME"), *home = getenv("HOME");
    int len = config && *config ? snprintf(path, sizeof path, "%s/kdeglobals", config)
                                : snprintf(path, sizeof path, "%s/.config/kdeglobals", home ? home : "");
    struct stat st;
    if (len >= (int)sizeof path || stat(path, &st) < 0 || !S_ISREG(st.st_mode) || st.st_size > 1 << 20) return false;
    char *text = nullptr;
    if (!g_file_get_contents(path, &text, nullptr, nullptr)) return false;
    bool ours = false, instant = false;
    char *rest = text;
    for (char *line; (line = strsep(&rest, "\n"));) {
        g_strstrip(line);
        if (*line == '[') ours = strcmp(line, "[KDE]") == 0;
        char *value = ours ? strchr(line, '=') : nullptr;
        if (!value) continue;
        *value++ = 0;
        if (strcmp(g_strchomp(line), "AnimationDurationFactor") != 0) continue;
        char *end;
        double factor = g_ascii_strtod(g_strstrip(value), &end);
        instant = end != value && *end == 0 && factor == 0;
        break;
    }
    g_free(text);
    return instant;
}

static void tell_motion(Bus *b) {
    int motion = b->on[MOTION_PORTAL] || b->on[MOTION_GNOME] || b->on[ANIMATIONS] || kde_is_instant();
    if (b->unread || motion == b->motion) return;
    b->motion = motion;
    th_tell(b->host, EV_REDUCE_MOTION, NO_ACCOUNT, 0, motion);
}

static void tell_scheme(Bus *b, int scheme) {
    if (scheme == b->scheme) return;
    b->scheme = scheme;
    th_tell(b->host, EV_COLOR_SCHEME, NO_ACCOUNT, 0, scheme);
}

static void setting_is(Bus *b, int which, GVariant *value) {
    g_variant_ref(value);
    while (g_variant_is_of_type(value, G_VARIANT_TYPE_VARIANT)) {
        GVariant *inner = g_variant_get_variant(value);
        g_variant_unref(value);
        value = inner;
    }
    int64_t number = g_variant_is_of_type(value, G_VARIANT_TYPE_UINT32) ? (int64_t)g_variant_get_uint32(value)
        : g_variant_is_of_type(value, G_VARIANT_TYPE_INT32)             ? g_variant_get_int32(value)
                                                                        : -1;
    const char *text = g_variant_is_of_type(value, G_VARIANT_TYPE_STRING) ? g_variant_get_string(value, nullptr) : "";
    if (which == SCHEME) tell_scheme(b, number == 1 || number == 2 ? (int)number : 0);
    else if (which == ANIMATIONS) b->on[which] = g_variant_is_of_type(value, G_VARIANT_TYPE_BOOLEAN) && !g_variant_get_boolean(value);
    else b->on[which] = number == 1 || strcmp(text, "reduce") == 0;
    g_variant_unref(value);
}

typedef struct {
    int which;
    bool old_method;
} Read;

static void on_setting(Bus *b, GVariant *reply, void *arg);

static void read_setting(Bus *b, Read *r) {
    bus_call(b, b->session, PORTAL, PORTAL_PATH, "org.freedesktop.portal.Settings", r->old_method ? "Read" : "ReadOne",
             g_variant_new("(ss)", settings[r->which].space, settings[r->which].key), "(v)", on_setting, r);
}

static void on_setting(Bus *b, GVariant *reply, void *arg) {
    Read *r = arg;
    if (!reply && !r->old_method && !b->closing) {
        r->old_method = true;
        return read_setting(b, r);
    }
    if (reply) {
        GVariant *value = g_variant_get_child_value(reply, 0);
        setting_is(b, r->which, value);
        g_variant_unref(value);
    } else if (r->which == SCHEME) {
        tell_scheme(b, 0);
    }
    g_free(r);
    b->unread--;
    tell_motion(b);
}

static void on_setting_changed(GDBusConnection *, const char *, const char *, const char *, const char *, GVariant *args,
                               void *arg) {
    Bus *b = arg;
    const char *space, *key;
    if (!g_variant_is_of_type(args, G_VARIANT_TYPE("(ssv)"))) return;
    GVariant *value;
    g_variant_get(args, "(&s&sv)", &space, &key, &value);
    for (int i = 0; i < SETTINGS; i++) {
        if (strcmp(space, settings[i].space) == 0 && strcmp(key, settings[i].key) == 0) setting_is(b, i, value);
    }
    g_variant_unref(value);
    tell_motion(b);
}

// ---- the cost of the network

static void tell_cost(Bus *b, int cost) {
    if (cost == b->cost) return;
    b->cost = cost;
    th_tell(b->host, EV_NETWORK, NO_ACCOUNT, 0, cost);
}

// NMMetered: 1 yes, 2 no, 3 yes by a guess, 4 no by a guess.
static void cost_is(Bus *b, uint32_t metered) {
    tell_cost(b, metered == 1 || metered == 3 ? 1 : metered == 2 || metered == 4 ? 2 : 0);
}

static void on_metered(Bus *b, GVariant *reply, void *) {
    GVariant *value = nullptr;
    if (reply) g_variant_get(reply, "(v)", &value);
    cost_is(b, value && g_variant_is_of_type(value, G_VARIANT_TYPE_UINT32) ? g_variant_get_uint32(value) : 0);
    if (value) g_variant_unref(value);
}

static void on_network(GDBusConnection *c, const char *, const char *, void *arg) {
    bus_call(arg, c, NETWORK, NETWORK_PATH, "org.freedesktop.DBus.Properties", "Get",
             g_variant_new("(ss)", NETWORK, "Metered"), "(v)", on_metered, nullptr);
}

static void on_no_network(GDBusConnection *, const char *, void *arg) { tell_cost(arg, 0); }

static void on_network_changed(GDBusConnection *, const char *, const char *, const char *, const char *, GVariant *args,
                               void *arg) {
    uint32_t metered;
    if (!g_variant_is_of_type(args, G_VARIANT_TYPE("(sa{sv}as)"))) return;
    GVariant *changed = g_variant_get_child_value(args, 1);
    if (g_variant_lookup(changed, "Metered", "u", &metered)) cost_is(arg, metered);
    g_variant_unref(changed);
}

static void watch(Bus *b) {
    if (b->watching) return;
    b->watching = true;
    b->unread = SETTINGS;
    if (bus_session(b)) {
        g_dbus_connection_signal_subscribe(b->session, PORTAL, "org.freedesktop.portal.Settings", "SettingChanged",
                                           PORTAL_PATH, nullptr, G_DBUS_SIGNAL_FLAGS_NONE, on_setting_changed, b, nullptr);
        for (int i = 0; i < SETTINGS; i++) {
            Read *r = g_new0(Read, 1);
            r->which = i;
            read_setting(b, r);
        }
    } else {
        b->unread = 0;
        tell_scheme(b, 0);
        tell_motion(b);
    }
    b->system = connect_to(b, G_BUS_TYPE_SYSTEM);
    if (!b->system) return tell_cost(b, 0);
    g_dbus_connection_signal_subscribe(b->system, NETWORK, "org.freedesktop.DBus.Properties", "PropertiesChanged",
                                       NETWORK_PATH, NETWORK, G_DBUS_SIGNAL_FLAGS_NONE, on_network_changed, b, nullptr);
    b->network_name = g_bus_watch_name_on_connection(b->system, NETWORK, G_BUS_NAME_WATCHER_FLAGS_NONE, on_network,
                                                     on_no_network, b, nullptr);
}

// ---- file dialogs

static void dialog_drop(Dialog *d) {
    Bus *b = d->bus;
    for (Dialog **at = &b->dialogs; *at; at = &(*at)->next) {
        if (*at != d) continue;
        *at = d->next;
        break;
    }
    if (d->signal) g_dbus_connection_signal_unsubscribe(b->session, d->signal);
    g_free(d->path);
    g_free(d);
}

static void dialog_failed(Bus *b, uint64_t id) { th_tell(b->host, EV_PICKED, NO_ACCOUNT, id, 1); }

static void on_picked(GDBusConnection *, const char *, const char *, const char *, const char *, GVariant *args, void *arg) {
    Dialog *d = arg;
    if (!g_variant_is_of_type(args, G_VARIANT_TYPE("(ua{sv})"))) return;
    uint32_t code;
    GVariant *results, *uris = nullptr;
    g_variant_get(args, "(u@a{sv})", &code, &results);
    if (code == 0) uris = g_variant_lookup_value(results, "uris", G_VARIANT_TYPE("as"));
    Buf paths = {};
    for (size_t i = 0, n = uris ? g_variant_n_children(uris) : 0; i < n; i++) {
        const char *uri;
        g_variant_get_child(uris, i, "&s", &uri);
        char *path = g_filename_from_uri(uri, nullptr, nullptr);
        if (path) (void)buf_add(&paths, path, strlen(path) + 1);
        g_free(path);
    }
    // Code 1 is Cancel, and 2 is a dialog that ended in another way.
    th_push(d->bus->host, EV_PICKED, NO_ACCOUNT, d->id, code > 1, 0, paths.data, paths.len, nullptr, 0);
    buf_free(&paths);
    if (uris) g_variant_unref(uris);
    g_variant_unref(results);
    dialog_drop(d);
}

static void dialog_listen(Dialog *d, const char *path) {
    if (d->signal) g_dbus_connection_signal_unsubscribe(d->bus->session, d->signal);
    g_free(d->path);
    d->path = g_strdup(path);
    d->signal = g_dbus_connection_signal_subscribe(d->bus->session, PORTAL, "org.freedesktop.portal.Request", "Response",
                                                   path, nullptr, G_DBUS_SIGNAL_FLAGS_NONE, on_picked, d, nullptr);
}

static void on_dialog(Bus *b, GVariant *reply, void *arg) {
    // The answer of the user can come before this reply, so the dialog can be gone.
    uint64_t id = (uintptr_t)arg;
    Dialog *d = b->dialogs;
    while (d && d->id != id) d = d->next;
    if (!d) return;
    if (!reply) {
        dialog_failed(b, id);
        return dialog_drop(d);
    }
    const char *path;
    g_variant_get(reply, "(&o)", &path);
    if (strcmp(path, d->path) != 0) dialog_listen(d, path);
}

static void pick(Bus *b, Cmd *c) {
    bool save = c->op == OP_PICK_SAVE;
    for (Dialog *d = b->dialogs; d; d = d->next) {
        if (d->id == c->id) return;
    }
    if (!bus_session(b) || !g_utf8_validate(c->a, (gssize)c->alen, nullptr) || !g_utf8_validate(c->b, (gssize)c->blen, nullptr)) {
        return dialog_failed(b, c->id);
    }
    char token[32], sender[128];
    snprintf(token, sizeof token, "thinwire_%u", ++b->last_dialog);
    snprintf(sender, sizeof sender, "%s", g_dbus_connection_get_unique_name(b->session) + 1);
    for (char *at = sender; *at; at++) {
        if (*at == '.') *at = '_';
    }
    char *path = g_strdup_printf("/org/freedesktop/portal/desktop/request/%s/%s", sender, token);
    Dialog *d = g_new0(Dialog, 1);
    *d = (Dialog){.next = b->dialogs, .bus = b, .id = c->id};
    b->dialogs = d;
    dialog_listen(d, path);
    g_free(path);

    GVariantBuilder o;
    g_variant_builder_init(&o, G_VARIANT_TYPE("a{sv}"));
    g_variant_builder_add(&o, "{sv}", "handle_token", g_variant_new_string(token));
    if (save) {
        g_variant_builder_add(&o, "{sv}", "current_name", g_variant_new_string(c->b));
    } else {
        g_variant_builder_add(&o, "{sv}", "multiple", g_variant_new_boolean(TRUE));
        g_variant_builder_add(&o, "{sv}", "filters",
                              g_variant_new_parsed("[('Images and videos', [(uint32 1, 'image/*'), (1, 'video/*')])]"));
    }
    bus_call(b, b->session, PORTAL, PORTAL_PATH, "org.freedesktop.portal.FileChooser", save ? "SaveFile" : "OpenFile",
             g_variant_new("(ssa{sv})", "", c->a, &o), "(o)", on_dialog, (void *)(uintptr_t)c->id);
}

// ---- the count on the launcher entry

static void count(Bus *b, uint64_t n) {
    if ((n == 0 && !b->counted) || !bus_session(b)) return;
    b->counted = n > 0;
    GVariantBuilder o;
    g_variant_builder_init(&o, G_VARIANT_TYPE("a{sv}"));
    g_variant_builder_add(&o, "{sv}", "count", g_variant_new_int64((int64_t)n));
    g_variant_builder_add(&o, "{sv}", "count-visible", g_variant_new_boolean(n > 0));
    g_dbus_connection_emit_signal(b->session, nullptr, "/com/thinwire/LauncherEntry", "com.canonical.Unity.LauncherEntry",
                                  "Update", g_variant_new("(sa{sv})", "application://thinwire.desktop", &o), nullptr);
}

// ---- the thread

typedef struct {
    Bus *bus;
    Cmd *cmd;
} Post;

static void post_free(void *arg) {
    Post *p = arg;
    cmd_free(p->cmd);
    g_free(p);
}

static gboolean on_post(void *arg) {
    Bus *b = ((Post *)arg)->bus;
    Cmd *c = ((Post *)arg)->cmd;
    if (b->closing) return G_SOURCE_REMOVE;
    switch (c->op) {
    case OP_WATCH: watch(b); break;
    case OP_PICK: case OP_PICK_SAVE: pick(b, c); break;
    case OP_BADGE: count(b, c->n); break;
    default:
        if (!b->notify) b->notify = notify_new(b);
        notify_command(b->notify, c);
    }
    return G_SOURCE_REMOVE;
}

static gboolean on_close(void *arg) {
    Bus *b = arg;
    count(b, 0);
    for (Dialog *d = b->dialogs; d; d = d->next) {
        g_dbus_connection_call(b->session, PORTAL, d->path, "org.freedesktop.portal.Request", "Close", nullptr, nullptr,
                               G_DBUS_CALL_FLAGS_NONE, CALL_MS, nullptr, nullptr, nullptr);
    }
    if (b->session) g_dbus_connection_flush_sync(b->session, nullptr, nullptr);
    b->closing = true;
    g_cancellable_cancel(b->cancel);
    end_when_quiet(b);
    return G_SOURCE_REMOVE;
}

static void close_connection(GDBusConnection **c) {
    if (*c) g_dbus_connection_close_sync(*c, nullptr, nullptr);
    g_clear_object(c);
}

static void *bus_main(void *arg) {
    Bus *b = arg;
    g_main_context_push_thread_default(b->context);
    g_main_loop_run(b->loop);
    if (b->network_name) g_bus_unwatch_name(b->network_name);
    while (b->dialogs) dialog_drop(b->dialogs);
    close_connection(&b->session);
    close_connection(&b->system);
    // The sources that GLib left behind keep memory until the context runs them.
    while (g_main_context_iteration(b->context, FALSE)) {}
    if (b->notify) notify_free(b->notify);
    g_main_context_pop_thread_default(b->context);
    return nullptr;
}

Bus *bus_new(Host *h) {
    Bus *b = calloc(1, sizeof *b);
    if (!b) return nullptr;
    b->host = h;
    b->scheme = b->motion = b->cost = -1;
    b->context = g_main_context_new();
    b->loop = g_main_loop_new(b->context, FALSE);
    b->cancel = g_cancellable_new();
    return b;
}

// Not g_main_context_invoke: that runs the function here when the loop has not started yet.
static void run_there(Bus *b, GSourceFunc run, void *arg, GDestroyNotify drop) {
    GSource *s = g_idle_source_new();
    g_source_set_priority(s, G_PRIORITY_DEFAULT);
    g_source_set_callback(s, run, arg, drop);
    g_source_attach(s, b->context);
    g_source_unref(s);
}

void bus_post(Bus *b, Cmd *c) {
    if (!b->thread.started && !thread_start(&b->thread, bus_main, b)) return cmd_free(c);
    Post *p = g_new(Post, 1);
    *p = (Post){b, c};
    run_there(b, on_post, p, post_free);
}

void bus_close(Bus *b) {
    if (b->thread.started) run_there(b, on_close, b, nullptr);
}

bool bus_join(Bus *b) { return thread_join(&b->thread, b->host->deadline); }

void bus_free(Bus *b) {
    g_main_loop_unref(b->loop);
    g_main_context_unref(b->context);
    g_object_unref(b->cancel);
    free(b);
}
