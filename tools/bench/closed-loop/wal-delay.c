#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

static long long now_ms(void) {
    struct timespec now;
    clock_gettime(CLOCK_MONOTONIC, &now);
    return now.tv_sec * 1000LL + now.tv_nsec / 1000000;
}

int fsync(int fd) {
    int (*real_sync)(int) = dlsym(RTLD_NEXT, "fsync");
    char link[64], path[4096];
    snprintf(link, sizeof(link), "/proc/self/fd/%d", fd);
    ssize_t len = readlink(link, path, sizeof(path) - 1);
    if (len <= 0) return real_sync(fd);
    path[len] = 0;
    if (!strstr(path, "/pg_wal/")) return real_sync(fd);
    if (access("/tmp/loop-delay", F_OK) != 0) return real_sync(fd);
    long long begin = now_ms();
    int marker = open("/tmp/loop-blocked", O_WRONLY | O_CREAT | O_APPEND | O_NOFOLLOW, 0600);
    if (marker >= 0) {
        dprintf(marker, "%d %lld\n", getpid(), begin);
        close(marker);
    }
    while (access("/tmp/loop-delay", F_OK) == 0 && now_ms() - begin < 15000) {
        usleep(10000);
    }
    int result = real_sync(fd);
    int saved = errno;
    int log = open("/tmp/loop-sync", O_WRONLY | O_CREAT | O_APPEND | O_NOFOLLOW, 0600);
    if (log >= 0) {
        dprintf(log, "%d %lld %lld %d\n", getpid(), begin, now_ms(), result);
        close(log);
    }
    errno = saved;
    return result;
}
