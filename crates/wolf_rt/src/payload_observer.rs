//! Test-harness observation of language payload work, not host heap activity.
//!
//! This module is absent unless the test-only `payload-observe` feature is set.
//! No language builtin or production runtime ABI is added.

/// Events in one explicitly delimited test interval.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    /// Payload storage requests, including container headers and backing buffers.
    pub allocations: u64,
    /// Calls that materialize independent container payloads.
    pub copy_calls: u64,
    /// Live elements visited by those copies (not scalar reads or header moves).
    pub copied_elements: u64,
}

/// Run a test interval and return its result and payload events.
///
/// The initial scaffold intentionally has no event source. The positive-control
/// tests must fail until a real allocator/copy observer replaces it; a zero from
/// this scaffold is not evidence of allocation-free execution.
pub fn observe<R>(f: impl FnOnce() -> R) -> (R, Counts) {
    (f(), Counts::default())
}
