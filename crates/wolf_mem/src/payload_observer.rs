//! Test-only observation of checked language payload work.
//!
//! Host parser, AST, diagnostics and interpreter metadata are not payload.
//! Current hooks cover owned storage duplicated by Value::clone: strings,
//! aggregate field/payload vectors and boxed dyn values. Field/type/tag names
//! are metadata, and copying an arena handle does not copy its payload.
//! Arena vector allocation/growth, constructors and explicit deep-copy paths
//! need separate hooks; this is not yet a complete checked allocation oracle.

use std::cell::Cell;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    /// Owned payload storage allocations, not host bookkeeping allocations.
    pub allocations: u64,
    /// Payload storage clone/materialization operations.
    pub copy_calls: u64,
    /// Fields, payload items or string bytes copied, in this machine's units.
    pub copied_elements: u64,
}

thread_local! {
    static COUNTS: Cell<Option<Counts>> = const { Cell::new(None) };
}

/// Measure one thread's payload operations, excluding setup and reporting.
pub fn observe<R>(f: impl FnOnce() -> R) -> (R, Counts) {
    COUNTS.with(|slot| {
        assert!(slot.get().is_none(), "nested checked payload observation");
        slot.set(Some(Counts::default()));
    });
    struct Close;
    impl Drop for Close {
        fn drop(&mut self) {
            COUNTS.with(|slot| slot.set(None));
        }
    }
    let close = Close;
    let result = f();
    let counts = COUNTS.with(|slot| slot.get().expect("active checked observation"));
    drop(close);
    (result, counts)
}

/// String/Vec clones allocate for their live prefix only, not spare capacity.
/// An empty clone has no owned storage to allocate or copy. A Box<Value> uses
/// one item: Value is nonzero-sized even when it denotes language unit.
pub(crate) fn clone_storage(elements: usize) {
    if elements == 0 {
        return;
    }
    COUNTS.with(|slot| {
        if let Some(mut counts) = slot.get() {
            counts.allocations += 1;
            counts.copy_calls += 1;
            counts.copied_elements += elements as u64;
            slot.set(Some(counts));
        }
    });
}

/// An expression-selected observation must prove that its window executed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Measurement {
    pub windows: u64,
    pub counts: Counts,
}

/// Initial expression-window scaffold: no evaluator hook is connected yet.
pub fn observe_span<R>(_span: wolf_span::Span, f: impl FnOnce() -> R) -> (R, Measurement) {
    (f(), Measurement::default())
}

/// Initial backing-vector scaffold; its allocation control must fail first.
pub(crate) fn clone_slice<T: Clone>(values: &[T]) -> Vec<T> {
    values.to_vec()
}
