# A bounded resolver, a numeric dial with one end, and absolute-end byte waits

Footprint: cross-cutting (`spec/`, the runtime ABI: six runtime symbols and a wire code)

A client that promises a connect timeout and a whole-operation timeout needs three things the runtime did not
have: a name lookup that ends inside a bound and keeps its failure classes apart, a dial over numeric addresses
that spends one end across every attempt and says why the last one failed, and byte reads and writes that wait
against an absolute end rather than a budget renewed on every call. `net_connect_within` (wolf-lang#1146) bounds
the dial but not the lookup in front of it, and `net_deadline` is a per-call budget that a slow peer renews with
every byte.

The prediction was committed first, at `7f2132f0` (`notes/bounded-resolve-and-deadlines-prediction.md`).

## The surface

```text
net_resolve(name: str, within_ms: int) -> List[str] ! {invalid, io, not_found, timeout}
net_resolve_until(name: str, until_ms: int) -> List[str] ! {invalid, io, not_found, timeout}
net_connect_addrs_within(addrs: List[str], port_number: int, within_ms: int)
    -> int ! {invalid, io, refused, timeout, unreachable, unsupported}
net_connect_addrs_until(addrs: List[str], port_number: int, until_ms: int)
    -> int ! {invalid, io, refused, timeout, unreachable, unsupported}
net_read_bytes_until(fd: int, max: int, until_ms: int) -> List[byte] ! {closed, io, timeout}
net_write_bytes_until(fd: int, data: List[byte], until_ms: int) -> () ! {closed, invalid, io, timeout}
```

The clauses are `[os.net.resolve]`, `[os.net.connect.addrs]` and `[os.net.io.until]`; the host table counts 203.
`unreachable` is a new mark and wire code 12. Nothing existing changes: every earlier builtin, row, code and runtime
symbol is as it was, and `connect_legacy_den_lobo` and `deadline_legacy_den_lobo` replay lobo's and den's shapes
over the existing builtins with the same output before and after.

Decisions, each as implemented:

- Each pair is one engine with one absolute end. `_within` makes the end from `now + within_ms` and refuses zero or
  less as `invalid`; `_until` takes a reading of `time_now_ms`'s own clock, checks its other arguments, and answers
  `timeout` before any lookup, dial, read or write when that end has passed. The `_until` forms exist so that
  validation comes before the expiry check without a second validator in the library.
- The resolver uses `getaddrinfo` directly on unix, so a missing name and a temporary or server failure stay apart
  (`not_found` against `io`); std's lookup reports both as one error. Numeric literals use `AI_NUMERICHOST`, so no
  resolver is ever asked for one.
- Four lookups per process, no queue, a detached worker per lookup and a one-answer channel per request. A fifth
  lookup is `io` at once; a timed-out caller drops its channel, so a late answer is freed by its worker; nothing
  joins a worker, so exit never waits. A lookup the host never returns holds its slot for good.
- A `timeout` from one dial attempt, the end or the kernel's own connect timeout, answers `timeout` at once, as the
  approved contract states ("Kernel ETIMEDOUT during an attempt is timeout even if other addresses remain").
  Otherwise the aggregate is `io` over `unreachable` over `refused`, and `unsupported` when every address is of a
  family the host does not have.
- The byte pair waits against the earlier of the end and the socket's armed budget, taken once at entry, and never
  changes the budget. A park that wakes early re-parks against the same end. A fired write is `timeout`.
- The checked machine carries the same rules by hand (`crates/wolf_mem/src/net_resolve.rs`), with its own four
  slots and its own clock anchor; `crates/wolf_driver/tests/net_resolve_parity.rs` pins every table of the two.

## Forbidden

- Changing any existing builtin, row tag, wire code, runtime symbol or caller.
- Resolving a public name or dialling off loopback in any row. Name resolution through a resolver runs only in a
  `--network none` container with its own hosts file, resolver configuration and name server; macOS resolves no
  name in any row, because its system resolver cannot be given a configuration of the row's own. The one dial off
  loopback, to the documentation address `192.0.2.1`, is answered by the kernel of a container with no route.
- A row that waits without a bound: every driver row has a 60 s limit and kills its child past it.

## Inputs, verified

- wolf-lang trunk `f1d07efa`, the v0.2.42 release commits not yet on it; rust 1.97.1 as pinned.
- The approved surfaces: wolf-lang#831's resolver, and the library's `resolve`, `connect_addrs_within` and the
  `_until` forms over these builtins.
- lobo's and den's call shapes over the existing builtins, at their trunks, copied into the two legacy rows.

## Prediction

Nine numbered claims, in the prediction file. Measured against them in the evidence below.

## Evidence index

Records and their `END` lines are in the pull request.

Two layers. The runtime and checked-machine unit rows inject the lookup and the dial, so they run on every host.
The container rows (`crates/wolf_driver/tests/net_resolve_container.rs`) resolve through the C library's own
`getaddrinfo` in a throwaway `--network none` linux container with the row's hosts file, resolver configuration
and a name server on loopback of the row's own, and compare each machine's answer with what `getaddrinfo` answers
in the same container; they run in the hosted Linux job, which requires them. macOS resolves no name in any row.

| row | where | macOS arm64 | Linux x86-64 | PAX |
|---|---|---|---|---|
| resolve-literals-no-query | runtime unit, driver lanes | run | gauntlet | image |
| resolve-host-order | runtime unit (injected); container | unit run; container not run | unit: gauntlet; container: hosted CI | not run |
| resolve-localhost-special | container | not run | hosted CI | not run |
| resolve-not-found | container | not run | hosted CI | not run |
| resolve-temporary-not-negative | runtime and checked unit, parity; container | unit run | unit: gauntlet; container: hosted CI | not run |
| resolve-budget-silent | runtime unit; container | unit run | unit: gauntlet; container: hosted CI | not run |
| resolve-worker-cap | runtime and checked unit; container | unit run | unit: gauntlet; container: hosted CI | not run |
| resolve-connect-chain | container | not run | hosted CI | not run |
| connect-address-validation | runtime unit, driver lanes | run | gauntlet | image |
| connect-refused-name | driver lanes | run | gauntlet | image |
| connect-unreachable-name | runtime unit; container | unit run | unit: gauntlet; container: hosted CI | not run |
| connect-budget-shared | runtime unit, driver lanes (unix) | run | gauntlet | image |
| connect-error-aggregate | runtime unit, parity | run | gauntlet | not run |
| deadline-clock-domain | runtime unit, driver lanes | run | gauntlet | image |
| deadline-already-expired | driver lanes | run | gauntlet | image |
| deadline-read-write-sequence | driver lanes | run | gauntlet | image |
| deadline-write-timeout-typed | driver lanes | run | gauntlet | image |
| deadline-eintr-ready-race | runtime unit | run | gauntlet | not run |
| deadline-relative-budget-compose | driver lanes | run | gauntlet | image |
| connect-legacy-den-lobo, deadline-legacy-den-lobo | driver lanes | run | gauntlet | image |

Plants, one commit, one file, one hunk each, off the line, each red by its named rows: the budget reset for each
address (connect-budget-shared); a temporary resolver failure mapped to `not_found`
(resolve-temporary-not-negative, and the parity row resolver-codes-are-read-alike); a fifth lookup admitted
(resolve-worker-cap); a fired write timer flattened to `io` (deadline-write-timeout-typed).

## Done-when

- The six builtins are on trunk with their clauses, the regenerated prelude and anchor files, and the CHANGELOG
  entry; every pin that counts them moved in its own commit.
- Every row above is green at the exact head on macOS arm64 and in the Linux container, the full gate is green on
  Linux, every plant is red by exactly its named rows, and the PAX image take is recorded.
- Not claimed: the reference interpreter (it does not resolve these builtins yet; its mirror is separate work), a
  Windows qualification beyond what hosted CI runs, a bound on memory inside the host's resolver library, and any
  TLS behaviour.
