//! The `73ea338` native time runtime — ms integers, X12 posture.
//!
//! Semantics are `ubcheck.rs`'s `time_builtin`, entry for entry:
//! `time_now_ms` is MONOTONIC from an arbitrary process-local anchor
//! (values are durations to compare/subtract, never wall timestamps),
//! `time_unix_ms` is the wall clock since the Unix epoch,
//! `time_sleep_ms` blocks the calling thread. wolf-lang#804 (wolf-lang#798,
//! `[os.clock.ns]`): `os_clock_ns` is the same monotonic clock, from the
//! same anchor, in nanoseconds — so `os_clock_ns() / 1_000_000` and
//! `time_now_ms()` read the same clock.
//!
//! # The X12 seam
//!
//! [`now_anchor`] is the ONE monotonic clock read in this module —
//! the site the `9c337ba` deterministic scheduler virtualizes when its
//! clock-hook seam widens from timers to clock READS (today the det
//! engine virtualizes timer fire order; a virtual `now` is the
//! tracked campaign-closeout item). Nothing else in `wolf_rt` may
//! read the clock for program-visible values; the CI grep-gate over
//! the intrinsics allowlist (`01ab40c`) starts from this inventory.

use std::sync::OnceLock;
use std::time::Instant;

/// The process-local monotonic anchor — the one program-visible clock
/// read (see the module doc). Fixed at first use.
fn now_anchor() -> Instant {
    static T0: OnceLock<Instant> = OnceLock::new();
    *T0.get_or_init(Instant::now)
}

/// The instant an `until_ms` reading names (`[os.net.io.until]`): the
/// anchor [`__wolf_rt_time_now_ms`] counts from, plus `until_ms`
/// milliseconds, so an end a program computed from `time_now_ms` is the
/// same instant here, never Unix time and never a relative budget.
/// `time_now_ms() >= until_ms` exactly when `Instant::now()` has reached
/// the answer. `None` when that end has already been reached (a negative
/// reading is long past); an end further than [`crate::resolve::FAR`] is
/// that far, so no deadline arithmetic overflows.
pub(crate) fn end_of(until_ms: i64) -> Option<Instant> {
    let ms = u64::try_from(until_ms).ok()?;
    let now = Instant::now();
    let far = now + crate::resolve::FAR;
    let end = now_anchor()
        .checked_add(std::time::Duration::from_millis(ms))
        .map_or(far, |t| t.min(far));
    (now < end).then_some(end)
}

/// `time_now_ms() -> int` — monotonic ms since the anchor.
#[unsafe(no_mangle)]
pub extern "C" fn __wolf_rt_time_now_ms() -> i64 {
    now_anchor().elapsed().as_millis().min(i64::MAX as u128) as i64
}

/// `os_clock_ns() -> int` (wolf-lang#804, wolf-lang#798, `[os.clock.ns]`) — the
/// monotonic clock in nanoseconds since the anchor [`__wolf_rt_time_now_ms`]
/// reads: the host's finest monotonic clock (`clock_gettime(CLOCK_MONOTONIC)`
/// on linux, the mach clock on macOS, `QueryPerformanceCounter` on
/// windows, as `std::time::Instant` reads them). An i64 of nanoseconds
/// lasts 292 years from the anchor; it saturates there.
#[unsafe(no_mangle)]
pub extern "C" fn __wolf_rt_os_clock_ns() -> i64 {
    now_anchor().elapsed().as_nanos().min(i64::MAX as u128) as i64
}

/// `time_unix_ms() -> int` — wall-clock ms since the Unix epoch (0 if
/// the host clock sits before it).
#[unsafe(no_mangle)]
pub extern "C" fn __wolf_rt_time_unix_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

/// `time_sleep_ms(ms)` — blocks the calling thread; non-positive
/// durations return immediately. A task's sleep holds its worker, so
/// the pool compensates as for any wait (wolf-lang#716: until then a sleeping
/// task's worker was simply gone for the duration — two sleeping tasks
/// on a one-cpu host left no worker for anything else). wolf-lang#896 (#683): a
/// task's sleep is one its proc's kill ends, and a killed compiled task
/// leaves here instead of running on ([`crate::leave_if_killed`]).
#[unsafe(no_mangle)]
pub extern "C" fn __wolf_rt_time_sleep_ms(ms: i64) {
    if ms > 0 {
        crate::host_wait(|| {
            crate::sleep_unless_killed(std::time::Duration::from_millis(ms as u64));
        });
    }
    // SAFETY: called by compiled code directly; nothing left to drop.
    unsafe { crate::leave_if_killed() };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monotonic_and_sleep() {
        let a = __wolf_rt_time_now_ms();
        __wolf_rt_time_sleep_ms(2);
        let b = __wolf_rt_time_now_ms();
        assert!(a >= 0);
        assert!(b > a, "sleep advanced the monotonic read");
        __wolf_rt_time_sleep_ms(0); // immediate
        __wolf_rt_time_sleep_ms(-5); // immediate, never a panic
    }

    /// wolf-lang#804 (#798): nanoseconds from the anchor the ms clock reads — a
    /// ~100 us piece of work is never 0 ns, and the two clocks agree to
    /// the millisecond.
    #[test]
    fn ns_resolves_what_ms_cannot() {
        let mut zeros = 0;
        for _ in 0..20 {
            let a = __wolf_rt_os_clock_ns();
            let mut acc = 0u64;
            for i in 0..20_000u64 {
                acc = acc.wrapping_add(std::hint::black_box(i % 7));
            }
            std::hint::black_box(acc);
            let b = __wolf_rt_os_clock_ns();
            assert!(b >= a, "monotonic");
            if b == a {
                zeros += 1;
            }
        }
        assert_eq!(zeros, 0, "a ~100 us round measured as 0 ns");
        let ms = __wolf_rt_time_now_ms();
        let ns = __wolf_rt_os_clock_ns();
        assert!(ns / 1_000_000 >= ms, "the same anchor: {ns} ns, {ms} ms");
        assert!(
            ns / 1_000_000 - ms <= 1_000,
            "the same anchor: {ns} ns, {ms} ms"
        );
    }

    /// deadline-clock-domain (the runtime's leg): an end read off
    /// `time_now_ms` is that instant on the same anchor; a passed or
    /// negative reading is no end at all; a huge one is clamped.
    #[test]
    fn deadline_clock_domain() {
        let now_ms = __wolf_rt_time_now_ms();
        let end = end_of(now_ms + 200).expect("an end ahead");
        let left = end.saturating_duration_since(Instant::now());
        assert!(left <= std::time::Duration::from_millis(200), "{left:?}");
        assert!(left >= std::time::Duration::from_millis(190), "{left:?}");
        assert_eq!(end_of(now_ms - 1), None);
        assert_eq!(end_of(-5), None);
        let far = end_of(i64::MAX).expect("clamped, not wrapped");
        assert!(far > Instant::now() + std::time::Duration::from_secs(3600));
        __wolf_rt_time_sleep_ms(30);
        let gone = __wolf_rt_time_now_ms();
        assert_eq!(end_of(gone), None, "an end equal to now is reached");
    }

    #[test]
    fn unix_is_after_2020() {
        // 2020-01-01 in ms — a loose sanity bound, not a wall assert.
        assert!(__wolf_rt_time_unix_ms() > 1_577_836_800_000);
    }
}
