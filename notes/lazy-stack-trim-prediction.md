# Prediction: idle workers trim their stacks lazily

This prediction was committed on branch `lazy-stack-trim`, from wolf-lang trunk `5c45289c`, before any
change to the runtime or any row. Issue #1249. The record of the change will be `notes/lazy-stack-trim.md`.

## What was measured

A probe spawned procs whose body returns at once, in two modes:
- `seq`: one proc in flight, spawned and joined in turn;
- `batch`: 32 procs in flight, each joined by its own handle.

It was built at `7808b1e7`. `git diff 7808b1e7 5c45289c -- crates/wolf_rt` is empty, so the runtime is the same
source as this base. It ran pinned to one cpu and to four, on Linux x86-64. The figures are per proc:

| | seq, 1 cpu | seq, 4 cpus | batch, 1 cpu | batch, 4 cpus |
|---|---|---|---|---|
| cpu (µs), median of 3 rounds | 5.79 | 10.27 | 2.88 | 8.81 |
| spread of the rounds (µs) | 0.04 | 0.15 | 0.07 | 0.30 |
| `madvise` | 1.98 | 2.06 | 0.30 | 0.85 |
| TLB shootdowns received | 0 | 0.31 | 0 | 0.75 |

**Where the `madvise` calls come from.** Every one is the pool's idle trim. A worker that finds no work calls
`trim_own_stack` before every park (`crates/wolf_rt/src/task/pool.rs`, `worker_main`). That call releases, with
`madvise(MADV_FREE)`, the part of its stack more than 64 KiB below its parking frame. No other runtime code calls
`madvise`.

**Where the shootdowns come from.** A `madvise` that clears a page table entry in a multithreaded process must flush
that entry from the other cpus running it. The shootdowns are the only per-proc change to the memory map that the
counts show.

## The rule

**A worker trims its stack when it has stayed parked with no work for 50 ms, and never on a park that work ends
sooner.**

Stated as a check a reader can make:
- An idle worker parks with a 50 ms timeout.
- If the park lasted 50 ms or more by the clock, and the worker is still on the idle list (no spawn took it off),
  it trims once.
- It then parks with no timeout until work comes.
- A park that returns sooner trims nothing. That covers work arriving, a wake for the retire check, or a stale
  wake-up. The worker goes back to looking for work, and its next park starts a new 50 ms.
- A worker that leaves the pool trims as it leaves. That is an extra that retires, or a worker parked after a
  contained trap. Its stack goes back to the pool's store, and the store must not pin pages.

**Why 50 ms.**
- **One notion of idle.** It is the pool's existing retire window, the time after which the pool already judges an
  idle extra to be truly idle. Using it again gives the pool one such notion instead of two.
- **No busy trims.** Every load measured on this path re-wakes a worker within microseconds (the probe) or a few
  milliseconds (lobo's 32-client drives). A busy pool's workers therefore never trim, while a pool that goes quiet
  trims within 50 ms.
- **Nothing lost for memory.** `MADV_FREE` is lazy on Linux and macOS alike: the pages stay resident, and are
  counted, until the kernel reclaims them under memory pressure. Making them reclaimable 50 ms later than today
  changes no resident-memory reading taken without pressure.

**The cost.** An idle worker wakes once, 50 ms after it goes idle, to trim. That is one wake per worker per idle
period. It is not periodic: after the trim the worker sleeps with no timeout, as it does today.

**The clock.** The rule is one function, `idle_sleep`, over a clock and a park it is handed. The rows drive it with a
fixed clock, never with a sleep.

## Rows, red first

1. **`idle_sleep`, four cases at a fixed clock** (`pool.rs`, unit):
   - (a) work arrives at 49.999 ms: no trim;
   - (b) the 50 ms pass with no work: exactly one trim, then one untimed park;
   - (c) a wake-up at 10 ms with no work and no spawn: no trim, and the call returns;
   - (d) work arrives exactly as the 50 ms end: no trim.

   Through the same seam, today's rule trims in every case, so (a), (c) and (d) are red before the change and (b)
   is green.
2. **`busy_parks_make_no_madvise`** (`crates/wolf_rt/tests/idle_trim.rs`, its own pool, every unix host). 2,000
   batches of four times the pool's target of empty tasks, joined from the main thread.
   - It asserts that workers went idle: the runtime's own count of idle parks rises by at least 500. The last
     worker out of a batch finds nothing to do until the main thread spawns the next one.
   - It asserts that the runtime's own count of `madvise` calls does not move.
   - Before the change there is one `madvise` per idle park, since every park trims. After: 0.
   - A run in which the harness itself paused for 25 ms or more between two batches is discarded and retaken, up to
     three times, so a stalled runner cannot count as a trim the rule allowed.
3. **`an_idle_worker_trims_a_deep_stack`** (same file). One task touches 1 MiB of its stack, page by page, and
   records the range. The pool is then left idle.
   - On Linux, `/proc/self/smaps` for the mapping holding that range must show its committed pages (`Rss` minus
     `LazyFree`) fall to at most 512 KiB, within 5 s by a polled deadline.
   - On every unix host, the runtime's `madvise` count must rise within the same deadline.
   - This is the property that keeps the trim honest. It is green before the change (the trim is immediate) and
     must stay green after it (the trim comes 50 ms later).

**The plant.** One hunk: the trim removed from `idle_sleep`. Its red set must be exactly row 1(b) and row 3, and
nothing else.

## Predictions for the change, each with what falsifies it

The A/B takes the probe at this base (`7808b1e7`, the same runtime source) against the probe built at the branch
head, interleaved in one take, three rounds.

| | predicted at head | falsified if |
|---|---|---|
| A1 | `madvise` per proc at most 0.05 in all four cells | any cell above 0.05 |
| A2 | TLB shootdowns per proc at four cpus at most 0.05, in `seq` and in `batch` | either above 0.05 |
| A3 | cpu per proc falls in `seq` at one cpu (by 0.6–2.0 µs), `seq` at four (1.0–3.0 µs) and `batch` at four (1.0–2.5 µs), each by more than three times that cell's own round spread in the take | any of the three falls by less, or `batch` at one cpu rises by more than three times its spread |
| A4 | row 3 green at the head, on Linux and on macOS | red on either |

For `batch` at one cpu the base makes only 0.30 `madvise` a proc. Its predicted fall is 0.1–0.5 µs, which may not
clear three times its spread, so it is predicted only not to rise.

**Thread starts, futex calls and context switches per proc.** These are predicted unchanged within their trunk
spread. The trim is the only thing that moves, and it starts no thread and takes no lock.

The second A/B is lobo's four-cpu streamed cost a request (256 KiB) at trunk against the head. Predicted: down by
1–4 µs of 73.5. Falsified if it rises beyond the rig's per-round spread.

## What must not move, and why

**Gates and rows that read resident memory.** These are predicted unchanged on every host they run on:
- `checked_budget`, `cwd_region_lanes`, `for_binding_copy_lanes`, `map_pairs_walk_lanes` and
  `region_outer_write_lanes`, which read `wait4`'s `ru_maxrss`;
- `region_copyout_lanes`, which reads `smaps_rollup` and `VmHWM`;
- `large_region_resident`, which reads anonymous memory from `smaps_rollup`;
- `parked_tasks`, which reads `VmRSS` per parked task;
- `soak_residue`, which reads `VmRSS`, or `ps rss` on macOS;
- the `bench_t1` gate in `xtask`, which reads `VmHWM`.

The reasons:
- Today's trim is `MADV_FREE`, whose pages stay resident and counted until reclaimed under pressure. Trimming them
  50 ms later changes no reading of `VmRSS`, `Rss`, `Anonymous` or a peak.
- A trim releases only pages more than 64 KiB below a worker's parking frame. A program whose tasks never go that
  deep has nothing to release under either rule.
- The parked tasks in `parked_tasks` hold workers blocked in waits, not parked idle, so neither rule trims them.

Falsified by any of these rows failing, or by its `REPORT` reading moving outside its own spread at trunk. On macOS
the claim rests on `MADV_FREE` being lazy there too. If a macOS reading does move, it can move by at most the pages
the workers used more than 64 KiB below their parking frames.

**Start-up footprint gates** (`bench/startup.json`: syscalls over C, minor faults over C, text pages). These are
unchanged. `hello` starts no task, so it never runs the worker loop. Since #1171 the pool's worker half is not even
linked into a program that starts none.

**`wait_spawn_footprint`** (symbol counts). Unchanged: the change is inside the worker loop, reachable only through
the pool's start.

**Stack-overflow rows** (`crates/wolf_rt/tests/stack_overflow.rs`, its linux body, and the driver rows that read
`stack overflow in task`). Unchanged: the guard, the altstack and the report are untouched. The trimmed range lies
wholly inside the stack proper, above the guard.

**`main_stack_bounds`.** Unchanged: the main thread is not a worker and is never trimmed.

**Thread counts** (the fork rows' thread census, `thread_count`, `no_spawn`, `no_io`). Unchanged: the change starts
no thread.

**`pool_retire` and `pool_growth`.** Unchanged: the retire window and the retire rule are the same. A retiring extra
now trims as it leaves, instead of at the park before its window.

**The idle program's context switches** (`job_wait_lanes`, at most 5 in three seconds counted from 1.5 s after
start). Unchanged at 0. An idle worker's one trim wake comes 50 ms after it goes idle, long before the count begins,
and the worker then sleeps with no timeout.
