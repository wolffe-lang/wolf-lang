//! Test-only observation of checked language payload work.
//!
//! Host parser, AST, diagnostics and interpreter metadata are not payload.
//! Value/key clones and backing-vector clones count owned storage duplication;
//! field/type/tag names and copied arena handles do not. Non-scalar deep-copy
//! walks are operations too; their recursive backing clones are separate work.
//! Element visits use this machine's fields/items/bytes, not native byte units.
//! Coverage is declared by the checked inventory in tests/fixtures. Crossing
//! an excluded surface invalidates the measurement instead of returning partial
//! counts as if they were zero. IO/host services, unmarked String materializers
//! and scheduler/task payloads are outside this profile. The root worker is
//! observed; spawning another evaluator stack invalidates the entire observed
//! run. This is not a whole-process or host-allocation profiler.

use std::cell::Cell;
use std::sync::atomic::{AtomicBool, Ordering};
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
    pub excluded: Option<ExcludedSurface>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExcludedSurface {
    pub category: &'static str,
    pub name: &'static str,
}

#[derive(Clone, Copy)]
struct State {
    target: Option<Span>,
    active: bool,
    measurement: Measurement,
}

thread_local! {
    static STATE: Cell<Option<State>> = const { Cell::new(None) };
    static PAYLOAD_ALLOCATION: Cell<bool> = const { Cell::new(false) };
}

static ALLOCATOR_PRESENT: AtomicBool = AtomicBool::new(false);

fn run<R>(target: Option<Span>, f: impl FnOnce() -> R) -> (R, Measurement) {
    assert!(
        ALLOCATOR_PRESENT.load(Ordering::Relaxed),
        "payload observation requires PayloadAllocator in the test executable"
    );
    STATE.with(|slot| {
        assert!(slot.get().is_none(), "nested checked payload observation");
        slot.set(Some(State {
            target,
            active: target.is_none(),
            measurement: Measurement {
                windows: u64::from(target.is_none()),
                counts: Counts::default(),
                excluded: None,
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
    assert_ne!(
        measured.counts.allocations,
        u64::MAX,
        "payload counter overflow"
    );
    if let Some(excluded) = measured.excluded {
        panic!(
            "unobserved payload surface {}:{}",
            excluded.category, excluded.name
        );
    }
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

/// A clone/copy walk, including an empty walk's call but no invented visits.
pub(crate) fn copying(elements: usize) {
    event(|counts| {
        counts.copy_calls += 1;
        counts.copied_elements += elements as u64;
    });
}

/// Count the actual destination grant, not an assumed allocation before a
/// clone. Values are cloned outside the vector-allocation scope so their
/// metadata stays excluded and their own payload hooks account for recursion.
pub(crate) fn clone_slice<T: Clone>(values: &[T]) -> Vec<T> {
    if !values.is_empty() {
        copying(values.len());
    }
    let mut copied = buffer_with_capacity(values.len());
    for value in values {
        copied.push(value.clone());
    }
    copied
}

pub(crate) fn clone_string(value: &str) -> String {
    if !value.is_empty() {
        copying(value.len());
    }
    allocating(|| value.to_owned())
}

pub(crate) fn buffer_with_capacity<T>(capacity: usize) -> Vec<T> {
    allocating(|| Vec::with_capacity(capacity))
}

pub(crate) fn boxed<T>(value: T) -> Box<T> {
    allocating(|| Box::new(value))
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
            state.measurement.excluded = state.measurement.excluded.or(measured.excluded);
            state.measurement.counts.allocations += measured.counts.allocations;
            state.measurement.counts.copy_calls += measured.counts.copy_calls;
            state.measurement.counts.copied_elements += measured.counts.copied_elements;
            slot.set(Some(state));
        });
    }
}

/// Install only in observation test executables, never in library users. Every
/// request still goes to System unchanged. Only explicitly scoped payload
/// allocations are counted; parser/diagnostic/observer allocations are not.
pub struct PayloadAllocator;

// This allocator hook must neither allocate nor unwind. Both TLS cells are
// const-initialized, non-dropping Copy values. Teardown access is fallible;
// overflow saturates here and is refused outside the allocator by run().
fn allocator_event(ptr: *mut u8) {
    if !ALLOCATOR_PRESENT.load(Ordering::Relaxed) {
        ALLOCATOR_PRESENT.store(true, Ordering::Relaxed);
    }
    if ptr.is_null() || !PAYLOAD_ALLOCATION.try_with(Cell::get).unwrap_or(false) {
        return;
    }
    let _ = STATE.try_with(|slot| {
        if let Some(mut state) = slot.get().filter(|state| state.active) {
            state.measurement.counts.allocations =
                state.measurement.counts.allocations.saturating_add(1);
            slot.set(Some(state));
        }
    });
}

// SAFETY: all operations delegate with unchanged arguments to System. The
// observation hook reads/writes only non-allocating TLS/atomic counters and
// cannot unwind. Returned pointers, alignment and deallocation are unchanged.
unsafe impl std::alloc::GlobalAlloc for PayloadAllocator {
    unsafe fn alloc(&self, layout: std::alloc::Layout) -> *mut u8 {
        let ptr = unsafe { std::alloc::System.alloc(layout) };
        allocator_event(ptr);
        ptr
    }
    unsafe fn alloc_zeroed(&self, layout: std::alloc::Layout) -> *mut u8 {
        let ptr = unsafe { std::alloc::System.alloc_zeroed(layout) };
        allocator_event(ptr);
        ptr
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: std::alloc::Layout) {
        unsafe { std::alloc::System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: std::alloc::Layout, new_size: usize) -> *mut u8 {
        let ptr = unsafe { std::alloc::System.realloc(ptr, layout, new_size) };
        allocator_event(ptr);
        ptr
    }
}

/// A narrow, payload-only standard-library operation. Never include AST
/// evaluation, field-name construction or diagnostic formatting in this scope.
#[must_use]
pub(crate) struct AllocationScope {
    previous: bool,
    _thread: std::marker::PhantomData<std::rc::Rc<()>>,
}

impl AllocationScope {
    pub(crate) fn start() -> Self {
        Self {
            previous: PAYLOAD_ALLOCATION.with(|slot| slot.replace(true)),
            _thread: std::marker::PhantomData,
        }
    }
}

impl Drop for AllocationScope {
    fn drop(&mut self) {
        PAYLOAD_ALLOCATION.with(|slot| slot.set(self.previous));
    }
}

pub(crate) fn allocating<R>(f: impl FnOnce() -> R) -> R {
    let _scope = AllocationScope::start();
    f()
}

/// Arguments are evaluated before the allocation scope, so their AST work and
/// metadata stay excluded. The push itself only moves the item and grows data.
pub(crate) fn push<T>(values: &mut Vec<T>, value: T) {
    allocating(|| values.push(value));
}

/// Place/path clones are descriptor metadata, even when a path carries a key.
/// Suppress nested key clone events too, without changing other observations.
pub(crate) fn without_events<R>(f: impl FnOnce() -> R) -> R {
    let active = STATE.with(|slot| {
        slot.get().map(|mut state| {
            let active = state.active;
            state.active = false;
            slot.set(Some(state));
            active
        })
    });
    struct Restore(Option<bool>);
    impl Drop for Restore {
        fn drop(&mut self) {
            if let Some(active) = self.0 {
                STATE.with(|slot| {
                    if let Some(mut state) = slot.get() {
                        state.active = active;
                        slot.set(Some(state));
                    }
                });
            }
        }
    }
    let _restore = Restore(active);
    f()
}

/// A source-audited inventory, checked against the complete prelude and String
/// dispatch tables. These are observer boundaries, not language availability.
const COVERAGE: &str = include_str!("../tests/fixtures/payload_observer/coverage.tsv");

fn coverage_entry(
    category: &str,
    name: &str,
) -> Option<(&'static str, &'static str, &'static str)> {
    COVERAGE
        .lines()
        .filter(|line| !line.starts_with('#'))
        .find_map(|line| {
            let mut columns = line.splitn(4, '\t');
            let kind = columns.next()?;
            let entry = columns.next()?;
            let status = columns.next()?;
            (kind == category && entry == name).then_some((kind, entry, status))
        })
}

/// Inspect the declared scope without executing a program.
pub fn coverage_status(category: &str, name: &str) -> Option<&'static str> {
    coverage_entry(category, name).map(|(_, _, status)| status)
}

fn exclude(category: &'static str, name: &'static str, whole_run: bool) {
    STATE.with(|slot| {
        if let Some(mut state) = slot.get().filter(|state| state.active || whole_run) {
            state
                .measurement
                .excluded
                .get_or_insert(ExcludedSurface { category, name });
            slot.set(Some(state));
        }
    });
}

pub(crate) fn enter_builtin(name: &str) {
    if let Some((category, name, status)) = coverage_entry("prelude", name)
        && status != "observed"
    {
        exclude(category, name, false);
    }
}

pub(crate) fn enter_string_method(name: &str) {
    match coverage_entry("str-method", name) {
        Some((_, _, "observed")) => {}
        Some((category, name, _)) => exclude(category, name, false),
        None => exclude("str-method", "unclassified", false),
    }
}

pub(crate) fn enter_execution(name: &'static str, whole_run: bool) {
    match coverage_entry("execution", name) {
        Some((_, _, "observed")) => {}
        Some((category, name, _)) => exclude(category, name, whole_run),
        None => exclude("execution", "unclassified", whole_run),
    }
}

/// Builtin receiver methods (List, Map, Pool and shared cells), by the
/// inventory's category and method name.
pub(crate) fn enter_container_method(category: &'static str, name: &str) {
    match coverage_entry(category, name) {
        Some((_, _, "observed")) => {}
        Some((category, name, _)) => exclude(category, name, false),
        None => exclude(category, "unclassified", false),
    }
}
