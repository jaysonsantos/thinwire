// Audio and video players with GStreamer. One thread with a GLib loop owns every pipeline: a change of
// state can take a while. The Blood thread only asks for the position and takes the newest picture.
#include "th.h"

#include <gst/app/gstappsink.h>
#include <gst/gst.h>
#include <stdlib.h>
#include <string.h>

enum { OPENING = 1, PLAYING, PAUSED, ENDED, FAILED };
enum { NO_DECODER = 1, UNPLAYABLE = 2 };
enum { MAX_SIDE = 4096, MIN_ROUND_MS = 100 };
enum { VIDEO = 1, SILENT = 2, REPEAT = 4, START_PAUSED = 8 };

typedef struct Player {
    struct Player *next;
    Media *media;
    uint64_t id;
    GstElement *pipe;
    GSource *watch, *round;
    bool video, repeat;
    bool wants, ready; // plays when it can; the first position is known
    bool missing;      // a decoder is not installed
    int64_t round_start;
    double rate;
    // Under the mutex of the media.
    int state, reason;
    GstSample *newest, *reading;
    uint64_t serial;
    bool told; // Blood has a Frame event that it did not answer yet
} Player;

struct Media {
    Host *host;
    Thread thread;
    GMainContext *context;
    GMainLoop *loop;
    bool started, works;
    pthread_mutex_t mutex; // guards the list and the marked parts of a player
    Player *players;
};

static Player *find(Media *m, uint64_t id) {
    Player *p = m->players;
    while (p && p->id != id) p = p->next;
    return p;
}

static void set_state(Player *p, int state, int reason) {
    Media *m = p->media;
    pthread_mutex_lock(&m->mutex);
    bool same = p->state == state || p->state == FAILED;
    if (!same) {
        p->state = state;
        p->reason = reason;
    }
    pthread_mutex_unlock(&m->mutex);
    if (!same) th_push(m->host, EV_PLAYER, NO_ACCOUNT, p->id, state, reason, nullptr, 0, nullptr, 0);
}

// ---- pictures: on a thread of GStreamer

static bool size_of(GstSample *sample, int *w, int *h) {
    GstCaps *caps = gst_sample_get_caps(sample);
    GstStructure *s = caps ? gst_caps_get_structure(caps, 0) : nullptr;
    return s && gst_structure_get_int(s, "width", w) && gst_structure_get_int(s, "height", h) && *w > 0 && *h > 0
        && *w <= MAX_SIDE && *h <= MAX_SIDE;
}

static GstFlowReturn keep_sample(Player *p, GstSample *sample) {
    int w, h;
    if (!sample) return GST_FLOW_EOS;
    GstBuffer *buffer = gst_sample_get_buffer(sample);
    if (!size_of(sample, &w, &h) || !buffer || gst_buffer_get_size(buffer) < (size_t)w * h * 4) {
        gst_sample_unref(sample);
        return GST_FLOW_OK;
    }
    pthread_mutex_lock(&p->media->mutex);
    GstSample *old = p->newest;
    p->newest = sample;
    p->serial++;
    bool tell = !p->told;
    p->told = true;
    pthread_mutex_unlock(&p->media->mutex);
    if (old) gst_sample_unref(old);
    if (tell) th_tell(p->media->host, EV_FRAME, NO_ACCOUNT, p->id, 0);
    return GST_FLOW_OK;
}

static GstFlowReturn on_sample(GstAppSink *sink, void *p) { return keep_sample(p, gst_app_sink_pull_sample(sink)); }
// A paused player shows its first picture and the picture after a seek.
static GstFlowReturn on_preroll(GstAppSink *sink, void *p) { return keep_sample(p, gst_app_sink_pull_preroll(sink)); }

// ---- control: on the thread of the media

static void seek_to(Player *p, int64_t ns, bool exact) {
    GstSeekFlags flags = GST_SEEK_FLAG_FLUSH | (exact ? GST_SEEK_FLAG_ACCURATE : GST_SEEK_FLAG_KEY_UNIT);
    gst_element_seek(p->pipe, p->rate, GST_FORMAT_TIME, flags, GST_SEEK_TYPE_SET, ns, GST_SEEK_TYPE_NONE, 0);
}

static int64_t position(GstElement *pipe) {
    int64_t at = 0;
    return gst_element_query_position(pipe, GST_FORMAT_TIME, &at) && at > 0 ? at : 0;
}

static void fail(Player *p, int reason) {
    set_state(p, FAILED, reason);
    gst_element_set_state(p->pipe, GST_STATE_NULL);
}

static void play_on(Player *p) {
    if (gst_element_set_state(p->pipe, p->wants ? GST_STATE_PLAYING : GST_STATE_PAUSED) == GST_STATE_CHANGE_FAILURE) return;
    if (p->ready) set_state(p, p->wants ? PLAYING : PAUSED, 0);
}

static gboolean on_round(void *arg) {
    Player *p = arg;
    g_source_unref(p->round);
    p->round = nullptr;
    p->round_start = now_ms();
    seek_to(p, 0, false);
    return G_SOURCE_REMOVE;
}

static void ended(Player *p) {
    if (!p->repeat) {
        p->wants = false;
        gst_element_set_state(p->pipe, GST_STATE_PAUSED);
        return set_state(p, ENDED, 0);
    }
    if (p->round) return;
    // A file with one picture ends at once, and it must not turn the processor.
    int64_t left = p->round_start + MIN_ROUND_MS - now_ms();
    p->round = g_timeout_source_new(left > 0 ? (unsigned)left : 0);
    g_source_set_callback(p->round, on_round, p, nullptr);
    g_source_attach(p->round, p->media->context);
}

// playbin tells about each stream that it cannot decode. It goes on with the others, but a video with only
// its sound is no video.
static bool lacks_picture(Player *p, GstMessage *message) {
    const GstStructure *s = gst_message_get_structure(message);
    if (!s || !gst_structure_has_name(s, "missing-plugin")) return false;
    p->missing = true;
    const GValue *detail = gst_structure_get_value(s, "detail");
    const GstCaps *caps = detail && GST_VALUE_HOLDS_CAPS(detail) ? gst_value_get_caps(detail) : nullptr;
    return p->video && caps && gst_caps_get_size(caps) > 0
        && g_str_has_prefix(gst_structure_get_name(gst_caps_get_structure(caps, 0)), "video/");
}

static gboolean on_message(GstBus *, GstMessage *message, void *arg) {
    Player *p = arg;
    GError *error = nullptr;
    switch (GST_MESSAGE_TYPE(message)) {
    case GST_MESSAGE_ERROR:
        gst_message_parse_error(message, &error, nullptr);
        bool missing = p->missing || (error && (g_error_matches(error, GST_STREAM_ERROR, GST_STREAM_ERROR_CODEC_NOT_FOUND)
                                 || g_error_matches(error, GST_CORE_ERROR, GST_CORE_ERROR_MISSING_PLUGIN)));
        g_clear_error(&error);
        fail(p, missing ? NO_DECODER : UNPLAYABLE);
        break;
    case GST_MESSAGE_ELEMENT:
        if (lacks_picture(p, message)) fail(p, NO_DECODER);
        break;
    case GST_MESSAGE_EOS:
        ended(p);
        break;
    case GST_MESSAGE_ASYNC_DONE:
        if (p->ready) break;
        // The file is open now, so a speed can start and the length is known.
        p->ready = true;
        if (p->rate != 1) seek_to(p, 0, true);
        set_state(p, p->wants ? PLAYING : PAUSED, 0);
        break;
    default:
        break;
    }
    return G_SOURCE_CONTINUE;
}

static void drop_player(Media *m, Player *p) {
    pthread_mutex_lock(&m->mutex);
    for (Player **at = &m->players; *at; at = &(*at)->next) {
        if (*at != p) continue;
        *at = p->next;
        break;
    }
    pthread_mutex_unlock(&m->mutex);
    if (p->round) {
        g_source_destroy(p->round);
        g_source_unref(p->round);
    }
    if (p->watch) {
        g_source_destroy(p->watch);
        g_source_unref(p->watch);
    }
    if (p->pipe) {
        gst_element_set_state(p->pipe, GST_STATE_NULL); // No picture comes after this.
        gst_object_unref(p->pipe);
    }
    if (p->newest) gst_sample_unref(p->newest);
    if (p->reading) gst_sample_unref(p->reading);
    free(p);
}

static GstElement *picture_sink(Player *p, int side) {
    GstElement *sink = gst_element_factory_make("appsink", nullptr);
    if (!sink) return nullptr;
    GstCaps *caps = gst_caps_new_simple("video/x-raw", "format", G_TYPE_STRING, "RGBA", "width", GST_TYPE_INT_RANGE, 1, side,
                                        "height", GST_TYPE_INT_RANGE, 1, side, "pixel-aspect-ratio", GST_TYPE_FRACTION, 1, 1,
                                        nullptr);
    g_object_set(sink, "caps", caps, "max-buffers", 2, "drop", TRUE, nullptr);
    gst_caps_unref(caps);
    GstAppSinkCallbacks calls = {.new_sample = on_sample, .new_preroll = on_preroll};
    gst_app_sink_set_callbacks(GST_APP_SINK(sink), &calls, p, nullptr);
    return sink;
}

// An element of the test programs in place of the sound device.
static void choose_audio(Player *p) {
    const char *name = getenv("THINWIRE_AUDIO_SINK");
    GstElement *sink = name && *name ? gst_element_factory_make(name, nullptr) : nullptr;
    if (!sink) return;
    g_object_set(sink, "sync", TRUE, nullptr); // at the speed of a sound device
    g_object_set(p->pipe, "audio-sink", sink, nullptr);
}

static void open_player(Media *m, Cmd *c) {
    Player *p = find(m, c->id);
    if (p) drop_player(m, p);
    p = calloc(1, sizeof *p);
    if (!p) return;
    unsigned flags = c->n & 0xFF;
    *p = (Player){.media = m, .id = c->id, .video = flags & VIDEO, .repeat = flags & REPEAT, .wants = !(flags & START_PAUSED), .state = OPENING,
                  .rate = (double)(c->n >> 24) / 100, .round_start = now_ms()};
    p->pipe = m->works ? gst_element_factory_make("playbin", nullptr) : nullptr;
    pthread_mutex_lock(&m->mutex);
    p->next = m->players;
    m->players = p;
    pthread_mutex_unlock(&m->mutex);

    char *uri = strlen(c->a) == c->alen ? g_filename_to_uri(c->a, nullptr, nullptr) : nullptr;
    GstElement *sink = p->pipe ? flags & VIDEO ? picture_sink(p, (int)(c->n >> 8 & 0xFFFF)) : gst_element_factory_make("fakesink", nullptr) : nullptr;
    if (!uri || !sink) {
        g_free(uri);
        return set_state(p, FAILED, uri ? NO_DECODER : UNPLAYABLE);
    }
    g_object_set(p->pipe, "uri", uri, "video-sink", sink, nullptr);
    g_free(uri);
    const char *parts = !(flags & VIDEO) ? "audio+soft-volume" : flags & SILENT ? "video+soft-colorbalance+deinterlace" : nullptr;
    if (parts) gst_util_set_object_arg(G_OBJECT(p->pipe), "flags", parts);
    choose_audio(p);
    GstElement *stretch = gst_element_factory_make("scaletempo", nullptr); // keeps the pitch at another speed
    if (stretch) g_object_set(p->pipe, "audio-filter", stretch, nullptr);

    GstBus *bus = gst_element_get_bus(p->pipe);
    p->watch = gst_bus_create_watch(bus);
    g_source_set_callback(p->watch, G_SOURCE_FUNC(on_message), p, nullptr);
    g_source_attach(p->watch, m->context);
    gst_object_unref(bus);
    // The state changes in the background, and an error comes as a message.
    play_on(p);
}

static void command(Media *m, Cmd *c) {
    if (c->op == OP_PLAY) return open_player(m, c);
    Player *p = find(m, c->id);
    if (!p) return;
    if (c->op == OP_STOP_PLAYER) return drop_player(m, p);
    pthread_mutex_lock(&m->mutex);
    int state = p->state;
    pthread_mutex_unlock(&m->mutex);
    if (state == FAILED) return;
    switch (c->op) {
    case OP_PAUSE:
        if (state == ENDED) return;
        p->wants = false;
        return play_on(p);
    case OP_RESUME:
        if (state == ENDED) seek_to(p, 0, false);
        p->wants = true;
        return play_on(p);
    case OP_SEEK:
        if (!p->ready) return;
        seek_to(p, c->n > INT64_MAX / GST_MSECOND ? 0 : (int64_t)(c->n * GST_MSECOND), true);
        if (state == ENDED) set_state(p, PAUSED, 0);
        return;
    case OP_RATE:
        p->rate = (double)c->n / 100;
        if (p->ready) seek_to(p, position(p->pipe), true);
        return;
    case OP_VOLUME:
        g_object_set(p->pipe, "volume", (double)c->n / 100, nullptr);
        return;
    default:
        return;
    }
}

// ---- the thread

typedef struct {
    Media *media;
    Cmd *cmd;
} Post;

static void post_free(void *arg) {
    Post *p = arg;
    cmd_free(p->cmd);
    g_free(p);
}

static gboolean on_post(void *arg) {
    Post *p = arg;
    if (!atomic_load(&p->media->host->closing)) command(p->media, p->cmd);
    return G_SOURCE_REMOVE;
}

static gboolean on_close(void *arg) {
    g_main_loop_quit(((Media *)arg)->loop);
    return G_SOURCE_REMOVE;
}

static void *media_main(void *arg) {
    Media *m = arg;
    g_main_context_push_thread_default(m->context);
    m->works = gst_init_check(nullptr, nullptr, nullptr);
    if (!m->works) th_log("GStreamer did not start");
    g_main_loop_run(m->loop);
    while (m->players) drop_player(m, m->players);
    g_main_context_pop_thread_default(m->context);
    return nullptr;
}

static void run_there(Media *m, GSourceFunc run, void *arg, GDestroyNotify drop) {
    GSource *s = g_idle_source_new();
    g_source_set_priority(s, G_PRIORITY_DEFAULT);
    g_source_set_callback(s, run, arg, drop);
    g_source_attach(s, m->context);
    g_source_unref(s);
}

Media *media_new(Host *h) {
    Media *m = calloc(1, sizeof *m);
    if (!m) return nullptr;
    m->host = h;
    pthread_mutex_init(&m->mutex, nullptr);
    m->context = g_main_context_new();
    m->loop = g_main_loop_new(m->context, FALSE);
    return m;
}

void media_post(Media *m, Cmd *c) {
    if (!m->started && !(m->started = thread_start(&m->thread, media_main, m))) return cmd_free(c);
    Post *p = g_new(Post, 1);
    *p = (Post){m, c};
    run_there(m, on_post, p, post_free);
}

void media_close(Media *m) {
    if (m->started) run_there(m, on_close, m, nullptr);
}

bool media_join(Media *m) { return thread_join(&m->thread, m->host->deadline); }

void media_free(Media *m) {
    g_main_loop_unref(m->loop);
    g_main_context_unref(m->context);
    pthread_mutex_destroy(&m->mutex);
    free(m);
}

// ---- what Blood asks, on its own thread

int media_progress(Media *m, uint64_t player, RawProgress *out) {
    pthread_mutex_lock(&m->mutex);
    Player *p = find(m, player);
    GstElement *pipe = nullptr;
    if (p) {
        *out = (RawProgress){.state = p->state, .reason = p->reason};
        if (p->pipe && p->state != OPENING && p->state != FAILED) pipe = gst_object_ref(p->pipe);
    }
    pthread_mutex_unlock(&m->mutex);
    if (!p) return 0;
    if (pipe) {
        int64_t length = 0;
        if (gst_element_query_duration(pipe, GST_FORMAT_TIME, &length) && length > 0) out->duration_ms = length / GST_MSECOND;
        out->position_ms = out->state == ENDED ? out->duration_ms : position(pipe) / GST_MSECOND;
        gst_object_unref(pipe);
    }
    return 1;
}

int media_frame(Media *m, uint64_t player, uint64_t after, RawFrame *out) {
    int w, h;
    pthread_mutex_lock(&m->mutex);
    Player *p = find(m, player);
    GstSample *old = nullptr;
    bool newer = false;
    if (p) {
        p->told = false;
        newer = p->newest && p->serial > after;
    }
    if (newer) {
        old = p->reading;
        p->reading = gst_sample_ref(p->newest);
        size_of(p->reading, &w, &h);
        *out = (RawFrame){p->serial, (uint64_t)w * (uint64_t)h * 4, (uint32_t)w, (uint32_t)h};
    }
    pthread_mutex_unlock(&m->mutex);
    if (old) gst_sample_unref(old);
    return newer;
}

int media_pixels(Media *m, uint64_t player, void *out, size_t len) {
    pthread_mutex_lock(&m->mutex);
    Player *p = find(m, player);
    GstSample *sample = p ? p->reading : nullptr;
    if (p) p->reading = nullptr;
    pthread_mutex_unlock(&m->mutex);
    if (!sample) return 0;
    GstBuffer *buffer = gst_sample_get_buffer(sample);
    bool ok = gst_buffer_extract(buffer, 0, out, len) == len;
    gst_sample_unref(sample);
    return ok;
}
