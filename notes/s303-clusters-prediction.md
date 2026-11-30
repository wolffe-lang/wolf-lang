# Prediction: codegen clusters that an unrelated edit does not reshuffle

Committed before the rows and before any change to the compiler. Base: wolf-lang trunk `95e4053f`
(0.2.42). Issue: wolf-lang#1238.

## What happens at the base

The release tier compiles a program as up to eight codegen units, and clang inlines only within a unit.
`crates/wolf_wir/src/midend/cluster.rs` fuses call-graph groups by affinity while a group stays within
512 WIR instructions, then places the groups, largest first, each into the lightest unit. That last step
is global: one group's change of size reorders every placement after it. Measured with
`--codegen-report` on macOS arm64:

- pelt trunk built by 0.2.36 keeps its arithmetic evaluator (a recursive cycle of 682 WIR and its small
  `mut` helpers) in one unit; one never-true test added first in `run_simple` or in `xw` splits it into
  two. Built by 0.2.42, pelt trunk is already split.
- Across six one-edit builds of pelt, 0 of 8 units kept their members, and 4.0% to 19.7% of call edges
  changed whether caller and callee share a unit.
- `crates/wolf_driver/tests/fixtures/cluster_stability/`: `base.lu` keeps its cycle in one unit at the
  base, and `added.lu`, the same plus one called function, splits it; 7 of its 33 call edges move.

## The change

1. **A cycle stays whole.** A call-graph cycle of at most 2,048 WIR (`cluster_cycle_max`) is fused into
   one group before affinity, past the 512 target, as `func.addr` referees already are. The small callees
   it reaches that only one unit's inliner can take (at most 96 WIR, refused for import: a `mut`
   parameter and more than one block) follow it, transitively. A larger cycle is cut as before.
2. **Each group has its own order of units.** Groups are still placed largest first, but each takes the
   first unit in an order derived from its own name (a SHA-256 of the group's least function name and
   the unit's index) whose load stays within 10% of the ideal (`cluster_slack_pct`), and the lightest
   unit only when none does. A change moves only the groups that compete for a unit with it.

Both knobs sit in the one threshold table. The partition stays a pure function of the summary.

## Rows

1. `crates/wolf_wir/tests/whole_program.rs`, a synthetic summary (a cycle of 520 WIR, two 30- and
   40-WIR `mut` helpers, thirty fillers, and one added 300-WIR function):
   `a_hot_cycle_and_its_helpers_share_a_cluster_when_a_function_is_added` and
   `an_added_function_moves_no_call_out_of_the_cycle_between_clusters`, red at the base, green after.
2. `crates/wolf_driver/tests/cluster_stability.rs`, the two fixture programs, read from
   `--codegen-report`: `an_added_function_keeps_the_hot_cycle_in_one_unit`,
   `an_added_function_moves_no_call_out_of_the_hot_cycle` and
   `an_added_function_moves_few_call_edges_between_units` (at most a tenth), red at the base, green after.
3. The plant: placement back to the lightest unit, one hunk; the fixture rows red by name.

## Numbered prediction

1. Rows 1 and 2 red at the base, green after; the plant red in the fixture rows.
2. The fixture programs after: the cycle in one unit in both; 2 of 33 call edges move (both from `main`).
3. pelt, one-edit builds (a never-true test first in `run_simple`, `xw`, `run_node`, `ring_push`), with
   the compiler after: at most 2% of call edges move in each (the base, measured beside it, moves 4% to
   20%), and the evaluator's cycle and helpers share one unit in all five builds.
4. den and yew, two one-edit builds each: at most 2% of call edges move.
5. In every build, the largest unit is at most 1.10 × the mean unit plus the largest group.
6. The release build's wall time moves by at most 0.5 s on pelt and den, and every corpus program's
   verdict and output is unchanged on both tiers.
7. Existing partition rows (`clustering_is_deterministic`, the cross-cluster import rows, the
   co-residency rows) stay green.

A falsifier for each: a row green at the base or red after; more than 2% of edges moved in any one-edit
build after the change; a unit over the balance bound; a corpus difference.

## Amendment, before any measurement (2026-11-30)

Item 5 compares the wrong sizes. `--codegen-report` states each unit's size after the cross-unit inlining
round, not the size the partition placed, and at the base those already differ: pelt trunk's largest unit
is 1.47 × the mean as reported. So item 5 is restated: in every build, the largest unit as reported is at
most 1.10 × the base build's largest unit as reported, and the partition's own placed loads (the
unit rows' synthetic summaries) stay within 1.10 × the ideal plus the largest group.
