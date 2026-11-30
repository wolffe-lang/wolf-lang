# A struct lent from a `mut` parameter when the call is in a later block

The prediction is `notes/s303-lend-prediction.md`, committed before the rows and the change.
Issue: wolf-lang#1235 (in part).

## Why

A struct passed by value from a `mut` binding is rebuilt from loads of its fields. The release tier
already avoids copying it when it can show that the bytes at the binding's address are the rebuilt
value for the whole call: it then passes the address. Before this change that proof needed the loads,
the rebuilt value and the call in one block, with nothing but constants, address arithmetic, loads and
aggregate operations between them. An argument with `||` or `&&` after the struct puts the call in a
later block, and a comparison between the struct and the call was enough to stop it. pelt measured the
cost: about 255 moves a copy of its shell state, on paths such as a simple command's.

## What changed

`crates/wolf_backend/src/read_lend.rs`:

- A barrier is now an instruction that is a call of any kind, frees a region, or makes a memory token.
  Every write in WIR mints its region's next token, so an instruction that makes none writes nothing.
  Arithmetic, comparisons, branches and loads are not barriers.
- The loads and the rebuilt value must still be in one block. The call may be in a later block when no
  barrier follows the first load in the loads' block, none is in any block on a path from there to the
  call's block that does not run the loads again, and none precedes the call in its own block.
- A call in a block on a cycle that avoids the loads' block is never lent: a later turn of the loop
  would read the address after a write.

Unchanged: the stored and by-value layouts must agree, the source must be the function's own `mut`
parameter, the rebuilt value must have one use, the callee must be an internal wolf function, and the
call must take no `mut` argument. The last rests on the language: one binding cannot be passed by value
and `mut` in one call (E1002), so no call can write the binding while the callee reads it.

## Rows

- Unit (WIR fixtures, `read_lend.rs`): `lends_across_the_blocks_of_a_short_circuit_argument` and
  `lends_past_a_comparison_in_the_same_block` (red before the change); `keeps_a_snapshot_when_one_path_writes`,
  `keeps_a_snapshot_when_one_path_calls`, `keeps_a_snapshot_when_the_join_writes_before_the_call`,
  `keeps_a_snapshot_when_the_call_is_in_a_loop` and
  `does_not_lend_across_blocks_into_a_call_with_a_mut_argument` (guards, the same before and after).
- End to end: `corpus/memory/read_lend_frame.lu` gains `step_across`, and the driver's frame gate
  (`read_lend_frames.rs`) holds its release frame to 256 bytes (it reserved the 3,208-byte struct
  before). `corpus/memory/read_lend_value_semantics.lu` gains a struct whose layouts agree, read after a
  `||` before a write, after it, and in a loop that writes after each call; its output is unchanged on
  both tiers. `corpus/memory/read_lend_value_and_mut_same_place.lu` holds the E1002 rule.
- A plant refuses the cross-block path again in one hunk; the short-circuit unit row and the frame gate
  fail by name.

## What still copies

- **A layout disagreement.** A struct's stored layout packs its fields; a by-value argument aligns them.
  When a narrow field (a `bool`) sits ahead of wider ones the two differ, and the bytes at the address
  are not the argument. Making one layout is a native ABI change and is not part of this.
- **A forwarded field.** When the function wrote a field before the call, the compiler passes the
  written value on instead of loading it again, and the rebuilt value is no longer an image of memory.
- **A local source.** A `var` passed `mut` to an inlined helper and then by value has a stack slot, not a
  parameter, as its source.

Each of these is measured in the pull request's evidence: a census of the release IR's by-value
arguments passed as copies of 512 bytes or more, before and after, on pelt.
