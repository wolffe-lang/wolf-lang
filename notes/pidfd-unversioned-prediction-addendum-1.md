# Addendum 1 to the pidfd-unversioned prediction (2026-11-30)

The prediction above is unchanged. This addendum records what the first take measured, the mechanism that replaces
the link-line definitions, and the rows and predictions for that mechanism. It was written before any of that
mechanism's code.

## What the first take measured

The change defined both names on every linux-gnu link line with `--defsym=…=0`. Built on glibc 2.39, it was wrong in
two ways.

- **Both linkers exported the definitions.** `pidfd_spawnp` and `pidfd_getpid` sat in `.dynsym` as `GLOBAL DEFAULT
  ABS`, so each would stand in for libc's for every library in the process. Row 1, widened before the change, failed
  on it as `exports`.
- **GNU ld gave std a non-null pointer.** In the binary linked by GNU ld 2.42, the GOT slot that std's `PidFd::pid`
  tests (`cmpq $0, …(%rip)`) carried an `R_X86_64_RELATIVE` relocation with addend 0. At run time it reads the
  program's load address, not null. lld left the slot at 0.

## What the linker witnesses showed

Small C programs hold the same relocation kinds std's object carries (`R_X86_64_GOTPCREL`, and a data pointer), and
each was linked as a PIE under GNU ld 2.42 and lld 18.

- **Under GNU ld, an absolute zero reached through the GOT never comes out null.**
  - Definitions by `--defsym`, a version script or a linker script get a `RELATIVE` GOT entry.
  - An assembler absolute symbol is refused once the linker relaxes the GOT load. With relaxation turned off it
    reads 0, but then a C object in the link that calls the function cannot link at all.
- **Hidden real functions are right under both linkers:**
  - the pointer is the function's address;
  - nothing in `.dynsym`, no `GLIBC_2.39` reference, no pointer set to the load address;
  - a C caller in the same link reaches them.
- **Code that nothing calls takes its references with it under `--gc-sections`** under both linkers. A program that
  never spawns already imports neither function.

## The mechanism now

**What the runtime defines.** On linux-gnu, the runtime itself defines `pidfd_spawnp` and `pidfd_getpid`, hidden, as
functions that answer as an absent call does:
- `pidfd_spawnp` returns `ENOSYS`;
- `pidfd_getpid` returns -1 with `errno` set to `ENOSYS`.

**How the definitions reach a spawning program.** The spawn code references an anchor in the same section, so any
program that spawns carries them. The driver's link lines go back to trunk's.

**What std 1.97.1 does with a non-null pointer.** It reads either pointer only under the unstable
`CommandExt::create_pidfd`, which the runtime never sets.

| where | what happens |
|---|---|
| **The probe**, `library/std/src/sys/process/unix/unix.rs` 494–527 | `pidfd_open` succeeds, so the probe records the fork path. It then tests `pidfd_spawnp.get().is_some() && let Ok(pid) = pidfd.pid()`. |
| **`PidFd::pid`**, `library/std/src/sys/pal/unix/linux/pidfd.rs` 26–49 | On a kernel before 6.13, the `PIDFD_GET_INFO` ioctl fails with `EINVAL` or `ENOTTY`, so it calls `pidfd_getpid`. That answers `ENOSYS`, the probe stays on the fork path, and std spawns by fork and exec. |
| **On 6.13 or later** | The ioctl answers, so the probe records `SPAWN`. The call at `unix.rs` 771–787 gets `ENOSYS`, records the fork path, and returns `Ok(None)`: the same fork-and-exec spawn. |

The probe result is kept for the process. So the cost is at most one extra call per process, after which std behaves
exactly as it does with a null pointer.

**What changes for a C library.** A C library linked statically into a program that calls either function gets the
`ENOSYS` answer. At trunk it got glibc's function. Shared libraries are unaffected, because the definitions are
hidden.

## Rows

All rows are in `crates/wolf_driver/tests/spawn_glibc_floor.rs` and run on Linux gnu.

1. **`spawn_needs_no_newer_glibc`**, as widened. The binary holds no `.dynsym` entry for either name (import or
   export), sets no pointer to its load address, needs no `GLIBC_2.39` and nothing above the row's floor, and runs.
2. **`spawn_starts_on_older_glibc`**, unchanged.
3. **`spawn_asks_for_no_pidfd`**, now the behavioural row on the shipped binary. It traces under `strace -f` for
   `clone`, `clone3`, `vfork`, `fork`, `pidfd_open`, `ioctl` and `openat`, and fails on:
   - `CLONE_PIDFD`;
   - any `pidfd_open`;
   - a `PIDFD_GET_INFO` ioctl;
   - an open of a `/fdinfo/` path, which is how glibc's `pidfd_getpid` reads a pid.

   The child must still exit 7.

   The as-trunk binary it also traced is gone. With the definitions in the runtime, no link-line argument is left to
   remove, so it cannot be built.
4. **`spawn_defines_the_two_names_hidden`.** In each spawning binary, both names are defined functions with hidden
   visibility in the static symbol table, in a real section.
5. **`no_spawn_carries_neither`.** A program that never spawns holds neither name and not the anchor, in either symbol
   table. This is predicted from the `--gc-sections` witness and measured by the row.
6. **`std_pidfd_references_are_known`.** This is the sentinel that replaces the as-trunk trace. It reads the pinned
   toolchain's std rlib for the host target and lists each function that holds a relocation against either name.
   - The list must be exactly `std::sys::process::unix::unix::common::Command::spawn` (against `pidfd_spawnp`) and
     `std::sys::pal::unix::linux::pidfd::PidFd::pid` (against `pidfd_getpid`). I measured it on x86-64 at 1.97.1.
   - A toolchain bump that moves or adds a reference fails it, which is the day to re-read std.
   - On a target with no recorded list, it says so by name.

**Plants:**
- **`pidfd-unversioned-plant`:** the runtime's definitions lose their hidden visibility.
- **`pidfd-unversioned-plant-sentinel`:** the sentinel's recorded list names a function std does not have.

## Predictions added

| | Prediction | Falsified if |
|---|---|---|
| P6 | at the head, rows 1, 3, 4, 5 and 6 are green on the 2.39 image, on every link line that runs | any red |
| P7 | at trunk (the rows on trunk's runtime and driver): row 1 red on every line (imports, 2.39); row 4 red (both names undefined); rows 3, 5 and 6 green | any other result |
| P8 | at the link-line definitions (`7d82a258`): row 1 red on every line (exports), with load-address pointers on the GNU ld line and none on lld | no load-address pointer under GNU ld, or one under lld |
| P9 | under `pidfd-unversioned-plant`: rows 1 and 4 red (exported, not hidden); rows 3, 5 and 6 green | any other row red, or row 1 or 4 green |
| P10 | under `pidfd-unversioned-plant-sentinel`: only row 6 red | any other row red, or row 6 green |
| P2′ | row 2 at the plant: every cell starts. An exported definition imports nothing, so it is the export, not the start, that is wrong. This replaces P2 for this plant. | a cell refused |

P1, P3, P4 and P5 stand as written, with the runtime's definitions in place of the link-line flags.
- **Per spawn,** std never calls either function, so the cost is trunk's.
- **`hello` spawns nothing,** so it carries neither definition, and its start-up is trunk's.

**What must not move** is as listed above. The runtime's definitions add two hidden functions and one anchor to a
spawning program's static symbol table, and nothing to its dynamic one.
