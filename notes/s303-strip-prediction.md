# Prediction: `wolf build --strip=debug|all`

Committed before the rows and before the change. Base: wolf-lang trunk `4d7602bf` (0.2.43).

## What changes

`wolf build` and `wolf run` take `--strip=debug` and `--strip=all`, on both tiers. The default build does not
change. Compressed debug sections, the other half of the plan for smaller Linux binaries, are not in this change:
wolf's own debugger refuses compressed sections today, so they wait until it reads them.

- **Linux and other ELF hosts, the default link line:** `--strip=debug` passes `-Wl,--strip-debug`, so no
  `.debug_*` section reaches the executable (the runtime's DWARF is most of a static binary); the symbol table
  stays. `--strip=all` passes `-Wl,--strip-all`: no `.debug_*` and no `.symtab`.
- **macOS:** the executable carries no DWARF (a debug map points at the objects, and `dsymutil` writes `.dSYM`).
  `--strip=debug` passes `-Wl,-S`, so the link writes no debug map, and skips `dsymutil`: no `.dSYM`. `--strip=all`
  does the same and then runs `strip` on the executable, which removes every symbol the loader does not need.
- **A selected linker** (`--linker`, `WOLF_LD`) receives `-Wl,--strip-debug` or `-Wl,--strip-all` on its cc-shaped
  line. A selection named `ligature` refuses `--strip` by name, before any work, as it refuses `--cold-function`.
- **Refused by name:** a freestanding target (its own linker scripts) and the hosted Windows link.
- **A cached script's key** includes the level, so a warm script cannot hand back an unstripped executable.
- **What `--strip=debug` loses:** source lines and stepping in gdb and lldb, source lines in perf and addr2line,
  variable locations, and wolf's debugger on that binary. It keeps wolf's own trap reports (`at file:line:col`),
  which come from sites compiled into the program, not from DWARF.
- **What `--strip=all` loses as well:** function names in profiles, backtraces and `nm`.

## The rows

`crates/wolf_driver/tests/strip_lanes.rs`:
1. `strip_debug_drops_the_dwarf_and_keeps_the_symbols`: an ELF hello built with `--strip=debug` on each tier has
   no `.debug_*` section and still has a `.symtab` naming its `main`; it runs and prints as the default build does.
2. `strip_all_drops_the_symbol_table_too`: the same with `--strip=all`: no `.debug_*`, no `.symtab`.
3. `a_stripped_program_still_reports_its_trap_site`: a program that traps, built at each level on each tier, still
   prints its `at file:line:col`.
4. `macos_strip_debug_writes_no_dsym` and `macos_strip_all_leaves_no_function_names`: no `.dSYM` and no debug map
   (`nm -a` shows no `OSO` entry); after `--strip=all`, `nm` names no `_W…$` function.
5. `the_default_build_keeps_its_debug_info`: without the flag, the ELF hello has `.debug_info` and `.debug_line`,
   and the Mach-O hello has its `.dSYM`. A guard: it passes before and after.
6. `a_selected_linker_receives_the_strip_flag` and `a_selected_ligature_refuses_strip_by_name`: a recording
   linker sees `-Wl,--strip-debug` or `-Wl,--strip-all`; a selection named `ligature` exits 2 naming `--strip`.
7. `strip_takes_a_level`: a bare `--strip` or an unknown level exits 2 naming `debug` and `all`.
8. `a_warm_script_does_not_ignore_strip`: a script run warm, then with `--strip=debug`, builds again.

## Predicted results

1. At the rows' commit, rows 1, 2, 3, 4, 6, 7 and 8 fail (the flag is unknown); row 5 passes. At the head every row
   passes on Linux x86-64, Linux aarch64 and macOS arm64. Each host runs its own rows; the others say why they stop.
2. The plant (`--strip` parsed and refused correctly, but no flag passed to the link; one hunk) fails rows 1, 2, 4
   and 6's recording row by name.
3. An ELF hello on the debug tier (glibc x86-64): `--strip=debug` makes the file at least 70% smaller; `--strip=all`
   takes off between 2% and 10% more of the default size. The `.text` section does not change by a byte.
4. howl's static musl binary (`3a21a7e`, 17.4 MB by the brief): `--strip=debug` brings it to at most 2.5 MB;
   `--strip=all` to at most 2.2 MB. Two builds at each level give equal digests.
5. On macOS the hello's executable shrinks by less than 5% with `--strip=debug` (only the debug map goes; the DWARF
   was never in it), and by 10% to 40% with `--strip=all`.
6. No row, corpus case or smoke run changes its output.

Falsifiers: an ELF hello less than 70% smaller with `--strip=debug`; howl above 2.5 MB; a changed `.text`; any trap
report without its site; any output change.
