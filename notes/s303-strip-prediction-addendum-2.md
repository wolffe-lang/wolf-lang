# Prediction addendum 2: `wolf build --strip=debug|all`

Written after the hosted Windows run went red, before any record of the change it describes. The predicted sizes in
`notes/s303-strip-prediction.md` stand unchanged. This addendum changes when two refusals happen, adds one leg to a
row, and adds a second plant.

## What the Windows run showed

On Windows, `a_freestanding_build_refuses_strip_by_name` failed. The freestanding build with `--strip=debug` was
refused with "--strip is not supported for the hosted Windows link", not the freestanding refusal. The driver decided
two refusals at parse time, before the target was known:
- the hosted Windows link's, by the host alone;
- ligature's, by the linker selection alone (`--linker` or `WOLF_LD`).

A freestanding build reaches neither the hosted Windows link nor ligature, so both answers were wrong for it. The
second was wrong on every host: a freestanding build with `WOLF_LD` naming ligature got the ligature refusal on Linux
and macOS too. `--cold-function` already refused a ligature selection in the hosted branch, not at parse.

## The change

Both refusals move into the hosted branch, beside the freestanding refusal, so all three come once the target is
known: before codegen and before any link. They still exit 2 and still name `--strip`. Where the note and addendum 1
say the Windows and ligature refusals come "before any work", read "once the target is known to be hosted, before
codegen".

A warm script cannot skip them. Its cache key holds `--linker` and `WOLF_LD`, and no stripped executable can be built
on a hosted Windows link.

## The row

`a_freestanding_build_refuses_strip_by_name` gains a leg: the same freestanding build with `WOLF_LD=ligature` must give
the freestanding refusal and write no object.
- At the row's commit, before the change, the row fails on every host. On Windows both legs fail; that red is the
  hosted Windows run at the head before the row changed.
- On trunk the row fails as every strip row does, because the flag is unknown. The red sets on trunk in addendum 1 do
  not change.

## The second plant

The parse-time refusals restored, one hunk, on the change. Predicted: it fails exactly
`a_freestanding_build_refuses_strip_by_name`, by its ligature leg on Linux and macOS and by both legs on Windows. The
first plant, where the level never reaches the link, keeps its predicted red sets.
