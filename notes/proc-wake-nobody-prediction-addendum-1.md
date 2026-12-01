# Step 4 (wolf-lang#1249), addendum 1: what the stack trace does to F3, stated before `wakes-head2`

Stamped 2026-12-01 11:17Z (read from `date -u`), before the rerun of the head's wake count.
The prediction (`notes/proc-wake-nobody-prediction.md`) is not edited; this adds to it.

## What the stopped take showed

- `wakes-head` stopped in its dry on the rig's `named` control. At the head, in `seq` at one cpu, the 600-proc run made
  only 4 wake-alls in all, 3 of them named. The base made about 1,800 in the same cell: the scope's wake, the
  publish's, and the joiner's channel wake, one each a proc.
- The step-4 change removes the first two. The third, the joiner being woken on its monitor channel, also vanished
  **under the stack trace**.
- **Why, as I read it:**
  - `strace -k` stops the main thread at its wake of the worker, for as long as it takes to unwind main's stack.
  - At one cpu the worker then runs.
  - At the base, the worker's path to the delivery made two futex calls, the scope's and the publish's wakes. It
    stopped at each, and main got the cpu back, registered on the channel and slept.
  - At the head the worker has no futex call left before the delivery. So it delivers first, and main never sleeps.
- **Why I read it as the trace, not the runtime:**
  - untraced voluntary switches in `seq` at one cpu are unchanged in the A/B (1.996 → 1.998);
  - under the lighter `strace -c`, futex calls in that cell fell by exactly 2.00 (6.995 → 4.999). The joiner's wait
    and its channel wake were still there.

## What I expect from `wakes-head2`

- **F2 holds:** the scope site and the publish make no wake at the head.
- **F3** (the channel's waking wakes unchanged within 0.1 a proc) **is confounded in `seq`** under the stack trace.
  At one cpu I expect it to read far below the base's 1.000, and so falsified by its own test. At four cpus the
  worker runs on another cpu and the effect should be smaller. I will score F3 as its test reads, and report the
  trace's part beside it, not in its place.

## The rig change

`rig/wakes.py`'s `named` control now:
- requires, in every run, that some futex call names a runtime frame. A stripped probe is still red by name.
- judges the 90% named share of wake-alls only in a run that makes at least 20. A run with fewer is reported on a
  `CONTROL named:` line.

Nothing in the measure or the classing changed.
