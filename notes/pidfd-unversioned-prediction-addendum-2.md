# Addendum 2 to the pidfd-unversioned prediction (2026-11-30)

The prediction and addendum 1 are unchanged. This addendum records what the second take measured against
addendum 1, corrects one predicted red set, and gives the rows and predictions for the two changes that follow. It
was written before either change.

## What the second take measured

All on glibc 2.39, with GNU ld 2.42 and lld 18.

- **P6, falsified.** At the head, rows 1, 3, 4 and 6 were green, but row 5 (`no_spawn_carries_neither`) was red on
  the GNU ld line. A program that never spawns held `pidfd_spawnp`, `pidfd_getpid` and the anchor as hidden
  functions. Under lld it held none of them.
  - Linker witnesses show the cause. Under GNU ld, a hidden definition of a name that a linked shared library also
    defines (`libc.so.6` defines both) is a root for `--gc-sections`, and the sections it refers to are kept with it.
    The same block under names no library defines is collected. lld collects both.
  - Nothing in such a program refers to the definitions, because std's code that would is collected under both
    linkers. They are not exported.
- **P9, falsified.** The plant's red set was rows 1, 4 and 5, not rows 1 and 4. Without `.hidden`, both linkers
  export the definitions, and an exported definition is a root under both linkers, so a program that never spawns
  keeps them too.
- **P10, falsified, by the same cause as P6.**
- **The rest held:** P7, P8, P1, P2′, P3, P4 and P5.

## The two changes

1. **`pidfd_getpid`'s `errno` write moves into the assembly block.** Before, the block jumped to a Rust function. In
   a GNU ld link that keeps the block, that function came with it. In the debug runtime, its raw-pointer write also
   carries Rust's dereference checks, which call into core. Now the block refers to nothing in the program, and to
   only one thing outside it: libc's `__errno_location`, which every program that uses std's I/O already imports.
   What a GNU ld program keeps is then the block itself and nothing more.
2. **Row 5 claims what is true on both linkers.** It is renamed `no_spawn_reaches_neither`. A program that never
   spawns:
   - has no `.dynsym` entry naming `pidfd_` and no `GLIBC_2.39` need;
   - holds none of std's code that refers to the two names (`Command::spawn`, `PidFd::pid`, read from its symbol
     table);
   - and where the definitions or the anchor remain, as they do under GNU ld, they are hidden functions whose sizes
     add up to at most 64 bytes. The row reports the sum, so growth fails it.

   Under lld none remain, and the row reports that too.

## Predictions, corrected and added

| | Prediction | Falsified if |
|---|---|---|
| P6′ | at the head, every row green on every line that runs | any red |
| P9′ | at `pidfd-unversioned-plant` (rebuilt on the new head): rows 1, 4 and 5 red. Row 5 is red because an exported definition is a root under both linkers, and the row refuses a definition that is not hidden. Rows 3 and 6 are green. | another row red, or row 1, 4 or 5 green |
| P10′ | at `pidfd-unversioned-plant-sentinel` (rebuilt): only row 6 red | another row red |
| P11 | row 5 at the head, on x86-64. Under GNU ld the three names remain, hidden, at 26 bytes (`pidfd_spawnp` 6, `pidfd_getpid` 19, the anchor 1). Under lld none remain. | more than 64 bytes, a name not hidden, std's referring code present, or anything under lld |
| P12 | between trunk and the head, a GNU ld program that never spawns grows in `.text` by the block alone (at most 64 bytes, with alignment) and gains no `.dynsym` entry | more growth, or a new dynamic symbol |

P1 to P5, P7 and P8 stand as written.
