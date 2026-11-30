# Prediction: a bounded resolver, a numeric multi-address dial, and absolute-end byte waits

Written before any change, at trunk `f1d07efa` (the v0.2.42 release commits not yet on trunk).

## The builtins

```text
net_resolve(name: str, within_ms: int) -> List[str] ! {invalid, not_found, timeout, io}
net_resolve_until(name: str, until_ms: int) -> List[str] ! {invalid, not_found, timeout, io}
net_connect_addrs_within(addrs: List[str], port_number: int, within_ms: int)
    -> int ! {invalid, refused, unreachable, timeout, unsupported, io}
net_connect_addrs_until(addrs: List[str], port_number: int, until_ms: int)
    -> int ! {invalid, refused, unreachable, timeout, unsupported, io}
net_read_bytes_until(fd: int, max: int, until_ms: int) -> List[byte] ! {closed, timeout, io}
net_write_bytes_until(fd: int, data: List[byte], until_ms: int) -> () ! {closed, invalid, timeout, io}
```

`until_ms` is a reading of the clock `time_now_ms` reads, from the same process-local anchor, never Unix time. The
`_within` and `_until` forms of each pair share one engine that holds one absolute end; `_within` makes the end from
`now + within_ms` after validating `within_ms > 0`, `_until` validates its other arguments first and answers
`timeout` before any lookup, dial, read or write when the end has already passed. `unreachable` is a new row tag,
wire code 12. Existing builtins, their rows, their codes and their callers do not change.

Semantics, in short (the clauses carry the whole of it):

- **Resolve.** Synchronous and bounded, through the host resolver with the same hints `net_connect` uses (any
  family, stream sockets, no flags). Numeric literals are parsed by the host's numeric parser and never reach the
  resolver. `invalid` before any lookup: an empty name, a NUL, more than 253 bytes (a trailing dot counts), a
  bracket, a `%` (scoped addresses are not served), a `:` in a name that is not an IPv6 literal (a port is not
  resolver input). Answers: unique numeric addresses in the resolver's order, first occurrence kept, IPv4 dotted and
  IPv6 in RFC 5952 text. `not_found` for no such name or no usable address; a temporary or server failure
  (`EAI_AGAIN`, `EAI_FAIL`, SERVFAIL, a refusing server) is `io`, never `not_found`. No cache, no TTL.
- **Workers.** At most four lookups in flight per process, no queue: a fifth answers `io` at once and starts
  nothing. Each lookup runs on its own detached thread holding one slot until the host returns; a timed-out caller
  drops its end of a one-request channel, so a late answer is freed and can reach no later request. Process exit
  never waits for a lookup. A lookup the host never returns holds its slot for good, which bounds the damage at four.
- **Dial.** Numeric addresses only, all validated before any dial: a non-empty list, a port in 1..65535, each
  address an IPv4 or IPv6 literal with no brackets, scope or NUL. One absolute end covers every attempt; each
  attempt is given what is left, and a failed attempt is closed before the next. The first success before the end
  wins, and a success that completes after the end is closed and answered `timeout`. A `timeout` from an attempt
  (the end, or the kernel's own connect timeout) answers `timeout` at once. An address of a family the host does not
  have is skipped; if every address is one, `unsupported`. When every other address fails before the end: `io` if
  any failed for another reason, else `unreachable` if any was a host or network unreachable, else `refused`.
- **Byte waits.** The read answers at most `max` bytes, waiting until data, the peer's end, or the earlier of the
  absolute end and the socket's own armed budget (`net_deadline`), which it reads and never changes. The write
  drains the whole list against the same earlier end and answers `timeout`, not `io`, when it fires; bytes may have
  been sent before that. A spurious wake or an interrupted wait re-parks against the same end.

## Rows

Driver lanes (checked, native, release; `crates/wolf_driver/tests/net_resolve_lanes.rs`):
resolve-literals-no-query, connect-address-validation, connect-refused-name, connect-budget-shared,
deadline-clock-domain, deadline-already-expired, deadline-read-write-sequence, deadline-write-timeout-typed,
deadline-relative-budget-compose, connect-legacy-den-lobo, deadline-legacy-den-lobo.

Runtime unit rows over an injected lookup, dial or wait (`crates/wolf_rt`, mirrored in `crates/wolf_mem` for the
checked machine): resolve-worker-cap, resolve-temporary-not-negative, resolve-budget-silent, resolve-host-order,
connect-error-aggregate, connect-budget-shared, connect-unreachable-name, deadline-eintr-ready-race.

A container leg on Linux, with a row-local hosts file and resolver configuration pointing at a loopback stub
server, runs resolve-host-order, resolve-localhost-special, resolve-not-found, resolve-temporary-not-negative,
resolve-budget-silent, connect-refused-name's lookup leg and connect-unreachable-name's routed leg. macOS resolves
no name in any row: its system resolver cannot be given a row-local configuration, so it runs these through the
injected lookup only. PAX runs the same container-shaped legs on a disposable image.

Plants, one commit, one file, one hunk each, off the line: the budget reset for each address (red:
connect-budget-shared); a temporary resolver failure mapped to `not_found` (red: resolve-temporary-not-negative);
a fifth lookup admitted (red: resolve-worker-cap); a fired write timer flattened to `io` (red:
deadline-write-timeout-typed).

## Numbered prediction

1. The six signatures and the new tag type-check and lower with no change to an existing builtin, row, wire code or
   runtime symbol; `RT_SYMBOLS` grows by exactly six and the prelude by six functions. Falsifier: any existing pin
   other than those counts changing.
2. A fifth concurrent lookup answers `io` in under 5 ms and creates no thread; four stalled lookups leave the
   process's exit under 1 s. Falsifier: a fifth worker, a queue, or an exit that waits.
3. NXDOMAIN and a no-address answer give `not_found`; SERVFAIL, a refusing server and a resolver timeout give `io`,
   on glibc and on musl. Falsifier: a temporary failure answered `not_found`, or NXDOMAIN answered `io`.
4. A resolver that never answers ends `net_resolve` at `timeout` within `within_ms + 50` ms, and its late answer
   reaches no later request.
5. Two held addresses spend one budget: total under 1.2 x `within_ms`. With the budget reset per address it is
   about 2 x.
6. An `until` read from `time_now_ms` fires no earlier than the end and at most 25 ms after it natively, 50 ms on
   the checked machine, on macOS arm64. An already-expired call reads no byte, writes no byte, and dials nothing.
7. A peer that never drains makes `net_write_bytes_until` of 8 MiB answer `timeout`, never `io`, on macOS and Linux.
8. lobo's and den's call shapes over the existing builtins compile and replay unchanged.
9. The largest step of the TLS client that cannot be interrupted is one P-384 ECDSA verification. wolf-std's own
   cost table measured 25.8 ms for it on Linux x86-64 in the default build (8.3 ms with `--release`). On macOS
   arm64 I predict a median of 12 to 30 ms and a worst of at most 45 ms over 160 calls in the default build; on
   Linux at most 50 ms; X25519 and the opening of a 16 KiB ChaCha20-Poly1305 record each below it. The bound a
   timeout claim may publish is the measured worst on Linux, macOS and PAX, default and release builds, plus a
   stated margin, never this prediction. Falsifier: any single call over 50 ms on an idle host in the default
   build, or another primitive being the largest.
