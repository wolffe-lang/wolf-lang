# Prediction: a spawning program built on glibc 2.39 needs only what it calls

This prediction was committed on branch `pidfd-unversioned`, from wolf-lang trunk `5c45289c`, before any change or
row. Issue #1243, ruled option A: the runtime's `pidfd_spawnp` and `pidfd_getpid` references stay unversioned. The
record of the change will be `notes/pidfd-unversioned.md`.

## Why the version need appears

**Where the references come from.**
- The runtime spawns through the Rust standard library's `std::process::Command` (`crates/wolf_rt/src/os.rs`). On
  glibc, a spawn with no hook goes through std's `posix_spawn` path.
- At the pinned Rust 1.97.1, that path declares `pidfd_spawnp` with std's `weak!` macro
  (`library/std/src/sys/process/unix/unix.rs`). `PidFd::pid` declares `pidfd_getpid` the same way.
- On ELF Linux, `weak!` is an extern-weak static (`library/std/src/sys/pal/unix/weak/weak_linkage.rs`), not a run-time
  `dlsym`.

**Why only some build hosts bind them.**
- A link on a glibc 2.39 host finds both functions in `libc.so.6` and imports them at `GLIBC_2.39`. The import
  stays weak, but its version need is written with flags `none`.
- A link on an older host finds neither, and leaves both references null.

**Why nothing is lost by leaving them null.** std reads those two pointers only when its caller asked for a pidfd:
in `posix_spawn`, both reads sit behind `self.get_create_pidfd()`. That request is `CommandExt::create_pidfd`, an
unstable API. The runtime builds on stable and never makes it. So no wolf program has called either function, on
any host. The import is an artefact of where the program was linked.

## The change

On linux-gnu, every link the driver makes adds `-Wl,--defsym=pidfd_spawnp=0` and `-Wl,--defsym=pidfd_getpid=0`:
- the default line (`link_staged`);
- the selected-linker line (`link::selected`).

Both come from one helper. The program then defines both names itself, at address 0:
- the two weak references resolve to that;
- nothing is imported from `libc.so.6`;
- no `GLIBC_2.39` need is written.

**A 2.39 link now behaves as a pre-2.39 link already does:** both pointers are null, and if they were ever read,
std would take the same branch it takes on an older host.

**What it does not cover, stated:**
- **A program linked by hand against `libwolf_rt.a`,** not through `wolf build`, `run` or `test`, keeps the references
  and their version need on a 2.39 host.
- **A later std that calls either function on a stable path** would make a spawn on 2.39 behave differently, with the
  function pointer null. Row 3 below is the alarm for that day: it fails as soon as a wolf spawn asks the kernel for
  a pidfd.

**Lines that are untouched:**
- **macOS:** a Mach-O link; the helper is empty off linux-gnu.
- **Windows:** a COFF link through its own path.
- **musl:** the driver makes no musl link. The static-entry rows link musl themselves, by `ld.lld` and GNU `ld`,
  with their own lines.
- **wasm:** the driver has no wasm link line.
- **A freestanding target:** emits objects and links nothing.
- **Hosted links:** made for the host only, so the flag never reaches a link for another target.

## Rows, red first at trunk

1. **`spawn_needs_no_newer_glibc`** (`crates/wolf_driver/tests/spawn_glibc_floor.rs`, Linux gnu).
   - **The fixture:** spawns `/bin/sh -c 'exit 7'` through `os_spawn_fds` and prints `child exited 7`.
   - **It is built three ways:**
     - the default line, with the linker the driver picks (named in the report);
     - a selected `cc -fuse-ld=bfd`;
     - a selected `cc -fuse-ld=lld`, where `ld.lld` exists. Where it does not, the report says so.
   - **For each binary**, read with `readelf`:
     - no dynamic import of `pidfd_spawnp` or `pidfd_getpid`;
     - no `GLIBC_2.39` version need;
     - on the default line, nothing above 2.35, and 2.35 only for `_dl_find_object`, which is #1242's and named as
       such;
     - on the selected lines, nothing above 2.34.
   - **Each binary runs**, and must print `child exited 7`.
   - **Where it can go red:** at trunk, on a host whose glibc has `pidfd_spawnp` (2.39 or later, such as CI's
     ubuntu-24.04 jobs and the pool image), both imports and the 2.39 need are present in every binary.
   - **On an older host** the row cannot be red at trunk. It says so by name, with the host's glibc, and still holds
     the assertions.
2. **`spawn_starts_on_older_glibc`** (same file). The default and selected `cc` binaries from row 1, built on the
   2.39 image, run in stock images by digest, with no network and a read-only mount. Each must print
   `child exited 7`:
   - ubuntu:22.04 (2.35), debian:12 (2.36), fedora:39 (2.38) and almalinux:9.9 (2.34, carrying the backported
     `_dl_find_object`): the default binary;
   - almalinux:9.0 and fedora:35 (2.34): the selected `cc` binary. The default line's `-static-libgcc` needs 2.35
     there (#1242). These two cells move to the default line when #1242 lands.

   At trunk every cell fails with `version 'GLIBC_2.39' not found`. The engine and images are named by environment
   (`WOLF_GLIBC_FLOOR_ENGINE`, `WOLF_GLIBC_FLOOR_IMAGES`). Without them the row says SKIP loudly, by name, and with
   `WOLF_GLIBC_FLOOR_REQUIRE` set the skip is a failure.
3. **`spawn_asks_for_no_pidfd`** (same file, where `strace` is present; required under
   `WOLF_SYSCALL_REQUIRE_STRACE`).
   - **The trace:** `strace -f` of the default binary's spawn, for `clone`, `clone3`, `vfork`, `fork` and
     `pidfd_open`.
   - **It fails if** any call carries `CLONE_PIDFD` or any `pidfd_open` appears.
   - **The detector is checked first on a planted line** that carries `CLONE_PIDFD`, which it must refuse.
   - **Its state:** green at trunk and at the head, since wolf never asked for a pidfd. It is the sentinel for the
     day a std change makes it ask.

**The plant.** One hunk: the helper returns no arguments. Its red set must be exactly row 1 (every binary, on a 2.39
host) and row 2 (every cell). Row 3 stays green.

## Predictions, each with what falsifies it

| | Prediction | Falsified if |
|---|---|---|
| P1 | rows 1 and 2 red at trunk on the 2.39 image, green at the head | any cell green at trunk, or red at the head |
| P2 | the plant's red set is exactly rows 1 and 2 | another row red, or a cell of either green |
| P3 | row 3 green at trunk, at the head and under the plant | red anywhere |
| P4 | the head's per-spawn cost equals trunk's: 2,000 spawns of `/bin/true`, three rounds interleaved, wall and cpu per spawn on the 2.39 image | the head differs from trunk by more than three times trunk's round spread |
| P5 | `hello`'s start-up system calls are identical at trunk and the head, counted by `strace -c` | any call count differs |

**Ground for P4 and P5.** Per spawn, the head runs the same instructions as trunk: std reads neither pointer
without a pidfd request. At start, the loader resolves two fewer dynamic symbols, which costs no system call. `hello`
spawns nothing, and its link carries the two definitions and nothing else.

**What must not move:**
- every existing spawn, process and fork row;
- the static-entry rows;
- the selected-linker rows (`linker_select`);
- `wait_spawn_footprint` (symbol counts);
- the start-up footprint gates (`bench/startup.json`);
- the release workflow's 2.35 run gate.

None of them reads the two symbols. The flag adds two absolute symbols to the static symbol table of a program, and
nothing to its dynamic one.
