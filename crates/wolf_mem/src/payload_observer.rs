//! Test-only observation of checked language payload work.
//!
//! Host parser, AST, diagnostics and interpreter metadata are not payload.
//! Value/key clones and backing-vector clones count owned storage duplication;
//! field/type/tag names and copied arena handles do not. Non-scalar deep-copy
//! walks are operations too; their recursive backing clones are separate work.
//! Element visits use this machine's fields/items/bytes, not native byte units.
//! Constructor and growth coverage is still being completed: this module does
//! not yet establish a complete checked allocation oracle.

use std::cell::Cell;
use wolf_span::Span;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    pub allocations: u64,
    pub copy_calls: u64,
    pub copied_elements: u64,
}

/// An expression-selected observation must prove that its window executed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Measurement {
    pub windows: u64,
    pub counts: Counts,
}

#[derive(Clone, Copy)]
struct State {
    target: Option<Span>,
    active: bool,
    measurement: Measurement,
}

thread_local! {
    static STATE: Cell<Option<State>> = const { Cell::new(None) };
}

fn run<R>(target: Option<Span>, f: impl FnOnce() -> R) -> (R, Measurement) {
    STATE.with(|slot| {
        assert!(slot.get().is_none(), "nested checked payload observation");
        slot.set(Some(State {
            target,
            active: target.is_none(),
            measurement: Measurement {
                windows: u64::from(target.is_none()),
                counts: Counts::default(),
            },
        }));
    });
    struct Close;
    impl Drop for Close {
        fn drop(&mut self) {
            STATE.with(|slot| slot.set(None));
        }
    }
    let close = Close;
    let result = f();
    let measured = STATE.with(|slot| slot.get().expect("active checked observation").measurement);
    drop(close);
    (result, measured)
}

/// Measure one thread's payload operations, excluding setup and reporting.
pub fn observe<R>(f: impl FnOnce() -> R) -> (R, Counts) {
    let (result, measured) = run(None, f);
    (result, measured.counts)
}

/// Observe only execution of this exact expression and its complete call tree.
/// Repeated outermost executions accumulate counts and increment `windows`.
pub fn observe_span<R>(span: Span, f: impl FnOnce() -> R) -> (R, Measurement) {
    run(Some(span), f)
}

#[must_use]
pub(crate) struct ExpressionWindow {
    opened: bool,
}

pub(crate) fn enter_expression(span: Span) -> ExpressionWindow {
    let opened = STATE.with(|slot| {
        let Some(mut state) = slot.get() else {
            return false;
        };
        if state.active || state.target != Some(span) {
            return false;
        }
        state.active = true;
        state.measurement.windows += 1;
        slot.set(Some(state));
        true
    });
    ExpressionWindow { opened }
}

impl Drop for ExpressionWindow {
    fn drop(&mut self) {
        if self.opened {
            STATE.with(|slot| {
                if let Some(mut state) = slot.get() {
                    state.active = false;
                    slot.set(Some(state));
                }
            });
        }
    }
}

fn event(f: impl FnOnce(&mut Counts)) {
    STATE.with(|slot| {
        if let Some(mut state) = slot.get().filter(|state| state.active) {
            f(&mut state.measurement.counts);
            slot.set(Some(state));
        }
    });
}

/// A nonempty payload buffer request; empty Vec/String values have no storage.
pub(crate) fn allocation(elements: usize) {
    if elements != 0 {
        event(|counts| counts.allocations += 1);
    }
}

/// A clone/copy walk, including an empty walk's call but no invented visits.
pub(crate) fn copying(elements: usize) {
    event(|counts| {
        counts.copy_calls += 1;
        counts.copied_elements += elements as u64;
    });
}

/// String/Vec clones allocate for their live prefix only, not spare capacity.
/// An empty clone has no storage to duplicate. Box<Value> uses one item.
pub(crate) fn clone_storage(elements: usize) {
    if elements != 0 {
        allocation(elements);
        copying(elements);
    }
}

pub(crate) fn clone_slice<T: Clone>(values: &[T]) -> Vec<T> {
    clone_storage(values.len());
    values.to_vec()
}
