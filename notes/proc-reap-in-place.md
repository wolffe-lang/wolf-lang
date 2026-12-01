# Record: a proc's exit sequence runs on its last task

Issue #1249, step 3. The prediction is `notes/proc-reap-in-place-prediction.md`, committed at `7b28f993` before any
change or row. The branch is `proc-reap-in-place`, cut from trunk `f1bfe5f2`; its head is `8356045e`.

## What changed

**A proc is one task.** `spawn_proc` used to queue two tasks: the body, `proc-main:<name>`, in the proc's own scope,
and `proc-reaper:<name>` in a root scope. The reaper waited out the proc's tree in a compensated blocking join, then
ran the exit sequence: the reason, the books, the kill and wait of procs still owed, and the free, publish and
delivery in the order the reason takes.

Now the proc's scope carries an exit hook, installed before `proc-main` is spawned.
- The `child_done` that takes the scope's live count to 0 takes the hook and the first failure under the scope's lock.
- It releases the lock and runs the sequence on its own thread.
- The sequence's steps and their order are unchanged.
- A panic in the sequence aborts the process with `wolf-proc: exit sequence panicked: <message>`. Unwinding is not
  possible on either thread that runs it: a worker after its task's body, or a contained trap's thread before it
  parks for good.
- In debug builds, a proc scope must have its hook when its last child finishes.

**The fork rule (`[os.proc.fork]`) is kept.** The proc counts as one live task from its spawn to the sequence's last
act, after the free, the publish and the delivery. That is the span the reaper task's own count used to cover.

**The root-supervisor scope object goes too.** Its only user was the reaper spawn, so keeping it would have left dead
code. The task dump no longer lists that scope or `proc-reaper:<name>` tasks. The root supervisor of
`[conc.task.root]` is the process's domain, and that is unchanged.

**Commits:**

| commit | what |
|---|---|
| `7b28f993` | the prediction |
| `49d4a117` | the fork's busy rule named as its own predicate |
| `091417d5` | three rows and a test-only pause in the sequence |
| `8f330707` | `a_proc_spawns_one_task` |
| `d0d7c8b6` | the change |
| `bacd6c29` | comments that named the reaper |
| `307cbe7a` | CHANGELOG |
| `3fcb7125` | the fork row names every window's verdict before it fails |
| `8356045e` | formatting; the head |

## The rows that record or compare a schedule

**Already checked at base before the prediction commit:**
- **The recorder rows** that record, replay and compare `sched-ev/1` streams: the nine `task::det` rows and
  `signal::tests::det_excludes_signal_delivery_from_replay`. None spawns a proc.
- **The two seam rows** that collect events in the process.

All twelve were green at base on macOS AArch64.

**Why no recorded stream could hold the reaper's events:**
- The deterministic engine tracks only tasks whose scope roots at its own domain scope, and a proc's scope has no
  parent. So neither a proc's tasks nor its reaper were ever granted or recorded.
- A reaper event could have entered a stream only through its `Spawn`, raised on the spawning thread, if a tracked
  task spawned a proc. No row does that.
- The native lane's seeded rows compare verdicts and output, not streams.

**At the head,** the same rows pass inside the full runtime runs on both machines. `conc_native`, whose nine seeded
rows run programs with procs, is 18 of 18 green at base and at the head on Linux, and at the head on macOS.

## The rows

| row | at `8f330707` (rows, no change) | at the head `8356045e` |
|---|---|---|
| `a_proc_spawns_one_task` | **red** on both machines: the dump lists `proc-reaper:one` under `root-supervisor` | green |
| `the_exit_sequence_holds_the_fork_rule` | green | green |
| `the_exit_waits_for_the_last_task` | green | green |
| `the_exit_runs_once_under_load` | green | green |

**At the head, on both machines:**
- every runtime row is green: on Linux, 428 library rows and every integration binary, the 425 at base plus the three
  new ones;
- `proc_must_join_lanes` 48, `fork_lanes` 16, `conc_native` 18 and `no_spawn_binary` 1 are green;
- clippy is clean, with warnings denied, over `wolf_rt` and `wolf_driver`.

**Skips on the Linux take:**
- `proc_must_join_lanes` ran without its sibling-interpreter oracle leg. Its expected answers were still compared.
- `fork_lanes`' container witnesses had no engine inside the take's container and skipped loudly.

CI's Linux job requires both, so the full matrix is where they run.

## The plants

| plant | hunk | predicted red | Linux | macOS |
|---|---|---|---|---|
| `plant-step3-hold` `9ef134bc` | the proc takes no live count | the fork row, both windows | both windows red: a fork got past the busy rule and waited in its hold for the paused sequence | the same |
| `plant-step3-hold-at-publish` `a3d7a881` | the count is released at the publish | the fork row, both windows | both windows red | the same |
| `plant-step3-early` `c7f95885` | the hook is taken when the live count falls to 1 or below | `the_exit_waits_for_the_last_task` | red in 2 of 2 runs | red in 2 of 2 runs |

- **The other proc rows and `a_proc_spawns_one_task`** stay green under every plant.
- **`fork_lanes`** stays green under `plant-step3-hold`; the prediction said it might go red.
- **The three `proc_must_join_lanes` trap and kill rows** stay green under `plant-step3-early`, as the prediction's
  correction expected.
- **`the_exit_runs_once_under_load` under `plant-step3-early`**, reported and not predicted: red in 2 of 7 runs on
  macOS and 0 of 2 on Linux.
  - The plant gives every proc exactly one reason, early.
  - The row sees it only when its monitor reads the reason before the proc's last task has counted itself out, which
    is a race.

## The probe A/B

The proc probe (`seq`: one proc in flight; `batch`: 32) was built at base `f1bfe5f2` and at the head `8356045e`.
- **Probe digests:** base `40ec081efb5828f868ed6af948f8cc517187c1e543669b9da5ca19a1f6f2add1`, head
  `bd52ca5851b8542cacc4a8ddcecfc57e88be2e6fb5efad0ae274e05e5b30878d`.
- **The take:** both ran in one take on Linux x86-64, pinned to one cpu and to four. Three rounds were run, the sides
  interleaved.
- **Thread starts** come from separate untraced takes of each probe, on the pid-namespace counter, each with its own
  controls.

| per proc | `seq`, 1 cpu | `seq`, 4 cpus | `batch`, 1 cpu | `batch`, 4 cpus |
|---|---|---|---|---|
| cpu (µs), base → head | 5.92 → 3.60 | 10.89 → 5.73 | 2.97 → 1.75 | 8.67 → 5.58 |
| change, against three base spreads | −2.32 (0.37) | −5.16 (3.10) | −1.22 (1.17) | −3.09 (0.75) |
| base rounds | 5.92, 5.83, 5.96 | 10.89, 11.43, 10.39 | 2.90, 3.29, 2.97 | 8.67, 8.81, 8.55 |
| head rounds | 3.68, 3.56, 3.60 | 5.49, 5.90, 5.73 | 1.80, 1.74, 1.75 | 5.58, 5.78, 5.51 |
| futex (traced) | 11.22 → 6.99 | 10.58 → 4.11 | 5.86 → 3.19 | 5.89 → 2.87 |
| voluntary switches | 3.00 → 2.00 | 2.59 → 1.84 | 0.77 → 0.32 | 0.51 → 0.46 |
| thread starts (untraced) | 0.0000 → 0.0000 | 0.0009 → 0.0000 | 0.0000 → 0.0000 | 0.0148 → 0.0000 |
| `madvise` | 1.98 → 1.00 | 2.10 → 0.98 | 0.24 → 0.06 | 0.78 → 0.13 |
| TLB shootdowns received | 0 → 0 | 0.41 → 0.00 | 0 → 0 | 0.74 → 0.70 |
| wall (µs) | 5.96 → 3.61 | 5.17 → 4.56 | 3.00 → 1.75 | 2.40 → 1.72 |

**Scored against the prediction:**

| | predicted | measured | verdict |
|---|---|---|---|
| S1 | `seq` futex falls 3 to 6, about 4; falsified below 2 or above 7 | falls 4.23 at one cpu, 6.47 at four | **held.** The four-cpu fall is above the predicted range but inside the bound. |
| S2 | `batch` futex falls 0.5 to 3; falsified on a rise above 0.5 or a fall above 4 | falls 2.67 and 3.02 | **held**, the four-cpu fall 0.02 past the range |
| S3 | `seq` thread starts at most 0.001; falsified above 0.004 | 0.0000 at both cpu counts | **held** |
| S4 | `batch` thread starts at four cpus at most 0.002, at one cpu at most 0.001 | 0.0000 at both (base 0.0148 at four) | **held** |
| S5 | `seq` cpu falls 0.6 to 2.0 µs at one cpu and 1.0 to 4.0 at four, beyond three spreads | falls 2.32 and 5.16, each beyond three spreads | **held by its test.** Both falls are above the predicted ranges: the prediction undershot. |
| S6 | `batch` cpu does not rise beyond three spreads; a fall of 0.2 to 2.5 expected | falls 1.22 and 3.09 | **held.** The four-cpu fall is above the expected range. |
| S7 | `seq` voluntary switches at one cpu fall 0.5 to 1.5; falsified below 0.3 or on a rise | fall 1.00 | **held** |

**Reported, not gated:**
- `seq` wall at four cpus falls from 5.17 to 4.56 µs a proc.
- `madvise` falls by one a proc in `seq` at both cpu counts.
- TLB shootdowns at four cpus in `seq` go from 0.41 a proc to none.

**What the undershoot says.**
- The prediction counted three costs: the reaper's queueing and wake, its sleep in the join, and the root scope's
  wake-up.
- It left out what the reaper's worker did after each sequence. It went idle, and on trunk an idle worker trims its
  stack before every park.
  - The counts show exactly that trim gone: one `madvise` a proc fewer in `seq`.
  - The shootdowns it caused at four cpus are gone with it.
- Thread starts in `batch` at four cpus went to none. In every head run, the probe kept 2 threads at one cpu and 4
  at four.
- The earlier stack-trim take priced a trim at about 0.18 µs and a shootdown at 1 to 2 µs. That explains part of the
  extra fall, not all of it, and the rest is not attributed here.

## Evidence

**macOS AArch64**, the Mac, from snapshots with fresh targets:
- the base schedule rows: run output sha256 `73f9251ab7ad3b466202c55b3a4a20365fc18e374c28f9aa89a81d359b381e3a`;
- the rows commit: run output sha256 `0fde94ec1beae87c28a4c8f29f2d5b1c560f9b079e21554d8c169b33570dcf20`. The red
  row's log is sha256 `a18187d0a964bc503e0052f8c118b5744719f18260c4a6527677cb6d4727247f`.
- the head and the plants: run output sha256 `179b6b0b5a7a161ec2ea31da0814d3ea5a015e4273c2353d4c1d6f4e8174bf47`.

**Linux x86-64**, kernel 7.2.4, an Ubuntu 24.04 image with glibc 2.39 and Rust 1.97.1. Every step's marker is 0.
The archive is sha256 `b349764f0f59c0508e7c8511ddca1d728966e79966fc2043f965731405c03168`. Inside it:

| file | sha256 |
|---|---|
| the rows at every label | `c8ebad389372884a54d8762ce8a0d71b7c83cccb4dad2f937e1c772e3cee7baa` |
| `a_proc_spawns_one_task` red at `8f330707` | `a5c4020c57bd018c60908574f2160124625004a90f39557aee862f307befb377` |
| the A/B take | `c0fdbf3394587aab9cfcf01caa4c7e054b77b6c8540de0928dee25cf76d03506` |
| its summary | `0a841e873883fdcbcf8a412b0135a6abac7374b6e846fc1cb93acc4fd00edb85` |
| thread starts, base probe | `80fbc35db2de5616cecb023d2616571982db6c3038c87020c88ab5e3a0025b3b` |
| thread starts, head probe | `b63838a96fee07f31fae77fd69cdfc5e2995f81523062628cf32ec9518efd570` |
| the base probe's build | `4d4349e0d8dec5dd48fd1a246fe4e5f770ccc546cd13caad25d824b2c431e26e` |
| the head probe's build | `1a721d57f70a3059eac5c40994553f742387cd0a76f3382a9f6afb2c58e7be4a` |

**Checks in those takes that belong to earlier predictions, and are not read here:**
- The A/B prints `CHECK A1`–`A3` from the stack-trim prediction.
- The thread-start takes print `CHECK T1`–`T5` from the thread-start prediction. The base probe reads falsified on
  T3 and T4, its `batch` churn at four cpus. The head probe holds all five.
