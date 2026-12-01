# Addendum 1 to the prediction for inlining small multi-block callees with `mut` parameters (2026-12-01)

The prediction above is unchanged. This addendum records what the first development build found, the rule and
the splice that replace the first change, the rows that changed, and the predictions for the record. It was written
after the replacement splice and before the record.

## What the first build found

The first change took each token chain's final version at a `ret` from the dominator tree: the last definition of
the chain's type in the `ret` block or in a block that dominates it. pelt and den both stopped on the verifier:

- pelt: ``token-linearity in @sh.show_one: effect token %1 consumed twice on one path: by b56: `%848, %849 = call
  @sh.may(%0, %1, %839, %824)` and by b59: `%860 = call @sh.emit(%0, %1, %859)` ``;
- den: ``token-linearity in @zlib.stored: effect token %10 consumed twice on one path: by b4: `%20, %21 = call
  @zlib.octet(%0, %10, %14)` and by b8: `jmp b9(%25, %10)` ``.

WIR gives a block a parameter for a token chain only when something after the join consumes the chain. A helper
whose `if` arm consumes the chain and then returns reaches its `ret` with two versions and no parameter, so the
dominator tree names the version from before the arm. No row had that shape; the downstream builds did.

## The rule and the splice now

- **The rule.** A callee with effect-token parameters and more than one block inlines when it is at most 32 WIR
  instructions *and its body has no loop*. Single-block token callees and token-free callees are unchanged.
- **The splice.** Before copying, it computes each chain's version at the entry and the end of every block, in one
  pass in reverse postorder (exact because the body is acyclic):
  - a block's version is its own parameter of the chain's type;
  - otherwise the one version all its predecessors end with;
  - otherwise a join, for which the block's copy gets a new parameter and every edge into it passes its source's
    version.
- **The call's token results.** They are the versions at each `ret`; a multi-return callee passes them to the join
  continuation.
- **Recursion.** It keeps the inliner's own rule: a recursive callee may inline one level into an outside caller and
  never into itself. The first rows said a recursive callee stays a call; that was not this change's rule to make.
- **The partition.** Its import candidacy is unchanged from trunk. The first change had opened it to the same
  callees, but the summary carries no loop flag, so the partition cannot tell which multi-block token callees the
  inliner still refuses. Same-module sites inline in the module phase, before the partition, either way.

## What the loop rule costs

Counted with an instrumented compiler (a local, never-pushed build that prints each site the loop rule alone
refuses, by caller, call and callee; every such callee is at most 32 WIR, so the budget would admit it):

| | sites refused for a loop alone | callees | largest |
| --- | --- | --- | --- |
| pelt `92dbb4e` | 47 | 7 | `sh.skip_nl` (13 WIR, 22 sites), `sh.encode_into` (19 WIR, 11 sites) |
| den `bc69026` | 14 | 3 | `zlib.code` (19 WIR, 11 sites) |

Against the 522 (pelt) and 237 (den) sites the cap admits by the summary bound, that is 9% and 6%.

## The rows now

- `crates/wolf_wir/tests/token_inline.rs`:
  - the two-path rows (single and multi return) and the two-chain row, as before;
  - `a_chain_consumed_on_one_arm_joins_before_the_caller_reads_it`, the shape the downstream builds found;
  - `a_small_token_callee_with_a_loop_stays_out_of_line`;
  - `a_token_cfg_over_the_cap_stays_out_of_line_and_recursion_keeps_its_rule`.
- `crates/wolf_driver/tests/token_inline_lanes.rs`:
  - the early-return driver row, as before;
  - `a_lending_holder_copies_no_more_than_its_twin`. At the WIR level a by-value struct argument is copied field
    by field (the backend turns it into a lend), so the 3,208-byte holder is about 1,200 WIR and never inlines
    under the cap; a helper small enough to inline lends at most about a dozen words. The row compares the
    wrapper's frame with a twin whose holder cannot inline, so a later cap that admits the holder is caught if it
    copies.
- `crates/wolf_driver/tests/cluster_stability.rs` (merged with wolf-lang#1238's partition):
  - `an_added_function_keeps_the_hot_cycle_in_one_unit` required every one of the cycle's functions and its two
    helpers (`peek`, `skip`) to be in a cluster, all in one.
  - `peek` is now inlined into every caller and is no longer a function. The row now lets the two helpers be absent
    from every cluster; the cycle's own functions must still each be in one, and every function present must be in
    the one unit.
- A gate step, `downstream`: the head's release compiler with `--release --emit=llvm-ir --codegen-report` (the
  whole mid-end and its verifier, no clang) over pelt `92dbb4e`, den `bc69026`, howl `3a21a7e`, yew `4120f3d` and
  fenrir `7a95679`, printing each program's verified function count and the total. fenrir stops at trunk on a
  known, filed mid-end failure (`dropped-fact` in `@types.compact`); the step passes it only if the head stops on
  the same text.

## Predictions for the record

1. The final rows, on trunk, fail by name exactly:
   - `single_return_token_cfg_inlines_with_its_finals`;
   - `multi_return_token_cfg_inlines_with_its_finals`;
   - `two_chains_and_an_early_return_keep_their_order`;
   - `a_chain_consumed_on_one_arm_joins_before_the_caller_reads_it`;
   - `an_early_return_mut_helper_inlines_and_every_tier_agrees`.

   The guards pass.
2. At the head, every row passes, and the downstream step verifies 4 programs and 11,301 functions (pelt 1,442, den
   2,625, howl 113, yew 7,121), with fenrir stopping on its known failure.
3. Three plants, each one commit on the head:
   - the cap at 0 fails item 1's five rows exactly;
   - no cycle kept whole (`cluster_cycle_max` 0) fails `an_added_function_keeps_the_hot_cycle_in_one_unit` and
     `a_hot_cycle_and_its_helpers_share_a_cluster_when_a_function_is_added` exactly;
   - the first splice restored fails `a_chain_consumed_on_one_arm_joins_before_the_caller_reads_it`,
     `a_small_token_callee_with_a_loop_stays_out_of_line`, `downstream_pelt` and `downstream_den` exactly.
4. Item 8 of the prediction names a pelt control loop "which calls none of these helpers". It calls `sh.ar_peek`
   through arithmetic expansion. Every caller of `sh.ar_peek` already shares its unit, so clang already inlines it,
   and the loop still isolates the cross-unit sites; the ±1% stands.
