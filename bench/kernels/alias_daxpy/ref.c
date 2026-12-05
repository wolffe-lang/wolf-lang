/* alias_daxpy = a1-triad (family A), NAIVE C — what people actually write:
 * `y[i] += a*x[i]` through plain pointer parameters, no `restrict`. clang
 * cannot prove y and x disjoint, so it either serializes or emits a
 * runtime overlap check + a scalar fallback. `expert.c` is the same loop
 * with hand-written `restrict` — what experts write.
 *
 * This split is `8e6216b`'s honesty fix: the file first shipped as `ref.c` was
 * the RESTRICT version, i.e. the naive-C gate was silently being scored
 * against expert C. It now lives in `expert.c` where it belongs.
 *
 * Protocol: argv[1]=ops; prints {"ns":..,"ops":..,"sink":..}. */
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <time.h>

#define N 4096

static void daxpy(double *y, const double *x, double a) {
    for (int i = 0; i < N; i++) y[i] += a * x[i];
}

volatile double sink;

int main(int argc, char **argv) {
    uint64_t ops = argc > 1 ? strtoull(argv[1], 0, 10) : 20000;
    static double x[N], y[N];
    double v = 0.0, w = 0.0;
    for (int i = 0; i < N; i++) {
        x[i] = v;
        y[i] = w;
        v += 0.5;
        w += 1.0;
    }
    struct timespec t0, t1;
    clock_gettime(CLOCK_MONOTONIC, &t0);
    for (uint64_t k = 0; k < ops; k++) daxpy(y, x, 1.000001);
    clock_gettime(CLOCK_MONOTONIC, &t1);
    sink = y[N - 1];
    uint64_t ns = (uint64_t)(t1.tv_sec - t0.tv_sec) * 1000000000ull
                + (uint64_t)(t1.tv_nsec - t0.tv_nsec);
    printf("{\"ns\":%llu,\"ops\":%llu,\"sink\":%.17g}\n",
           (unsigned long long)ns, (unsigned long long)(ops * N), y[N - 1]);
    return 0;
}
