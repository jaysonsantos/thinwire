// Files of the accounts, on the disk thread. Every path of an adapter must be below a folder of its account.
#include "th.h"

#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <strings.h>
#include <sys/random.h>
#include <sys/stat.h>
#include <unistd.h>

enum { MAX_DEPTH = 64, CHUNK = 1 << 18, FOLDER = O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC };
enum : off_t { MAX_TAKEN = 64 << 20 };

int open_parent(const char *root, const char *path, bool make, const char **last) {
    size_t len = strlen(root);
    if (strncmp(path, root, len) != 0 || path[len] != '/') return -1;
    const char *at = path + len;
    // The root itself comes from the app, so a link above it is a choice of the user.
    int dir = open(root, O_RDONLY | O_DIRECTORY | O_CLOEXEC);
    while (dir >= 0) {
        while (*at == '/') at++;
        size_t part = strcspn(at, "/");
        char name[256];
        if (part == 0 || part >= sizeof name) break;
        memcpy(name, at, part);
        name[part] = 0;
        if (strcmp(name, ".") == 0 || strcmp(name, "..") == 0) break;
        if (at[part] == 0) {
            *last = at;
            return dir;
        }
        if (make) (void)mkdirat(dir, name, 0700);
        int next = openat(dir, name, FOLDER);
        close(dir);
        dir = next;
        at += part;
    }
    if (dir >= 0) close(dir);
    return -1;
}

static void delete_tree(int dir, const char *name, int depth) {
    if (unlinkat(dir, name, 0) == 0 || errno == ENOENT || depth > MAX_DEPTH) return;
    int fd = openat(dir, name, FOLDER);
    DIR *list = fd >= 0 ? fdopendir(fd) : nullptr;
    if (!list) {
        if (fd >= 0) close(fd);
        return;
    }
    for (struct dirent *e; (e = readdir(list));) {
        if (strcmp(e->d_name, ".") != 0 && strcmp(e->d_name, "..") != 0) delete_tree(fd, e->d_name, depth + 1);
    }
    closedir(list);
    (void)unlinkat(dir, name, AT_REMOVEDIR);
}

static void delete_paths(const char *root, Cmd *c) {
    for (const char *path = c->a, *end = c->a + c->alen; path < end; path += strlen(path) + 1) {
        const char *last;
        int dir = open_parent(root, path, false, &last);
        if (dir < 0) continue;
        delete_tree(dir, last, 0);
        close(dir);
    }
}

static bool rename_path(const char *root, Cmd *c) {
    if (strlen(c->a) != c->alen || strlen(c->b) != c->blen) return false;
    const char *from, *to;
    int from_dir = open_parent(root, c->a, false, &from);
    int to_dir = from_dir >= 0 ? open_parent(root, c->b, true, &to) : -1;
    bool ok = to_dir >= 0 && renameat(from_dir, from, to_dir, to) == 0;
    if (from_dir >= 0) close(from_dir);
    if (to_dir >= 0) close(to_dir);
    return ok;
}

static void take_file(Host *h, const char *root, Cmd *c) {
    Buf bytes = {};
    const char *last;
    int dir = strlen(c->a) == c->alen ? open_parent(root, c->a, false, &last) : -1;
    int fd = dir >= 0 ? openat(dir, last, O_RDONLY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC) : -1;
    struct stat st;
    if (fd >= 0 && fstat(fd, &st) == 0 && S_ISREG(st.st_mode)) {
        char *part = malloc(CHUNK);
        bool ok = part && st.st_size <= MAX_TAKEN;
        while (ok) {
            ssize_t got = read(fd, part, CHUNK);
            if (got == 0) break;
            ok = got > 0 && bytes.len + (size_t)got <= (size_t)MAX_TAKEN && buf_add(&bytes, part, (size_t)got);
        }
        if (!ok) buf_free(&bytes);
        free(part);
        (void)unlinkat(dir, last, 0);
    }
    if (fd >= 0) close(fd);
    if (dir >= 0) close(dir);
    th_push(h, EV_FILE_TAKEN, c->account, 0, 0, 0, c->a, c->alen, bytes.data, bytes.len);
    buf_free(&bytes);
}

// ---- a file that shows with its name only when it is complete

static bool save_open(Save *s, const char *name) {
    uint64_t random;
    s->fd = -1;
    s->name = strdup(name);
    for (int i = 0; s->name && s->fd < 0 && i < 8; i++) {
        if (getrandom(&random, sizeof random, 0) != sizeof random) break;
        snprintf(s->temp, sizeof s->temp, ".part-%016llx", (unsigned long long)random);
        s->fd = openat(s->dir, s->temp, O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW | O_CLOEXEC, 0600);
    }
    if (s->fd >= 0) return true;
    free(s->name);
    close(s->dir);
    return false;
}

bool save_begin(Host *h, uint32_t account, const char *path, Save *s) {
    const char *last = nullptr;
    int dir = -1;
    for (int which = DIR_DATA; which <= DIR_CACHE && dir < 0; which++) {
        char *root = account_dir(h, account, which);
        if (root) dir = open_parent(root, path, true, &last);
        free(root);
    }
    if (dir < 0) return false;
    *s = (Save){.dir = dir};
    return save_open(s, last);
}

bool save_write(Save *s, const void *data, size_t len) {
    for (const char *at = data; len;) {
        ssize_t put = write(s->fd, at, len);
        if (put < 0 && errno == EINTR) continue;
        if (put <= 0) return false;
        at += put;
        len -= (size_t)put;
    }
    return true;
}

bool save_end(Save *s, bool keep) {
    bool ok = close(s->fd) == 0 && keep && renameat(s->dir, s->temp, s->dir, s->name) == 0;
    if (!ok) (void)unlinkat(s->dir, s->temp, 0);
    close(s->dir);
    free(s->name);
    *s = (Save){.dir = -1, .fd = -1};
    return ok;
}

// Copies a file to a place that the user chose.
static bool copy_file(Host *h, const char *from, const char *to) {
    const char *slash = strrchr(to, '/');
    if (from[0] != '/' || to[0] != '/' || !slash[1]) return false;
    int in = open(from, O_RDONLY | O_NONBLOCK | O_CLOEXEC);
    struct stat st;
    if (in < 0) return false;
    char *folder = strndup(to, slash == to ? 1 : (size_t)(slash - to));
    Save s = {.dir = -1};
    bool ok = fstat(in, &st) == 0 && S_ISREG(st.st_mode) && folder
        && (s.dir = open(folder, O_RDONLY | O_DIRECTORY | O_CLOEXEC)) >= 0 && save_open(&s, slash + 1);
    free(folder);
    if (ok) {
        char *part = malloc(CHUNK);
        ok = part;
        while (ok && !atomic_load(&h->closing)) {
            ssize_t got = read(in, part, CHUNK);
            if (got == 0) break;
            ok = got > 0 && save_write(&s, part, (size_t)got);
        }
        free(part);
        ok = save_end(&s, ok && !atomic_load(&h->closing));
    }
    close(in);
    return ok;
}

bool can_open_file(const char *path) {
    static const char *const known[] = {
        "pdf", "txt", "csv", "png", "jpg", "jpeg", "gif", "webp", "heic", "heif", "bmp", "zip", "docx", "xlsx",
        "pptx", "mp3", "ogg", "opus", "m4a", "aac", "wav", "mp4", "m4v", "mov", "webm", "mkv", "avi", "3gp",
    };
    const char *name = strrchr(path, '/');
    if (path[0] != '/' || !name) return false;
    const char *dot = strrchr(name, '.');
    for (size_t i = 0; dot && i < sizeof known / sizeof *known; i++) {
        if (strcasecmp(dot + 1, known[i]) == 0) return true;
    }
    return false;
}

static void start_account(Host *h, uint32_t account) {
    char *data = account_dir(h, account, DIR_DATA), *cache = account_dir(h, account, DIR_CACHE);
    if (!data || !cache) th_log("the folder of an account cannot be made");
    const char *d = data ? data : "", *c = cache ? cache : "";
    th_push(h, EV_START, account, 0, 0, 0, d, strlen(d), c, strlen(c));
    free(data);
    free(cache);
}

void disk_work(Host *h, Cmd *c) {
    if (c->op == OP_START) return start_account(h, c->account);
    if (c->op == OP_COPY) {
        bool ok = strlen(c->a) == c->alen && strlen(c->b) == c->blen && copy_file(h, c->a, c->b);
        return th_tell(h, EV_COPIED, c->account, c->id, ok);
    }
    char *root = account_dir(h, c->account, DIR_DATA);
    const char *base = root ? root : "\n"; // no path is below this
    if (c->op == OP_DELETE) delete_paths(base, c);
    if (c->op == OP_RENAME) th_tell(h, EV_RENAMED, c->account, 0, rename_path(base, c));
    if (c->op == OP_TAKE_FILE) take_file(h, base, c);
    free(root);
}
