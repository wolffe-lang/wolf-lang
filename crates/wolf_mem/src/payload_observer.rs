//! Test-only observation of checked language payload work.
//!
//! Host parser, AST, diagnostics and interpreter metadata are not payload.
//! Value/key clones and backing-vector clones count owned storage duplication;
//! field/type/tag names and copied arena handles do not. Non-scalar deep-copy
//! walks are operations too; their recursive backing clones are separate work.
//! Element visits use this machine's fields/items/bytes, not native byte units.
//! Constructor and growth coverage is still being completed: this module does
//! not yet establish a complete checked allocation oracle.

use std::alloc::GlobalAlloc;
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

/// Explicit handoff to the checked machine's sized-stack root worker. The
/// collector is test bookkeeping, not language payload. Separate observations
/// get separate collectors; spawned language task stacks are not covered here.
#[derive(Clone)]
pub(crate) struct WorkerContext {
    target: Option<Span>,
    active: bool,
    result: std::sync::Arc<std::sync::Mutex<Measurement>>,
}

pub(crate) fn worker_context() -> Option<WorkerContext> {
    STATE.with(|slot| {
        slot.get().map(|state| WorkerContext {
            target: state.target,
            active: state.active,
            result: std::sync::Arc::new(std::sync::Mutex::new(Measurement::default())),
        })
    })
}

#[must_use]
pub(crate) struct WorkerObservation {
    context: WorkerContext,
    _thread: std::marker::PhantomData<std::rc::Rc<()>>,
}

pub(crate) fn enter_worker(context: Option<WorkerContext>) -> Option<WorkerObservation> {
    context.map(|context| {
        STATE.with(|slot| {
            assert!(
                slot.get().is_none(),
                "checked worker already has an observation"
            );
            slot.set(Some(State {
                target: context.target,
                active: context.active,
                measurement: Measurement::default(),
            }));
        });
        WorkerObservation {
            context,
            _thread: std::marker::PhantomData,
        }
    })
}

impl Drop for WorkerObservation {
    fn drop(&mut self) {
        let measured = STATE.with(|slot| slot.take().expect("observed checked worker").measurement);
        *self
            .context
            .result
            .lock()
            .expect("checked observation collector") = measured;
    }
}

/// Called only after the root worker has joined. If spawning failed, the
/// machine ran on the caller, whose counters already contain the observation;
/// the unused worker collector contributes zero rather than double-counting.
pub(crate) fn join_worker(context: Option<WorkerContext>) {
    if let Some(context) = context {
        let measured = *context
            .result
            .lock()
            .expect("checked observation collector");
        STATE.with(|slot| {
            let mut state = slot.get().expect("caller observation remains active");
            state.measurement.windows += measured.windows;
            state.measurement.counts.allocations += measured.counts.allocations;
            state.measurement.counts.copy_calls += measured.counts.copy_calls;
            state.measurement.counts.copied_elements += measured.counts.copied_elements;
            slot.set(Some(state));
        });
    }
}

/// Test-executable allocator proxy. This initial scaffold delegates unchanged
/// to System; its allocation controls must fail before event wiring lands.
pub struct PayloadAllocator;

// SAFETY: all operations delegate to System with the caller's exact arguments.
unsafe impl std::alloc::GlobalAlloc for PayloadAllocator {
    unsafe fn alloc(&self, layout: std::alloc::Layout) -> *mut u8 {
        unsafe { std::alloc::System.alloc(layout) }
    }
    unsafe fn alloc_zeroed(&self, layout: std::alloc::Layout) -> *mut u8 {
        unsafe { std::alloc::System.alloc_zeroed(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: std::alloc::Layout) {
        unsafe { std::alloc::System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: std::alloc::Layout, new_size: usize) -> *mut u8 {
        unsafe { std::alloc::System.realloc(ptr, layout, new_size) }
    }
}

/// Initial payload-only allocation scope scaffold; no events are marked yet.
pub(crate) fn allocating<R>(f: impl FnOnce() -> R) -> R {
    f()
}
