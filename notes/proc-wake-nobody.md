# Record: skip the notify that wakes nobody

Issue #1249, step 4. The prediction is `notes/proc-wake-nobody-prediction.md`, committed at `180a1595` before any change
or row. The branch is `proc-wake-nobody`, cut from trunk `68c19b99`; the recorded head is `19d5067a`.

## What changed

**The two wakes on the proc path.** A proc's teardown used to make two `notify_all`s that woke nobody:
- the proc scope's last child, in `ScopeInner::child_done` when `live` reaches 0;
- the publish, in the exit sequence.

On Linux each is a futex system call whether or not anyone sleeps.

**The change.**
- Each scope and each proc counts the threads asleep on its condvar. A waiter counts itself under the lock before
  `cv.wait` and uncounts after waking: the scope's `join` and `wait_cancelled`, and the proc's `wait_exited` and
  `wait_exited_unless_killed`.
- The two wakes are made only when that count is above 0.
- Every other wake is unchanged: `cancel`'s, the parked registry's, and every other condvar's.

**Why no wake is lost.** The waiter's predicate check, count and `cv.wait`, and the waker's predicate change, count
read and `notify_all`, are two critical sections on one mutex, so one runs wholly before the other. If the waker's
runs first, the waiter sees the change and does not sleep. If the waiter's runs first, the waker sees a count of at
least 1. The repo has no model checker, so a row forces each order.

**Commits:**

| commit | what |
|---|---|
| `180a1595` | the prediction |
| `b6a68a64` | the count, kept but not yet read; every wake still unconditional |
| `ffaefcde` | the rows in `task::proc::wake_rows`, with test-only wake counters and a hold before a waiter takes its lock |
| `4c8ce6a0` | the change: the two wakes read the count |
| `19d5067a` | CHANGELOG |

**One fix before any push.** The first local run of the rows commit failed clippy's `items_after_test_module`: the
test-only seam module sat before real items in `scope.rs`. The commit was amended to move the module to the file's
end, the same lines in another order, and the two commits after it were replayed. No pool take used the earlier
commits, and none was pushed.

**The row design, against the prediction.** The waiter-first order is forced by holding the waker's body on a channel
until the waiter shows a count of 1. Only the two waiter-side holds (a scope's `join` and `kill`'s wait) were needed,
so there is no waker-side hold.

## The rows

| row | at `ffaefcde` (no gate) | at the head |
|---|---|---|
| `a_proc_no_one_waits_on_makes_no_wake` | **red**: `WAKES scope=100 publish=100` | green |
| `a_waiter_racing_the_exit_is_always_woken` | green | green |
| `both_orders_of_the_wake_decision_wake_the_waiter` | green | green |

**The same on both machines.**
- On macOS AArch64: at the count-only commit `b6a68a64`, every runtime row is green and clippy is clean, so the count
  alone changes no behaviour.
- On Linux x86-64: at base and at the head, every runtime row is green (429 and 432 library rows) and so are the
  driver's proc, must-join, fork, conc and no-spawn lanes. Clippy is clean at the head.

| plant | hunk | red, on both machines |
|---|---|---|
| `plant-step4-uncounted-join` `035488b3` | the scope's `join` does not count itself | "the join asleep with a count of 1 never happened", and the race's scope-join half missed its 30 s deadline |
| `plant-step4-uncounted-kill` `a327d0a7` | `kill`'s wait does not count itself | "the kill asleep with a count of 1 never happened", and the race's kill half missed its deadline |
| `plant-step4-ungated-publish` `09cc27b8` | the publish notifies unconditionally | `WAKES scope=0 publish=100` |

Each plant turned red exactly its predicted set.

## The witness and the base's wakes

Each futex wake was counted with its stack, on Linux x86-64:
- at the step-3 head `8356045e`, before the prediction;
- again at this branch's base `68c19b99`.

Each proc made exactly 1.000 waiterless wake-all at the scope's last child and 1.000 at the publish, in every cell.
Those two sites made 100% of all waiterless wake-alls.

## The cost

The probes were built at base `68c19b99` and at the head `19d5067a`, with the same trunk link line. They ran on Linux
x86-64, pinned to one cpu and to four, three rounds, the sides interleaved. Thread starts are counted untraced, and the
wakes by stack.

| per proc | `seq`, 1 cpu | `seq`, 4 cpus | `batch`, 1 cpu | `batch`, 4 cpus |
|---|---|---|---|---|
| futex (traced, `-c`) | 6.995 → 4.999 | 4.098 → 2.079 | 3.197 → 0.170 | 2.826 → 0.793 |
| cpu (µs) | 3.61 → 3.40 | 5.59 → 5.48 | 1.75 → 1.60 | 5.72 → 5.49 |
| three base spreads (µs) | 0.57 | 2.19 | 0.11 | 0.39 |
| voluntary switches | 1.996 → 1.998 | 1.567 → 1.987 | 0.309 → 0.345 | 0.485 → 0.485 |
| thread starts (untraced) | 0 → 0 | 0 → 0 | 0 → 0 | 0 → 0 |
| wake-alls at the scope site / publish (stack-traced) | 1.000 / 1.000 → 0 / 0 | 1.000 / 1.000 → 0 / 0 | 1.000 / 1.000 → 0 / 0 | 1.000 / 1.000 → 0 / 0 |
| the channel's waking wake-alls (stack-traced) | 1.000 → 0.000 | 1.000 → 0.131 | 0.350 → 0.000 | 0.161 → 0.002 |
| wall (µs) | 3.63 → 3.42 | 4.23 → 4.37 | 1.74 → 1.60 | 1.75 → 1.71 |

**Scored as each test reads:**

| | predicted | measured | verdict |
|---|---|---|---|
| F1 | futex falls 1.6 to 2.4 in every cell; falsified below 1.0 or above 3.0 | falls 2.00, 2.02, 3.03, 2.03 | **falsified** in `batch` at one cpu, by 0.03 |
| F2 | the two sites make no wake at the head | 0.000 at both, every cell | **held** |
| F3 | the channel's waking wakes unchanged within 0.1; falsified beyond 0.2 | fell 1.000, 0.869, 0.350, 0.159 | **falsified** in three cells |
| F4 | cpu falls 0.1 to 0.8 µs at one cpu; no rise beyond three spreads at four | falls 0.21 and 0.15 at one cpu; falls 0.11 and 0.22 at four | **held** |
| F5 | voluntary switches within 0.15; thread starts 0 | thread starts 0 everywhere; voluntary switches +0.002, +0.420, +0.036, 0.000 | **falsified** in `seq` at four cpus |

### The misses, and the trace's part in each

**F3: mostly the trace.** Addendum 1 (`notes/proc-wake-nobody-prediction-addendum-1.md`, stamped 11:17Z before the
rerun that measured F3, committed verbatim after it) predicted this.
- Under `strace -k`, a futex call stops its thread for the length of a stack unwind.
- At the base, the worker's path to the delivery made two futex calls, the two removed wakes. While it was stopped
  at them, main got the cpu, registered on the monitor channel and slept, and the delivery then woke it.
- At the head that path has no futex call. So under the trace the worker delivers before main sleeps, and the
  channel's wake is never needed. The stack-traced waits a proc fall with it: 2.907 → 1.026 in `seq` at one cpu.
- **Untraced, the joiner still sleeps.** Voluntary switches in `seq` at one cpu are 1.996 and 1.998. Under the
  lighter `strace -c`, futex in that cell fell by exactly the two removed wakes (2.00).
- So the instrument, not the runtime, removed the channel's wakes. F3 cannot be read under this trace.

**F1, one cell: likely the trace again.** In `batch` at one cpu, futex fell by 3.03: the two removed wakes and about
one more.
- `strace -c` also stops every traced call, more briefly. The base's `batch` joins sleep on the channel 0.35 times a
  proc, and the stack-traced counts show those sleeps vanishing under a trace at the head.
- Untraced voluntary switches in that cell did not fall (0.309 → 0.345).
- I read the extra fall as the same trace effect, smaller. That is an inference, not a measurement.

**F5, one cell: real, and the trace has no part.** Voluntary switches are counted untraced. In `seq` at four cpus they
rose 0.42 a proc, and wall time rose 0.14 µs, while cpu fell.
- It matches what step 1 found when it removed a syscall from the worker's idle path. A worker that finishes its
  teardown sooner goes to sleep sooner, so the next spawn more often finds it asleep and must wake it.
- In the other three cells switches moved by at most 0.04.

**Reported, not gated.**
- In `batch` at four cpus, `madvise` rose 0.117 → 0.583 and TLB shootdowns 0.699 → 0.820 a proc. These are the
  idle trim on trunk, which trims at every park, met more often by workers that now go idle sooner.
- In `seq` at four cpus, function-call interrupts fell 0.735 → 0.122.

### The rig, changed between takes

The first head wake take stopped on the rig's `named` control, before measuring. That control asked that 90% of a
run's wake-alls carry a runtime frame, to catch a stripped probe. At the head, a run makes only 2 to 19 wake-alls in
all, because the per-proc ones are gone, and one of them has no runtime frame. A share of so few cannot be judged.
- **The new rule:** every run must have futex calls that name a runtime frame, and the share is judged only in a run
  with at least 20 wake-alls.
- **What stayed the same:** the measure and the classing.
- **The manifests:**
  - the rig took the witness, the rows, both builds, the A/B, the base's wakes and the first head attempt under
    `rig.list` sha256 `31448575fa8b7b7d2122ec8436bf9bcad4ee6a638ee60dee923b403bd3e1d420`;
  - the head's wakes and both thread-start takes ran under `ce3489fc01990c205547b3f82b7ee474f7a603698ec927818af0a6d9e8b63fe1`.

## Evidence

**Linux x86-64**, kernel 7.2.4, an Ubuntu 24.04 image with glibc 2.39 and Rust 1.97.1. Every step's marker is 0
except the stopped first head wake take.

| archive | sha256 |
|---|---|
| the witness | `afabe01b611725ce7efff68aa93c296137233fd55eb7e89bec8eb8d36aadb336` |
| the first takes, through the stopped one | `ae64384f14adf5f48202a170df01ea24758eb9f055a0e237e1898d60040cdfd9` |
| every take, the rerun included | `eb65f169d6d22e0395044b605b406f8570ae49c8fedf55a6ff4fb19b041b3f19` |

In the last archive:

| file | sha256 |
|---|---|
| rows at all six labels | `b9a9f617377cc8de149d337d224cf69e80a53585677b97b6039732bca5d0d854` |
| `a_proc_no_one_waits_on_makes_no_wake` red at `ffaefcde` | `5b42da2ed0bfd5da1006cf6df02cbaf730bdc31aac5fcaf5b9553fe02f15c7d6` |
| uncounted-join plant | `487d228b3f33ed364e1101607fb55aa2815c5b21bf9884174b4ada0752a7bf22` |
| uncounted-kill plant | `740454bc1fe225f00d2a5e0c827e5a90da61a6d57b98a55b01c16380a385595a` |
| ungated-publish plant | `4b6ec62e26a2503a044751b085846464e56943619f91c4c4debf606ae98e0a2d` |
| the A/B | `8eb6d8b942202d8ec6ef43ef26a923c48a3a1d31d412834706f6fe16b0e6e7e4` |
| the base's wakes | `03e959f4289fba8299874f42fa74a1515e7c3a048ecdac97494be92d72aa128d` |
| the stopped head wake take | `8d24284c368c3cc4a369b7477ea1bb1beda6f7948b6cc5d9b76a0077f4ca9c2a` |
| the head's wakes | `8fcd0cdbfd5e58ee3cc35878d09c3e81a73029a074e4417e3bfeebe29c7e79a6` |
| thread starts, base | `a04f734a3de79ff86682b59548c7cc4f8822485f8dbfbe4a695cb94289d4b748` |
| thread starts, head | `c1900e172fa8aeb48a8098998b6a8020b98aac965e1cdedf47888f134801298c` |

**macOS AArch64:**
- the count-only commit: run output sha256 `50ec05da25ce6db70f02b15afc021c7eb5d9109cfc6200e1429c251d37d00bf3`. The
  same run also took the superseded commits and found the clippy defect.
- the rows commit, the head and the plants: run output sha256
  `37df943a9834400d4059c4049065c8ff77538d7b6037651cb5d9a1eb839b7572`.
