# Prediction: the net table lock leaves the socket syscalls

Committed on branch `net-table-lock` before any change to the runtime or any row, from wolf-lang
trunk `95e4053f` (0.2.42). Issue #1230. The record of the change is `notes/net-table-lock.md`.

## What the issue measured

On 0.2.41, lobo (an HTTP proxy written in wolf, one proc per proxied request) cost 51.0 µs of CPU a
request on one cpu and 171.5 µs on four, at about the same rate (16,244 and 17,312 requests a
second). An strace of 2,000 requests at 32 clients found 85,823 futex calls, 85,247 of them on one
address: 24.1 waits and 18.5 wakes a request. The stacks are the net builtins, `write_shim` and
`try_then_park`, through `Mutex::lock_contended`.

## The mechanism, by reading `crates/wolf_rt/src/net.rs` at the base

- The process's socket table is one `std::sync::Mutex<NetTable>` (`NET`, taken by `tbl()`).
- The non-blocking half of every call runs while that lock is held: the read in `read_shim`, the
  write and its deferred `TCP_NODELAY` in `write_shim`, the gathered writes, `write_some`, the
  accept with the new stream's posture, the dialed stream's posture, the listener's bind and
  posture, and the close of the descriptor.
- A call takes the lock twice before its first syscall answers: once for the park parameters, once
  for the attempt.
- Reading lobo's request path against this, one proxied request takes the lock about 17 times on the
  proc's side, with 8 syscalls inside it. The serving loop adds a few more. About 25 takes against
  24.1 measured waits a request means nearly every take contends: the lock is held for the length of
  a syscall, so two threads making socket calls at once queue on it.

The change: the table lock covers the lookup of a handle only. Each socket is held by a shared
entry; a call takes the lock once, clones the entry, releases the lock and makes its syscall on the
entry. It looks the handle up again after a park, so a close during a park is seen as before. A
close removes the handle under the lock, waits out any call still in its non-blocking syscall on that
socket, and only then closes the descriptor, so the descriptor is closed when `net_close` returns.

## Rows, and what each should show

1. `net_syscalls_under_table_lock`. Test builds count each socket operation made while the calling
   thread holds the table lock. A loopback pair on the shared table runs 1,000 round trips of
   16 bytes with listen, dial, accept, deadline and three closes.
   - At the base: about 4,008 on linux (4,000 reads and writes, the listener's and the dialed
     stream's posture, the accept, two deferred `TCP_NODELAY` writes, three closes) and one more on
     macOS, where the accepted stream's posture is a second call.
   - After the change: **0**. This is the gate.
2. `net_table_takes_per_ready_op`. Lock takes for one write and one read that do not park.
   At the base: 2 each. After: **1 each**.
3. `net_close_waits_out_an_in_flight_read`. A read is held inside its syscall on one thread while
   another thread closes the same handle. The close must return only after the read's syscall has
   finished and the descriptor is closed. The read must get its bytes, not a closed descriptor, and a
   read after the close must be `io`.
   - At the base: green, because the lock serializes the two calls.
   - After the change: green, by the wait.
   - The plant (below) makes it red.

The plant, on its own branch off the line: the close drops its own reference and returns without
waiting for the in-flight call. Row 3 must go red by name.

## What it should move

- lobo at four cpus and 32 clients:
  - CPU a request falls from 171.5 µs to 90 µs or less, and to 65 µs or less at 2 clients.
  - Futex calls on the table's address fall to at most 1 a request.
  - The most frequent futex address afterwards is the reactor's wait table or the task pool, at no
    more than 5 calls a request.
  - At one cpu the cost stays at 52 µs or less.
  - The rate at four cpus is no lower than 17,312 a second; a rise is expected, but the issue does
    not say how much the upstream and the load generator allow.
  - **Falsified if** the four-cpu cost is above 120 µs, the table's address is above 4 futex calls a
    request, the one-cpu cost is above 53 µs, or the rate falls below 16,500.
- den: no measurable change; its socket calls run on one thread, uncontended. **Falsified if** any
  den row moves by more than 0.1 %.
- pelt: no change; it makes no socket call. **Falsified if** any pelt row moves by more than 0.1 %.

## Not changed

No runtime entry, no ABI, no spec text. The file table (`fs.rs`) holds its own lock across its read
syscall in the same way. That is a separate issue and is not touched here.
