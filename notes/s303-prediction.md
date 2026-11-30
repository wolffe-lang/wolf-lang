# Prediction: the list entries of the native runtime, stated in the ABI chapter

Committed before the row and before any spec text. Base: wolf-lang trunk `95e4053f` (0.2.42).

## What changes

The ABI chapter states the 0.2.42 runtime's list entries only by the renaming rule of
`[abi.native.unstable]`. A program that emits its own calls into `libwolf_rt.a` (a compiler written in
wolf, for one) needs each entry's arguments in order, its answer, and the header words compiled code may
touch, from a document rather than from the runtime's source. Two clauses are added to §1:
`[abi.native.list]` (the 32-byte header) and `[abi.native.list.entries]` (twelve entries). No compiler,
runtime or corpus file changes.

## The row

`crates/wolf_driver/tests/list_abi_spec.rs`, four tests:

1. `the_chapter_lists_every_list_entry_the_compiler_emits`: the entry table against the codegen's runtime
   symbol table (name, arity, whether it answers), both ways; no retired name listed.
2. `the_chapter_names_each_argument_in_the_runtime_order`: the table's argument names, in order, against
   the runtime's `extern "C"` signatures in `crates/wolf_rt/src/list.rs` and `task/mod.rs`.
3. `the_chapter_states_the_runtime_header_layout`: the header table against `wolf_rt::list::DEBUG_LAYOUT`.
4. `the_runtime_archive_defines_exactly_the_chapter_entries` (unix): the list and `par` entries the runtime
   archive defines, read with `nm`, against the table, both ways, and none of the nine retired names
   defined. `WOLF_RT_ARCHIVE` points it at another archive, such as a shipped one.

## Predicted results

1. At the row's commit (the row, no spec text) all four tests fail: tests 1, 2 and 4 with
   `spec/04-abi.md has no clause `[abi.native.list.entries]``, test 3 with
   `spec/04-abi.md has no clause `[abi.native.list]``.
2. At the head all four pass on macOS arm64.
3. With `WOLF_RT_ARCHIVE` set to the released 0.2.42 `libwolf_rt.a` for macOS arm64, and to the released
   musl x86-64 one, test 4 passes against each.
4. The plant (reserve's `n` and `elem` swapped in the table, one hunk) fails test 2 alone, by name; tests
   1, 3 and 4 pass, since the arity is unchanged.
5. `cargo xtask spec-extract --check` passes at the head with 757 anchors (755 at the base); `cargo xtask
   conformance` reports 757 anchors, the two new ones as debt (no corpus file tags them).
6. `cargo test -p xtask` passes at the head: both anchors sit in the registered `abi` namespace.
7. Linux runs the same four tests in CI and they pass there; Windows skips test 4 (it has no `nm`), and the
   other three pass.

A falsifier for each: any test green at the row's commit; any test red at the head; a plant red in a test
other than test 2, or green in test 2.
