# Prediction: skip the notify that wakes nobody

This prediction was committed on branch `proc-wake-nobody`, from wolf-lang trunk `68c19b99`, before any change to the
runtime or any row. Issue #1249, step 4. The record of the change will be `notes/proc-wake-nobody.md`.

Stamped 2026-12-01 10:23Z (read from `date -u` at the commit).

## Where the wasted wakes are

On Linux, std's futex condvar makes `notify_all` a `FUTEX_WAKE` of `i32::MAX` every time, whether or not anyone waits.
After step 3, a proc's teardown makes two such wakes:
- **The proc scope's last child.** `ScopeInner::child_done` notifies when `live` reaches 0. Nothing waits on a proc
  scope's condvar: its only `join` caller was the reaper, which step 3 removed, and its `wait_cancelled` waiters are its
  own tasks, all done by then.
- **The publish.** The exit sequence notifies the proc's condvar. Only `kill`, a dying proc waiting out the procs it
  owes, and the root's death wait on it. `join` waits on a monitor channel instead.

**Measured before this prediction.** A witness-only take on the step-3 head `8356045e` counted every futex wake with
its stack, on Linux x86-64. Its runtime is the same source as this branch's base. Each proc made exactly 1.000
waiterless wake-all at each of the two sites, in both of the probe's modes, at one cpu and at four. The two sites
made 100% of all waiterless wake-alls. Nothing else made any.

## The change

**A sleeper count under each condvar's own lock.**
- `ScopeState` and `ProcSt` each get `sleepers: u32`.
- Every wait on those two condvars increments the count before it calls `cv.wait` (or `wait_timeout`), and decrements
  it after waking, all under the lock. On the scope that is `join` and `wait_cancelled`; on the proc,
  `wait_exited` and `wait_exited_unless_killed`.
- `child_done` notifies at `live == 0` only when the scope's count is above 0, and the publish only when the proc's is.
- Every other wake is unchanged: `cancel`'s, the parked registry's, and every other condvar's.

**Why no wake can be lost.** The waiter's predicate check, count increment and entry into `cv.wait` form one critical
section. The waker's predicate change, count read, decision and `notify_all` form another, on the same mutex. A mutex
orders its critical sections totally:
- **if the waker's section comes first,** the waiter sees the change and never sleeps;
- **if the waiter's section comes first,** the waker reads a count of at least 1 and notifies.

`cv.wait` registers the waiter before it releases the lock. So no waiter can arrive between the waker's count read and
its decision.

The repo has no model checker (no loom, shuttle, kani or miri). Its deterministic scheduler interleaves only at
schedule points, never inside a critical section, so the argument rests on the mutex. A deterministic row forces each
order.

**Commits, in order:**
1. this prediction;
2. the count, kept but not yet read. Every wake is still unconditional, so behaviour is unchanged;
3. the rows, with a `cfg(test)` wake count at each of the two sites and a seam that holds a thread before it takes a
   lock;
4. the change: the two wakes read the count;
5. the CHANGELOG entry.

## The rows

All of them are in the test module `task::proc::wake_rows`.

| row | at commit 3 (no gate) | at the head |
|---|---|---|
| `a_proc_no_one_waits_on_makes_no_wake`: in a re-executed copy of the test binary running this row alone, 100 procs that return at once, each monitored and its reason received; both sites' wake counts read 0 | **red**: 100 at the scope site and 100 at the publish | green |
| `a_waiter_racing_the_exit_is_always_woken`: 5,000 kills racing a proc's normal exit, and 5,000 scope joins racing their one child; all return within 30 s | green | green |
| `both_orders_of_the_wake_decision_wake_the_waiter`: each site, each order forced. **Waiter first:** the waiter is shown asleep with a count of 1, then the waker runs, and the waiter returns. **Waker first:** the waiter is held before it takes the lock, the waker finishes, the waiter is released and returns. Each within 10 s. | green | green |

Every existing join, kill, monitor, link and must-join row must not move, on every platform the full matrix runs.

## The plants

| plant | one hunk | predicted red |
|---|---|---|
| `plant-step4-uncounted-join` | the scope's `join` does not count itself | `both_orders_of_the_wake_decision_wake_the_waiter`, the scope site's waiter-first order (deterministic: the count never reads 1); `a_waiter_racing_the_exit_is_always_woken`, its scope half by its deadline |
| `plant-step4-uncounted-kill` | `wait_exited_unless_killed` does not count itself | the same two rows, at the proc site and in the kill half |
| `plant-step4-ungated-publish` | the publish notifies unconditionally | `a_proc_no_one_waits_on_makes_no_wake`: the publish count reads 100, the scope count 0 |

A plant's run takes only the `wake_rows` module. A plant that loses a wake hangs any join or kill that sleeps, so the
rest of the suite would hang rather than fail.

## The cost

**The setup.**
- **Probes:** the proc probe from #1249 (`seq`: one proc in flight; `batch`: 32), built at base (`68c19b99`) and at
  the head. Both are built from the same trunk link line.
- **The A/B:** both run in one take on Linux x86-64, pinned to one cpu and to four, three rounds, the sides interleaved.
- **Wakes:** then the wake count by stack, on each probe.

| | prediction (head minus base, per proc) | falsified if |
|---|---|---|
| F1 | futex calls (traced, `-c`) fall by 1.6 to 2.4 in every cell | any cell falls by less than 1.0 or more than 3.0 |
| F2 | at the head, the two sites make no wake in any cell: at most 0.05 a proc each | above 0.1 for either site in any cell |
| F3 | the channel's waking wakes are unchanged, within 0.1 a proc in every cell | moved by more than 0.2 in any cell |
| F4 | cpu at one cpu falls by 0.1 to 0.8 µs in both modes; at four cpus no rise beyond three of base's spreads | a rise beyond three spreads in any cell, or a fall above 1.2 µs at one cpu |
| F5 | voluntary switches within 0.15 of base in every cell; untraced thread starts stay 0 | outside 0.15, or any thread start above 0.002 |

**Reported, not gated:**
- wall time in every cell;
- the cpu change against three spreads in each cell. At four cpus I expect the fall to sit inside three spreads.

**Other hosts are not measured.** The saving is a Linux syscall. The rows run everywhere.
