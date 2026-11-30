# Prediction: a proc's exit sequence runs on its last task

This prediction was committed on branch `proc-reap-in-place`, from wolf-lang trunk `f1bfe5f2`, before any change
to the runtime or any row. Issue #1249, step 3. The record of the change will be `notes/proc-reap-in-place.md`.

Stamped 2026-11-30 21:21Z (read from `date -u` at the commit).

## The change

**Today.** `spawn_proc` (`crates/wolf_rt/src/task/proc.rs`) queues two tasks: the body, `proc-main:<name>`, in the
proc's own parentless scope, and `proc-reaper:<name>` in the root scope. The reaper's first act is
`proc.scope.join()`, a compensated blocking wait for the proc's tree. It then runs the exit sequence: (a) decide the
reason, (b) take the books, (c) for a kill or a fault, kill and wait out the procs still owed, (d) free, publish and
deliver, in the order the reason takes.

**After.** There is no reaper task. The same sequence runs from the event that ends the reaper's wait today: the
`child_done` that takes the proc scope's live count to 0.
- The proc scope is made by its own constructor and holds an exit hook, installed by `spawn_proc` before
  `proc-main` is spawned.
- `child_done` decides, under the scope's lock, whether this child was the last, and takes the hook and the first
  failure there. It releases the lock and only then runs the hook on its own thread.
- The hook runs the sequence, unchanged in its steps and their order, without the join.
- A panic inside the sequence would be a runtime bug. It aborts the process with
  `wolf-proc: exit sequence panicked: <message>` rather than unwind into the scheduler or into compiled frames.
- In debug builds, a proc scope that reaches a live count of 0 must have had its hook installed.

**The fork rule (`[os.proc.fork]`).** A proc holds one count on the process-wide task count from its spawn to the
sequence's last act, after the free, the publish and the delivery, in whichever order the reason takes. That is the
span of the reaper task's own count today. So `os_fork` answers `busy` while any proc is anywhere in its teardown.

**Nothing else moves:** the sequence, `kill_mark`, the proc's condvar, the registry and its lock order, every
builtin, ABI, wire code and the spec. The task dump stops listing `proc-reaper:<name>`; nothing reads that name.

## The rows

| row | at base `f1bfe5f2` | at the head |
|---|---|---|
| `a_proc_spawns_one_task` (`crates/wolf_rt/tests/proc_one_task.rs`): while a proc's body is parked, the task dump lists `proc-main:<name>`, one task in all, and no `proc-reaper:` | **red**: two tasks, one of them `proc-reaper:one` | green |
| `the_exit_sequence_holds_the_fork_rule`: in a re-executed copy of the test binary running this row alone, a real `fork` attempted while the sequence is paused must answer `busy`, in two windows; after the sequence the busy predicate must clear | green: the reaper task's own count spans the sequence | green: the proc's hold |
| `the_exit_waits_for_the_last_task`: the body spawns a task that sleeps 50 ms and sets a flag; the monitor's reason must arrive after the flag | green | green |
| `the_exit_runs_once_under_load`: 1,000 procs, each ending eight tasks together; each monitor receives exactly one reason, after all eight tasks of its proc have counted themselves out, and no second one | green | green |

The two windows of the fork row are: a proc whose body returns, paused after publish and delivery and before the
free; and a killed proc, paused after the free, publish and delivery, at the sequence's last act. The pause is a
`cfg(test)` seam; the release staticlib carries none.

## The plants and what each turns red

| plant | one hunk | red set |
|---|---|---|
| `plant-step3-hold` | the hold does nothing | `the_exit_sequence_holds_the_fork_rule`, both windows. `fork_lanes::the_busy_rule_and_the_pool` may go red too if its timing meets a window; reported either way. |
| `plant-step3-hold-at-publish` | the hold is released at the publish | `the_exit_sequence_holds_the_fork_rule`, both windows: each is after the publish |
| `plant-step3-early` | the hook is taken when the live count falls to 1 or below | `the_exit_waits_for_the_last_task` |

**A correction to the contract's red set for `plant-step3-early`.** The contract expected this plant to turn
`the_exit_runs_once_under_load` red with two or zero reasons for some proc. It cannot: the hook is taken once, so
every proc still gets exactly one reason, only early. The row can see the plant only through its completion count,
when the proc's last task has not counted itself out by the time its monitor reads the reason, and that is a race.
I do not predict it red under this plant; I will report what it does. The deterministic witness of the plant is
`the_exit_waits_for_the_last_task`, whose 50 ms sleep holds the race open.

**Why "1 or below".** Taken at exactly 1, the hook would never run for a proc of one task, so every such proc
would never end and nearly every proc row would hang. At 1 or below, a proc of one task still ends at 0, and only a
proc with a second task still live ends early.

The contract also expected this plant probably to turn the three `proc_must_join_lanes` trap and kill rows red.
Their procs end early only where a second task of the dying proc is still live when the first ends, so I no longer
predict them red; they are reported.

## The rows that record or compare a schedule

A recorded schedule could hold the reaper's events. I listed every row that records, replays or compares one, and
every seeded row over a program with procs:
- **The recorder's rows** (`sched-ev/1` streams recorded, replayed and compared): the nine in `task::det::tests` and
  `signal::tests::det_excludes_signal_delivery_from_replay`. None spawns a proc.
- **The seam rows** that collect events in the process: `task::proc::tests::seam_observes_proc_events` (a proc;
  it keeps only the `ProcSpawn`, `ProcKill` and `ProcExit` events and checks each is present) and
  `task::tests::sched_seam_observes_events` (no proc).
- **The native seeded rows over programs with procs**, in `crates/wolf_driver/tests/conc_native.rs`:
  `killed_proc_skips_defers`, `cancelled_proc_runs_defers`, `linked_procs_share_fate`,
  `the_kitchen_sink_procs_file_runs`, `a_proc_spawned_in_a_loop_runs_on_both_tiers`,
  `mid_end_does_not_change_seeded_conc_behavior`, `the_release_tier_runs_the_conc_corpus`,
  `the_defer_law_holds_on_the_release_tier` and `the_same_seed_gives_the_same_output_ten_times`. They compare
  verdicts and output across seeds and runs. The native lane records no decision stream.

**Why no recorded stream can hold the reaper's events.** The deterministic engine tracks only tasks whose scope
chain roots at its own domain scope, and a proc's scope has no parent, so neither a proc's tasks nor its reaper are
ever granted or recorded. An event is recorded only when it is raised on a tracked thread that holds the baton. The
one way a reaper event could enter a stream is its `Spawn` event, which is raised on the spawning thread, when a
tracked task spawns a proc. No recorder row spawns a proc.

**Already run at base, before this commit,** on macOS AArch64 from a snapshot of `f1bfe5f2` with a fresh target:
the nine recorder rows, the signal row and the two seam rows, 12 of 12 green. The native seeded rows run at base and
at the head in the record's take.

**Prediction:** every row above passes at the head, unchanged.

## The probe A/B

The proc probe from #1249 (`seq`: one proc in flight; `batch`: 32), pinned to one cpu and to four, built at base and
at the head and run in one take, the two sides interleaved, on Linux x86-64.
- cpu a proc, untraced: 20,000 minus 2,000 procs, three rounds;
- futex calls a proc, under `strace -f -c`: 3,000 minus 500;
- thread starts a proc, untraced: the pid-namespace counter.

The bands are the take's own base spreads, so nothing below depends on earlier takes' absolute numbers. Those were
(`seq` 1 cpu, `seq` 4 cpus, `batch` 1 cpu, `batch` 4 cpus): cpu 5.79 / 10.27 / 2.88 / 8.81 µs; futex 11.1 / 11.0 /
5.8 / 6.0; thread starts 0 / 0.0024 / 0 / 0.0174.

| | Prediction (head minus base) | Falsified if |
|---|---|---|
| S1 | `seq` futex calls a proc fall by 3 to 6 at one cpu and at four, about 4. Each proc loses: a worker woken for the reaper and its park after (2); the reaper's sleep and wake in its join when the body has not finished (0 to 2); and the root scope's `notify_all` when its live count returns to 0, a syscall every time (1). | either fall below 2 or above 7 |
| S2 | `batch` futex calls a proc fall by 0.5 to 3 | they rise by more than 0.5, or fall by more than 4 |
| S3 | `seq` thread starts a proc stay at most 0.001 at both cpu counts. No compensated join remains on the proc path. | above 0.004 |
| S4 | `batch` churn at four cpus goes: thread starts a proc at most 0.002, against base's 0.0157–0.0179. At one cpu it stays at most 0.001. | above 0.005 at four cpus, or above 0.002 at one |
| S5 | cpu a proc falls in `seq`: by 0.6 to 2.0 µs at one cpu and 1.0 to 4.0 µs at four. In each, the fall exceeds three times base's round spread. | a fall within three spreads, or any rise |
| S6 | cpu a proc in `batch` does not rise by more than three of base's spreads; I expect a fall of 0.2 to 2.5 µs | a rise beyond three spreads |
| S7 | voluntary switches a proc in `seq` at one cpu fall by 0.5 to 1.5 (base about 3.0) | a fall below 0.3, or a rise |

**Reported, not gated:**
- `seq` wall time at four cpus. The teardown now runs on the body's worker instead of a second one, so wall time
  may move either way.
- `madvise` a proc, expected to fall with the removed park.
- TLB shootdowns.

## What must not move

On every platform the full matrix runs:
- every proc exit, kill, monitor and link row in `crates/wolf_rt`;
- `proc_must_join_lanes`: `a_trap_between_spawn_and_join_in_a_proc_kills_the_owed_proc`,
  `a_killed_spawner_waits_out_its_owed_proc` and `a_killed_proc_is_reclaimed_before_its_reason`, which witness
  step (c);
- `fork_lanes`, the busy rule's rows among them;
- `pool_retire` (its comment changes, its assertions do not);
- `no_spawn_binary` and the runtime's `no_spawn` test.
