// Secrets, on one thread: a prompt of the keychain can wait for the user. The names here are the names of
// the Rust program, but the service is another one. A few entries of that program also work here, when this
// program has none of its own (`shared`). They are only read: this program never changes or removes one.
#include "th.h"

#include <libsecret/secret.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/random.h>

// Written by scripts/credentials.sh. It is not in git.
#if __has_include("credentials.h")
#include "credentials.h"
#endif
#ifndef TELEGRAM_API_ID
#define TELEGRAM_API_ID ""
#endif
#ifndef TELEGRAM_API_HASH
#define TELEGRAM_API_HASH ""
#endif
#ifndef SLACK_CLIENT_ID
#define SLACK_CLIENT_ID ""
#endif
#ifndef SLACK_CLIENT_SECRET
#define SLACK_CLIENT_SECRET ""
#endif
#ifndef SLACK_APP_TOKEN
#define SLACK_APP_TOKEN ""
#endif

#define SERVICE "thinwire-blood"
#define RUST_SERVICE "thinwire"

typedef struct Secret {
    struct Secret *next;
    char *name, *value;
} Secret;

struct Keys {
    Worker worker;
    GCancellable *cancel;
    bool memory;
    Secret *secrets;
};

enum Result { NONE, FOUND, DENIED };

static const SecretSchema schema = {
    // The attributes of the Rust program and of the `keyring` tool. They use another schema name.
    "io.github.thinwire.Blood", SECRET_SCHEMA_DONT_MATCH_NAME,
    {{"service", SECRET_SCHEMA_ATTRIBUTE_STRING}, {"username", SECRET_SCHEMA_ATTRIBUTE_STRING}, {}},
    0, 0, 0, 0, 0, 0, 0, 0,
};

// The values of the publisher, which the build can have. A value of the keychain wins over them.
static const struct { const char *name, *value; } built[] = {
    {"telegram.api_id", TELEGRAM_API_ID},     {"telegram.api_hash", TELEGRAM_API_HASH},
    {"slack.client_id", SLACK_CLIENT_ID},     {"slack.client_secret", SLACK_CLIENT_SECRET},
    {"slack.app_token", SLACK_APP_TOKEN},
};

static const char *built_value(const char *name) {
    for (size_t i = 0; i < sizeof built / sizeof *built; i++) {
        if (strcmp(built[i].name, name) == 0) return built[i].value;
    }
    return "";
}

// What two programs can use at one time: the keys of an app and the tokens of a bot. A session belongs to one
// program, so `telegram.session`, `telegram.db_key`, and the store keys of the helpers are not here.
static bool shared(const char *name) {
    static const char *const names[] = {
        "telegram.api_id", "telegram.api_hash", "discord.bot_token", "slack.client_id", "slack.client_secret",
        "slack.app_token", "slack.bot_token",   "slack.team_id",     "slack.app_id",
    };
    size_t len = strcspn(name, "#");
    for (size_t i = 0; i < sizeof names / sizeof *names; i++) {
        if (strlen(names[i]) == len && memcmp(names[i], name, len) == 0) return true;
    }
    return false;
}

static bool is_app_id(const char *name) { return strcmp(name, "telegram.api_id") == 0; }
static bool is_app_hash(const char *name) { return strcmp(name, "telegram.api_hash") == 0; }

// Every account has its own secrets. Only the two values of the Telegram app are for all of them.
static char *full_name(Cmd *c) {
    char *out = nullptr;
    uint32_t word = c->account & 0xFFFF, slot = word % 256;
    if (strlen(c->a) != c->alen || c->alen == 0) return nullptr;
    if (word == NO_ACCOUNT || slot == 0 || is_app_id(c->a) || is_app_hash(c->a)) return strdup(c->a);
    return asprintf(&out, "%s#%u", c->a, slot) < 0 ? nullptr : out;
}

static void wipe(char *value) {
    if (value) explicit_bzero(value, strlen(value));
    free(value);
}

static enum Result memory_get(Keys *k, const char *name, char **value) {
    for (Secret *s = k->secrets; s; s = s->next) {
        if (strcmp(s->name, name) == 0) return (*value = strdup(s->value)) ? FOUND : DENIED;
    }
    return NONE;
}

static bool memory_set(Keys *k, const char *name, const char *value) {
    for (Secret **at = &k->secrets; *at; at = &(*at)->next) {
        Secret *s = *at;
        if (strcmp(s->name, name) != 0) continue;
        *at = s->next;
        wipe(s->name);
        wipe(s->value);
        free(s);
        break;
    }
    if (!value) return true;
    Secret *s = calloc(1, sizeof *s);
    if (!s) return false;
    *s = (Secret){k->secrets, strdup(name), strdup(value)};
    k->secrets = s;
    return s->name && s->value;
}

// A prompt that the user closed looks like a secret that is not there. The search shows locked ones too.
static bool is_locked(Keys *k, const char *service, const char *name) {
    GError *error = nullptr;
    GList *found = secret_password_search_sync(&schema, SECRET_SEARCH_ALL, k->cancel, &error, "service", service, "username",
                                               name, nullptr);
    bool locked = found || error;
    g_clear_error(&error);
    g_list_free_full(found, g_object_unref);
    return locked;
}

static enum Result read_entry(Keys *k, const char *service, const char *name, char **value) {
    GError *error = nullptr;
    char *found = secret_password_lookup_sync(&schema, k->cancel, &error, "service", service, "username", name, nullptr);
    if (error) {
        g_error_free(error);
        return DENIED;
    }
    if (!found) return is_locked(k, service, name) ? DENIED : NONE;
    *value = strdup(found);
    secret_password_free(found);
    return *value ? FOUND : DENIED;
}

static enum Result get(Keys *k, const char *name, char **value) {
    if (k->memory) return memory_get(k, name, value);
    enum Result result = read_entry(k, SERVICE, name, value);
    // An empty entry says that the user unlinked the account here: the other program can still have it.
    if (result == FOUND && !**value) {
        free(*value);
        *value = nullptr;
        return NONE;
    }
    return result == NONE && shared(name) ? read_entry(k, RUST_SERVICE, name, value) : result;
}

static bool set(Keys *k, const char *name, const char *value) {
    if (k->memory) return memory_set(k, name, value);
    GError *error = nullptr;
    bool ok;
    if (!value && shared(name)) {
        char *other = nullptr;
        if (read_entry(k, RUST_SERVICE, name, &other) != NONE) value = "";
        wipe(other);
    }
    if (value) {
        ok = secret_password_store_sync(&schema, SECRET_COLLECTION_DEFAULT, "Thinwire", value, k->cancel, &error,
                                        "service", SERVICE, "username", name, nullptr);
    } else {
        // False with no error says that there was no such secret.
        secret_password_clear_sync(&schema, k->cancel, &error, "service", SERVICE, "username", name, nullptr);
        ok = !error;
    }
    if (error) g_error_free(error);
    return ok && !error;
}

static void tell(Host *h, Cmd *c, enum Result result, const char *value) {
    th_push(h, EV_SECRET, c->account, 0, result, 0, c->a, c->alen, value, value ? strlen(value) : 0);
}

static void make(Host *h, Cmd *c, const char *name) {
    uint8_t bytes[32];
    char hex[65] = "";
    bool ok = getrandom(bytes, sizeof bytes, 0) == sizeof bytes;
    for (size_t i = 0; ok && i < sizeof bytes; i++) snprintf(hex + 2 * i, 3, "%02x", bytes[i]);
    ok = ok && set(h->keys, name, hex);
    tell(h, c, ok ? FOUND : DENIED, ok ? hex : nullptr);
    explicit_bzero(bytes, sizeof bytes);
    explicit_bzero(hex, sizeof hex);
}

static void work(Host *h, Cmd *c) {
    char *name = full_name(c), *value = nullptr;
    if (c->op == OP_SECRET_MAKE && name) {
        make(h, c, name);
    } else if (c->op == OP_SECRET_GET || c->op == OP_SECRET_MAKE) {
        enum Result result = name ? get(h->keys, name, &value) : DENIED;
        const char *own = name ? built_value(c->a) : "";
        if (result != FOUND && *own) tell(h, c, FOUND, own);
        else tell(h, c, result, value);
    } else {
        bool plain = strlen(c->b) == c->blen; // A keychain keeps text with no NUL.
        bool ok = name && plain && set(h->keys, name, c->op == OP_SECRET_SET ? c->b : nullptr);
        if (c->op == OP_SECRET_SET) th_push(h, EV_SECRET_STORED, c->account, 0, ok, 0, c->a, c->alen, nullptr, 0);
    }
    wipe(value);
    free(name);
}

Keys *keys_new(Host *h) {
    Keys *k = calloc(1, sizeof *k);
    if (!k) return nullptr;
    k->memory = h->memory_keys;
    k->cancel = g_cancellable_new();
    h->keys = k; // The worker reads it.
    if (worker_start(&k->worker, h, work)) return k;
    h->keys = nullptr;
    keys_free(k);
    return nullptr;
}

void keys_post(Keys *k, Cmd *c) { worker_post(&k->worker, c); }

void keys_close(Keys *k) {
    g_cancellable_cancel(k->cancel);
    worker_end(&k->worker);
}

bool keys_join(Keys *k) { return thread_join(&k->worker.thread, k->worker.host->deadline); }

void keys_free(Keys *k) {
    while (k->secrets) memory_set(k, k->secrets->name, nullptr);
    g_object_unref(k->cancel);
    worker_free(&k->worker);
    free(k);
}
