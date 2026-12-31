/*
 * LD_PRELOAD shim: SIGKILL the process at the moment it goes to remove a `*.wal.checkpoint` file.
 *
 * lbug 0.21.2 finishes a checkpoint by deleting `<db>.shadow` *before* retiring the frozen log
 * `<db>.wal.checkpoint`, so killing at the second removal leaves exactly the state of issue #1088:
 * a frozen log ending in a committed checkpoint, with no shadow file.
 *
 * Armed only once the file named by $FROZEN_SENTINEL exists, so that the checkpoints made while the
 * fixture is being populated complete normally.
 */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

static void check(const char *path) {
    const char *sentinel = getenv("FROZEN_SENTINEL");
    const char *suffix = ".wal.checkpoint";
    size_t n, m = strlen(suffix);

    if (!path || !sentinel || access(sentinel, F_OK) != 0) {
        return;
    }
    n = strlen(path);
    if (n >= m && strcmp(path + n - m, suffix) == 0) {
        fprintf(stderr, "kill_on_remove: killing the process before it removes %s\n", path);
        kill(getpid(), SIGKILL);
    }
}

int remove(const char *path) {
    static int (*real)(const char *);
    check(path);
    if (!real) {
        real = dlsym(RTLD_NEXT, "remove");
    }
    return real(path);
}

int unlink(const char *path) {
    static int (*real)(const char *);
    check(path);
    if (!real) {
        real = dlsym(RTLD_NEXT, "unlink");
    }
    return real(path);
}

int unlinkat(int dirfd, const char *path, int flags) {
    static int (*real)(int, const char *, int);
    check(path);
    if (!real) {
        real = dlsym(RTLD_NEXT, "unlinkat");
    }
    return real(dirfd, path, flags);
}
