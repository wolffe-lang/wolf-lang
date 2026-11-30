# Prediction: the default Linux link loads GCC's shared unwinder again (wolf-lang#1242, option A)

Committed before the rows and before the change. Base: wolf-lang trunk `f1bfe5f2`.

## What changes

`wolf build`'s default link on linux-gnu (`link_staged` in `crates/wolf_driver/src/main.rs`) stops passing
`-static-libgcc` to `cc`. gcc then links `libgcc_s.so.1` again instead of copying `libgcc_eh.a`'s unwinder into
the program. On a host with GCC 12 or later built against glibc 2.35 or later (Ubuntu 24.04, the hosted runner
image), that copied unwinder calls `_dl_find_object@GLIBC_2.35`, so every program built there needs glibc 2.35
and does not start on a glibc 2.34 such as AlmaLinux 9.0's. Without the flag the reference stays inside the
host's own `libgcc_s.so.1`, and the program's newest glibc need returns to 2.34.

What is given up: the start-up saving 0.2.42 bought with the flag, nine system calls and about 180 kB of
resident memory for every program.

Not changed: a selected linker (`--linker`, `WOLF_LD`) goes through `link::selected`, whose line never carried
the flag. The driver has no musl link of its own; the musl runtime archive is linked by its users with LLVM's
`libunwind.a`, never `libgcc_eh`. The release archives are built on Ubuntu 22.04, whose GCC 11 unwinder does
not call `_dl_find_object`, and their own build is cargo's link of the `wolf` binary, not this line. No release
workflow changes.

## The rows

`crates/wolf_driver/tests/glibc_floor.rs`, linux-gnu only: `corpus/hello.lu` and `corpus/projects/wordtree.lu`
(a program with maps, lists and strings that starts no process, so the separate `pidfd_spawnp` import of
spawning programs does not enter), each built by `wolf build` with the default link on the native and the
release tier. For each binary the row reads, with `readelf`, the undefined dynamic symbols and the version
needs, and requires that no `_dl_find_object` is imported and that the newest `GLIBC_` version needed is at
most 2.34. It also prints whether this host's `libgcc_eh.a` references `_dl_find_object`, since only such a
host can show the row red.

Trunk's `spawn_glibc_floor` (wolf-lang#1243) allows a spawning program on the default line to need `GLIBC_2.35`,
for this issue's `_dl_find_object` alone. The rows' commit tightens it to 2.34 on every line, so that row holds
the same floor for a program that spawns.

## Predicted results

1. On ubuntu-24.04 (gcc 13, glibc 2.39), at the rows' commit, every one of the four builds imports
   `_dl_find_object` and needs `GLIBC_2.35`; both row functions fail by name, and so does
   `spawn_needs_no_newer_glibc`, on the default line alone.
2. On ubuntu-24.04 at the head, all four builds need at most `GLIBC_2.34`, import no `_dl_find_object`, and
   list `libgcc_s.so.1` among their `NEEDED` libraries; the rows pass, and `spawn_needs_no_newer_glibc`
   passes on every line.
3. The plant (the flag restored, one hunk) fails both row functions by name on ubuntu-24.04 (its record runs
   only `glibc_floor`, so the named set is exactly those two).
4. On a host whose `libgcc_eh.a` does not reference `_dl_find_object` (Ubuntu 22.04, GCC 11) the rows pass at
   both commits and say that this host cannot show them red. macOS and Windows do not compile them.
5. `bench-gates`' start-up rows on ubuntu-24.04 move by the cost given up: the hello's system calls over its
   C twin rise from 1 to about 10 (12 before 0.2.42's two start-up changes, less the 2 that the alternate
   stack change saved), and the minor faults over C from 5 to about 15 (the shared unwinder's 10, as the
   floor's own method text measured). The hello's own text pages stay at or below 66, since the unwinder's
   code leaves the binary. The two ceilings are raised to the measured values in this change; the
   alternate-stack row does not move.
6. The selected-linker rows of `linker_select` are unchanged; its default-line row loses the flag.
   `unwind_foreign_lanes` keeps its outcome (SIGABRT with libstdc++'s terminate message); its reading of
   the driver's line changes from "carries the flag" to "does not".
7. Re-measured after, in the issue's 24.04 image: the default link of hello imports no `_dl_find_object`,
   needs at most 2.34 and lists `libgcc_s.so.1`, on both tiers; the hello runs on AlmaLinux 9.0 and Fedora 35.
