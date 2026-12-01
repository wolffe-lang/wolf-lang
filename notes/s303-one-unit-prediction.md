# Prediction: one codegen unit in a release build, as an option

Committed before the rows and before the change. Base: wolf-lang trunk `a369b126`.

## What changes

`wolf build --release --one-unit` and `wolf run --release --one-unit` build the program as one codegen unit: the
whole-program phase partitions with at most one cluster (`cluster_max` 1 instead of 8), so the release backend
hands clang one module. clang inlines only within a unit, so with one unit every call is one it may inline, and
the binary no longer depends on how the program happens to split. The default stays as it is. On the debug tier
the flag is refused by name, before any work. `wolf test` and the conform-run rungs do not take it.

`cluster::partition` already returns one cluster holding every function when its cluster count clamps to 1, so
this is a true one-cluster build, not eight units merged afterwards. One consequence: the whole-program phase's
cross-cluster inlining round then sees every body as local, so the build may inline more in WIR than eight units
would. The release object cache keys each unit on its content, so switching the setting rebuilds once and then
hits, with no change to the keys.

## The rows

`crates/wolf_driver/tests/one_unit.rs`:
1. `the_flag_builds_one_unit`: the cluster-stability fixture `base.lu`, which splits into several units by
   default, builds as exactly one cluster holding every function, and `--verbose` says `codegen 1 unit(s)`.
2. `one_unit_runs_as_the_default_build_does`: `corpus/hello.lu`, `corpus/projects/wordtree.lu`, the fixture and
   `corpus/conc/chan_drain_after_inclusive_loop.lu` (tasks and a channel), each built both ways, print the same
   output and exit the same; one of them through `wolf run`.
3. `the_debug_tier_refuses_the_flag_by_name`: `wolf build --one-unit` and `wolf run --one-unit` without
   `--release` exit 2 naming `--release`, and build nothing.
4. `switching_rebuilds_once`: one program in one cache, built default, then with the flag (its one unit compiled),
   then with the flag again (its one unit reused).

## Predicted results

1. At the rows' commit every row fails: the flag is unknown, so each build exits with the usage error (row 3
   fails because the refusal does not name `--release`). At the head all pass on macOS arm64 and Linux x86-64.
2. The plant (the flag parsed and refused correctly, but the partition left at its default under it, one hunk)
   fails rows 1 and 4 by name, and passes rows 2 and 3.
3. pelt (`92dbb4e`), `--release --no-cache`, the std 0.2.42 ships: the one-unit build takes 5 to 12 s longer in
   wall time than the default, runs one clang of 6 to 12 s under 1 GB resident, and its binary is 1% to 4%
   smaller.
4. den (`bc69026`), the same way: 12 to 25 s longer, one clang under 2 GB, a binary 2% to 6% smaller.
5. For both, the report reads `-> 1 cluster(s)` and `0 cross-cluster`, and the program's WIR after the mid-end
   is within 5% of the default build's either way. A larger move would mean the one-unit build is not the
   "nearly free" option it was priced as.
6. Each program's smoke run gives the same output both ways.

yew is not measured: one clang on its 325 MB whole-module IR needs a host with memory to spare, and the build
before it takes about 40 minutes of single-core front and mid-end.
