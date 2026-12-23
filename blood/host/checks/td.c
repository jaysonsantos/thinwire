// TDLib loads, answers two accounts at once, and closes. No login and no request to Telegram.
#include "checks.h"

int main(int, char **argv) {
    enum { FIRST = 0, SECOND = 1 };
    uint64_t h = open_at(argv[1], "memory", 256);
    Head head;
    run(h, OP_TD_OPEN, FIRST, 0, 0, "");
    run(h, OP_TD_OPEN, SECOND, 0, 0, "");
    run(h, OP_TD_SEND, FIRST, 0, 0, "{\"@type\":\"getOption\",\"name\":\"version\",\"@extra\":\"one\"}");
    run(h, OP_TD_SEND, SECOND, 0, 0, "{\"@type\":\"getOption\",\"name\":\"version\",\"@extra\":\"two\"}");
    int seen = 0;
    while (seen != 3) {
        char *text = wait_event(h, EV_TD, &head, 10000);
        CHECK(text);
        if (strstr(text, "\"@extra\":\"one\"")) {
            CHECK(head.account == FIRST && strstr(text, "optionValueString"));
            puts(text);
            seen |= 1;
        }
        if (strstr(text, "\"@extra\":\"two\"")) {
            CHECK(head.account == SECOND);
            seen |= 2;
        }
        CHECK(!strstr(text, "not installed"));
        free(text);
    }
    // The adapter opens the next client as soon as it hears that this one closed.
    run(h, OP_TD_SEND, FIRST, 0, 0, "{\"@type\":\"close\"}");
    for (char *text; (text = wait_event(h, EV_TD, &head, 10000));) {
        bool closed = head.account == FIRST && strstr(text, "authorizationStateClosed");
        free(text);
        if (closed) break;
    }
    run(h, OP_TD_OPEN, FIRST, 0, 0, "");
    char *text = wait_event(h, EV_TD, &head, 10000);
    CHECK(text && head.account == FIRST);
    free(text);
    run(h, OP_STOP, SECOND, 0, 0, "");
    run(h, OP_TD_OPEN, SECOND, 0, 0, "");
    text = nullptr;
    do {
        free(text);
        text = wait_event(h, EV_TD, &head, 10000);
    } while (text && head.account != SECOND);
    CHECK(text);
    free(text);
    int64_t start = now_ms();
    thinwire_host_close(h);
    printf("td: closed in %ld ms: ok\n", now_ms() - start);
    CHECK(now_ms() - start < 5000);
}
