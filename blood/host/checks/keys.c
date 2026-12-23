// The keychain with the entries of the Rust program in it (see keys.sh, invented values): what two programs can
// use is read, a session is not, and the entries of the Rust program never change.
#include "checks.h"

enum { NONE, FOUND, DISCORD = 2 << 8, DISCORD_2 = DISCORD + 1 };

static uint64_t h;

// Is the secret `value`? Nothing is `nullptr`.
static bool is(uint32_t account, const char *name, const char *value) {
    Head head;
    run(h, OP_SECRET_GET, account, 0, 0, name);
    char *text = wait_event(h, EV_SECRET, &head, 10000);
    CHECK(text && head.account == account);
    bool same = value ? head.a == FOUND && strcmp(text + strlen(name), value) == 0 : head.a == NONE;
    if (!same) fprintf(stderr, "%s: result %ld\n", name, (long)head.a);
    free(text);
    return same;
}

static void set(uint32_t account, const char *name, const char *value) {
    Head head;
    thinwire_host_run(h, OP_SECRET_SET, account, 0, 0, name, strlen(name), value, strlen(value));
    char *text = wait_event(h, EV_SECRET_STORED, &head, 10000);
    CHECK(text && head.a == 1);
    free(text);
}

int main(int, char **argv) {
    h = open_at(argv[1], "", 256);
    CHECK(is(DISCORD, "discord.bot_token", "rust-token"));
    CHECK(is(DISCORD_2, "discord.bot_token", "rust-token-1"));
    CHECK(is(DISCORD, "slack.client_id", nullptr));
    // A session belongs to the program that made it.
    CHECK(is(0, "telegram.session", nullptr));
    CHECK(is(0, "telegram.db_key", nullptr));
    CHECK(is(0, "whatsapp.store_key", nullptr));
    // An own entry wins, and an unlink holds here only.
    set(DISCORD, "discord.bot_token", "own-token");
    CHECK(is(DISCORD, "discord.bot_token", "own-token"));
    run(h, OP_SECRET_DELETE, DISCORD, 0, 0, "discord.bot_token");
    CHECK(is(DISCORD, "discord.bot_token", nullptr));
    CHECK(is(DISCORD_2, "discord.bot_token", "rust-token-1"));
    set(DISCORD, "discord.bot_token", "own-token");
    CHECK(is(DISCORD, "discord.bot_token", "own-token"));
    set(0, "telegram.session", "ready");
    run(h, OP_SECRET_DELETE, 0, 0, 0, "telegram.session");
    CHECK(is(0, "telegram.session", nullptr));
    thinwire_host_close(h);
    puts("keys: ok");
}
