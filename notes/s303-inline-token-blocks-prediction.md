# Prediction: inline small multi-block callees that take `mut` parameters

Committed before the rows and before the change. Base: wolf-lang trunk `a4c84064`.

## What changes

The mid-end's inliner refuses every callee with effect-token parameters (every `mut` parameter carries one) unless
its body is a single block, whatever its size. After this change, such a callee with more than one block may inline
when it is at most 32 WIR instructions (`inline_token_blocks_max`), under the usual budget. At each of its `ret`
blocks, the final version of each token chain is the last definition of that chain's type on the way up the
dominator tree, ending at the entry parameter. Those versions pass to the join block beside the return values, and
the call's token results become the join block's parameters. Import candidacy in the partition (`importable`)
follows the same rule, so a helper the inliner now accepts is no longer pulled into a hot cycle's group as one only
its own unit could inline.

## The rows

- `crates/wolf_wir` unit rows:
  1. a two-path callee with one `mut` parameter, written on both paths, inlines; the module verifies; each path's
     write reaches the caller;
  2. a callee over 32 WIR, and a recursive one, stay calls;
  3. a callee with two `mut` parameters and an early return inlines; both chains keep their order through the join.
- `crates/wolf_driver` rows:
  4. a fixture whose `mut` helper has an early return. After inlining, the helper is absent from `--codegen-report`.
     The program's output is the same on the checked, native and release tiers.
  5. a lending helper inlined into a caller whose binding is a local copies no more bytes than at trunk (the
     release IR's `memcpy` sizes).

## Inputs measured at the base

Release builds by trunk `a4c84064` with its bundled std (wolf-std `20e8daba`), `--codegen-report`:
- pelt `92dbb4e`: 673 functions, 211,970 WIR after the mid-end; 52 multi-block token callees of at most 32 WIR.
  Every site of those (522, of which 255 inside loops) inlined at the callee's size would add 11,432 WIR (+5.4%);
  that is an upper bound before simplification and before any callee left without callers is removed.
- den `bc69026`: 1,497 functions, 523,022 WIR; 34 such callees; 237 sites (97 inside loops), at most +4,567 WIR
  (+0.9%).
- Where the hot helpers sit today: in pelt, `sh.split_fields` and `sh.fast_shadow` (unit c00) call `sh.putb`
  (c02) and `sh.putc` (c07), and `sh.xw` (c03) calls `sh.lit`, `sh.putb` and `sh.qlit` (c02), so clang cannot
  inline those calls. In den, `worktree.render_status` (c01) calls `worktree.line` (c00) at loop depth 2; but
  `zlib.emit_dynamic` and `zlib.emit_code` share c06, and `pretty.render` and `pretty.line` share c05, so clang
  already inlines those.

## Predicted results

1. Rows 1, 3 and 4 fail at the rows' commit and pass at the head. Rows 2 and 5 pass at both. On macOS arm64 and
   Linux x86-64.
2. The plant (the cap at 0, so the single-block rule is back; one hunk) fails rows 1, 3 and 4 by name.
3. pelt, release: WIR after the mid-end grows 2% to 6%. `sh.ar_err`, `sh.ar_peek`, `sh.putb`, `sh.lit` and
   `sh.qlit` are absent from the summary. `sh.ws` (53 WIR) is still present.
4. den, release: WIR grows 0.3% to 1.5%.
5. On the Mac, each release build's wall time stays within +3% of trunk's; each binary within 2% of trunk's size;
   `__text` within +3%.
6. The stable partition's rows (`cluster_stability`, `whole_program`) pass unchanged.
7. No corpus case, row or smoke run changes its output on any tier.
8. Linux x86-64 instruction counts (user space, `perf stat -e instructions:u`), the release binaries of trunk and
   the head, the same std, each loop run long enough that start-up is under 1% of the count:
   - pelt, field splitting: `while read a b c d e f g h; do :; done` over a file of 64-byte lines of 8 fields.
     `read` splits each line through `split_fields`, which calls `putb` per byte across units today. Predicted
     3% to 10% fewer instructions per line.
   - pelt, the control: a loop of `:` and `i=$((i+1))` alone, which calls none of these helpers. Within ±1%.
   - den, `status` in a worktree with 2,000 modified files: `render_status` calls `line` per entry across units
     today. Predicted 0.5% to 3% fewer instructions (stat and hashing dominate).
   - den, the control: `log` over 2,000 commits, whose `pretty.line` already shares a unit with its caller. Within
     ±1%.

Falsifiers:
- pelt's WIR over +6% or den's over +1.5%;
- any of item 3's five helpers still present;
- any output change;
- the copy row moving;
- a control loop moving by more than 1%;
- pelt's field-splitting loop not getting cheaper.
