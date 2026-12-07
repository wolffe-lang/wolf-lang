//! Test-harness observation of language payload work, not host heap activity.
//!
//! This module is absent unless the test-only `payload-observe` feature is set.
//! No language builtin or production runtime ABI is added. Windows are local to
//! the calling thread: they do not measure tasks dispatched to other threads.
//!
//! Allocation events count requests to the hosted root and explicit-region
//! payload allocators, including headers and backing storage, even on a warm
//! bump chunk. Arena chunk acquisition, region bookkeeping and host test/AST
//! allocations are not events. Copy events cover List copies/slices, Map copies
//! and string repeat (also used to materialize strings during region copy-out).
//! They do not yet cover compiler-emitted aggregate copy traversal,
//! the checked evaluator or the freestanding runtime.

use std::cell::Cell;

/// Events in one explicitly delimited test interval.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    /// Payload storage requests, including container headers and backing buffers.
    pub allocations: u64,
    /// Calls to the instrumented payload copy/materialization entries.
    pub copy_calls: u64,
    /// Live elements/entries/bytes copied (not scalar reads or header moves).
    pub copied_elements: u64,
}

thread_local! {
    static COUNTS: Cell<Option<Counts>> = const { Cell::new(None) };
}

/// Run a test interval and return its result and payload events.
///
/// Nested intervals panic without changing the outer interval. Unwinding the
/// measured operation closes its interval, so later tests start empty. Neither
/// the window nor its event hooks allocate payload or host heap storage.
pub fn observe<R>(f: impl FnOnce() -> R) -> (R, Counts) {
    let window = Window::start();
    let result = f();
    (result, window.finish())
}

fn event(f: impl FnOnce(&mut Counts)) {
    COUNTS.with(|slot| {
        if let Some(mut counts) = slot.get() {
            f(&mut counts);
            slot.set(Some(counts));
        }
    });
}

pub(crate) fn allocation() {
    event(|counts| counts.allocations += 1);
}

pub(crate) fn copy(elements: u64) {
    event(|counts| {
        counts.copy_calls += 1;
        counts.copied_elements += elements;
    });
}

/// A split test interval, for harness callbacks around emitted code.
///
/// This guard cannot move to another thread. Dropping it without `finish`
/// discards its counts and closes the interval, including during unwinding.
/// It shares the active interval with [`observe`], so nesting is refused.
#[must_use]
pub struct Window {
    _thread: std::marker::PhantomData<std::rc::Rc<()>>,
}

impl Window {
    pub fn start() -> Self {
        COUNTS.with(|slot| {
            assert!(slot.get().is_none(), "nested payload observation window");
            slot.set(Some(Counts::default()));
        });
        Self {
            _thread: std::marker::PhantomData,
        }
    }

    pub fn finish(self) -> Counts {
        COUNTS.with(|slot| slot.get().expect("active observation window"))
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        COUNTS.with(|slot| slot.set(None));
    }
}
