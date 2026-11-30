# Codegen clusters that an unrelated edit does not reshuffle

The prediction is `notes/s303-clusters-prediction.md`, committed before the rows and the change.
Issue: wolf-lang#1238.

## Why

clang inlines only within a codegen unit, and the release tier's units came from a placement that one
edit anywhere could reorder. pelt saw it: one comparison added to a caller far from its arithmetic
evaluator moved half of the evaluator's functions to another unit, the evaluator's small helpers were
called instead of inlined, and every arithmetic expansion cost 220 to 330 more instructions. The
evaluator's source and its IR were unchanged. A speed change could not be measured apart from the
layout it happened to produce.

## What changed

`crates/wolf_wir/src/midend/cluster.rs`, two steps, with two new knobs in the one threshold table:

- **A hot cycle stays whole.** Before affinity, a call-graph cycle of at most `cluster_cycle_max` (2,048)
  WIR instructions is fused into one group past the 512 target, and so are the small callees it reaches
  that only one unit's inliner can take: refused for import (a `mut` parameter and more than one block)
  and at most 96 instructions, transitively. A larger cycle (pelt's command executor is 39,604) is cut
  by affinity as before.
- **Each group has its own order of units.** Groups are placed largest first, as before, but each takes
  the first unit in an order derived from its own least function name whose load stays within
  `cluster_slack_pct` (10%) of an even share, and the lightest unit only when none does. A change moves
  only the groups that compete with it for a unit.

The partition is still a pure function of the summary: names, hashes and sizes decide every order.

## Rows

- `crates/wolf_wir/tests/whole_program.rs`, a synthetic summary: a 520-instruction cycle, two small
  `mut` helpers, thirty fillers, and one added 300-instruction function. The cycle and its helpers share
  a cluster with and without it, and none of the cycle's calls changes clusters.
- `crates/wolf_driver/tests/cluster_stability.rs`, two programs that differ by one called function
  (`tests/fixtures/cluster_stability/`), read from `--codegen-report`: the cycle and its helpers share
  one unit in both, none of the cycle's calls moves, and at most a tenth of all call edges change
  whether caller and callee share a unit.
- The plant pulls in only the helpers that could be imported anyway (none here), one hunk; the rows
  that need the helpers beside the cycle fail by name.

## Measured

The pull request's evidence lists, for pelt, den and yew, the share of call edges that one-edit builds
move between units and the largest unit against the mean, before and after, all from `--codegen-report`.
