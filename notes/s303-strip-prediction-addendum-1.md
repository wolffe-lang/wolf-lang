# Prediction addendum 1: `wolf build --strip=debug|all`

The predicted sizes in `notes/s303-strip-prediction.md` stand unchanged. This addendum changes one row's witness, adds two
rows for refusals the note named but did not row, says which commit the red record runs, and states each host's red
sets and one narrowing the note left out. Each section says when it was written.

## Row 4's macOS `--strip=all` witness

Changed after the first two macOS takes stopped at their development gate on this row, before any record was read.

The note said that after `--strip=all`, `nm` names no `_W…$` function. Two things were wrong with that witness:

- Mach-O adds a leading underscore to every symbol, so `nm` shows a wolf function as `__W…$`. The first form of the
  row matched nothing, so the default build's guard failed.
- A release-tier hello names no wolf function even in the default build: its functions inline into the entry. "No
  wolf name after stripping" therefore proves nothing on that tier.

The row now counts defined symbols (`nm -U`). The default build defines more than 100 (the runtime's alone). The
stripped build keeps at most `__mh_execute_header` and `_main`, and no wolf name. It still runs and prints exactly as
the default build does, on both tiers. A hand check of the premise: Apple's `strip` on a copy of a wolf-built program
with 4,600 defined symbols left only `__mh_execute_header`, and the program still ran.

## Two refusal rows

Added after the first macOS red record (on the row file without them) was read; that record is superseded by the
one on the final row file. The note says a freestanding target and the hosted Windows link refuse `--strip` by name,
but no row held either:

- `a_freestanding_build_refuses_strip_by_name`, on every host: `--target x86_64-unknown-none --emit=obj` with each
  level exits 2 naming `--strip requires a hosted link`, and writes no object. The refusal comes once the target is
  known, after the front and mid-end and before codegen, as `--cold-function`'s does.
- `the_windows_link_refuses_strip_by_name`, on Windows hosts only (the others print why they stop): each level exits
  2 naming the hosted Windows link, and builds no program. Its red side is not recorded; Windows CI runs it at the
  head.

## The red record's commit

The row file changed after its first commit, so the red record does not run that commit. It runs the final row file
on trunk: one commit on `4d7602bf` that adds `crates/wolf_driver/tests/strip_lanes.rs` exactly as it stands at the
head.

## Red sets per host

Written with the two refusal rows. The note gave the union. Each host runs its own rows; the others print why they
stop and pass.

- **macOS arm64, red side:** `a_stripped_program_still_reports_its_trap_site`, `macos_strip_debug_writes_no_dsym`,
  `macos_strip_all_leaves_no_function_names`, `strip_takes_a_level`, `a_warm_script_does_not_ignore_strip` and
  `a_freestanding_build_refuses_strip_by_name`. Six rows. The ELF rows, both selected-linker rows and the Windows row
  stop, each saying why.
- **Linux x86-64, red side:** `strip_debug_drops_the_dwarf_and_keeps_the_symbols`,
  `strip_all_drops_the_symbol_table_too`, `a_stripped_program_still_reports_its_trap_site`, `strip_takes_a_level`,
  `a_selected_linker_receives_the_strip_flag`, `a_selected_ligature_refuses_strip_by_name`,
  `a_warm_script_does_not_ignore_strip` and `a_freestanding_build_refuses_strip_by_name`. Eight rows. The two Mach-O
  rows and the Windows row stop.
- **The plant** (the flag parsed and refused as at the head, but nothing passed to the link; one hunk) fails, on
  macOS arm64, `macos_strip_debug_writes_no_dsym` and `macos_strip_all_leaves_no_function_names`. On Linux x86-64 it
  fails `strip_debug_drops_the_dwarf_and_keeps_the_symbols`, `strip_all_drops_the_symbol_table_too` and
  `a_selected_linker_receives_the_strip_flag`. This is the note's "rows 1, 2, 4 and 6's recording row", split by host.
- Row 5 passes on both sides on every host. Both refusal rows pass with the plant: the refusals come before the link.

## A narrowing the note left out

Written before any record was read.

After every hosted link, the driver checks that the linker honoured the stable code layout, by reading the
functions' symbols in the executable. After an ELF link with `--strip=all` there are none to read, so the driver
skips that check for ELF `--strip=all`; the layout's arguments are still passed to the linker, and `--verbose` says
the check was skipped. Every other level and format still runs it; on macOS, `strip` runs after the check.
