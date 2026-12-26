# Contributing to wolf

## Commits
- Commit often, in chunks: one logical change per commit. Never `git add -A`.
- Messages: terse, imperative, under 250 characters.
- A count in a subject line (`anchors 452 -> 453`) is advisory; the
  registry is the count. Predict against `spec/anchors.json` (and the
  corpus, the catalog) read at the commit, never against a message
  (F-0100's rule — wolf-lang#309 has an instance in each direction).
- Tests land in the same commit as the code they test. Benchmarks land with
  the perf claims they prove.

## Quality bars
- `cargo xtask ci` must be green before pushing. It runs `cargo fmt --check`,
  `clippy -D warnings`, and the workspace tests, then every verify lane in
  turn (`deps-check`, `corpus`, `abi-check`, `debug-check`, and the rest).
  The step list is the `ci()` table in `xtask/src/main.rs`; a lane added
  there is a lane you have to pass.
- The crate dependency direction is locked (see `Cargo.toml` and
  `cargo xtask deps-check`):
  `span ← diag ← {lex, ast} ← parse ← sema ← mem ← wir ← backend ← codegen_* ← driver`;
  `wolf_rt` may depend on `wolf_span` at most.
- Every diagnostic gets a reviewed snapshot. A corpus surface change updates
  `corpus/` in the same commit as the spec change, so the corpus never drifts
  from the locked surface (review checklist item).
- Diagnostic messages follow `crates/wolf_diag/VOICE.md`, and a PR that adds
  or changes one quotes the guide in review. Every code needs a registry
  entry with a real explanation and at least one snapshot fixture;
  `cargo xtask diag-catalog` gates that. Compiler-phase crates never print
  (`cargo xtask print-gate`).
- Platform-agnostic by default: code must not assume linux/x86-64. The CI
  matrix (linux x86-64/aarch64, macOS aarch64, windows x86-64, freebsd
  cross-build) is the arbiter.

## CI tiers and the merge rule (wolf-lang#754)
The org has 20 concurrent CI jobs for every repository, 5 of them macOS.
`.github/workflows/ci.yml` runs in tiers, chosen by its `plan` job
(`ci/tiers.py`, held by `ci/tiers-test.py`); the run's last job is named
for the tier and is red unless the plan succeeded, every job it chose
succeeded and every other job was skipped.

| run | tier | jobs selected by the planner |
|---|---|---|
| pull request with PR-class paths and no full-class path or tier label | `tier pr` | `plan-test`, `lint-test`, `fuzz-smoke` |
| pull request with `full-matrix`, push to `trunk`, dispatch with `tier=full` or with no jobs/tier, or pull request with an unclassified/unreadable path (including no paths) | `tier full` | `plan-test`, `lint-test`, `variadic-abi`, `fuzz-smoke`, `build-test`, `freebsd-check` (all selectable jobs except `native-macos`) |
| nightly, dispatch with `tier=release`, or pull request with `release-matrix` | `tier release` | `plan-test`, `lint-test`, `variadic-abi`, `native-macos`, `fuzz-smoke`, `build-test`, `freebsd-check` (every selectable job) |
| prose-only pull request, or planner's label no-op cases | `tier noop` | none |
| nightly at a commit whose latest `tier release` is green and completed at most 144 hours earlier (`ci/covered.py`) | `tier skipped` | none; the run's warning and summary name the green run that covers it |
| dispatch naming dependency-closed jobs | `tier partial` | only the named jobs |

`variadic-abi` runs the x86-64 Linux and freestanding C-varargs witnesses,
including the prologue inliner barrier, both emitters, source promotions,
and guarded-SSE disassembly. It is independently selectable with
`-f jobs=variadic-abi` for a planted break. The PR gauntlet already runs
these tests through the workspace, so the focused job is not duplicated
on every PR push. Lane evidence under `notes/` is PR-class, not prose.

A skipped night's run is green but tested nothing: its last job is named
`tier skipped`, and the run's page carries a warning naming the run that
covers it. To find the last night that tested trunk, look for the last
`tier release` check, not the last green scheduled run. A commit that does
not move is still tested in full at least every seventh night.

`plan`, `tier` and `nightly-red` are workflow jobs but are not selectable; `tier` is the verdict job and `nightly-red` runs after it. The three `native-macos` shards are in `tier release`, not `tier full`.

- **Merge gates:** `Footprint: notes` needs the audit only; `Footprint: module` needs a green `tier pr`; `Footprint: cross-cutting` needs the `full-matrix` label and a green `tier full` at the final head. Every module or cross-cutting PR also needs a green `tier pr` before merge.
- Open the PR **without** the label (`opened` and `labeled` together start
  two full runs, and the second cancels the first). Push until the head is
  the one to merge, then `gh pr edit <N> --add-label full-matrix` and wait.
  A push after that runs full again, so label last.
- A new push cancels the same branch's older run of the same tier. Trunk
  pushes, the nightly and dispatches are never cancelled.
- Prose is narrow and decided by path: `CHANGELOG.md`, `CONTRIBUTING.md`,
  `docs/*.md` and `docs/release/*.md`. **Not prose:** anything under
  `spec/` (`anchors.json` and `prelude.json` included), `README.md`, and
  the generated `docs/diagnostics.md`, `docs/warnings.md` and `docs/api/`;
  gates read all of them. A changed path no rule of `ci/tiers.py` names
  runs the full tier; add the rule in the same PR. A prose-only PR still
  needs the label's run to merge.
- A planted break needs one job, and no pull request. Cut the plant branch
  from a branch that carries these tiers (trunk since wolf-lang#754, or your lane
  branch rebased onto it), commit the break, push the branch, then
  `gh workflow run ci --ref <plant-branch> -f jobs="<job id> ..."`, e.g.
  `-f jobs=lint-test` for a gauntlet witness or `-f jobs=native-macos` for
  a macOS one. The run uses the plant branch's own `ci.yml`, runs only the
  named jobs, and its last job is `tier partial`: red when a named job
  failed, never a merge gate. Cite its run id; `gh run list -w ci -b
  <plant-branch>` finds it. Before wolf-lang#754 a lane had to open a draft PR for
  this and cancel the jobs it did not need.

## Testing conventions
- Property tests use proptest. Case count follows `PROPTEST_CASES`, which is
  small in PR CI and large in nightly CI. Exemplar: `crates/wolf_span/tests/`.
- Snapshots use insta. Run `cargo insta review` to update one deliberately;
  exemplar: `xtask/tests/directive_snapshots.rs`.
- Benchmarks: `cargo xtask bench --track=<runtime|compile>` emits JSONL to
  `bench-results/`. `cargo xtask bench diff <base> <cand> [--gate]` is the
  variance-aware comparison (median + 3×MAD noise floor, 2% practical floor,
  N≥10 runs). Reference kernels live in `bench/kernels/`.
- Fuzz targets live in `fuzz/`. `cargo xtask fuzz-smoke` builds them where
  cargo-fuzz (nightly) is available, and skips loudly where it is not.
- Driver tests (`crates/wolf_driver/tests/`) get the `wolf` binary from
  `lane_exit::wolf()`, which builds the runtime archive beside it once per
  test run, and judge every native or release outcome with
  `lane_exit::skipped`. A machine the host refuses fails the test unless the
  run names it and why: `WOLF_TEST_SKIP='release=no clang 15 here'`
  (`;`-separated `machine=reason` entries, the machine `native` or
  `release`). The backend's own refusal of a host it does not serve, such as
  the release tier on windows, is a counted skip without it, and
  `WOLF_TEST_NATIVE_REQUIRE=1` allows no skip at all. Every skip prints a
  `wolf-lanes: SKIP` line even when its test passes. With
  `WOLF_TEST_LEDGER=<dir>` each test process records the rows each machine
  ran and skipped; `cargo xtask lanes-ledger <dir>` sums them and can refuse
  them (`--refuse-skips`, `--require=native,release`), and `cargo xtask ci`
  refuses a test step in which a machine the host serves ran no row.
- A driver test that needs something this host may not have says so through
  `lane_exit`, because cargo reports a test that returned early as `ok`. The
  reference interpreter comes from `lane_exit::lupin(scope)`: `LUPIN`, or a
  `wolf-interp` checkout beside this one. Anything else that is missing goes
  through `lane_exit::absent(scope, need, why)`. The scope is `Whole` when
  the test does nothing without it and `Part` when the rest still runs. A
  plain `cargo test` passes without the interpreter and prints each skip;
  the ledger names every test that did nothing. A job that fetched an
  interpreter (`ci/fetch-lupin`) sets `WOLF_PAIRING_REQUIRE_SIBLING=1`, and
  there a missing one fails. `cargo xtask lanes-ledger <dir> --skips=<file>`,
  and `cargo xtask ci` with `WOLF_TEST_SKIPS=<file>`, hold a run to a list of
  the skips it may have, one `binary::test need # why` a line: a skip that is
  not listed fails, and so does a listed one that did not happen.
- `lanes_census.rs` fails any test file that gets `wolf`, builds the runtime,
  judges a refusal, finds the interpreter or prints a skip on its own. A test
  that runs `wolf` from a directory of its own places it there with
  `lane_exit::wolf_in(dir)`, and a fake tool with `lane_exit::write_exe`:
  both write the file through a `cp` child, so a test thread that forks
  meanwhile cannot hold it open for writing, which Linux would refuse to run
  (`Text file busy`, #928).

## Toolchain
- Pinned in `rust-toolchain.toml` (rustup/CI) and `rust-version` (everyone).
  Bump it in its own commit, with CI green.

## Releases
- Before the tag, check the agents' guide against the release's own
  archives: `WOLF=<wolf from the archive> LUPIN=<the paired lupin>
  docs/agents-guide-check.sh docs/agents-guide.md` exits 0 (lupin takes the
  wolf archive's `std/`, found beside `wolf` or named by `LUPIN_STD`), and the guide's
  version line names the release, its lupin and its bundled std. A fence
  whose verdict moved is the language changing under the guide: rewrite
  that section in the release PR, never delete the fence to make the check
  pass. New surface the release ships gets its fence in the same PR.

## Where the plan lives
- The sprint plan, the decision log and research reports are kept outside
  this repository. The sprint files are the implementation contract; the
  decision log is the design authority.
