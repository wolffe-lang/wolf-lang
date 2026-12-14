/* The two published host entries, called from C as the ABI chapter states
 * them (`[abi.native.host]`, `[abi.native.host.env_args]`,
 * `[abi.native.host.fs_read_text]` in spec/04-abi.md).
 *
 * `host1.h` is the chapter's own C block, which the driver
 * (`tests/host_entries_abi.rs`) copies out of the chapter before it
 * compiles this file, so these checks are made against the declarations a
 * second implementation reads. The case is HOST1_CASE; the fixtures are in
 * the working directory, which is HOST1_DIR. Each check prints `PASS
 * <name>`, `FAIL <name>: <detail>` or `SKIP <name> reason=<why>`, and the
 * last line counts them. The exit status is 1 when any check failed.
 *
 * Beside the contract's two entries this file calls `__wolf_rt_main_start`
 * (`[abi.target.main]`) and the list entries (`[abi.native.list.entries]`),
 * which the chapter names, and, as witnesses only, five internal entries:
 * `__wolf_rt_os_error` reads the word item 5 of fs_read_text's clause
 * states, and the region entries make a region ambient so that item 6 of
 * both clauses can be checked. None of the five is part of the contract.
 */
#include "host1.h"

#include <errno.h>
#include <pthread.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

void __wolf_rt_main_start(int argc, char **argv, char **envp);
int64_t __wolf_rt_list_len(wolf_list32 *hdr);
int64_t __wolf_rt_list32_read(wolf_list32 *hdr, int64_t i, int64_t elem, void *dst);

/* Witnesses only: internal entries, outside the contract. */
int64_t __wolf_rt_os_error(void);
void *__wolf_rt_region_new(void);
void __wolf_rt_region_set_cap(void *region, int64_t cap);
void *__wolf_rt_region_ambient_enter(void *region);
void __wolf_rt_region_ambient_leave(void *prev);
int64_t __wolf_rt_region_bytes(void *region);

_Static_assert(sizeof(wolf_list32) == 32, "the List header is 32 bytes");
_Static_assert(sizeof(wolf_str) == 16, "a str element is 16 bytes");
_Static_assert(sizeof(wolf_host1_text) == 16, "fs_read_text answers two words");

static int passed, failed, skipped;

static void pass(const char *name) {
    printf("PASS %s\n", name);
    passed++;
}

static void fail(const char *name, const char *fmt, ...) __attribute__((format(printf, 2, 3)));

static void fail(const char *name, const char *fmt, ...) {
    va_list ap;
    printf("FAIL %s: ", name);
    va_start(ap, fmt);
    vprintf(fmt, ap);
    va_end(ap);
    printf("\n");
    failed++;
}

static void skip(const char *name, const char *why) {
    printf("SKIP %s reason=%s\n", name, why);
    skipped++;
}

static int finish(void) {
    printf("HOST1 pass=%d fail=%d skip=%d\n", passed, failed, skipped);
    fflush(stdout);
    return failed ? 1 : 0;
}

/* ------------------------------------------------------------ fs_read_text */

static wolf_host1_text read_text(const char *path) {
    return __wolf_rt_host1_fs_read_text((const uint8_t *)path, (int64_t)strlen(path));
}

/* One failure row: the tag and the word after it. A read of a missing file
 * first leaves ENOENT in the word, so a 0 after a pre-host decision shows
 * that the entry cleared it. */
static void expect_fail(const char *name, const uint8_t *path, int64_t len, int64_t tag, int64_t word) {
    (void)read_text("missing.txt");
    wolf_host1_text t = __wolf_rt_host1_fs_read_text(path, len);
    int64_t got = __wolf_rt_os_error();
    if (t.ptr != NULL) {
        fail(name, "answered text of %lld bytes, wanted tag %lld", (long long)t.word, (long long)tag);
    } else if (t.word != tag) {
        fail(name, "tag %lld, wanted %lld", (long long)t.word, (long long)tag);
    } else if (got != word) {
        fail(name, "os_error %lld, wanted %lld", (long long)got, (long long)word);
    } else {
        pass(name);
    }
}

static void expect_text(const char *name, const char *path, const char *want, int64_t want_len) {
    (void)read_text("missing.txt");
    wolf_host1_text t = read_text(path);
    int64_t got = __wolf_rt_os_error();
    if (t.ptr == NULL) {
        fail(name, "failed with tag %lld (os_error %lld)", (long long)t.word, (long long)got);
    } else if (t.word != want_len) {
        fail(name, "length %lld, wanted %lld", (long long)t.word, (long long)want_len);
    } else if (want_len && memcmp(t.ptr, want, (size_t)want_len) != 0) {
        fail(name, "bytes differ from the %lld expected", (long long)want_len);
    } else if (got != 0) {
        fail(name, "os_error %lld after a success, wanted 0", (long long)got);
    } else {
        pass(name);
    }
}

static const char DATA[] = "h\xc3\xa9llo\nwolf\n";

static void fs_table(const char *phase) {
    char name[96];
#define NAMED(n) (snprintf(name, sizeof name, "%s-%s", n, phase), name)
    expect_text(NAMED("fs-data"), "data.txt", DATA, 12);
    expect_text(NAMED("fs-empty"), "empty.txt", "", 0);
    expect_fail(NAMED("fs-missing"), (const uint8_t *)"nothing.txt", 11, WOLF_HOST1_NOT_FOUND, ENOENT);
    expect_fail(NAMED("fs-missing-dir"), (const uint8_t *)"nodir/x.txt", 11, WOLF_HOST1_NOT_FOUND, ENOENT);
    expect_fail(NAMED("fs-empty-path"), NULL, 0, WOLF_HOST1_NOT_FOUND, ENOENT);
    expect_fail(NAMED("fs-directory"), (const uint8_t *)"tree", 4, WOLF_HOST1_IO, EISDIR);
    expect_fail(NAMED("fs-through-file"), (const uint8_t *)"data.txt/x", 10, WOLF_HOST1_IO, ENOTDIR);
    expect_fail(NAMED("fs-utf8"), (const uint8_t *)"bad.txt", 7, WOLF_HOST1_UTF8, 0);
    expect_fail(NAMED("fs-nul"), (const uint8_t *)"data.txt\0x", 10, WOLF_HOST1_IO, 0);
    expect_fail(NAMED("fs-path-not-utf8"), (const uint8_t *)"\xff", 1, WOLF_HOST1_IO, 0);
    expect_fail(NAMED("fs-negative-len"), (const uint8_t *)"data.txt", -1, WOLF_HOST1_IO, 0);
    expect_fail(NAMED("fs-null-path"), NULL, 5, WOLF_HOST1_IO, 0);
    if (geteuid() == 0) {
        skip(NAMED("fs-denied"), "root-reads-mode-000");
        skip(NAMED("fs-denied-dir"), "root-reads-mode-000");
    } else {
        expect_fail(NAMED("fs-denied"), (const uint8_t *)"locked.txt", 10, WOLF_HOST1_DENIED, EACCES);
        expect_fail(NAMED("fs-denied-dir"), (const uint8_t *)"shut/inner.txt", 14, WOLF_HOST1_DENIED, EACCES);
    }
#undef NAMED
}

static void *thread_reads(void *out) {
    int64_t *o = out;
    wolf_host1_text miss = read_text("missing.txt");
    o[0] = miss.ptr == NULL ? miss.word : -1;
    o[1] = __wolf_rt_os_error();
    wolf_host1_text hit = read_text("data.txt");
    o[2] = hit.ptr != NULL && hit.word == 12 && memcmp(hit.ptr, DATA, 12) == 0;
    return NULL;
}

static int case_fs(int argc, char **argv, char **envp) {
    /* The numbers the clause's table states for Linux and macOS. */
    if (ENOENT == 2 && EACCES == 13 && ENOTDIR == 20 && EISDIR == 21 && EPERM == 1) {
        pass("fs-errno-numbers");
    } else {
        fail("fs-errno-numbers", "ENOENT %d EACCES %d ENOTDIR %d EISDIR %d EPERM %d differ from the clause's", ENOENT, EACCES, ENOTDIR, EISDIR, EPERM);
    }

    /* Item 8: no start-up needed. */
    fs_table("before-start");
    __wolf_rt_main_start(argc, argv, envp);
    fs_table("after-start");

    /* An absolute path is the host's too. */
    const char *dir = getenv("HOST1_DIR");
    char abs[4096];
    snprintf(abs, sizeof abs, "%s/data.txt", dir ? dir : ".");
    expect_text("fs-absolute", abs, DATA, 12);

    /* Item 6: a fresh copy each call. */
    wolf_host1_text a = read_text("data.txt");
    wolf_host1_text b = read_text("data.txt");
    if (a.ptr == NULL || b.ptr == NULL) {
        fail("fs-fresh", "a read failed (%lld, %lld)", (long long)a.word, (long long)b.word);
    } else if (a.ptr == b.ptr) {
        fail("fs-fresh", "two calls answered the same storage");
    } else if (memcmp(a.ptr, DATA, 12) != 0 || memcmp(b.ptr, DATA, 12) != 0) {
        fail("fs-fresh", "an answer's bytes are not the file's after the second call");
    } else {
        pass("fs-fresh");
    }

    /* Item 5: the word is the calling thread's. */
    (void)read_text("data.txt");
    int64_t seen[3] = {0, 0, 0};
    pthread_t t;
    if (pthread_create(&t, NULL, thread_reads, seen) != 0 || pthread_join(t, NULL) != 0) {
        fail("fs-thread", "no second thread");
    } else if (seen[0] != WOLF_HOST1_NOT_FOUND || seen[1] != ENOENT || seen[2] != 1) {
        fail("fs-thread", "the second thread read tag %lld, os_error %lld, text %lld", (long long)seen[0], (long long)seen[1], (long long)seen[2]);
    } else if (__wolf_rt_os_error() != 0) {
        fail("fs-thread", "the main thread's word moved to %lld", (long long)__wolf_rt_os_error());
    } else {
        pass("fs-thread");
    }

    /* Item 6: no region is charged, and no cap is passed inside the entry. */
    void *r = __wolf_rt_region_new();
    void *prev = __wolf_rt_region_ambient_enter(r);
    int64_t before = __wolf_rt_region_bytes(r);
    wolf_host1_text in_region = read_text("data.txt");
    int64_t after = __wolf_rt_region_bytes(r);
    __wolf_rt_region_ambient_leave(prev);
    if (in_region.ptr == NULL || in_region.word != 12) {
        fail("fs-no-charge", "the read in a region failed (%lld)", (long long)in_region.word);
    } else if (after != before) {
        fail("fs-no-charge", "the ambient region's ledger moved from %lld to %lld", (long long)before, (long long)after);
    } else {
        pass("fs-no-charge");
    }
    void *capped = __wolf_rt_region_new();
    __wolf_rt_region_set_cap(capped, 0);
    prev = __wolf_rt_region_ambient_enter(capped);
    wolf_host1_text under_cap = read_text("data.txt");
    __wolf_rt_region_ambient_leave(prev);
    if (under_cap.ptr == NULL || under_cap.word != 12) {
        fail("fs-capped", "the read under cap 0 failed (%lld)", (long long)under_cap.word);
    } else {
        pass("fs-capped");
    }
    return finish();
}

/* ---------------------------------------------------------------- env_args */

/* The answer against the expected arguments: item 3's layout, read
 * directly and through the list entries. */
static void expect_list(const char *name, wolf_list32 *h, int n, char **want) {
    if (h == NULL) {
        fail(name, "a NULL header");
        return;
    }
    if (h->len != n || __wolf_rt_list_len(h) != n) {
        fail(name, "len %lld, wanted %lld", (long long)h->len, (long long)n);
        return;
    }
    if (h->cap < h->len || (h->cap == 0 && h->data != NULL)) {
        fail(name, "cap %lld against len %lld", (long long)h->cap, (long long)h->len);
        return;
    }
    for (int i = 0; i < n; i++) {
        const wolf_str *e = (const wolf_str *)((const char *)h->data + 16 * (size_t)i);
        int64_t want_len = (int64_t)strlen(want[i]);
        wolf_str via = {NULL, -1};
        if (e->len != want_len || (want_len && memcmp(e->ptr, want[i], (size_t)want_len) != 0)) {
            fail(name, "element %d differs (length %lld)", i, (long long)e->len);
            return;
        }
        if (__wolf_rt_list32_read(h, i, 16, &via) != 1 || via.ptr != e->ptr || via.len != e->len) {
            fail(name, "__wolf_rt_list32_read disagrees at %d", i);
            return;
        }
    }
    wolf_str past = {NULL, -1};
    if (__wolf_rt_list32_read(h, n, 16, &past) != 0) {
        fail(name, "an element past len %d was read", n);
        return;
    }
    pass(name);
}

static int case_args(int argc, char **argv, char **envp) {
    __wolf_rt_main_start(argc, argv, envp);
    wolf_list32 *a = __wolf_rt_host1_env_args();
    expect_list("args-layout", a, argc - 1, argv + 1);
    wolf_list32 *b = __wolf_rt_host1_env_args();
    expect_list("args-second-call", b, argc - 1, argv + 1);
    int shared = a == b || a->data == b->data;
    for (int i = 0; !shared && i < argc - 1; i++) {
        const wolf_str *x = (const wolf_str *)((const char *)a->data + 16 * (size_t)i);
        const wolf_str *y = (const wolf_str *)((const char *)b->data + 16 * (size_t)i);
        shared = x->len > 0 && x->ptr == y->ptr;
    }
    if (shared) {
        fail("args-fresh", "two calls share storage");
    } else {
        pass("args-fresh");
    }
    expect_list("args-first-intact", a, argc - 1, argv + 1);
    return finish();
}

static char *SYNTHETIC[] = {"\xff", "x", "yz", NULL};

static int case_args_synthetic(char **envp) {
    __wolf_rt_main_start(3, SYNTHETIC, envp);
    expect_list("args-record", __wolf_rt_host1_env_args(), 2, SYNTHETIC + 1);
    return finish();
}

static int case_args_absent(const char *which, int argc, char **argv, char **envp) {
    if (strcmp(which, "argc0") == 0) {
        __wolf_rt_main_start(0, argv, envp);
    } else if (strcmp(which, "null") == 0) {
        __wolf_rt_main_start(argc, NULL, envp);
    } else {
        __wolf_rt_main_start(1, argv, envp);
    }
    char name[64];
    snprintf(name, sizeof name, "args-absent-%s", which);
    expect_list(name, __wolf_rt_host1_env_args(), 0, NULL);
    return finish();
}

static int case_args_trap(int argc, char **argv, char **envp) {
    __wolf_rt_main_start(argc, argv, envp);
    /* Buffered, never flushed here: item 7 says the C library's exit writes it. */
    printf("start\n");
    wolf_list32 *h = __wolf_rt_host1_env_args();
    printf("RETURNED len=%lld\n", h ? (long long)h->len : -1LL);
    return 0;
}

static int case_args_charged(int argc, char **argv, char **envp) {
    __wolf_rt_main_start(argc, argv, envp);
    void *r = __wolf_rt_region_new();
    void *prev = __wolf_rt_region_ambient_enter(r);
    int64_t before = __wolf_rt_region_bytes(r);
    wolf_list32 *h = __wolf_rt_host1_env_args();
    int64_t after = __wolf_rt_region_bytes(r);
    __wolf_rt_region_ambient_leave(prev);
    expect_list("args-in-region", h, argc - 1, argv + 1);
    if (after <= before) {
        fail("args-charged", "the ambient region's ledger stayed at %lld (%lld before)", (long long)after, (long long)before);
    } else {
        pass("args-charged");
    }
    return finish();
}

static int case_args_cap(int argc, char **argv, char **envp) {
    __wolf_rt_main_start(argc, argv, envp);
    void *r = __wolf_rt_region_new();
    __wolf_rt_region_set_cap(r, 0);
    (void)__wolf_rt_region_ambient_enter(r);
    printf("start\n");
    wolf_list32 *h = __wolf_rt_host1_env_args();
    printf("RETURNED len=%lld\n", h ? (long long)h->len : -1LL);
    return 0;
}

int main(int argc, char **argv, char **envp) {
    const char *c = getenv("HOST1_CASE");
    if (c == NULL) {
        fprintf(stderr, "host1: HOST1_CASE is unset\n");
        return 2;
    }
    if (strcmp(c, "fs") == 0) return case_fs(argc, argv, envp);
    if (strcmp(c, "args") == 0) return case_args(argc, argv, envp);
    if (strcmp(c, "args-synthetic") == 0) return case_args_synthetic(envp);
    if (strncmp(c, "args-absent-", 12) == 0) return case_args_absent(c + 12, argc, argv, envp);
    if (strcmp(c, "args-trap") == 0) return case_args_trap(argc, argv, envp);
    if (strcmp(c, "args-charged") == 0) return case_args_charged(argc, argv, envp);
    if (strcmp(c, "args-cap") == 0) return case_args_cap(argc, argv, envp);
    fprintf(stderr, "host1: unknown case %s\n", c);
    return 2;
}
