/*
 * wolf-lang#1399 (`[os.fs.error]`): a close the host refuses, written for
 * this gate. Loaded into ONE program the test started (LD_PRELOAD on
 * linux, DYLD_INSERT_LIBRARIES with dyld's interposing on macOS), it lets
 * every close through but the FIRST (CLOSEFAIL_TIMES: the first N) of a
 * descriptor whose file's path ends in "closefail.dat". That close is MADE (the descriptor is gone, as
 * close(2) leaves it on every answer but EINTR) and then answered -1 with
 * errno EIO: the delayed write-back failure a network file system reports
 * at close. Later closes of the file pass (the program reads it back, and
 * a reader's close is not the row). The path is read from the descriptor
 * itself (/proc/self/fd on linux, F_GETPATH on macOS), so no open is
 * watched.
 *
 * CLOSEFAIL_LOG, when set, names a file that gets one line per refused
 * close:
 *
 *   refused <path>
 */
#define _GNU_SOURCE 1
#if defined(__APPLE__)
#define _DARWIN_C_SOURCE 1
#endif

#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/param.h>
#include <unistd.h>

static const char SUFFIX[] = "closefail.dat";

/* The closes refused so far. */
static int refused;

static int times(void) {
    const char *n = getenv("CLOSEFAIL_TIMES");
    return n == NULL || *n == '\0' ? 1 : atoi(n);
}

/* The path of the file behind `fd`, or 0 when the host names none. */
static int path_of(int fd, char *path, size_t cap) {
#if defined(__APPLE__)
    if (cap < MAXPATHLEN) return 0;
    return fcntl(fd, F_GETPATH, path) != -1;
#else
    char link[64];
    snprintf(link, sizeof link, "/proc/self/fd/%d", fd);
    ssize_t n = readlink(link, path, cap - 1);
    if (n <= 0) return 0;
    path[n] = '\0';
    return 1;
#endif
}

static int refused_here(const char *path) {
    size_t n = strlen(path), k = sizeof SUFFIX - 1;
    return n >= k && strcmp(path + n - k, SUFFIX) == 0;
}

static void note(const char *path) {
    const char *log = getenv("CLOSEFAIL_LOG");
    if (log == NULL || *log == '\0') return;
    int fd = open(log, O_WRONLY | O_CREAT | O_APPEND | O_CLOEXEC, 0644);
    if (fd < 0) return;
    char line[MAXPATHLEN + 16];
    int n = snprintf(line, sizeof line, "refused %s\n", path);
    if (n > 0) {
        /* glibc marks write warn_unused_result, which a (void) cast does not
         * silence under gcc; the log is best effort. */
        ssize_t w = write(fd, line, (size_t)n < sizeof line ? (size_t)n : sizeof line - 1);
        (void)w;
    }
#if defined(__APPLE__)
    close(fd);
#else
    ((int (*)(int))dlsym(RTLD_NEXT, "close"))(fd);
#endif
}

#if defined(__APPLE__)
/* dyld interposing: calls from this library reach the real close. */
static int closefail_close(int fd)
#else
int close(int fd)
#endif
{
    char path[MAXPATHLEN > PATH_MAX ? MAXPATHLEN + 1 : PATH_MAX + 1];
    int saved = errno;
    int target = path_of(fd, path, sizeof path) && refused_here(path);
    errno = saved;
#if defined(__APPLE__)
    int rc = close(fd);
#else
    static int (*real_close)(int);
    if (real_close == NULL) {
        real_close = (int (*)(int))dlsym(RTLD_NEXT, "close");
        if (real_close == NULL) _exit(98);
    }
    int rc = real_close(fd);
#endif
    if (!target || rc != 0 || __atomic_fetch_add(&refused, 1, __ATOMIC_SEQ_CST) >= times())
        return rc;
    note(path);
    errno = EIO;
    return -1;
}

#if defined(__APPLE__)
__attribute__((used)) static const struct {
    const void *replacement;
    const void *replacee;
} closefail_interpose __attribute__((section("__DATA,__interpose"))) = {
    (const void *)(unsigned long)&closefail_close, (const void *)(unsigned long)&close};
#endif
