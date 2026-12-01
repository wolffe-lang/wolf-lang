# Prediction: the bundled std moves to wolf-std 20e8daba

Committed before the row and before the pin moves. Base: wolf-lang trunk `4a98f50d`. The bundled std is
`crates/wolf_driver/STD-PIN`'s `d58f9e1c`, last moved with 0.2.42.

## What the move carries

wolf-std trunk `20e8daba` changes four files under `std/` since `d58f9e1c`:

- `std/time/time.lu`: `deadline_after(within: Duration) -> Instant ! {invalid}`, `remaining(until: Instant)
  -> Duration` and `is_expired(until: Instant) -> bool` (wolffe-lang/wolf-std#170).
- `std/net/net.lu`: `connect_within(addr: str, within: time.Duration) -> Socket ! {…}`, over the prelude's
  `net_connect_within`, which has been in the prelude since 0.2.41 (wolffe-lang/wolf-std#170).
- `std/x/tls/client/client.lu` and `std/x/README.md`: ALPN for the experimental TLS client
  (wolffe-lang/wolf-std#173).

## The row

The one gate step that reads the bundled std's API is `dist-smoke`. `xtask dist` stages the std at STD-PIN
into the archive, then runs a `use std.env` witness through the unpacked `wolf` with no other std in reach.
A second witness beside it calls the deadline helpers:

```wolf
use std.time

fn main() -> !int {
    let end = time.deadline_after(time.seconds(60))?
    print("{time.is_expired(end)} {time.as_millis(time.remaining(end)) > 0}")
    0
}
```

The checked tier must answer `exit(0)` with `false true`. The native tier must print the same, or refuse
by name where it is unserved, as the env witness does.

## Prediction

1. **The row is red before the move.** With STD-PIN at `d58f9e1c`, whose `std.time` has no
   `deadline_after`, `cargo xtask dist` exits 1. The env witness passes first; then the new witness fails
   by name on the checked tier.
2. **The move is green.** With STD-PIN at `20e8daba`, `cargo xtask dist` exits 0 and prints both
   witnesses' smoke lines. `cargo xtask fmt-fixpoint` is a fixed point over the new std files, which
   wolf-std formatted with 0.2.42's `wolf fmt` (moderate confidence: the formatter on trunk is newer).
3. **Nothing else moves.** No corpus or driver row reads the bundled std: a checkout's `target/*/wolf`
   has no `std` beside it. The full gate is green at the head as it is at the base.
