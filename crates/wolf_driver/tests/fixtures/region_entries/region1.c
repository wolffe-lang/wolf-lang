/* The published region entries, called from C as the ABI chapter states
 * them (`[abi.native.region]` and the four clauses after it in
 * spec/04-abi.md).
 *
 * `region1.h` is the chapter's own C block, which the driver
 * (`tests/region_entries_abi.rs`) copies out of the chapter before it
 * compiles this file. The driver also defines NEW, ENTER, FREE, MAP_ENTER
 * and LEAVE as the entries' names, so the names are written once, there.
 * The case is REGION1_CASE. Each check prints `PASS <name>` or
 * `FAIL <name>: <detail>`, and the last line counts them. The exit status
 * is 1 when any check failed.
 *
 * Beside the contract's five entries this file calls three list entries
 * (`[abi.native.list.entries]`), which the chapter states, and, as
 * witnesses only, five internal entries: two read the accounting the
 * clauses speak of, and three make, fill and read a map. None of the five
 * is part of the contract.
 */
#include <stdint.h>

#include "region1.h"

#include <pthread.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

void *__wolf_rt_list32_new(int64_t elem);
void __wolf_rt_list32_push(void *hdr, int64_t elem, const void *src);
wolf_region *__wolf_rt_list32_enter(void *hdr);

/* Witnesses only: internal entries, outside the contract. */
int64_t __wolf_rt_region_bytes(wolf_region *region);
int64_t __wolf_rt_live_region_bytes(void);
wolf_map *__wolf_rt_map_new(int64_t key_kind, int64_t key_size, int64_t val_off, int64_t val_size, int64_t stride);
void __wolf_rt_map_set(wolf_map *map, int64_t *entry);
int64_t __wolf_rt_map_get(wolf_map *map, int64_t *entry);

static int passed, failed;

static void check(const char *name, int ok, const char *fmt, ...) __attribute__((format(printf, 3, 4)));

static void check(const char *name, int ok, const char *fmt, ...) {
    if (ok) {
        printf("PASS %s\n", name);
        passed++;
        return;
    }
    va_list ap;
    printf("FAIL %s: ", name);
    va_start(ap, fmt);
    vprintf(fmt, ap);
    va_end(ap);
    printf("\n");
    failed++;
}

static int finish(void) {
    printf("REGION1 pass=%d fail=%d\n", passed, failed);
    fflush(stdout);
    return failed ? 1 : 0;
}

/* Which of two regions an ambient allocation lands in: a fresh list with
 * one element, and the two ledgers before and after it. */
enum { NEITHER = 0, FIRST = 1, SECOND = 2, BOTH = 3 };

static int lands(wolf_region *first, wolf_region *second) {
    int64_t a = __wolf_rt_region_bytes(first);
    int64_t b = __wolf_rt_region_bytes(second);
    int64_t word = 7;
    void *list = __wolf_rt_list32_new(8);
    __wolf_rt_list32_push(list, 8, &word);
    return (__wolf_rt_region_bytes(first) > a ? FIRST : 0) | (__wolf_rt_region_bytes(second) > b ? SECOND : 0);
}

/* ---------------------------------------------------------------- new */

static int case_new(void) {
    int64_t live = __wolf_rt_live_region_bytes();
    wolf_region *a = NEW();
    wolf_region *b = NEW();
    check("new-not-null", a != NULL && b != NULL, "%p and %p", (void *)a, (void *)b);
    check("new-distinct", a != b, "two live regions share the handle %p", (void *)a);
    int64_t la = __wolf_rt_region_bytes(a), lb = __wolf_rt_region_bytes(b);
    check("new-ledger-zero", la == 0 && lb == 0, "ledgers %lld and %lld", (long long)la, (long long)lb);
    int64_t now = __wolf_rt_live_region_bytes();
    check("new-live-unmoved", now == live, "live bytes %lld, %lld before", (long long)now, (long long)live);

    /* A region made while another is ambient does not become ambient. */
    wolf_region *prev = ENTER(a);
    wolf_region *c = NEW();
    int where = lands(a, c);
    LEAVE(prev);
    check("new-ambient-unmoved", where == FIRST, "the list landed in %d, wanted the ambient region", where);
    return finish();
}

/* -------------------------------------------------------- enter, leave */

static void *second_thread(void *out) {
    *(wolf_region **)out = ENTER(NULL);
    LEAVE(*(wolf_region **)out);
    return NULL;
}

static int case_enter(void) {
    wolf_region *a = NEW();
    wolf_region *b = NEW();
    int64_t la = __wolf_rt_region_bytes(a), lb = __wolf_rt_region_bytes(b);

    wolf_region *p0 = ENTER(a);
    check("enter-from-root", p0 == NULL, "answered %p, wanted NULL", (void *)p0);
    int where = lands(a, b);
    check("enter-places", where == FIRST, "the list landed in %d, wanted the entered region", where);
    la = __wolf_rt_region_bytes(a);

    wolf_region *p1 = ENTER(b);
    check("enter-nested", p1 == a, "answered %p, wanted the outer region %p", (void *)p1, (void *)a);
    wolf_region *p2 = ENTER(NULL);
    check("enter-root", p2 == b, "answered %p, wanted %p", (void *)p2, (void *)b);
    int64_t na = __wolf_rt_region_bytes(a), nb = __wolf_rt_region_bytes(b);
    check("enter-no-charge", na == la && nb == lb, "ledgers moved by %lld and %lld", (long long)(na - la), (long long)(nb - lb));
    where = lands(a, b);
    check("enter-root-places", where == NEITHER, "the list landed in %d, wanted the process root", where);

    /* Another thread's ambient region is its own. */
    wolf_region *seen = b;
    LEAVE(p2);
    pthread_t t;
    int ran = pthread_create(&t, NULL, second_thread, &seen) == 0 && pthread_join(t, NULL) == 0;
    check("enter-thread", ran && seen == NULL, "ran %d, the second thread's ambient region was %p", ran, (void *)seen);

    where = lands(a, b);
    check("leave-inner", where == SECOND, "the list landed in %d, wanted the inner region", where);
    LEAVE(p1);
    where = lands(a, b);
    check("leave-outer", where == FIRST, "the list landed in %d, wanted the outer region", where);
    LEAVE(p0);
    where = lands(a, b);
    check("leave-root", where == NEITHER, "the list landed in %d, wanted the process root", where);
    return finish();
}

/* --------------------------------------------------------------- free */

static wolf_region *filled(void) {
    wolf_region *r = NEW();
    wolf_region *prev = ENTER(r);
    void *list = __wolf_rt_list32_new(8);
    for (int64_t i = 0; i < 1000; i++) __wolf_rt_list32_push(list, 8, &i);
    LEAVE(prev);
    return r;
}

static void *freeing_thread(void *region) {
    FREE(region);
    return NULL;
}

static int case_free(void) {
    int64_t start = __wolf_rt_live_region_bytes();
    int rounds = 0, held = 0;
    for (int i = 0; i < 100; i++) {
        wolf_region *r = filled();
        held += __wolf_rt_live_region_bytes() - start >= 8000;
        FREE(r);
        rounds += __wolf_rt_live_region_bytes() == start;
    }
    check("free-held-before", held == 100, "%d of 100 rounds held 8000 live bytes before the free", held);
    check("free-returns-all", rounds == 100, "%d of 100 rounds ended at the first reading; %lld bytes are left", rounds, (long long)(__wolf_rt_live_region_bytes() - start));

    int64_t before = __wolf_rt_live_region_bytes();
    FREE(NEW());
    check("free-empty", __wolf_rt_live_region_bytes() == before, "freeing an empty region moved the live bytes");

    /* One region's free leaves another alone. */
    wolf_region *kept = filled();
    int64_t ledger = __wolf_rt_region_bytes(kept);
    before = __wolf_rt_live_region_bytes();
    FREE(filled());
    int64_t after = __wolf_rt_live_region_bytes();
    check("free-only-its-own", after == before && __wolf_rt_region_bytes(kept) == ledger, "live bytes moved by %lld", (long long)(after - before));

    pthread_t t;
    int ran = pthread_create(&t, NULL, freeing_thread, kept) == 0 && pthread_join(t, NULL) == 0;
    after = __wolf_rt_live_region_bytes();
    check("free-other-thread", ran && after < before, "ran %d, live bytes %lld, %lld before", ran, (long long)after, (long long)before);
    return finish();
}

/* ---------------------------------------------------------- map_enter */

/* A `Map[int, int]`: keys compare by their bytes, an entry is 16 bytes. */
static wolf_map *map_in(wolf_region *region, int64_t entries) {
    wolf_region *prev = ENTER(region);
    wolf_map *m = __wolf_rt_map_new(0, 8, 8, 8, 16);
    LEAVE(prev);
    for (int64_t k = 0; k < entries; k++) {
        int64_t entry[2] = {k, k * 3};
        __wolf_rt_map_set(m, entry);
    }
    return m;
}

static int intact(wolf_map *m, int64_t entries) {
    for (int64_t k = 0; k < entries; k++) {
        int64_t entry[2] = {k, -1};
        if (__wolf_rt_map_get(m, entry) != 1 || entry[1] != k * 3) return 0;
    }
    int64_t past[2] = {entries, -1};
    return __wolf_rt_map_get(m, past) == 0;
}

/* With `b` ambient, the map's own region is entered and left: the answer,
 * where a list lands inside and after, no charge, and the entries. */
static void enters(const char *what, wolf_map *m, int64_t entries, wolf_region *a, wolf_region *b, int inside) {
    char name[64];
    wolf_region *outer = ENTER(b);
    int64_t la = __wolf_rt_region_bytes(a), lb = __wolf_rt_region_bytes(b);
    wolf_region *prev = MAP_ENTER(m);
    int64_t na = __wolf_rt_region_bytes(a), nb = __wolf_rt_region_bytes(b);
    int in = lands(a, b);
    LEAVE(prev);
    int out = lands(a, b);
    LEAVE(outer);
    snprintf(name, sizeof name, "map-%s-answer", what);
    check(name, prev == b, "answered %p, wanted the ambient region %p", (void *)prev, (void *)b);
    snprintf(name, sizeof name, "map-%s-no-charge", what);
    check(name, na == la && nb == lb, "ledgers moved by %lld and %lld", (long long)(na - la), (long long)(nb - lb));
    snprintf(name, sizeof name, "map-%s-inside", what);
    check(name, in == inside, "the list landed in %d, wanted %d", in, inside);
    snprintf(name, sizeof name, "map-%s-after", what);
    check(name, out == SECOND, "the list landed in %d, wanted the region left to", out);
    snprintf(name, sizeof name, "map-%s-intact", what);
    check(name, intact(m, entries), "an entry changed");
}

static int case_map(void) {
    wolf_region *a = NEW();
    wolf_region *b = NEW();
    enters("empty", map_in(a, 0), 0, a, b, FIRST);
    enters("grown", map_in(a, 500), 500, a, b, FIRST);
    enters("root", map_in(NULL, 3), 3, a, b, NEITHER);

    /* The list entry already published has the same shape. */
    wolf_region *outer = ENTER(a);
    void *list = __wolf_rt_list32_new(8);
    LEAVE(outer);
    wolf_map *m = map_in(a, 1);
    outer = ENTER(b);
    wolf_region *by_list = __wolf_rt_list32_enter(list);
    LEAVE(by_list);
    wolf_region *by_map = MAP_ENTER(m);
    LEAVE(by_map);
    LEAVE(outer);
    check("map-as-list", by_list == b && by_map == by_list, "the list entry answered %p, the map entry %p", (void *)by_list, (void *)by_map);
    return finish();
}

int main(void) {
    const char *c = getenv("REGION1_CASE");
    if (c == NULL) {
        fprintf(stderr, "region1: REGION1_CASE is unset\n");
        return 2;
    }
    if (strcmp(c, "new") == 0) return case_new();
    if (strcmp(c, "enter") == 0) return case_enter();
    if (strcmp(c, "free") == 0) return case_free();
    if (strcmp(c, "map") == 0) return case_map();
    fprintf(stderr, "region1: unknown case %s\n", c);
    return 2;
}
