/* wolf-lang#1641: the C half of `callback_kill.lu`. It takes something,
 * waits until the proc has been killed, calls back and releases it. */
#include <pthread.h>
#include <unistd.h>

extern long long kx_back(int kind);

static volatile int held;
static volatile long long answer;

void kc_with(int kind) {
    held++;
    usleep(300000);
    answer = kx_back(kind);
    held--;
}

static void *body(void *kind) {
    kc_with(*(int *)kind);
    return 0;
}

void kc_on_a_thread(int kind) {
    pthread_t t;
    held++;
    if (pthread_create(&t, 0, body, &kind) == 0) {
        pthread_join(t, 0);
        held--;
    }
}

int kc_held(void) { return held; }

long long kc_answer(void) {
    long long a = answer;
    answer = 0;
    return a;
}
