#define _POSIX_C_SOURCE 200809L
#include <errno.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdlib.h>
#include <time.h>
#include <unistd.h>

extern int64_t grace_callback(void);

static _Atomic int ready;
static _Atomic int32_t spin;

void grace_mark(void) { atomic_fetch_add(&ready, 1); }

int32_t *grace_spin_word(void) { return (int32_t *)&spin; }

int32_t grace_ready(int32_t kind) {
    if (kind == 1) return atomic_load(&spin) == 1;
    return atomic_load(&ready) >= (kind == 2 ? 2 : 1);
}

static void sleep_ms(long ms) {
    struct timespec delay = {ms / 1000, (ms % 1000) * 1000000};
    while (nanosleep(&delay, &delay) < 0 && errno == EINTR) {}
}

void grace_peer(int32_t kind) {
    if (kind == 0) grace_mark();
    else grace_callback();
    if (kind <= 1) {
        for (;;) pause(); /* No signal can make this call return to Wolf. */
    }
    if (kind == 3) sleep_ms(325);
    if (write(STDOUT_FILENO, "C released\n", 11) != 11) _exit(17);
}

void grace_gate(void) {
    const char *path = getenv("WOLF_ROOT_GRACE_GATE");
    if (!path) _exit(18);
    while (access(path, F_OK) < 0) {
        if (errno != ENOENT) _exit(19);
        sleep_ms(1);
    }
}
