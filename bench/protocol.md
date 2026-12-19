# The T1 comparison protocol (`8e6216b`, the M2 gate)

This is the in-repo protocol document the `8e6216b` contract requires. It says
exactly how "wolf beats `clang -O3`" is measured, which numbers are allowed
to fail a build, and which of the benchmarking crimes we have and have not
closed. If you want to refute the M2 claim, everything you need is here and
in `bench/kernels/manifest.json`; if a step below is wrong, the claim is
wrong, and we would rather you found it than a reader of a blog post.

Run it:

```
cargo xtask bench --track=t1 --runs=10 --out=bench-results/t1.jsonl
cargo xtask bench --track=irvolume --out=bench-results/irvolume.jsonl
cargo xtask bench gate bench-results/t1.jsonl      # the M2 verdict
cargo xtask bench-gates                            # the deterministic gates
```

## 1. The suite

Five families, thirteen kernels, declared in `bench/kernels/manifest.json`.
Each kernel directory holds:

| file | role |
|---|---|
| `kernel.lu` | the wolf implementation — idiomatic, no `unsafe`, no hand-tuning a normal user would not write |
| `ref.c` | **naive C**: what people actually write. This is the GATED comparison |
| `expert.c` | hand-`restrict`/hand-SoA C: what experts write (families A and C). Report-only |
| `ref.rs` | Rust `-O`. Report-only |
| `wrapping.lu` | family E only: the same kernel over `wrapping[int]`. The checked-vs-wrapping delta IS the X3 overhead number |

Families and their theses:

- **A — aliasing** (`alias_daxpy`, `a2_stencil1d`, `a5_hoist_call`): wolf's
  `mut`/`read` param modes prove disjointness that naive C needs
  hand-`restrict` for (reports/01 facts 1–2).
- **B — arena vs malloc** (`list_alloc`, `b3_churn`): region bump
  allocation and wholesale free vs malloc/free discipline (fact 5).
- **C — layout** (`aos_dot`, `c2_ecs_sweep`): **layout-free internal ABI +
  SoA-as-idiom vs C's fixed AoS ABI.** This wording is report-10 amendment
  4, the family-C honesty fix: wolf does **not** choose your layout at v1.
  What it gives you is an internal ABI with no C struct-layout obligation,
  so the SoA idiom costs nothing at the boundary. Compiler-chosen layout is
  a post-v1 campaign on I9's hooks, not a benchmark footnote.
- **D — strings** (`word_count`, `d1_utf8_validate`, `d2_substr_search`):
  `str` views against hand-written byte scans.
- **E — checked arithmetic** (`e1_sum_reduce`, `e2_checksum`,
  `e3_index_arith`): X3's empirical defence, priced.

Not implemented at `8e6216b`, and why (the full accounting is in
`bench/loss-ledger.md`): `a3-stencil2d`, `a4-matvec`, `b1-tree-build-walk`,
`b2-json-dom`, `b4-pointer-chase`, `c1-particles`, `c3-niche-filter`,
`d4-format` are shapes of kernels already present, and they would add
measurement time without adding a distinct finding while the container gap
(G1 in the ledger) dominates every array-shaped result. `c7b7f02` closed G1, so
the array-shaped ones now measure their own theses and are the first to
add; the string- and allocation-shaped ones wait on G2 and G5. **Family F
(concurrency) cannot be measured at all**: the release tier refuses
`func.addr`, so no wolf task or channel program compiles through Tier-R
(`wolf_codegen_llvm::emit` — "the release tier does not lower concurrency
yet"). `f0da6e6`'s M2 evidence is therefore blocked, not pending.

## 2. Toolchains and flags

- wolf: `wolf build kernel.lu -o bin --release`. **No per-kernel flags, no
  PGO** (D4: measurements are on default whole-program release builds).
  `9f7bdfe` adds a `wolf_pgo` lane; it is **ungated** and sits beside the gated
  figure with the other scrutiny lanes — see §6a.
  Internally that is WIR → `c055bf8` mid-end → whole-program → LLVM IR →
  `clang -x ir -c -O2 -fPIC`. The `-O2` is the backend's own hardcoded
  level, not a benchmark choice.
- **which `libwolf_rt.a` the wolf lane links (`5b73bd8`).** The driver finds the
  runtime archive next to the `wolf` binary, and the harness runs
  `target/debug/wolf` — so from `8e6216b` to `7935cbd` every wolf measurement linked
  the runtime compiled `-O0`. It is not a footnote: A/B on this host at
  the same sizes gives **12.8x on `word_count`, 5.4x on `b3_churn`, 5.0x
  on `d2_substr_search`, 2.8x on `list_alloc`**, and every published
  family-B and family-D number before `5b73bd8` is a number about that -O0
  archive. The harness now builds `wolf_rt` in release and points
  `WOLF_RT_LIB` at it; which archive was linked rides in every wolf
  record's `config` and in a suite-level `runtime_build` record. If the
  release build fails the harness falls back, says so on stderr, and the
  label in the report says so too.
- naive C: `clang -O3 ref.c` (the gate).
- expert C: `clang -O3 expert.c` (report-only).
- Rust: `rustc -O --edition=2024 ref.rs` (report-only).
- Scrutiny lane, **ungated**, report-10 amendment 5: `clang -O3
  -march=native ref.c` and PGO'd `clang -O3 ref.c` (instrument → train on
  1/8 of the sweeps → `llvm-profdata merge` → `-fprofile-instr-use`).
- Exact compiler version strings land in every record's `config` field.

Every lane's version, flags and machine facts ride in the report JSON. A
number without its toolchain is not a measurement.

## 3. Measurement

- **Self-timed regions.** Each kernel times its own hot loop and prints
  `{"ns":…,"ops":…,"sink":…}`; the harness divides to get ns per unit of
  work. Process startup is therefore outside every measurement.
- **wolf's clock is milliseconds** (`time_now_ms` is the only monotonic
  clock the language exposes). Kernels are sized so the wolf lane spends
  150–400 ms under the clock, i.e. quantisation is ≤ 0.7% — below the 2%
  practical floor. When a finer clock exists, sizes can shrink.
  **This is a size the suite has to keep re-earning, and between `8e6216b` and
  `7935cbd` it silently lost it** (#84, generalised by the `5b73bd8` audit). `c7b7f02` and
  The byte-view change made the wolf lane up to 100x faster and nobody re-calibrated, so
  by `7935cbd` `alias_daxpy` and `c2_ecs_sweep` were reading **one millisecond
  tick** — 100% quantisation — `a2_stencil1d` two and `aos_dot` three.
  Family C's 2.086x "the only family that WINS its thesis" was a
  one-to-three-bucket reading. Every count in the manifest was
  recalibrated at `5b73bd8` against a measured wall on the release runtime;
  over the two 7-run measurements the wolf lanes spent **79–403 ms**
  under the clock, one tick being **0.25–1.27%** of the reading (target
  250 ms, and the spread around it is the shared host, not the sizing).
  The harness now publishes
  `clock_quantum_frac` (and `wall_ms`) per wolf lane per kernel, so the
  next time a sprint makes wolf faster the staleness is a number in the
  report instead of a silent widening of the bucket. A finer clock is
  still the real fix and is still not there: `time_now_ms` is the only
  monotonic surface the language exposes, and exposing a nanosecond one
  is `wolf_rt` + prelude + lowering work, outside the harness.
- **Paired, interleaved runs.** N ≥ 3 (nightly: 10) passes; within each
  pass the lane order is **rotated**, so no lane systematically owns the
  warm cache or the drift at the end of the sweep.
- **Median + MAD**, published per lane. Significance uses the s01/rustc-perf
  model already in `bench diff`: a delta must clear both 3×MAD and a 2%
  practical floor.
- **Full distributions.** Every individual sample is a record in the report
  JSON with its layout tag (report-10 amendment 5), not just median+MAD.
- **Instruction counts** via `perf stat` where `perf` exists, for stability
  beside wall time for honesty. `perf` is not available on every host; when
  it is missing the lane says so and the wall numbers stand alone.
- **Equal sweep counts across lanes.** The harness supports different
  counts per lane, but the suite sets them equal, because every kernel's
  correctness sink chains across sweeps and unequal counts would make the
  lanes compute different values. The consequence is honest and visible:
  where wolf is 100× slower, the C lane's sample is ~1 ms, so its MAD is
  published and a reader can judge its resolution for themselves.

### Correctness first

Every kernel prints a `sink`. Before a single timing sample is taken, all
lanes run once and their sinks are compared — exactly for integers, to a
relative tolerance of 1e-12 for floats (three compilers over IEEE
arithmetic are not one program twice). A divergence aborts the kernel. A
performance number from a lane that computes something else is worse than
no number at all.

### The folded-workload guard

A lane whose measured cost falls below 0.01 ns per unit of work did not run
the workload; it proved the answer and printed it. Such a lane contributes
no comparison, and the report records `folded_workload` instead. This is not
hypothetical: the first full run caught `e3_index_arith`'s Rust lane, where
rustc solved the closed form of a loop over a compile-time-constant bound
and "beat" wolf by 200000×. The Rust references now pass their loop inputs
through `std::hint::black_box`, and the guard stays as the backstop.

### The folded-workload guard covers the subject too (`5b73bd8`)

The guard used to police only the comparison lanes. It now runs on the
wolf lane as well: a folded subject would manufacture an unbounded win
against every lane at once, which is the half of the check that could
actually flatter us, and it was the half that was missing.

## 4. Layout-bias control (report-10 amendment 1, GATE-RELEVANT)

Stabilizer: once code/stack/heap layout is randomized, -O3 vs -O2 on SPEC
CPU2006 is statistically indistinguishable from noise. Mytkowicz: the size
of the environment block, or the order of object files at link time, is
enough on its own to flip a paper's conclusion; of 133 surveyed papers, none
adequately controlled measurement bias. Those effects are the same size as
the effect M2 claims. Without controlling them, M2 is refutable by
construction.

So the gated pair (wolf, naive C) is measured under four configurations:

| id | environment padding | ASLR |
|---|---|---|
| L0 | none | on |
| L1 | 4 KiB | on |
| L2 | 64 KiB | on |
| L3 | none | off (`setarch -R`) |

Every reported median comes from **L0**. The **layout-noise floor** is the
relative spread of the medians across configurations, `(max − min) / min`,
computed per lane; a kernel's floor is the **maximum** of the wolf and
naive-C floors — the conservative direction, because a bigger floor
swallows more claimed wins. **A win below the floor is a TIE, regardless of
MAD.** The floor never drops below the 2% practical floor.

Known limitation, stated rather than hidden: **link order is not
perturbed.** A single-object kernel has no link order to permute, and wolf's
driver links internally with no ordering knob. That axis is therefore
unexercised, so the reported floors may understate the true layout
sensitivity. Where `setarch` is unavailable, L3 is skipped and the floor
narrows further; the harness says so on stderr. Both are why the floor takes
the max across lanes instead of the wolf lane alone.

## 5. Vectorization witnesses (report-10 amendment 2)

For families A, C and E the harness stores LLVM optimization remarks per
kernel: `clang -O3 -Rpass=loop-vectorize` on `ref.c`, and `clang -x ir -O2
-Rpass=loop-vectorize` on the module wolf's backend actually emits (same
level the backend itself uses). The counts are deterministic, so **they
gate**: `bench/gates.json` records a floor per lane per kernel, and
`cargo xtask bench-gates` fails when a loop that used to vectorize stops.
A de-vectorized loop is thereby visible before any wall clock moves.

Every wolf floor was 0 at `8e6216b` — that was the finding, not the target. `c7b7f02`
ratchets `alias_daxpy` to 1: the first loop wolf vectorizes on this suite,
and now the first one that would fail the gate by stopping.

## 6. The metadata-drop sentinel (report-10 amendment 3)

A **permanent** lane, family A, one extra compile and run per commit:
`WOLF_STRIP_FACTS=1` lowers with every fact channel silenced — no
`noalias`/`readonly`/`dereferenceable`, no scoped-noalias, no `!range`,
`!invariant.load` or `!prof`, alignment claims dropped to 1. The reported
`metadata_bonus` is `stripped / annotated − 1`: what the bonus channel is
worth today. Metadata is a bonus (D2) — our own mid-end exploits the same
facts in WIR, so LLVM dropping it costs speed and never correctness.
Pricing it per commit is how channel decay on an LLVM bump shows up as a
number instead of as a mystery. Ungated, always published.

**Read it with its resolution.** From `8e6216b` to `7935cbd` the sentinel reported
`+1.1%` and then `+0.0%` on family A, and the `+0.0%` was not a result:
the kernels ran 1–6 ms against a 1 ms clock, so a bucket was 17–100%
wide and both lanes landed in the same one (#84). Every
`metadata_bonus` record now carries `clock_quantum_frac` — one tick over
the measured wall — and a `readable` flag that is true only when the
delta exceeds it. `5b73bd8`'s resize takes family A to 0.46–0.77% per tick,
which is the first time this lane has been able to say anything at all —
and what it says, on a shared host, is that the run-to-run spread (5–9
points) is bigger than the bonus. The bucket is no longer the limit; the
machine is. See `bench/loss-ledger.md`.

## 6a. The wolf PGO lane (`9f7bdfe`) — ungated, and deliberately so

`wolf build --release --profile-gen` → run on a **training** input →
`wolf build --release --profile=<f.wprof>` → measure on a **different**
input. Published per kernel as `pgo_speedup` (`> 1` means the profiled
build was faster), with its layout floor, its clock quantum and its
tie/win verdict beside it. `bench gate` never reads it.

**It never gates, by contract.** D4 makes PGO integrated, optional and
never required; every `8e6216b` gate number was achieved without it and stays
that way. This lane is evidence for the book's chapters 18–21, and a canary: if PGO
ever becomes load-bearing for M2, that is a regression in the default
pipeline and gets triaged as one, not celebrated as a PGO win.

**Train and measure are named, and the separation is weak — say so.**
The lane trains at `ops/8` sweeps and measures at the full `ops`,
mirroring the clang PGO lane so the two are comparable. But the suite's
only input knob is the sweep count, so the training and measurement
inputs run *the same code paths at different trip counts*. That is the
direction that flatters PGO: a profile trained on the shape it is
measured on is the best case, and the classic way to make PGO look
wonderful is to train and measure on one workload. **The number this
lane reports is an upper bound on what PGO buys here, not an estimate
of it.** Giving each kernel a second, differently-shaped input is the
fix; it is kernel-authoring work, not harness work, and it is open.

**Read it through the floor.** §4's rule applies unchanged: a win
smaller than the kernel's layout-noise floor is a TIE regardless of
MAD. A PGO delta the floor swallows is a finding — it says the default
pipeline already had the win — and is reported as such.

## 7. What gates, and what only reports (D5)

`0a68e8c`'s first `bench diff --gate` trip was `max_rss +37.8%` on an xtask-only
commit, next to wall times "improving" 60%: no variance floor, no credible
gate. The rule that came out of it stands — **only deterministic metrics
gate merges** — and this sprint does not repeal it. It builds the floors so
the wall numbers become publishable, not so they become gates.

**Gating** (`cargo xtask bench-gates`, a step of `cargo xtask ci`):

| metric | why it can gate |
|---|---|
| LLVM IR instruction ratio (mid-end vs naive): a geomean ceiling over the kernel suite, and since wolf-lang#272 (#270) a ratio **per corpus path** in `bench/ir-volume.json` — an existing path that grows past its slack reds by name, a new path is reported and never red, the corpus geomean is a reference line | same input, same count, any machine — and per path, because a geomean over a growing population cannot tell a witness entering from a lowering that grew |
| vectorization witness counts per kernel per lane | remark counts are a function of the IR and the clang version |
| **the naive-C baseline still makes the calls its thesis needs** (`5b73bd8`, `baseline_calls` in the manifest vs `nm -u`) | symbol presence is a property of the binary. Not stable across clang majors — and a clang that deletes our baseline's workload is exactly the event worth a red build |
| correctness sinks across all lanes | equality, not timing |
| `bench diff --gate` on `*_hits` / `*hit_rate` counters | unchanged from `0a68e8c` |
| **the runtime's own start-up and exit, in system calls** (wolf-lang#931, wolf-lang#918): a release-tier `corpus/hello.lu` against its C twin `bench/startup/hello.c`, each traced once by `strace`, the difference held at or below `bench/startup.json` | a count of calls, not a clock: the loader's calls appear in both binaries and cancel, so it is a property of the wolf build on a given C library. 0.2.35's entry made every program pay seventeen more (a main-thread stack query through stdio, an altstack unmapped at exit) and nothing saw it |
| **the start-up floor** (bench-gates' floor rows, `bench/startup.json`): a release-tier `corpus/hello.lu`'s minor faults and own text pages over its C twin, each read at the program's exit stop with address randomisation off (`bench/startup/exitstop.c`, the medians of 21 interleaved reads), and a main-thread overflow's report held under half of its 32 KiB alternate stack; the hello's resident memory and the stack's byte count are printed beside them, report-only | with randomisation off each reading is the same from read to read on one host. Faults read 5, 5 and 6 over C on three hosted runners and 4 to 6 in a container on another machine, against a record of 5 and a ceiling of 8; text pages read 66, 67 and 66 on the runners and 66 in the container, against a ceiling of 68: one page of spread, so a host that reads 68 or more puts text pages report-only rather than widening them. Resident memory cannot gate: the runners read 328, 396 and 392 kB over C and the container 316 and 324, with those same faults, because how many file pages the kernel maps for each fault is the host's. Faults carry what resident carried: 128 KiB of data touched at entry adds 31 faults and the shared unwinder 10, each over the faults row's ceiling; a regression that adds resident memory without adding a fault or a text page (a larger mapping behind a fault that already happens) is not caught. The stack's byte count cannot gate either: 5960, 7944 and 7944 bytes on the runners and 7816 in the container, and the kernel's `AT_MINSIGSTKSZ` printed beside it is the largest frame the kernel could push, not the one it pushed (11952 on two of the runners, more than everything written). The half rule reads everything, the kernel's frame included, and every host is far under it |

**Report-only** (nightly, dedicated runner, published with distributions):
every `ns_per_op`, every speedup and geomean, the X3 overhead delta, the
metadata-bonus delta, LLVM's share of build wall time, `max_rss`, all
`*_per_sec` throughput, and the start-up wall time `bench-gates` prints
beside its count (fifty interleaved starts of the wolf and C hellos, the
medians and their ratio: on the 16-cpu Linux host the start's spread is about the size
of the change the count exists for, wolf-lang#931), and the start-up floor's
resident memory and alternate-stack byte count (see the floor row above:
both differ between hosts). These decide **M2** — over three consecutive
nightly runs on the dedicated runner — but they never fail a PR.

## 8. The M2 gate

Primary (contract §3), computed by `cargo xtask bench gate <t1.jsonl>`:

1. geomean speedup vs naive `clang -O3` across the suite ≥ **1.00**;
2. no individual kernel losing by more than **10%** unless covered by a
   documented exception in `bench/bench-exceptions.md`;
3. exceptions capped at **3**.

Clause 2 is the one that matters most: `evaluate_gate` is unit-tested
against a suite whose geomean is exactly 1.000 while one kernel loses 4×,
and it refuses. A geomean must never launder a family-shaped loss, which is
also why every report prints **per-family geomeans beside the suite
number**.

Secondary, reported and never gated: geomean vs expert C (target ≥ 0.95),
geomean vs `rustc -O` (target ≥ 1.00).

X3 tracker: the checked-vs-wrapping geomean across family E, against the
~2–3% revisit threshold. A breach does not fail M2 by itself — it triggers
the D2/X3 revisit clause: a decision-log entry with the numbers, and a human
decides.

`bench gate` re-derives every verdict from the raw ratio and the raw floor
and **refuses to run if a stored verdict disagrees with the re-derived
one**: the report JSON and the decision procedure are not allowed to drift
apart.

## 9. The benchmarking-crimes checklist (Heiser), answered

Adopted per report-10 amendment 5. Where we are still guilty, it says so.

| crime | status |
|---|---|
| **Selective benchmarking** — reporting only favourable subsets | Closed. Every kernel in the manifest is reported, per family, wins and losses alike; the M2 gate reads all of them. Kernels may be added post-M2; removing or weakening one requires the exception process. |
| **Improper baseline** — comparing against a straw man | Closed. `8e6216b` found one (the file first shipped as `alias_daxpy/ref.c` was the **`restrict`** version, so the "naive C" gate was scored against expert C; it now lives in `expert.c`). The `5b73bd8` audit found the opposite failure — baselines that are *stronger* than their label — and reports it in §11 rather than weakening them: family A's naive lanes get disjointness for free from inlining, so wolf is scored against a C lane that already has the fact. That is the conservative direction and it stays. |
| **Improper baseline** — a baseline that does not execute its workload | **Was open and nobody had looked.** `5b73bd8` audited all 19 C sources (scaling test + disassembly). `b3_churn/ref.c` mallocs a buffer that provably did not escape, so clang deleted the allocation: the "malloc/free per request" baseline contained no call to malloc and ran 2.6 ns/op of arithmetic. Fixed — the buffer escapes to a volatile sink, the allocation is back (7.2 ns/op), the sink is unchanged. `a5_hoist_call` is worse and is NOT fixed: see §11. |
| **Improper baseline** — comparing a hand loop to a tuned library | Closed by construction: `d1`/`d2` deliberately avoid `strstr`, `str::find` and `std::str::from_utf8`, all of which are hand-vectorized library routines. Every lane runs the same hand-written loop. |
| **Arithmetic mean of ratios** | Closed. Geomean everywhere ratios are averaged. |
| **Missing significance / no error bars** | Closed. Median + MAD, 3×MAD + 2% practical floor, full distributions in the report JSON. |
| **Missing layout-bias control** | Partly closed — the whole point of §4. Environment size and ASLR are perturbed; **link order is not**. Stated as a known limitation, mitigated by taking the max floor across lanes. |
| **Throughput/latency conflation** | Closed. Every kernel reports ns per unit of work; nothing is quoted as a rate. |
| **Unequal work between lanes** | Partly closed, downgraded by `5b73bd8`. Identical sources, identical inputs, identical sweep counts, and a sink comparison that fails the kernel if any lane computes something else — but identical SOURCE is not identical WORK once two optimizers disagree about what to delete. `a5_hoist_call` is the case: both lanes fold the callee away, so the kernel measures two folded loops instead of the CSE-across-calls it names (§11). The folded-workload guard now runs on the wolf lane too, which catches the extreme form. |
| **Downplaying the competition** | Closed by the scrutiny lane: `-march=native` and PGO'd clang are published beside the gated number, ungated, in the same report JSON. |
| **No steady-state detection** (vm-warmup) | Partly closed. AOT wolf is far less exposed than a VM, but "assume nothing, detect stability" is not implemented: we publish the full distribution and let a reader see multimodality rather than classifying it. Open item for s64. |
| **Unstated machine configuration** | Partly closed. Compiler versions and flags are recorded per record; frequency governor and SMT state are recorded by the runner, not by the harness — a dedicated-runner item, not a harness item. |
| **Cherry-picked N** | Closed. `--runs` is a parameter, its value rides the run, and nightly fixes it at 10. |

## 10. The honest iteration loop

Losing kernels are expected; laundering them is forbidden. Every loss is
diagnosed into one of four classes and recorded in `bench/loss-ledger.md`:
(a) the fact exists in WIR but was not encoded or used, (b) the fact does
not exist yet, (c) LLVM dropped our metadata, (d) the win requires UB we
renounced or a deliberate semantic. (a)–(c) are fixed in the fact pipeline
with the kernel as the regression test — never by special-casing a
benchmark shape. (d) becomes an entry in `bench/bench-exceptions.md`.

## 11. The `5b73bd8` baseline audit: what each C lane actually executes

Three faults reached this rig from other sprints and none from the rig
itself, which is the part worth sitting with: the suite had no way to
notice that a lane stopped doing the work. The audit below is the
instrument that was missing — a scaling test (`ns/op` must be flat in
`ops`; work hoisted out of the timed loop shows up as `ns/op` falling)
plus disassembly of the timed region of all 19 C sources. Run it again
whenever a kernel is added or clang changes major version.

Its cheap half is now automated and gates: a kernel declares
`baseline_calls` in the manifest (`["malloc","free"]` for the two whose
thesis is allocation discipline) and `cargo xtask bench-gates` checks them
against `nm -u` on the compiled naive binary. That would have caught
`b3_churn` on the day it broke. It does not catch the general case — a
deleted loop leaves no missing symbol — which is why the manual procedure
above stays written down.

| kernel | lane | what the compiled baseline actually executes |
|---|---|---|
| `alias_daxpy` | naive | the full FLOPs, **vectorized with no runtime alias check**: `daxpy` is `static` and both buffers are file-scope arrays, so clang proves disjointness by inlining. The naive lane already has the fact the kernel says it lacks. Expert is 17% faster only on unrolling. Left alone: a stronger baseline is the conservative direction. |
| `a2_stencil1d` | naive | same, and more so — naive and expert compile to the same shape and land 0.25% apart. |
| `a5_hoist_call` | naive + expert | **neither the call nor the loads.** clang solves the recursion's closed form, proves the callee readnone, hoists both loads and vectorizes. So does wolf's own tier. Not fixable one-sided — see below. |
| `list_alloc` | naive | real malloc/free per node (3 call sites, 26.5 vs expert's 3.5 ns/op). Honest. |
| `b3_churn` | naive | **was: no allocation at all** — clang deleted a non-escaping malloc/free pair, leaving 2.6 ns/op of arithmetic. Fixed at `5b73bd8` (the buffer escapes to a volatile sink); 7–9 ns/op with the allocation back, sink unchanged, and `bench-gates` now fails if the symbols go missing again. |
| `aos_dot`, `c2_ecs_sweep` | naive + expert | real strided AoS loads, outer and inner loops both present. The 20% `ns/op` drop between `ops` and `4·ops` is first-touch cache cost on a 2.4/6.4 MB array, amortised at the `5b73bd8` sizes. |
| `word_count`, `d1`, `d2` | naive | real byte loops over a real heap input. Honest. |
| `e1`, `e2`, `e3` | naive | real loops; flat in `ops`, so LICM did not hoist the pure inner call out of the timed loop (LLVM has no loop-invariant *loop* motion, which is the only reason these survive). |

### `a5_hoist_call` cannot be fixed on one side, and was not

The kernel is written around "a `read` parameter is immutable across an
opaque call", and there is no opaque call in any lane. clang solves it;
so does wolf's release tier (checked in the disassembly of both). Three
same-TU repairs were tried and all failed — a run-time recursion depth,
a `volatile` function pointer, and publishing the buffer's address to a
global alias. Moving the callee into its own translation unit does work
and was measured (0.219 → 1.31 ns/op, with the reload back in the loop),
**and it was backed out**, because there is no counterpart on the wolf
side: wolf compiles whole-program into one module, has no `noinline`,
and Tier-R refuses `func.addr`, so there is no indirect call either.
Fixing only the C lane would have turned a 0.17x loss into a win
manufactured by unequal work — the exact direction of error this suite
exists to catch, and the one nobody catches by accident because it
flatters us. The kernel stays as it is, its number is reported as what
it is (two folded arithmetic loops), and what it would take to measure
the thesis is in the ledger under G7.

### Reviewed compile-counter changes

`cargo xtask bench diff BASE CANDIDATE --gate` remains strict. The hosted
compile comparison adds `--reviewed`. A reduction in attempted work can
reduce successful peephole hits too. For that case only, review the exact
counter change alongside a comparison of surviving work. This does not
edit the nightly data or the runtime kernel exceptions.

After review, end the PR with one commit titled `Review compile shift for
#N` that changes only `bench/compile-exceptions.tsv`. Its first line has
five tab-separated fields: `review`, the numeric PR number, the full SHA
of the immediately preceding compiler commit, an exclusive UTC expiry
(`YYYY-MM-DD`), and the reason with evidence. Each following line has
four fields: `decrease`, one exact `bench/compile/lang/metric_hits` key,
its old integer value and its new integer value. No ranges, patterns,
duplicate keys or unused entries. Both samples must be singletons, and
the normal significance test must flag that exact decrease.

The file is read from Git. The gate checks the PR number, the parent and
the tested tree, and logs every applied line. Any further change requires
a fresh review. Only the PR introducing or replacing the file and its
fast-forward onto trunk can use it. An inherited or deleted file grants
nothing. Rebase before writing the receipt, and replace it rather than
appending another review. The next nightly still measures trunk normally.
