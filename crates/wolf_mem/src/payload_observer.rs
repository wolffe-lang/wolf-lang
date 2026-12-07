//! Test-only observation of checked language payload work.
//!
//! Host parser, AST, diagnostics and interpreter metadata are not payload.
//! This initial observer has no event source: the positive controls must fail
//! until actual payload clone/allocation paths are connected.

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    pub allocations: u64,
    pub copy_calls: u64,
    pub copied_elements: u64,
}

pub fn observe<R>(f: impl FnOnce() -> R) -> (R, Counts) {
    (f(), Counts::default())
}
