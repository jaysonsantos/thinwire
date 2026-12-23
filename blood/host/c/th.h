// The shared parts of the C code of `host`.
//
// One Host has some threads, and each thread takes commands from its own Worker or loop. Only the Blood
// thread calls the thinwire_host_* functions. Rules for every thread:
// - What happens goes out through th_push. It waits while the queue is full, so no lock that the Blood
//   thread takes may be held during th_push.
// - No log line has user data.
#pragma once

#include <gio/gio.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stddef.h>
#include <stdint.h>
#include <sys/types.h>

// Keep these numbers equal to the constants in ../native.blood.
enum Op : uint32_t {
    OP_START = 1, OP_STOP, OP_TD_OPEN, OP_TD_SEND, OP_HTTP, OP_WS_OPEN, OP_WS_SEND, OP_WS_CLOSE,
    OP_HELPER_START, OP_HELPER_LINE, OP_HELPER_CLOSE, OP_HELPER_KILL, OP_TIMER, OP_SECRET_GET,
    OP_SECRET_SET, OP_SECRET_DELETE, OP_LOOPBACK_OPEN, OP_LOOPBACK_CLOSE, OP_OPEN_URL, OP_DELETE,
    OP_RENAME, OP_COPY, OP_OPEN_FILE, OP_CLIPBOARD, OP_REPLY, OP_CLOSING, OP_WATCH, OP_NOTIFY,
    OP_NOTIFY_UPDATE, OP_DISMISS, OP_BADGE, OP_PICK, OP_PICK_SAVE, OP_PLAY, OP_PAUSE, OP_RESUME,
    OP_SEEK, OP_RATE, OP_VOLUME, OP_STOP_PLAYER, OP_SECRET_MAKE, OP_TAKE_FILE,
    // Only inside C.
    OP_SERVE = 100,
};

enum Kind : uint32_t {
    EV_START = 1, EV_TD, EV_HTTP, EV_HTTP_FAILED, EV_WS_OPENED, EV_WS_TEXT, EV_WS_CLOSED,
    EV_HELPER_STARTED, EV_HELPER_MISSING, EV_HELPER_LINE, EV_HELPER_EXITED, EV_TIMER, EV_SECRET,
    EV_SECRET_STORED, EV_LOOPBACK, EV_LOOPBACK_FAILED, EV_RENAMED, EV_SHOW, EV_CONTROL, EV_CLICKED,
    EV_COLOR_SCHEME, EV_REDUCE_MOTION, EV_NETWORK, EV_PICKED, EV_CLIPBOARD, EV_COPIED, EV_PLAYER,
    EV_FRAME, EV_FILE_TAKEN,
};

// An account in C: the kind times 256 plus the slot in the low 16 bits, and in the high 16 bits a number
// that OP_STOP raises. So nothing of a stopped account reaches the account that starts after it.
enum { NO_ACCOUNT = 0xFFFF, KINDS = 5, ACCOUNTS = KINDS * 256 };

typedef struct Host Host;

// ---- queue.c

typedef struct {
    char *data;
    size_t len, cap;
} Buf;

[[nodiscard]] bool buf_add(Buf *b, const void *data, size_t len);
void buf_cut(Buf *b, size_t len); // drops the first bytes
void buf_free(Buf *b);            // clears the bytes first: they can be secret

typedef struct Event {
    struct Event *next;
    enum Kind kind;
    uint32_t account;
    uint64_t id;
    int64_t a, b;
    size_t len, split;
    char data[];
} Event;

typedef struct {
    pthread_mutex_t mutex;
    pthread_cond_t room;
    Event *first, **last, *taken;
    size_t count, bytes, capacity;
    int fd;
    bool closing;
    uint16_t age[ACCOUNTS];
} Queue;

// A command from Blood. `a` and `b` have a NUL after them.
typedef struct Cmd {
    struct Cmd *next;
    uint32_t op, account;
    uint64_t id, n;
    size_t alen, blen;
    char *a, *b;
} Cmd;

Cmd *cmd_new(uint32_t op, uint32_t account, uint64_t id, uint64_t n, const void *a, size_t alen,
             const void *b, size_t blen);
void cmd_free(Cmd *c);

// Commands for one thread. `wake` tells the thread.
typedef struct {
    pthread_mutex_t mutex;
    Cmd *first, **last;
} Inbox;

void inbox_init(Inbox *in);
void inbox_put(Inbox *in, Cmd *c);
Cmd *inbox_take_all(Inbox *in);
void inbox_free(Inbox *in);

bool queue_init(Queue *q, size_t capacity);
void queue_close(Queue *q); // everybody who waits goes on, and later events are dropped
void queue_free(Queue *q);
uint32_t queue_account(Queue *q, uint32_t word);
void queue_forget_account(Queue *q, uint32_t account);
void queue_forget_timer(Queue *q, uint32_t account, uint64_t id);

// Puts an event into the queue. The data is `x` and then `y`.
void th_push(Host *h, enum Kind kind, uint32_t account, uint64_t id, int64_t a, int64_t b,
             const void *x, size_t xlen, const void *y, size_t ylen);
void th_tell(Host *h, enum Kind kind, uint32_t account, uint64_t id, int64_t a);

// ---- host.c

typedef struct {
    pthread_t thread;
    bool started;
} Thread;

// A thread that takes one command after the other.
typedef struct {
    Thread thread;
    Host *host;
    void (*work)(Host *h, Cmd *c);
    pthread_mutex_t mutex;
    pthread_cond_t cond;
    Cmd *first, **last;
    bool ending;
} Worker;

bool worker_start(Worker *w, Host *h, void (*work)(Host *, Cmd *));
void worker_post(Worker *w, Cmd *c);
void worker_end(Worker *w); // after the commands that wait
void worker_free(Worker *w);

typedef struct Io Io;
typedef struct Net Net;
typedef struct Td Td;
typedef struct Keys Keys;
typedef struct Bus Bus;
typedef struct Media Media;

struct Host {
    Queue queue;
    char *data, *cache, *config, *helpers;
    bool memory_keys;
    int lock_fd;
    atomic_bool closing;
    int64_t deadline; // of thinwire_host_close, in the time of now_ms. Set before `closing`
    Io *io;
    Net *net;
    Td *td;
    Keys *keys;
    Bus *bus;
    Media *media;
    Worker disk;
};

int64_t now_ms(void);
// Starts a thread that blocks every signal, so a closed pipe is an error and not a signal.
bool thread_start(Thread *t, void *(*main)(void *), void *arg);
// Waits for the end of the thread until `deadline`. False when it still runs.
bool thread_join(Thread *t, int64_t deadline);
// The folder of an account or of the app, made with mode 0700. NULL when it cannot be made. Free it.
char *account_dir(Host *h, uint32_t account, int which);
enum { DIR_DATA, DIR_CACHE, DIR_CONFIG };
// The folder of this program, with no slash after it. Free it.
char *program_dir(void);
// A log line. `text` is a constant.
void th_log(const char *text);

// ---- io.c: timers, child processes, and the loop of the sockets

Io *io_new(Host *h);
void io_post(Io *io, Cmd *c);
bool io_join(Io *io); // after `closing`
void io_free(Io *io);
void io_wake(Io *io);

// One descriptor to look at in the next poll. `ready` gets the events of poll.
typedef void (*Ready)(Io *io, void *owner, short events);
void io_watch(Io *io, int fd, short events, Ready ready, void *owner);
void io_wake_at(Io *io, int64_t ms);
Host *io_host(Io *io);

// ---- sockets.c

typedef struct Sockets Sockets;
Sockets *sockets_new(void);
void sockets_free(Sockets *s);
void sockets_command(Io *io, Sockets *s, Cmd *c);
void sockets_prepare(Io *io, Sockets *s); // adds the watches and ends what is late
void sockets_closing(Sockets *s);
int sockets_serve(Host *h, uint32_t which);

// ---- files.c

void disk_work(Host *h, Cmd *c);
// Opens the folder of the last part of `path`, which must be below `root`. It follows no link and no "..".
// `last` points into `path`. -1 when it refuses.
int open_parent(const char *root, const char *path, bool make, const char **last);

typedef struct {
    int dir, fd;
    char temp[32];
    char *name;
} Save;

bool save_begin(Host *h, uint32_t account, const char *path, Save *s);
bool save_write(Save *s, const void *data, size_t len);
bool save_end(Save *s, bool keep);
bool can_open_file(const char *path);

// ---- net.c

Net *net_new(Host *h);
void net_post(Net *n, Cmd *c);
void net_wake(Net *n);
bool net_join(Net *n);
void net_free(Net *n);

// ---- td.c

Td *td_new(Host *h);
void td_post(Td *t, Cmd *c);
void td_close(Td *t); // asks every client to close
bool td_join(Td *t);
void td_free(Td *t);

// ---- keys.c

Keys *keys_new(Host *h);
void keys_post(Keys *k, Cmd *c);
void keys_close(Keys *k);
bool keys_join(Keys *k);
void keys_free(Keys *k);

// ---- desktop.c: a thread with a GLib loop for D-Bus

Bus *bus_new(Host *h);
void bus_post(Bus *b, Cmd *c);
void bus_close(Bus *b);
bool bus_join(Bus *b);
void bus_free(Bus *b);

// Only on the thread of the bus.
Host *bus_host(Bus *b);
// The session bus, or NULL.
GDBusConnection *bus_session(Bus *b);
typedef void (*Replied)(Bus *b, GVariant *reply, void *arg); // `reply` is NULL after an error
// Calls a method and gives the reply to `then`, always and one time. Takes a floating `args`.
void bus_call(Bus *b, GDBusConnection *to, const char *name, const char *path, const char *interface,
              const char *method, GVariant *args, const char *type, Replied then, void *arg);
void bus_later(Bus *b, unsigned ms, GSourceFunc then, void *arg);

// ---- notify.c: on the thread of the bus

typedef struct Notify Notify;
Notify *notify_new(Bus *b);
void notify_command(Notify *n, Cmd *c);
void notify_free(Notify *n);

// ---- media.c

typedef struct {
    int64_t position_ms, duration_ms;
    int32_t state, reason;
} RawProgress;

typedef struct {
    uint64_t serial, len;
    uint32_t width, height;
} RawFrame;

Media *media_new(Host *h);
void media_post(Media *m, Cmd *c);
void media_close(Media *m);
bool media_join(Media *m);
void media_free(Media *m);
int media_progress(Media *m, uint64_t player, RawProgress *out);
int media_frame(Media *m, uint64_t player, uint64_t after, RawFrame *out);
int media_pixels(Media *m, uint64_t player, void *out, size_t len);
