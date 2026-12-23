// Sound with a sink that plays nothing: pause, seek, speed, volume, the end, and many players that stop at once.
#include "checks.h"

#include <math.h>

static void write_wav(const char *path, int seconds) {
    FILE *f = fopen(path, "wb");
    CHECK(f);
    uint32_t rate = 8000, bytes = rate * 2 * (uint32_t)seconds, size = 36 + bytes;
    fwrite("RIFF", 1, 4, f);
    fwrite(&size, 4, 1, f);
    fwrite("WAVEfmt ", 1, 8, f);
    fwrite((uint32_t[]){16, 1 | 1 << 16, rate, rate * 2, 2 | 16 << 16}, 4, 5, f);
    fwrite("data", 1, 4, f);
    fwrite(&bytes, 4, 1, f);
    for (uint32_t i = 0; i < bytes / 2; i++) {
        int16_t v = (int16_t)(8000 * sin(i * 0.3));
        fwrite(&v, 2, 1, f);
    }
    fclose(f);
}

static void state(uint64_t h, uint64_t player, int64_t want, int64_t reason) {
    Head head;
    char *text = wait_event(h, EV_PLAYER, &head, 10000);
    if (!text || head.id != player || head.a != want || head.b != reason) {
        fprintf(stderr, "player %lu: state %ld %ld, not %ld %ld\n", head.id, head.a, head.b, want, reason);
        abort();
    }
    free(text);
}

// A second run, with no decoder for the clip.
static int no_decoder(char **argv) {
    uint64_t h = open_at(argv[1], "memory", 256);
    Head head;
    for (uint64_t flags = 1; flags <= 3; flags += 2) {
        run(h, OP_PLAY, NO_ACCOUNT, 1, UINT64_C(100) << 24 | 640 << 8 | flags, argv[2]);
        do free(wait_event(h, EV_PLAYER, &head, 10000));
        while (head.a == 2);
        CHECK(head.a == 5 && head.b == 1);
    }
    thinwire_host_close(h);
    puts("media with no decoder: ok");
    return 0;
}

int main(int argc, char **argv) {
    if (argc > 3) return no_decoder(argv);
    char wav[4096];
    RawProgress p;
    snprintf(wav, sizeof wav, "%s/tone.wav", argv[1]);
    write_wav(wav, 3);
    uint64_t h = open_at(argv[1], "memory", 256), normal = UINT64_C(100) << 24;
    run(h, OP_PLAY, NO_ACCOUNT, 1, normal | 8, wav);
    state(h, 1, 3, 0);
    CHECK(thinwire_host_progress(h, 1, &p) && p.duration_ms == 3000 && p.position_ms == 0);
    run(h, OP_VOLUME, NO_ACCOUNT, 1, 50, "");
    run(h, OP_SEEK, NO_ACCOUNT, 1, 1500, "");
    for (int i = 0; i < 100 && (!thinwire_host_progress(h, 1, &p) || p.position_ms != 1500); i++) usleep(20000);
    CHECK(p.position_ms == 1500);
    run(h, OP_RESUME, NO_ACCOUNT, 1, 0, "");
    state(h, 1, 2, 0);
    usleep(300000);
    run(h, OP_PAUSE, NO_ACCOUNT, 1, 0, "");
    state(h, 1, 3, 0);
    thinwire_host_progress(h, 1, &p);
    CHECK(p.position_ms > 1500 && p.position_ms < 2600);
    // The last second at double speed takes half a second and a bit.
    run(h, OP_SEEK, NO_ACCOUNT, 1, 1000, "");
    run(h, OP_RATE, NO_ACCOUNT, 1, 200, "");
    int64_t start = now_ms();
    run(h, OP_RESUME, NO_ACCOUNT, 1, 0, "");
    state(h, 1, 2, 0);
    state(h, 1, 4, 0);
    int64_t took = now_ms() - start;
    CHECK(took > 700 && took < 1700);
    // A video with its sound track, if it has one, and a video as sound only.
    run(h, OP_PLAY, NO_ACCOUNT, 2, normal | 1 | 1920 << 8, argv[2]);
    state(h, 2, 2, 0);
    state(h, 2, 4, 0);

    // Players that end in the middle of their work.
    for (uint64_t i = 10; i < 40; i++) {
        run(h, OP_PLAY, NO_ACCOUNT, i % 4 + 10, normal | 1 | 2 | 4 | 64 << 8, argv[2]);
        usleep((unsigned)(i % 5) * 7000);
        if (i % 3 == 0) run(h, OP_STOP_PLAYER, NO_ACCOUNT, i % 4 + 10, 0, "");
    }
    start = now_ms();
    thinwire_host_close(h);
    CHECK(now_ms() - start < 3000);
    puts("media: ok");
}
