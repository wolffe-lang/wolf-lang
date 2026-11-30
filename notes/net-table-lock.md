# The net table lock covers the lookup only

Issue #1230. Branch `net-table-lock`, from wolf-lang trunk `18e5f900`. The prediction, committed
before any change, is `notes/net-table-lock-prediction.md`.

## What changed

The runtime's socket table (`NET` in `crates/wolf_rt/src/net.rs`) is one `std::sync::Mutex`. Until
this change, every shim made its non-blocking syscall while holding it:
- the read in `read_shim`, and the write and its deferred `TCP_NODELAY` in `write_shim`;
- both gathered writes and `net_write_some`;
- the accept, with the new stream's posture flag;
- the dialed stream's posture flag, and the listener's bind and posture flag;
- `net_port`, `net_nodelay` and `net_peer_cred`;
- the close of the descriptor.

Each parking call also took the lock twice before its first syscall answered: once for the park
parameters and once for the attempt. In a server whose tasks make socket calls at once, the threads
queued on that one lock for each other's syscalls.

Now:
- A table entry is shared (`Arc<Entry>`). The socket's deadline budget and its `TCP_NODELAY` state are
  atomics on the entry, and every syscall half is a method on the entry.
- A call takes the lock once (`lookup`), clones the entry, releases the lock, reads its park
  parameters off the entry and makes its syscall on it.
- The entry is held for one attempt's syscall and never across a park. After a wake the handle is
  looked up again (`attempt_entry`), so a close made during a park is the next attempt's `io`, as
  before.
- Binds, postures and dials run before the socket enters the table (`enter_listener`,
  `enter_stream`). The table lock is taken only for the insert.
- `net_close` removes the handle and makes the readiness-set removal under the lock, in the same order
  as before. With the lock released, it then waits out any call still in its syscall on that socket
  (`finish_close`) and closes the descriptor itself, so the descriptor is closed when `net_close`
  returns.
- An adopted descriptor stays in the adopted set until it is closed, so a second adopt of a number
  that is still open is `io`, as before.
- A holder never takes the table lock while it holds an entry, so a close that waits on a holder can
  never wait on itself.

What still works under the lock, on purpose:
- `net_adopt_listener`, which checks and marks the adopted set;
- the readiness-set and spawn maps (`dup_of`, `with_raw`, `raw_fds_of`);
- `net_wait`'s handle-to-descriptor map;
- a close's readiness-set removal.

Each is ordered against a close by the lock. None runs once per request in a server.

Trunk `18e5f900` added the until byte pair (`net_read_bytes_until`, `net_write_bytes_until`) and the
address-list dial (`net_connect_addrs_within`, `net_connect_addrs_until`) with the old pattern. They
are moved onto the same path in their own commit, and the first row covers them.

## Rows

All three are unit rows in `net.rs`, on the shared table through the shims. Test builds carry a
witness: per thread, the table lock takes, whether the lock is held, and each socket operation made
while it is (every syscall on a socket of the table, the binds and the close of a descriptor). Per
entry, a serial whose drop follows the socket's. A one-shot hold can stop a read inside its syscall
half.

1. `net_syscalls_under_table_lock`: socket operations made while the calling thread holds the lock.
   The row runs 1,000 round trips of 16 bytes, with listen, port, dial, accept, deadline, a gathered
   write, a one-send write, the until byte pair, an address-list dial and five closes.
   - At the original base `95e4053f` (macOS arm64, before the until pair and the address-list dial
     existed): **5,995**.
   - That is more than the prediction's "about 4,008", because on macOS many reads find `WouldBlock`
     first and their retry also ran under the lock.
   - **Gate: 0.**
2. `net_table_takes_per_ready_op`: lock takes for one write and one read that do not park. At the base:
   **(2, 2)**. **Gate: (1, 1).**
3. `net_close_waits_out_an_in_flight_read`: a read is held inside its syscall on one thread while
   another thread closes the handle.
   - The descriptor must stay open while the read is in its syscall, and the read must answer from its
     own socket.
   - `net_close` must return only after the descriptor is closed and after the read was released.
   - The handle must be `io` afterwards.
   - Green at the base, where the lock serialized the two calls. Green after, by the wait.

The plant, on its own branch off the green head: the close drops its own reference and returns
without waiting out the call in its syscall. Row 3 goes red by name.

The red counts at the new base, the green record, the plant's record and the full gauntlet are in the
pull request's evidence index.

## What it should move, and what was not measured here

- No server was measured. The predictions for lobo's cost at one, two and four cpus, and for futex
  calls on the table's address, are in the prediction note with their falsifiers. They are to be
  measured on a Linux host with lobo built against the base and against this head.
- macOS was the only host for the unit rows' red. Linux and Windows run them in CI.
- The file table (`crates/wolf_rt/src/fs.rs`) holds its own lock across its read and write syscalls
  and across the `_at` calls. That is a separate issue and is not changed here.
