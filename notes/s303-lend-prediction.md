# Prediction: a struct lent from a `mut` parameter when the call is in a later block

Committed before the rows and before any change to the compiler. Base: wolf-lang trunk `95e4053f`
(0.2.42). Issue: wolf-lang#1235.

## What happens at the base

A struct passed by value is rebuilt from loads when its source is a `mut` binding. The release tier's
copy elision (`crates/wolf_backend/src/read_lend.rs`) then passes the parameter's own address instead of
a copy, but only when:

1. the loads, the rebuilt value and the call are in one block, and nothing between the first load and the
   call is outside a short list (constants, address arithmetic, loads, aggregate building and reading);
2. the stored (`mut`) layout and the by-value layout agree;
3. the source is the function's own `mut` parameter, the rebuilt value has one use, the callee is an
   internal wolf function, and the call takes no `mut` argument.

Measured at the base (macOS arm64, `--release --emit=llvm-ir`), on a struct of five `int` fields whose
layouts agree:

- `reader(x, p || q)` from `mut x`: the call is two blocks after the loads (the `||`), and `x` is copied;
- `reader(x, p)` from `mut x`: one block, and `x` is lent;
- a local `var` passed `mut` to an inlined helper and then by value: copied (its source is a stack slot,
  rule 3).

## The change

Rule 1 only. The loads and the rebuilt value stay in one block, but the call may be in a later block.
The copy is elided when no write and no call can run between the first load and the call on any path:

- in the loads' block after the first load, in every block on a path from there to the call's block, and
  in the call's block before the call;
- an instruction counts against it if it is a call of any kind or makes a memory token (every store,
  allocation and reference-count operation does). Arithmetic, comparisons, branches and loads do not;
- a call whose block lies on a cycle that does not pass through the loads' block is never lent, since a
  later turn of the loop would read the address after a write.

The same definition replaces the short list inside one block, so a comparison or an arithmetic argument
between the rebuilt value and the call no longer forces a copy. Rules 2 and 3 are unchanged. A local
source (rule 3) and one layout (rule 2) are not part of this change.

## Rows, and what each shows

Unit rows in `read_lend.rs` (WIR fixtures):

1. `lends_across_the_blocks_of_a_short_circuit_argument`: red at the base (0 lent), green after (1).
2. `lends_past_a_comparison_in_the_same_block`: red at the base (0), green after (1).
3. `keeps_a_snapshot_when_one_path_writes`: 0 at the base and after.
4. `keeps_a_snapshot_when_one_path_calls`: 0 at the base and after.
5. `keeps_a_snapshot_when_the_call_is_in_a_loop`: 0 at the base and after.
6. `does_not_lend_across_blocks_into_a_call_with_a_mut_argument`: 0 at the base and after.

End to end:

7. `corpus/memory/read_lend_frame.lu` gains `step_across`, whose by-value argument follows a `||`. The
   driver's frame gate (`read_lend_frames.rs`) measures its release frame: at the base it reserves the
   3,208-byte struct (red), after it reserves at most 256 bytes (green). The native tier's figure is
   printed, not gated.
8. `corpus/memory/read_lend_value_semantics.lu` gains a struct whose layouts agree, read by value after a
   `||` three ways: before a write, after a write, and in a loop that writes after each call. Its output
   stays `read-lend-values: ok` on both tiers. In the release IR the first call is lent after the change;
   the other two stay copies, because the compiler forwards the field just written instead of loading it,
   and a rebuilt value with a forwarded field is not an image of the memory (rule 1's other half, kept).
9. `corpus/memory/read_lend_value_and_mut_same_place.lu`: passing one binding by value and `mut` in one
   call is E1002 at the base and after, which is the language rule the elision rests on.

The plant: the cross-block path refused again (one hunk); rows 1 and 7 red by name.

## Counts

A census of the release IR (`ptr readonly` by-value arguments passed a stack slot of 512 bytes or more):

10. pelt trunk `92dbb4e` built by 0.2.42: 146 at the base. After: between 110 and 146. Most of pelt's
    copies are of a shell state whose layouts disagree (rule 2), which this change does not touch, and
    the copy before `run_fast` also follows writes to six of the state's fields in the same function,
    whose values are forwarded (row 8's second and third calls), which this change does not touch either.
11. The five-field fixture above: 2 at the base (the `||` call and the local), 1 after (the local).
12. The corpus gains one file (row 9); no other corpus program's verdict or output changes on either tier.

A falsifier for each: rows 1, 2 or 7 green at the base or red after; any of rows 3 to 6, 8 or 9 different
after; the pelt count outside its band; any corpus output different.
