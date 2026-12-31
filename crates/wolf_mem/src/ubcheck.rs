//! The miri-lite UB checker (s23) — the operational model, executable.
//!
//! An interpretive checker over sema's typed HIR plus this crate's own
//! facts: it executes the SAME dynamic semantics the corpus pins, at
//! the depth needed to decide `[mem.ub]` rows P1–P6/L1–L3/T1 on
//! unsafe-tier programs. It is deliberately NOT a second full
//! interpreter — the independent oracle is wolf-interp's is04 machine;
//! this machine exists so the *compiler* can check the model it
//! enforces statically (D11's "shipped Miri-equivalent checker", the
//! validation budget of 01 Q6), and so `wolf run --checked` (s31) has
//! an engine today.
//!
//! # The shadow machine
//!
//! - **Allocations** carry bytes, per-byte initialization (L1), an
//!   owning region (none for a block C's allocator returned,
//!   `[abi.c.import.own]`), and a **tree of tags** per
//!   `[mem.prov.tag]`/`[mem.prov.state]` — Reserved/Active/Frozen/
//!   Disabled with child/foreign transitions, protectors escalating
//!   foreign writes.
//! - **Regions** are dynamic values: created (`region()`, `region r
//!   { }`), opened (ambient stack), frozen (`freeze` → every owned
//!   tag Frozen, `[mem.prov.region]`), and freed (every owned tag
//!   tree Disabled; later access is P4). A region's backing base
//!   (`r as *u8`) is a zero-initialized arena block.
//! - **Row order is the is04 choice**, adopted deliberately so the
//!   two machines agree where both detect (their approximation
//!   contract §7.1): P3 → P4 → P1/P2 → L2 → L1. One access true of
//!   several rows reports the first.
//! - **The modelled C set is is04's** (s22): `c.malloc`, `c.calloc`,
//!   `c.free`, `c.memset`, `c.memcpy`. `malloc` bytes are
//!   uninitialized (L1 reachable); `free` Disables the whole tag tree
//!   (later tagged access P1, wildcard access L2); a double free or a
//!   free of an interior/foreign pointer is L2 (`free` dereferences
//!   the block it releases).
//! - **Attribution (s22 → s23):** every verdict names its `[mem.ub]`
//!   row, the licensed optimization the D2 pairing says the UB would
//!   break, and the responsible operation's span — the span of an s22
//!   attribution fact (raw access, expose, door, assume, c-call)
//!   recorded by the lowerer. [`attribute`] cross-checks a finding
//!   against [`crate::FnFacts`].
//!
//! # The checker-side quarantine equivalent (D21)
//!
//! Freed memory is never reused and never forgotten: a freed
//! allocation stays in the shadow store, poisoned, so use-after-free
//! and OOB-into-freed-span are deterministic verdicts — the same
//! contract the debug quarantine allocator (`wolf_rt::quarantine`,
//! stubbed this sprint, wired s32) gives compiled `--checked` builds.
//!
//! # Honest scope
//!
//! One task runs at a time (s226, `tasks.rs`: spec/03's tasks under a
//! deterministic scheduler; a data race is the trap kind `race`,
//! `[conc.mm.race.3]`, found by happens-before). T2 (torn writes) is
//! unreachable — no two tasks ever run at once. Constructs beyond
//! the executable surface refuse with [`NotYet`] and the driver
//! reports `unsupported` (the conservatism ledger). Execution is
//! budget-bounded ([`Budget`]) with honest exhaustion.

use std::collections::{HashMap, HashSet};

use wolf_ast::{
    Arg, AssignStmt, Block as AstBlock, BorrowExpr, BracketApply, CallExpr, CastExpr, DeferStmt,
    ElseExpr, ExprStmt, FieldInit, ForExpr, GreenNode, IfExpr, InBlock, MatchExpr, MemberExpr,
    ParenExpr, PrefixExpr, RangeExpr, RegionBlock, ReturnExpr, StringExpr, StructLit, SyntaxKind,
    TupleExpr, UnsafeBlock, WhileExpr, is_pattern_kind,
};
use wolf_diag::{Diagnostic, codes};
use wolf_sema::check::{CallSig, CastKind, Dispatch};
use wolf_sema::sig::ItemSig;
use wolf_sema::types::{Prim, TyId, TyKind, TypeTable};
use wolf_sema::{BodyResult, Fold, NotYet, Package, Typecheck, TypedBody};
use wolf_span::Span;

#[cfg(all(test, feature = "payload-observe"))]
#[path = "ubcheck/payload_observer_tests.rs"]
mod payload_observer_tests;

#[cfg(feature = "payload-observe")]
#[path = "ubcheck/payload_clone.rs"]
mod payload_clone;

#[cfg(test)]
#[path = "ubcheck/block_address_tests.rs"]
mod block_address_tests;

#[cfg(test)]
#[path = "ubcheck/copy_within_tests.rs"]
mod copy_within_tests;

#[cfg(test)]
#[path = "ubcheck/shadow_retirement_tests.rs"]
mod shadow_retirement_tests;

#[path = "ubcheck/shadow_backing.rs"]
mod shadow_backing;

#[path = "ubcheck/owned_backing.rs"]
mod owned_backing;
use owned_backing::{Meter, Slots, Text};

#[cfg(test)]
#[path = "ubcheck/shadow_ledger_tests.rs"]
mod shadow_ledger_tests;

#[cfg(test)]
#[path = "ubcheck/owned_value_backing_tests.rs"]
mod owned_value_backing_tests;

// Only language payload vectors use this seam, never frame/AST metadata.
#[cfg(feature = "payload-observe")]
macro_rules! clone_payload_vec {
    ($values:expr) => {
        crate::payload_observer::clone_slice(&$values)
    };
}
#[cfg(not(feature = "payload-observe"))]
macro_rules! clone_payload_vec {
    ($values:expr) => {
        ($values).clone()
    };
}

#[cfg(feature = "payload-observe")]
macro_rules! push_payload {
    ($values:expr, $value:expr) => {
        crate::payload_observer::push(&mut $values, $value)
    };
}
#[cfg(not(feature = "payload-observe"))]
macro_rules! push_payload {
    ($values:expr, $value:expr) => {
        ($values).push($value)
    };
}

#[cfg(feature = "payload-observe")]
macro_rules! payload_capacity {
    ($capacity:expr) => {
        crate::payload_observer::buffer_with_capacity($capacity)
    };
}
#[cfg(not(feature = "payload-observe"))]
macro_rules! payload_capacity {
    ($capacity:expr) => {
        Vec::with_capacity($capacity)
    };
}

#[cfg(feature = "payload-observe")]
macro_rules! payload_box {
    ($value:expr) => {
        crate::payload_observer::boxed($value)
    };
}
#[cfg(not(feature = "payload-observe"))]
macro_rules! payload_box {
    ($value:expr) => {
        Box::new($value)
    };
}

// ------------------------------------------------------------ verdicts --

/// One `[mem.ub]` row this machine can reach.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UbRow {
    P1,
    P2,
    P3,
    P4,
    P5,
    P6,
    L1,
    L2,
    /// kw07: a volatile access through a misaligned address
    /// (`[mem.unsafe.volatile.3]`).
    L3,
    /// s209 (ruling #36 = A): an ordinary raw access through an
    /// address not aligned to its pointee (`[mem.unsafe.raw.4]`).
    L4,
    T1,
}

impl UbRow {
    pub fn as_str(self) -> &'static str {
        match self {
            UbRow::P1 => "P1",
            UbRow::P2 => "P2",
            UbRow::P3 => "P3",
            UbRow::P4 => "P4",
            UbRow::P5 => "P5",
            UbRow::P6 => "P6",
            UbRow::L1 => "L1",
            UbRow::L2 => "L2",
            UbRow::L3 => "L3",
            UbRow::L4 => "L4",
            UbRow::T1 => "T1",
        }
    }

    /// The spec clause the row's rule lives at (the is04 assignment,
    /// adopted so `x-ub-clause` compares).
    pub fn clause(self) -> &'static str {
        match self {
            UbRow::P1 | UbRow::P2 => "mem.prov.state",
            UbRow::P4 => "mem.prov.region",
            UbRow::P5 => "mem.unsafe.raw.2",
            UbRow::P6 => "mem.unsafe.door",
            UbRow::L2 => "mem.unsafe.raw.1",
            UbRow::L3 => "mem.unsafe.volatile",
            UbRow::L4 => "mem.unsafe.raw.4",
            UbRow::P3 | UbRow::L1 | UbRow::T1 => "mem.ub",
        }
    }

    /// The licensed optimization the D2 pairing says this UB would
    /// break (spec/02 §7's table, verbatim spine).
    pub fn licensed(self) -> &'static str {
        match self {
            UbRow::P1 => {
                "O1: `mut` params lower to `noalias` + `dereferenceable`; \
                          unique-tag stores forward without memory checks"
            }
            UbRow::P2 => {
                "O2: `read` params are immutable-for-the-call — loads hoist/CSE \
                          across opaque calls; `imm` data const-propagates"
            }
            UbRow::P3 => {
                "O3a: `dereferenceable(n)` on known-size accesses; bounds-based \
                          alias disproof between distinct allocations"
            }
            UbRow::P4 => {
                "O3b: one alias-scope domain per region — pointers into distinct \
                          regions never alias; O4: closed regions yield `invariant.load`"
            }
            UbRow::P5 => {
                "O5: the asserted ranges get `noalias` treatment in Tier-3 code — \
                          vectorization/reordering as if proven"
            }
            UbRow::P6 => {
                "O6: safe-tier code after the door keeps all safe-tier \
                          entitlements (O1–O4) — safe code never re-checks"
            }
            UbRow::L1 => {
                "O7: moves lower to memcpy-and-forget; dead-store elimination on \
                          moved-from places; no zero-init of locals"
            }
            UbRow::L2 => {
                "O8: escape analysis / stack promotion without conservatively \
                          pinning addresses"
            }
            UbRow::L3 => {
                "O11: each volatile call is one aligned machine access of its \
                          width — no split into narrower accesses, no alignment check"
            }
            UbRow::L4 => {
                "O12: every ordinary raw access is emitted at the pointee's natural \
                          alignment — no alignment check, no split into narrower accesses"
            }
            UbRow::T1 => {
                "O9: niche packing; match jump tables without default arms; \
                          UTF-8 fast paths without re-validation"
            }
        }
    }
}

/// A UB verdict: the D2 pairing made executable — row, clause,
/// licensed optimization, the access span, and the span that created
/// the responsible tag (allocation site for roots).
#[derive(Debug, Clone)]
pub struct UbFinding {
    pub row: UbRow,
    /// What happened, in operation vocabulary.
    pub message: String,
    /// The access/operation span (`x-ub-span`).
    pub span: Span,
    /// Where the responsible tag/allocation was created
    /// (`x-ub-tag-span`).
    pub tag_span: Span,
}

/// A deterministic fault (`[conf.trap.set]` kind + the clause that
/// defines it + the faulting site).
#[derive(Debug, Clone)]
pub struct TrapInfo {
    pub kind: &'static str,
    pub clause: &'static str,
    pub span: Span,
    /// The PROGRAM's own words for this fault, when it wrote any:
    /// today exactly `assert(cond, msg)`'s second argument, evaluated
    /// on the failing path and only there (`[conf.trap.assert]`).
    ///
    /// s169 ([proto.record.trap], wolf-lang#150). The machine already
    /// evaluated this string — it has to, the clause says the message
    /// is evaluated on the failing path — and then dropped it on the
    /// floor, so every runner reading a record saw `trap(assert)` and
    /// nothing else. `None` is honest-absent, never an empty string.
    pub message: Option<String>,
    /// The already evaluated operands of a failed equality assertion.
    pub compared: Option<(String, String)>,
}

/// The outcome of one checked execution.
#[derive(Debug, Clone)]
pub enum Verdict {
    Exit(u8),
    Trap(TrapInfo),
    Ub(UbFinding),
}

/// A completed run: verdict plus everything the program printed.
#[derive(Debug)]
pub struct RunOutcome {
    pub verdict: Verdict,
    pub stdout: String,
    /// The `eprint` channel (s38). The differential record never
    /// hashes stderr — it is the rich human channel — but tests
    /// assert it and the driver forwards it.
    pub stderr: String,
}

/// Execution budget: steps (every expression evaluation counts one)
/// and total shadow-memory bytes. Exhaustion is an honest refusal —
/// never a verdict.
#[derive(Debug, Clone, Copy)]
pub struct Budget {
    pub steps: u64,
    pub mem_bytes: u64,
}

impl Default for Budget {
    fn default() -> Self {
        Budget {
            steps: 20_000_000,
            mem_bytes: 256 << 20,
        }
    }
}

/// Effective limits. `None` lifts only the named execution budget.
#[derive(Debug, Clone, Copy)]
pub struct BudgetLimits {
    pub steps: Option<u64>,
    pub mem_bytes: Option<u64>,
}

impl From<Budget> for BudgetLimits {
    fn from(value: Budget) -> Self {
        Self {
            steps: Some(value.steps),
            mem_bytes: Some(value.mem_bytes),
        }
    }
}

impl Default for BudgetLimits {
    fn default() -> Self {
        Budget::default().into()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BudgetKind {
    Steps,
    Allocation,
}

impl BudgetKind {
    pub fn reason(self) -> &'static str {
        match self {
            Self::Steps => "step budget exhausted",
            Self::Allocation => "shadow-memory budget exhausted",
        }
    }
}

/// The counters before admitting the operation that would exceed a limit.
#[derive(Debug, Clone, Copy)]
pub struct BudgetStop {
    pub kind: BudgetKind,
    pub steps_used: u64,
    pub allocation_bytes_used: u64,
    pub limits: BudgetLimits,
    pub requested_bytes: Option<u64>,
    pub span: Option<Span>,
}

/// An honest refusal; budget counters are attached only to budget stops.
#[derive(Debug)]
pub struct RunRefusal {
    pub reason: NotYet,
    pub budget: Option<Box<BudgetStop>>,
}

impl From<NotYet> for RunRefusal {
    fn from(reason: NotYet) -> Self {
        Self {
            reason,
            budget: None,
        }
    }
}

/// Where a checked run's program output goes AS IT IS WRITTEN (s250,
/// wolf-lang#810's `--nocapture`). The machine always captures — the
/// verdict, the record and a failing test's report read the capture —
/// and an echo also hands every write to the `wolf` process's own
/// stream at the moment the program makes it, so a passing test's
/// `SKIP:` lines are seen (#571's evidence rule) and a slow one is
/// watched rather than waited on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Echo {
    /// Capture only: the default, and every machine's posture before s250.
    #[default]
    Off,
    /// The program's standard output to the process's, its standard
    /// error to the process's.
    Split,
    /// Both to the process's standard error: a `--json` run, whose
    /// standard output is the event stream.
    Stderr,
}

/// What a checked run is FOR, beyond its budget and its entry (s250).
#[derive(Debug, Clone, Copy, Default)]
pub struct RunOpts<'a> {
    /// Complete byte argv, including argv[0]; empty when not supplied.
    pub argv: &'a [Vec<u8>],
    /// See [`Echo`].
    pub echo: Echo,
    /// The run is a `wolf test` test (s250, wolf-lang#810): `os_exe()`
    /// refuses by name ([`OS_EXE_UNDER_TEST`]) instead of answering the
    /// `wolf` binary, the executable this machine runs inside, so a test
    /// that re-spawns the program under test never starts the compiler
    /// with the program's arguments. `[os.proc.exe]`; outside `wolf test`
    /// (`conform-run --checked`, `wolf run --checked`) `os_exe()` is
    /// unchanged.
    pub under_test: bool,
}

/// The refusal `os_exe()` answers on the checked machine under `wolf
/// test` ([`RunOpts::under_test`]). `wolf test` runs a refused `main`
/// test natively, where `os_exe()` is the test's own executable.
pub const OS_EXE_UNDER_TEST: &str = "`os_exe()` under `wolf test`: the checked machine runs \
     inside the `wolf` binary, so it has no test executable to name ([os.proc.exe])";

/// Render a UB finding as the user-facing E1401 diagnostic: the row,
/// the responsible operation, and the licensed optimization it would
/// break (the D2 pairing, executable).
pub fn ub_diagnostic(f: &UbFinding) -> Diagnostic {
    Diagnostic::error(
        codes::E1401,
        f.span,
        format!(
            "undefined behavior: [mem.ub] row {} — {}",
            f.row.as_str(),
            f.message
        ),
    )
    .with_label("the operation that reaches undefined behavior")
    .with_secondary(
        f.tag_span,
        "the provenance this operation violates was created here",
    )
    .with_note(format!(
        "this row licenses {} — compiled code may already have been transformed \
         under that assumption, so the behavior of an unchecked build is undefined \
         ([{}]). The `--checked` machine reports it deterministically instead.",
        f.row.licensed(),
        f.row.clause(),
    ))
}

// ------------------------------------------------------------- machine --

/// Every block starts at a multiple of this, and the first block at this.
const ALLOC_ALIGN: u64 = 0x1_0000;
const REGION_BACKING: u64 = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TagState {
    Reserved,
    Active,
    Frozen,
    Disabled,
}

#[derive(Debug, Clone)]
struct Tag {
    parent: Option<u32>,
    state: TagState,
    protected: u32,
    exposed: bool,
    origin: Span,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeadReason {
    CFree,
    RegionFreed,
}

#[derive(Debug)]
struct Allocation {
    /// The address of its first byte.
    base: u64,
    size: u64,
    bytes: Vec<u8>,
    init: Vec<bool>,
    /// The region current when this was allocated: its owner, unless C's
    /// allocator returned it ([`Allocation::owner`]).
    region: usize,
    from_malloc: bool,
    live: bool,
    dead: Option<DeadReason>,
    tags: Vec<Tag>,
    span: Span,
}

impl Allocation {
    /// The region that owns this allocation; `None` for a block C's
    /// allocator returned, which is C's until `c.free`
    /// (`[abi.c.import.own]`).
    fn owner(&self) -> Option<usize> {
        (!self.from_malloc).then_some(self.region)
    }

    /// Retire the backing, but quarantine the identity, bounds and tag
    /// tree for stale-pointer diagnostics (D21). The cumulative budget
    /// does not refund a charge when the backing goes away.
    fn retire(&mut self, reason: DeadReason) -> u64 {
        debug_assert!(self.live);
        let bytes = shadow_backing::extent::<u8>(self.bytes.capacity())
            .expect("checked shadow bytes capacity");
        let init = shadow_backing::extent::<bool>(self.init.capacity())
            .expect("checked shadow init capacity");
        let released = bytes
            .checked_add(init)
            .expect("checked shadow buffer total");
        self.live = false;
        self.dead = Some(reason);
        for tag in &mut self.tags {
            tag.state = TagState::Disabled;
        }
        self.bytes = Vec::new();
        self.init = Vec::new();
        released
    }

    /// Where a block of `size` bytes goes after `prev`, the newest one: the
    /// first aligned address that leaves `prev` its bytes and its
    /// one-past-the-end address, and leaves at least one address after that
    /// to nobody. Freed blocks keep their addresses, so none is used twice.
    fn place(prev: Option<&Self>, size: u64) -> Result<u64, shadow_backing::Error> {
        let free = match prev {
            Some(a) => a
                .base
                .checked_add(a.size)
                .and_then(|end| end.checked_add(2)),
            None => Some(1),
        };
        free.and_then(|at| at.checked_next_multiple_of(ALLOC_ALIGN))
            // The new block's one-past-the-end address must exist too.
            .filter(|base| base.checked_add(size).is_some())
            .ok_or(shadow_backing::Error::Addresses)
    }
}

/// A raw pointer value: provenance (allocation + tag) or dangling.
#[derive(Debug, Clone, Copy)]
struct PtrVal {
    /// `None`: wildcard that resolved to no live exposed allocation —
    /// dangling; deref is L2.
    alloc: Option<usize>,
    tag: u32,
    offset: i64,
    /// The absolute address (implementation-specified layout: base +
    /// offset; a protocol fact, never a comparison surface).
    addr: u64,
}

#[derive(Debug)]
struct DynRegion {
    live: bool,
    frozen: bool,
    backing: Option<usize>,
    span: Span,
    /// Bytes ever charged by allocations attributed to this region
    /// (s131, #187): this machine's own ledger for the accounting
    /// queries — cumulative over the region's lifetime, zero at
    /// creation, in the shadow-memory model's units (each modeled
    /// allocation's size, not the native tier's rounded container
    /// charges; `[mem.region.account.1]` pins the relations, not the
    /// units).
    charged: u64,
    /// The creation-time byte budget (s132, `[mem.region.cap.1]`,
    /// D68/#187): a charge that takes `charged` past this traps
    /// `alloc-contract` at the charging site — in THIS machine's
    /// units, like the ledger itself (the cap compares against the
    /// ledger, whatever the tier's ledger charges). `None` =
    /// unbounded.
    cap: Option<u64>,
}

#[derive(Debug, Clone)]
struct PoolSlot {
    generation: i64,
    live: bool,
    value: Value,
}

#[derive(Debug)]
struct RcCell {
    strong: u32,
    weak: u32,
    value: Value,
}

/// A dynamic value. Copy-ness mirrors the static `is_copy` set:
/// scalars, strings (immutable views), ranges, handles, raw pointers
/// copy; aggregates, containers, cells and regions move.
#[derive(Debug)]
#[cfg_attr(not(feature = "payload-observe"), derive(Clone))]
enum Value {
    Unit,
    Int(i64),
    Bool(bool),
    /// A `char` (s121, D58): a Unicode scalar value — the host `char`
    /// carries exactly the ruled domain (`0..=0x10FFFF` minus the
    /// surrogate gap), so an out-of-domain `Value::Char` is
    /// unconstructible by the same rule the compiled lanes trap on.
    Char(char),
    /// A `byte` (s135, D72): one octet. The host `u8` IS the ruled
    /// domain, so an out-of-range byte is unconstructible; the cast
    /// in truncates (`n as u8`, the low eight bits) and the cast out
    /// widens, and every operator widens first ([type.byte.op]) — a
    /// `Value::Byte` never reaches integer arithmetic as itself. The
    /// list slot it charges is ONE byte (`slot_bytes`), the property
    /// wolf-lang#203 asked for on this tier.
    Byte(u8),
    /// The executable float (s38): `f64` values under IEEE semantics —
    /// arithmetic never traps (X3 is integer law; inf/nan are values).
    /// `f32` stays an honest refusal until a use case rules its
    /// rounding story.
    F64(f64),
    Str(Text),
    Range {
        start: i64,
        end: i64,
        /// `range[char]` rather than `range[int]` (s158,
        /// `[type.range.name]`): the endpoints are scalar values, and
        /// this says to read them back as `char` — `r.start` on
        /// `'a'..'d'` is `a`, not `97`.
        chars: bool,
    },
    Struct {
        fields: Slots<(String, Value)>,
    },
    /// A top-level fn as a VALUE (s95/s97's fn values, the checked
    /// twin): the body index. Copies — a fn value is a pointer.
    Fn(usize),
    /// A trait object (D47/s98's checked twin): the concrete type's
    /// name rides the value so `dyn_call` dispatch can resolve the
    /// impl at run time — the executor's answer to the native pair's
    /// vtable half. Value-semantic: the mem tier's static loan (the
    /// pair borrows its place) already refused every program where
    /// cloning the inner is observable.
    Dyn {
        concrete: String,
        inner: Box<Value>,
    },
    Enum {
        variant: String,
        payload: Vec<Value>,
    },
    List(usize),
    /// A `Map[K, V]` (s152, `[type.map]`): an index into the
    /// machine's map arena — entries in insertion order, keys one of
    /// the four `[type.map.key]` admits. Moves, like a `List`.
    Map(usize),
    Pool(usize),
    /// A `channel[T]` (#342, `[conc.chan]`): an index into the
    /// machine's channel arena. A handle — copying it names the same
    /// channel, as the native tier's pointer does.
    Chan(usize),
    Handle {
        index: usize,
        generation: i64,
    },
    Shared(usize),
    Weak(usize),
    Region(usize),
    /// A closure (s226): an index into the machine's closure arena —
    /// the body and the captures copied at construction
    /// (`[gram.expr.closure]`; lupin's reading). A fn value copies.
    Closure(usize),
    /// A `Mutex` (s226, `[conc.mm.hb.mutex]`): a scheduler-owned sync
    /// object, by creation order (`[conc.when.order]`'s canonical order).
    Mutex(usize),
    /// A scope handle (s226, `[conc.task.scope]`): `Scope`, an ordinary
    /// value a function can be handed.
    TaskScope(usize),
    /// A proc handle (s226, `[conc.proc.handle]`): `Proc[T]`.
    Proc(usize),
    Ptr(PtrVal),
    /// An error-channel value (`!T`'s row half): tag + payload.
    ErrTag {
        tag: String,
        payload: Vec<Value>,
    },
    /// A `mut` parameter: an alias of the caller's place.
    Ref(Place),
    Moved,
    Uninit,
}

impl Value {
    fn owned_text(value: impl Into<Text>) -> Self {
        Self::Str(value.into())
    }

    fn is_copy(&self) -> bool {
        matches!(
            self,
            Value::Unit
                | Value::Int(_)
                | Value::Bool(_)
                | Value::Char(_)
                | Value::Byte(_)
                | Value::F64(_)
                | Value::Str(_)
                | Value::Range { .. }
                | Value::Handle { .. }
                | Value::Ptr(_)
                | Value::Fn(_)
                | Value::Chan(_)
                | Value::Closure(_)
                | Value::Mutex(_)
                | Value::TaskScope(_)
                | Value::Proc(_)
        )
    }
}

/// A `Map` key as the machine compares it (s152, `[type.map.key]`):
/// exactly the four admitted key types, so equality is the language's
/// own and never a user impl's.
#[derive(Debug, PartialEq)]
#[cfg_attr(not(feature = "payload-observe"), derive(Clone))]
enum MapKey {
    Int(i64),
    Str(String),
    Char(char),
    Bool(bool),
}

impl MapKey {
    fn of(v: &Value) -> Option<MapKey> {
        match v {
            Value::Int(i) => Some(MapKey::Int(*i)),
            Value::Str(s) => {
                #[cfg(feature = "payload-observe")]
                let copied = crate::payload_observer::clone_string(s);
                #[cfg(not(feature = "payload-observe"))]
                let copied = s.to_string();
                Some(MapKey::Str(copied))
            }
            Value::Char(c) => Some(MapKey::Char(*c)),
            Value::Bool(b) => Some(MapKey::Bool(*b)),
            _ => None,
        }
    }

    fn value(&self) -> Value {
        match self {
            MapKey::Int(i) => Value::Int(*i),
            MapKey::Str(s) => {
                #[cfg(feature = "payload-observe")]
                let copied = crate::payload_observer::clone_string(s);
                #[cfg(not(feature = "payload-observe"))]
                let copied = s.clone();
                Value::owned_text(copied)
            }
            MapKey::Char(c) => Value::Char(*c),
            MapKey::Bool(b) => Value::Bool(*b),
        }
    }
}

/// One step of a place path, indices resolved at path-build time.
#[derive(Debug, PartialEq)]
#[cfg_attr(not(feature = "payload-observe"), derive(Clone))]
enum PStep {
    Field(String),
    ListIdx {
        index: i64,
        span: Span,
    },
    /// `m[k]` as a WRITE target (`[mem.map.absent]`): the insert-or-
    /// replace place. Reads never build this step — an absent key
    /// answers the `none` row at the expression, not a place fault.
    MapKey {
        key: MapKey,
        span: Span,
    },
    PoolIdx {
        index: usize,
        generation: i64,
        span: Span,
    },
}

/// An absolute place: frame-indexed local plus a resolved path.
#[derive(Debug, PartialEq)]
#[cfg_attr(not(feature = "payload-observe"), derive(Clone))]
struct Place {
    frame: usize,
    local: usize,
    path: Vec<PStep>,
}

/// Why evaluation stopped (beyond a value).
#[derive(Debug)]
enum Stop {
    Trap(TrapInfo),
    Ub(UbFinding),
    Refuse(NotYet),
    Budget(BudgetStop),
    Guard(&'static str),
    /// `os_exit(code)` (s40): the program asked to stop — an ordinary
    /// exit verdict, not a trap. Defers do NOT run (the documented
    /// `os.exit` contract: immediate termination; native calls the
    /// runtime exit with the same rule).
    Exit(u8),
    /// s226 (`[conc.proc.kill]`): this task's proc was killed, or the
    /// run is ending — the task unwinds without running user code (no
    /// `defer` runs on a `Stop`). Never a verdict: a task's own end.
    Killed,
}

impl Stop {
    /// Attribute an allocation refusal to its innermost evaluating site.
    fn at(mut self, span: Span) -> Self {
        if let Self::Budget(stop) = &mut self {
            stop.span.get_or_insert(span);
        }
        self
    }
}

/// Control flow out of an expression.
enum Flow {
    Val(Value),
    Return(Value),
    /// A row error unwinding. The flag is PROPAGATION (#122): `false`
    /// for a raw row value (a raise site, a fallible call's error
    /// half) — the shape that BINDS at `let`/`var` (D52's
    /// declared-row-first reading; rows are values, and native and
    /// lupin both bind here) — `true` once a `?` has explicitly
    /// propagated it, which keeps unwinding through every binder.
    Err(Value, bool),
    Break,
    Continue,
}

/// A raw (non-propagating) row error — see [`Flow::Err`].
/// Does an argument name a place, which keeps its owner through the call?
/// Anything else — a call, a `move`, an `if` — hands over a value.
fn names_a_place(v: &GreenNode) -> bool {
    let mut v = v;
    while let Some(inner) = ParenExpr::cast(v).and_then(|p| p.expr()) {
        v = inner;
    }
    matches!(
        v.kind,
        SyntaxKind::PathExpr | SyntaxKind::MemberExpr | SyntaxKind::BracketApply
    )
}

fn raise(v: Value) -> Flow {
    Flow::Err(v, false)
}

type E<T> = Result<T, Stop>;
type AssertionOperands = [(Value, Option<TyId>); 2];

/// What a place lookup (or a byte view) found (wolf-lang#481): the
/// thing itself, nothing ("not a place" — the caller evaluates the
/// expression instead, and no operand has run), or the FLOW an operand
/// produced on the way (a propagating `?`, a `return`, a `break`). An
/// operand runs once ([mem.model.order]), so a flow is handed back and
/// returned by the caller, never dropped and re-run by its fallback.
enum Found<T> {
    At(T),
    Not,
    Flow(Flow),
}

/// What a slice's endpoints are resolved against: a `str`'s length, which
/// no endpoint can change, or a list's, read when it is asked for.
enum SliceLen {
    Known(i64),
    OfList(usize),
    // The path operands have run; the endpoints may still replace the list.
    Place(Place, Span),
}

/// One end of a slice before the length is known: an offset, or a count
/// back from the end (an open upper side is none back).
#[derive(Clone, Copy)]
enum SliceEnd {
    At(i64),
    Back(i64),
}

impl SliceEnd {
    fn within(self, len: i64) -> i64 {
        match self {
            SliceEnd::At(n) => n,
            SliceEnd::Back(n) => len.wrapping_sub(n),
        }
    }
}

/// `Found` as an `Option`, returning an operand's flow from the
/// enclosing `E<Flow>` function at the point its `eval` fallback would
/// have returned it.
macro_rules! found {
    ($e:expr) => {
        match $e? {
            Found::At(x) => Some(x),
            Found::Not => None,
            Found::Flow(f) => return Ok(f),
        }
    };
}

macro_rules! val {
    ($e:expr) => {
        match $e? {
            Flow::Val(v) => v,
            other => return Ok(other),
        }
    };
}

// After the macros: a child module sees them only below their
// definition.
mod tasks;

/// Scope-exit obligation, LIFO with the defers
/// (`[mem.shared.drop.1]`).
enum Cleanup<'t> {
    Defer(&'t GreenNode, bool),
    /// A `shared`/`weak` local's drop-if-live.
    DropLocal(usize),
    /// A first-class region value's binding-scope free.
    FreeRegionLocal(usize),
}

struct Scope<'t> {
    names: Vec<(String, usize)>,
    cleanup: Vec<Cleanup<'t>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum ReadStorage {
    List(usize),
    Map(usize),
    Pool(usize),
}

fn read_storage(v: &Value) -> Option<ReadStorage> {
    match v {
        Value::List(id) => Some(ReadStorage::List(*id)),
        Value::Map(id) => Some(ReadStorage::Map(*id)),
        Value::Pool(id) => Some(ReadStorage::Pool(*id)),
        _ => None,
    }
}

// Source spans are diagnostic coordinates, not part of a place's identity.
fn same_step(a: &PStep, b: &PStep) -> bool {
    match (a, b) {
        (PStep::Field(a), PStep::Field(b)) => a == b,
        (PStep::ListIdx { index: a, .. }, PStep::ListIdx { index: b, .. }) => a == b,
        (PStep::MapKey { key: a, .. }, PStep::MapKey { key: b, .. }) => a == b,
        (
            PStep::PoolIdx {
                index: a,
                generation: ag,
                ..
            },
            PStep::PoolIdx {
                index: b,
                generation: bg,
                ..
            },
        ) => a == b && ag == bg,
        _ => false,
    }
}

struct Frame<'t> {
    body: usize,
    // A read parameter's arena storage remains the caller's. Moves out
    // of it are tombstones in THIS activation, never writes to the arena.
    read_roots: Vec<Value>,
    read_moves: Vec<(ReadStorage, Vec<PStep>)>,
    locals: Vec<Value>,
    scopes: Vec<Scope<'t>>,
    /// s255 (`[mem.region.outer-write]`): per local, the ambient
    /// stack's depth at its declaration — the region ambient there is
    /// `ambient[depth - 1]` (a parameter's: the frame's entry ambient,
    /// the caller's current region), and a store into the local from a
    /// deeper stack is a write into an OUTER value.
    decl_depth: Vec<usize>,
    /// wolf-lang#1092: the regions the calls being evaluated here lend that
    /// no binding owns (`f(make())`), innermost call last. Each ends with
    /// its call.
    lent_temporaries: Vec<Value>,
}

/// Per-body evaluation context: the typed side tables, span-keyed.
/// s290 (`[os.ready.set]`): one entry of a checked readiness set — a
/// handle of either table, its interest (1 read, 2 write, 3 both) and the
/// caller's key.
#[derive(Debug, Clone, Copy)]
struct ReadyEntry {
    net: bool,
    handle: i64,
    interest: i64,
    key: i64,
}

/// One open socket in the checked machine's table (s39 net tier).
#[derive(Debug)]
enum NetSock {
    Listener(std::net::TcpListener),
    Stream(std::net::TcpStream),
    /// s136 (#227, `[os.net.unix]`): an `AF_UNIX` listener and its
    /// path — unlinked at `net_close` (the runtime's posture, mirrored).
    #[cfg(unix)]
    UnixListener(std::os::unix::net::UnixListener, std::path::PathBuf),
    #[cfg(unix)]
    UnixStream(std::os::unix::net::UnixStream),
    /// wolf-lang#835 (`[os.net.connect.start]`): a connect started and not
    /// yet finished — the socket, non-blocking until it is, and once the
    /// host has told of a failure its row and number, kept because the
    /// host tells it once. No call but the waits, the finish and the close
    /// takes one.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    Dialling(std::net::TcpStream, Option<(&'static str, i64)>),
}

impl NetSock {
    fn is_stream(&self) -> bool {
        match self {
            NetSock::Stream(_) => true,
            #[cfg(unix)]
            NetSock::UnixStream(_) => true,
            _ => false,
        }
    }

    /// A duplicate (close-on-exec) of the socket's descriptor, for a
    /// child's map (`[os.proc.fds]`).
    #[cfg(unix)]
    fn duplicate(&self) -> std::io::Result<std::fs::File> {
        use std::os::fd::AsFd as _;
        let fd = match self {
            NetSock::Listener(l) => l.as_fd(),
            NetSock::Stream(s) => s.as_fd(),
            NetSock::UnixListener(l, _) => l.as_fd(),
            NetSock::UnixStream(s) => s.as_fd(),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            NetSock::Dialling(s, _) => s.as_fd(),
        };
        fd.try_clone_to_owned().map(std::fs::File::from)
    }

    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        use std::io::Read as _;
        match self {
            NetSock::Stream(s) => s.read(buf),
            #[cfg(unix)]
            NetSock::UnixStream(s) => s.read(buf),
            _ => Err(std::io::Error::from(std::io::ErrorKind::Other)),
        }
    }

    fn write_all(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        use std::io::Write as _;
        match self {
            NetSock::Stream(s) => s.write_all(bytes),
            #[cfg(unix)]
            NetSock::UnixStream(s) => s.write_all(bytes),
            _ => Err(std::io::Error::from(std::io::ErrorKind::Other)),
        }
    }

    /// s141 (#254, `[os.net.writev]`): every part in order as one
    /// gathered write — std's `write_vectored` (`writev(2)` on
    /// unix, `WSASend` on windows) driven to completion, the mirror
    /// of the runtime's `NetTable::writev`. Empty parts never reach
    /// the kernel; the checked machine's streams are blocking, so a
    /// short write is followed by the next syscall, never a park.
    fn write_all_vectored(&mut self, parts: &[Vec<u8>]) -> std::io::Result<()> {
        use std::io::Write as _;
        let mut slices: Vec<std::io::IoSlice<'_>> = parts
            .iter()
            .filter(|p| !p.is_empty())
            .map(|p| std::io::IoSlice::new(p))
            .collect();
        let mut bufs: &mut [std::io::IoSlice<'_>] = &mut slices;
        while !bufs.is_empty() {
            let n = match self {
                NetSock::Stream(s) => s.write_vectored(bufs),
                #[cfg(unix)]
                NetSock::UnixStream(s) => s.write_vectored(bufs),
                _ => Err(std::io::Error::from(std::io::ErrorKind::Other)),
            }?;
            if n == 0 {
                return Err(std::io::Error::from(std::io::ErrorKind::WriteZero));
            }
            std::io::IoSlice::advance_slices(&mut bufs, n);
        }
        Ok(())
    }

    /// s141 (#254, `[os.net.nodelay]`): the TCP stream's Nagle
    /// switch; any other socket is `io` (the option is TCP's).
    fn set_nodelay(&mut self, on: bool) -> std::io::Result<()> {
        match self {
            NetSock::Stream(s) => s.set_nodelay(on),
            _ => Err(std::io::Error::from(std::io::ErrorKind::Other)),
        }
    }

    /// s141 (#254): the posture a TCP stream enters the table with,
    /// the runtime's `push_stream` mirrored — Nagle OFF. A unix
    /// stream has no such option and passes through.
    fn under_posture(self) -> std::io::Result<NetSock> {
        if let NetSock::Stream(s) = &self {
            s.set_nodelay(true)?;
        }
        Ok(self)
    }

    fn set_timeouts(&mut self, budget: Option<std::time::Duration>) -> std::io::Result<()> {
        match self {
            NetSock::Stream(s) => s
                .set_read_timeout(budget)
                .and_then(|()| s.set_write_timeout(budget)),
            #[cfg(unix)]
            NetSock::UnixStream(s) => s
                .set_read_timeout(budget)
                .and_then(|()| s.set_write_timeout(budget)),
            _ => Err(std::io::Error::from(std::io::ErrorKind::Other)),
        }
    }

    /// Is the stream's handle still live (EBADF says no)? The #224
    /// reset-socket probe, either family.
    fn alive(&self) -> bool {
        match self {
            NetSock::Stream(s) => s.local_addr().is_ok(),
            #[cfg(unix)]
            NetSock::UnixStream(s) => s.local_addr().is_ok(),
            _ => false,
        }
    }

    /// One accepted connection of the listener's family; an armed
    /// budget bounds the park (s106 — the `timeout` tag, reachable).
    /// s226: is there something to accept or read within `timeout_ms`?
    fn poll_readable(&self, timeout_ms: i32) -> std::io::Result<bool> {
        #[cfg(unix)]
        let raw = {
            use std::os::fd::AsRawFd as _;
            match self {
                NetSock::Listener(l) => l.as_raw_fd(),
                NetSock::Stream(st) => st.as_raw_fd(),
                NetSock::UnixListener(l, _) => l.as_raw_fd(),
                NetSock::UnixStream(st) => st.as_raw_fd(),
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                NetSock::Dialling(st, _) => st.as_raw_fd(),
            }
        };
        #[cfg(windows)]
        let raw = {
            use std::os::windows::io::AsRawSocket as _;
            match self {
                NetSock::Listener(l) => l.as_raw_socket(),
                NetSock::Stream(st) => st.as_raw_socket(),
            }
        };
        #[cfg(any(unix, windows))]
        {
            checked_poll_readable(&[(raw, false)], timeout_ms)
                .map(|flags| flags.first().copied().unwrap_or(true))
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = timeout_ms;
            Ok(true)
        }
    }

    /// s245 (wolf-lang#777): can a write go within `timeout_ms` — room in
    /// the send buffer, or an error or hang-up the write will report?
    /// `poll_readable`'s twin.
    fn poll_writable(&self, timeout_ms: i32) -> std::io::Result<bool> {
        #[cfg(unix)]
        let raw = {
            use std::os::fd::AsRawFd as _;
            match self {
                NetSock::Listener(l) => l.as_raw_fd(),
                NetSock::Stream(st) => st.as_raw_fd(),
                NetSock::UnixListener(l, _) => l.as_raw_fd(),
                NetSock::UnixStream(st) => st.as_raw_fd(),
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                NetSock::Dialling(st, _) => st.as_raw_fd(),
            }
        };
        #[cfg(windows)]
        let raw = {
            use std::os::windows::io::AsRawSocket as _;
            match self {
                NetSock::Listener(l) => l.as_raw_socket(),
                NetSock::Stream(st) => st.as_raw_socket(),
            }
        };
        #[cfg(any(unix, windows))]
        {
            checked_poll_writable(raw, timeout_ms)
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = timeout_ms;
            Ok(true)
        }
    }

    /// s245 (wolf-lang#777): one gathered write of what the socket takes
    /// NOW — the socket nonblocking for this one call, then blocking
    /// again, as the machine's streams always are. `WouldBlock` is a full
    /// send buffer.
    fn write_now(&mut self, bufs: &[std::io::IoSlice<'_>]) -> std::io::Result<usize> {
        use std::io::Write as _;
        match self {
            NetSock::Stream(s) => {
                s.set_nonblocking(true)?;
                let r = s.write_vectored(bufs);
                s.set_nonblocking(false)?;
                r
            }
            #[cfg(unix)]
            NetSock::UnixStream(s) => {
                s.set_nonblocking(true)?;
                let r = s.write_vectored(bufs);
                s.set_nonblocking(false)?;
                r
            }
            _ => Err(std::io::Error::from(std::io::ErrorKind::Other)),
        }
    }

    /// s245: the write budget a stream carries (`net_deadline` arms both
    /// directions).
    fn write_budget(&self) -> Option<std::time::Duration> {
        match self {
            NetSock::Stream(s) => s.write_timeout().ok().flatten(),
            #[cfg(unix)]
            NetSock::UnixStream(s) => s.write_timeout().ok().flatten(),
            _ => None,
        }
    }

    /// s226: the read budget a stream carries (`net_deadline`).
    fn read_budget(&self) -> Option<std::time::Duration> {
        match self {
            NetSock::Stream(s) => s.read_timeout().ok().flatten(),
            #[cfg(unix)]
            NetSock::UnixStream(s) => s.read_timeout().ok().flatten(),
            _ => None,
        }
    }

    fn accept_with(&self, budget: Option<std::time::Duration>) -> std::io::Result<NetSock> {
        match self {
            NetSock::Listener(l) => match budget {
                Some(b) => accept_deadline(l, b).map(|(s, _)| NetSock::Stream(s)),
                None => l.accept().map(|(s, _)| NetSock::Stream(s)),
            },
            #[cfg(unix)]
            NetSock::UnixListener(l, _) => match budget {
                Some(b) => accept_deadline_unix(l, b).map(|(s, _)| NetSock::UnixStream(s)),
                None => l.accept().map(|(s, _)| NetSock::UnixStream(s)),
            },
            _ => Err(std::io::Error::from(std::io::ErrorKind::Other)),
        }
    }
}

/// The s39 net row-tag mapping: `io::ErrorKind` → net row tag. Mirrors
/// `wolf_rt::net::err_tag` by hand — wolf_mem and wolf_rt may not see
/// each other (the locked graph; D15) — and the driver's `net_parity`
/// test pins the two, exactly the fmt-shim precedent. Public for that
/// test alone.
pub fn net_err_tag(kind: std::io::ErrorKind) -> &'static str {
    use std::io::ErrorKind as K;
    match kind {
        K::ConnectionRefused => "refused",
        K::TimedOut | K::WouldBlock => "timeout",
        K::ConnectionReset | K::ConnectionAborted | K::BrokenPipe | K::NotConnected => "closed",
        // s136 (#227): the unix-domain path rows — declared only by
        // `net_listen_unix`/`net_connect_unix`; `coarse` folds them to
        // `io` everywhere else.
        K::NotFound => "not_found",
        K::PermissionDenied => "denied",
        K::AddrInUse => "exists",
        _ => "io",
    }
}

/// OS entropy for the checked lane's `os_random` (s118, #143): the
/// HAND MIRROR of `wolf_rt::random::fill` — wolf_mem and wolf_rt may
/// not see each other (the locked graph; D15), so the platform matrix
/// of spec `[os.random.platform]` is implemented here directly, the
/// [`net_err_tag`] precedent. `true` iff EVERY byte came from the
/// platform CSPRNG; on `false` the caller traps (`[os.random.trap]`)
/// — there is deliberately no fallback of any kind in this function.
///
/// Linux: `getrandom(2)` flags 0 (blocks only until the pool
/// initializes; EINTR retries; short reads continue).
#[cfg(target_os = "linux")]
fn os_entropy_fill(buf: &mut [u8]) -> bool {
    let mut done = 0usize;
    while done < buf.len() {
        let rest = &mut buf[done..];
        // SAFETY: live buffer, correct length, flags 0.
        let n = unsafe { libc::getrandom(rest.as_mut_ptr().cast(), rest.len(), 0) };
        if n < 0 {
            if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return false;
        }
        done += n as usize;
    }
    true
}

/// macOS / FreeBSD: `getentropy(3)` in 256-byte chunks (the call's own
/// per-request cap — a larger request is EIO by contract).
#[cfg(any(target_os = "macos", target_os = "freebsd"))]
fn os_entropy_fill(buf: &mut [u8]) -> bool {
    for chunk in buf.chunks_mut(256) {
        // SAFETY: live chunk, length <= 256 by construction.
        if unsafe { libc::getentropy(chunk.as_mut_ptr().cast(), chunk.len()) } != 0 {
            return false;
        }
    }
    true
}

/// Windows (tier-1): `BCryptGenRandom` with the system-preferred RNG —
/// the documented modern call, declared directly against bcrypt.dll
/// (no crate; the wolf_rt::random posture).
#[cfg(windows)]
fn os_entropy_fill(buf: &mut [u8]) -> bool {
    #[link(name = "bcrypt")]
    unsafe extern "system" {
        fn BCryptGenRandom(
            halgorithm: *mut core::ffi::c_void,
            pbbuffer: *mut u8,
            cbbuffer: u32,
            dwflags: u32,
        ) -> i32;
    }
    const BCRYPT_USE_SYSTEM_PREFERRED_RNG: u32 = 0x0000_0002;
    for chunk in buf.chunks_mut(1 << 30) {
        // SAFETY: live chunk; length fits u32 by construction.
        let status = unsafe {
            BCryptGenRandom(
                std::ptr::null_mut(),
                chunk.as_mut_ptr(),
                chunk.len() as u32,
                BCRYPT_USE_SYSTEM_PREFERRED_RNG,
            )
        };
        if status != 0 {
            return false;
        }
    }
    true
}

/// The NAMED platform gap (`[os.random.platform]`): no entropy backend
/// here yet, so `os_random` TRAPS — never a PRNG, never silence.
#[cfg(not(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "freebsd",
    windows
)))]
fn os_entropy_fill(_buf: &mut [u8]) -> bool {
    false
}

/// Accept under a deadline budget on the checked lane's v0 blocking
/// path (s106, `net_deadline`): std's listener has no timed accept,
/// so the emulation polls nonblocking until the budget elapses — the
/// checked twin of the native reactor's timer wheel. A fired budget
/// is `TimedOut`, which [`net_err_tag`] resolves as the `timeout` row.
/// `accept_deadline`'s unix-domain twin (s136): the same 1 ms poll
/// against the budget, over an `AF_UNIX` listener.
#[cfg(unix)]
fn accept_deadline_unix(
    l: &std::os::unix::net::UnixListener,
    budget: std::time::Duration,
) -> std::io::Result<(
    std::os::unix::net::UnixStream,
    std::os::unix::net::SocketAddr,
)> {
    let t0 = std::time::Instant::now();
    l.set_nonblocking(true)?;
    let out = loop {
        match l.accept() {
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                if t0.elapsed() >= budget {
                    break Err(std::io::Error::from(std::io::ErrorKind::TimedOut));
                }
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            other => break other,
        }
    };
    let _ = l.set_nonblocking(false);
    if let Ok((s, _)) = &out {
        let _ = s.set_nonblocking(false);
    }
    out
}

/// wolf-lang#1146 (`[os.net.connect.within]`): the checked machine's dial
/// with a budget, the HAND MIRROR of `wolf_rt::net::dial_within` (wolf_mem
/// and wolf_rt may not see each other; D15): the name resolved first and
/// outside the budget, then every address in turn, each given what is left
/// of it. Spent, it is `TimedOut` (the `timeout` row); otherwise the last
/// address's own error.
fn checked_dial_within(
    addr: &str,
    budget: std::time::Duration,
) -> std::io::Result<std::net::TcpStream> {
    use std::net::ToSocketAddrs as _;
    let addrs: Vec<std::net::SocketAddr> = addr.to_socket_addrs()?.collect();
    if addrs.is_empty() {
        return Err(std::io::Error::other("the name resolved to no address"));
    }
    let deadline = std::time::Instant::now() + budget;
    let mut last = None;
    for sa in addrs {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            break;
        }
        match std::net::TcpStream::connect_timeout(&sa, left) {
            Ok(s) => return Ok(s),
            Err(e) => last = Some(e),
        }
    }
    match last {
        Some(e) if std::time::Instant::now() < deadline => Err(e),
        _ => Err(std::io::Error::from(std::io::ErrorKind::TimedOut)),
    }
}

/// `sa` as the host's own socket address, and that address's length.
#[cfg(unix)]
fn checked_sockaddr_of(sa: std::net::SocketAddr) -> (libc::sockaddr_storage, libc::socklen_t) {
    use std::net::SocketAddr;
    // SAFETY: a zeroed sockaddr_storage is a valid, oversized buffer
    // for either family.
    let mut storage: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
    let len: libc::socklen_t = match sa {
        SocketAddr::V4(v4) => {
            // SAFETY: sockaddr_in fits inside sockaddr_storage.
            let sin = unsafe { &mut *(&raw mut storage).cast::<libc::sockaddr_in>() };
            sin.sin_family = libc::AF_INET as libc::sa_family_t;
            sin.sin_port = v4.port().to_be();
            sin.sin_addr = libc::in_addr {
                s_addr: u32::from_ne_bytes(v4.ip().octets()),
            };
            std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t
        }
        SocketAddr::V6(v6) => {
            // SAFETY: sockaddr_in6 fits inside sockaddr_storage.
            let sin6 = unsafe { &mut *(&raw mut storage).cast::<libc::sockaddr_in6>() };
            sin6.sin6_family = libc::AF_INET6 as libc::sa_family_t;
            sin6.sin6_port = v6.port().to_be();
            sin6.sin6_flowinfo = v6.flowinfo();
            sin6.sin6_addr = libc::in6_addr {
                s6_addr: v6.ip().octets(),
            };
            sin6.sin6_scope_id = v6.scope_id();
            std::mem::size_of::<libc::sockaddr_in6>() as libc::socklen_t
        }
    };
    (storage, len)
}

/// wolf-lang#835 (`[os.net.connect.start]`): a connect begun and not waited
/// for, the HAND MIRROR of `wolf_rt::net::start_dial` (D15).
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn checked_start_dial(sa: std::net::SocketAddr) -> std::io::Result<std::net::TcpStream> {
    use std::os::fd::FromRawFd as _;
    let family = if sa.is_ipv4() {
        libc::AF_INET
    } else {
        libc::AF_INET6
    };
    // SAFETY: plain socket creation; the result is checked below.
    let fd = unsafe { libc::socket(family, libc::SOCK_STREAM, 0) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: a fresh, open stream socket nothing else owns; owned from
    // here, so every early return closes it.
    let s = unsafe { std::net::TcpStream::from_raw_fd(fd) };
    // SAFETY: a live descriptor.
    if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    s.set_nonblocking(true)?;
    let (storage, len) = checked_sockaddr_of(sa);
    // SAFETY: a live socket, a live address and its length.
    if unsafe { libc::connect(fd, (&raw const storage).cast(), len) } < 0 {
        let e = std::io::Error::last_os_error();
        if !matches!(e.raw_os_error(), Some(libc::EINPROGRESS | libc::EINTR)) {
            return Err(e);
        }
    }
    Ok(s)
}

/// Whether the host has ended a started connect, `Err` its failure: the
/// runtime's `Entry::dial_ended`, mirrored. Writability first, because the
/// socket's error is 0 both under way and made.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn checked_dial_ended(s: &std::net::TcpStream) -> std::io::Result<bool> {
    use std::os::fd::AsRawFd as _;
    let mut p = libc::pollfd {
        fd: s.as_raw_fd(),
        events: libc::POLLOUT,
        revents: 0,
    };
    // SAFETY: one live pollfd; a timeout of 0 never waits.
    let n = unsafe { libc::poll(&raw mut p, 1, 0) };
    if n < 0 {
        let e = std::io::Error::last_os_error();
        return if e.kind() == std::io::ErrorKind::Interrupted {
            Ok(false)
        } else {
            Err(e)
        };
    }
    if n == 0 {
        return Ok(false);
    }
    match s.take_error()? {
        Some(e) => Err(e),
        None if p.revents & libc::POLLOUT != 0 => Ok(true),
        None => Err(std::io::Error::from(std::io::ErrorKind::Other)),
    }
}

/// A failed connect's row, `wolf_rt::net::dial_tag`'s; one the call does
/// not declare is `io`, as lowering makes it.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn checked_dial_tag(e: &std::io::Error, declared: &[&str]) -> &'static str {
    use crate::net_resolve::DialFail;
    let t = match crate::net_resolve::dial_fail(e) {
        DialFail::Timeout => "timeout",
        DialFail::Refused => "refused",
        DialFail::Unreachable => "unreachable",
        DialFail::Unsupported => "unsupported",
        DialFail::Io => "io",
    };
    if declared.contains(&t) { t } else { "io" }
}

/// s137 (#234, `[os.net.listen.opts]`): the checked machine's bind
/// with listener options — the HAND MIRROR of `wolf_rt::net::bind_with`
/// (wolf_mem and wolf_rt may not see each other; D15), call for call:
/// a close-on-exec stream socket, `SO_REUSEADDR` as std sets it,
/// `SO_REUSEPORT` before the bind when asked, the caller's backlog
/// hint (`<= 0`: std's 128). The driver's `net_parity` test pins the
/// two tables' rows; the option semantics per host are the runtime's
/// module doc and the clause.
#[cfg(unix)]
fn checked_bind_with(
    addr: &str,
    reuse_port: bool,
    backlog: i64,
) -> std::io::Result<std::net::TcpListener> {
    use std::net::{SocketAddr, ToSocketAddrs as _};
    use std::os::fd::FromRawFd as _;
    let sa = addr
        .to_socket_addrs()?
        .next()
        .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
    let family = match sa {
        SocketAddr::V4(_) => libc::AF_INET,
        SocketAddr::V6(_) => libc::AF_INET6,
    };
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    let ty = libc::SOCK_STREAM | libc::SOCK_CLOEXEC;
    #[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
    let ty = libc::SOCK_STREAM;
    // SAFETY: plain socket creation; the result is checked below.
    let fd = unsafe { libc::socket(family, ty, 0) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: a fresh, open stream socket nothing else owns; owned
    // from here so every early return closes it.
    let l = unsafe { std::net::TcpListener::from_raw_fd(fd) };
    #[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
    {
        // SAFETY: valid fd.
        if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    let one: libc::c_int = 1;
    let optlen = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
    for (want, opt) in [(true, libc::SO_REUSEADDR), (reuse_port, libc::SO_REUSEPORT)] {
        if !want {
            continue;
        }
        // SAFETY: valid fd, a live c_int and its true length.
        if unsafe { libc::setsockopt(fd, libc::SOL_SOCKET, opt, (&raw const one).cast(), optlen) }
            < 0
        {
            return Err(std::io::Error::last_os_error());
        }
    }
    let (storage, len) = checked_sockaddr_of(sa);
    // SAFETY: valid fd, a live sockaddr and its length.
    if unsafe { libc::bind(fd, (&raw const storage).cast(), len) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let queue = if backlog > 0 {
        i32::try_from(backlog).unwrap_or(i32::MAX)
    } else {
        128
    };
    // SAFETY: valid, bound fd.
    if unsafe { libc::listen(fd, queue) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(l)
}

/// s137 (#127, `[os.net.wait]`): the checked machine's readiness poll
/// — the HAND MIRROR of the runtime's `reactor::poll_readable`
/// (wolf_mem and wolf_rt may not see each other; D15). One flag per
/// input descriptor, in the input's order: true when the next read
/// will not block (data, a pending connection, an ended peer, an
/// error). A descriptor marked `true` is a started connect
/// (`[os.net.connect.start]`), asked whether it has ended: writable, or
/// failed. `EINTR` retries.
#[cfg(unix)]
fn checked_poll_readable(
    fds: &[(std::os::fd::RawFd, bool)],
    timeout_ms: i32,
) -> std::io::Result<Vec<bool>> {
    let mut pfds: Vec<libc::pollfd> = fds
        .iter()
        .map(|&(fd, dial)| libc::pollfd {
            fd,
            events: if dial { libc::POLLOUT } else { libc::POLLIN },
            revents: 0,
        })
        .collect();
    loop {
        // SAFETY: a live, correctly-counted pollfd array.
        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout_ms) };
        if rc < 0 {
            let e = std::io::Error::last_os_error();
            if e.raw_os_error() == Some(libc::EINTR) {
                for p in &mut pfds {
                    p.revents = 0;
                }
                continue;
            }
            return Err(e);
        }
        return Ok(pfds.iter().map(|p| p.revents != 0).collect());
    }
}

/// The windows twin of [`checked_poll_readable`] — `WSAPoll` over the
/// caller's set, declared directly (the runtime's own windows rung is
/// built on the same call; D15 keeps the two implementations apart,
/// not the syscall). Without it `net_wait` would be the one net call
/// with a per-host row, and `[os.net.wait]` would owe a refusal
/// sentence for a host whose kernel answers the question perfectly
/// well.
#[cfg(windows)]
fn checked_poll_readable(
    fds: &[(std::os::windows::io::RawSocket, bool)],
    timeout_ms: i32,
) -> std::io::Result<Vec<bool>> {
    #[repr(C)]
    struct PollFd {
        fd: usize,
        events: i16,
        revents: i16,
    }
    const POLLRDNORM: i16 = 0x0100;
    const POLLERR: i16 = 0x0001;
    const POLLHUP: i16 = 0x0002;
    const POLLNVAL: i16 = 0x0004;
    #[link(name = "ws2_32")]
    unsafe extern "system" {
        fn WSAPoll(fds: *mut PollFd, count: u32, timeout_ms: i32) -> i32;
        fn WSAGetLastError() -> i32;
    }
    let mut pfds: Vec<PollFd> = fds
        .iter()
        // No connect is started on this host, so every ask is a read.
        .map(|&(fd, _)| PollFd {
            fd: fd as usize,
            events: POLLRDNORM,
            revents: 0,
        })
        .collect();
    // SAFETY: a live, correctly-counted WSAPOLLFD array.
    let rc = unsafe { WSAPoll(pfds.as_mut_ptr(), pfds.len() as u32, timeout_ms) };
    if rc < 0 {
        // SAFETY: a plain error read.
        return Err(std::io::Error::from_raw_os_error(unsafe {
            WSAGetLastError()
        }));
    }
    let ready = POLLRDNORM | POLLHUP | POLLERR | POLLNVAL;
    Ok(pfds.iter().map(|p| p.revents & ready != 0).collect())
}

/// s245 (wolf-lang#777): [`checked_poll_readable`]'s write twin for one
/// socket: true when a write will not block (room to send, an error, a
/// hang-up). `EINTR` retries.
#[cfg(unix)]
fn checked_poll_writable(fd: std::os::fd::RawFd, timeout_ms: i32) -> std::io::Result<bool> {
    let mut p = libc::pollfd {
        fd,
        events: libc::POLLOUT,
        revents: 0,
    };
    loop {
        // SAFETY: one live pollfd.
        let rc = unsafe { libc::poll(&mut p, 1, timeout_ms) };
        if rc < 0 {
            let e = std::io::Error::last_os_error();
            if e.raw_os_error() == Some(libc::EINTR) {
                p.revents = 0;
                continue;
            }
            return Err(e);
        }
        let ready = libc::POLLOUT | libc::POLLHUP | libc::POLLERR | libc::POLLNVAL;
        return Ok(p.revents & ready != 0);
    }
}

/// The windows twin of the unix `checked_poll_writable` — `WSAPoll`, as
/// [`checked_poll_readable`]'s.
#[cfg(windows)]
fn checked_poll_writable(
    fd: std::os::windows::io::RawSocket,
    timeout_ms: i32,
) -> std::io::Result<bool> {
    #[repr(C)]
    struct PollFd {
        fd: usize,
        events: i16,
        revents: i16,
    }
    const POLLWRNORM: i16 = 0x0010;
    const POLLERR: i16 = 0x0001;
    const POLLHUP: i16 = 0x0002;
    const POLLNVAL: i16 = 0x0004;
    #[link(name = "ws2_32")]
    unsafe extern "system" {
        fn WSAPoll(fds: *mut PollFd, count: u32, timeout_ms: i32) -> i32;
        fn WSAGetLastError() -> i32;
    }
    let mut p = PollFd {
        fd: fd as usize,
        events: POLLWRNORM,
        revents: 0,
    };
    // SAFETY: one live WSAPOLLFD.
    let rc = unsafe { WSAPoll(&mut p, 1, timeout_ms) };
    if rc < 0 {
        // SAFETY: a plain error read.
        return Err(std::io::Error::from_raw_os_error(unsafe {
            WSAGetLastError()
        }));
    }
    let ready = POLLWRNORM | POLLHUP | POLLERR | POLLNVAL;
    Ok(p.revents & ready != 0)
}

fn accept_deadline(
    l: &std::net::TcpListener,
    budget: std::time::Duration,
) -> std::io::Result<(std::net::TcpStream, std::net::SocketAddr)> {
    let t0 = std::time::Instant::now();
    l.set_nonblocking(true)?;
    let out = loop {
        match l.accept() {
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                if t0.elapsed() >= budget {
                    break Err(std::io::Error::from(std::io::ErrorKind::TimedOut));
                }
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            other => break other,
        }
    };
    let _ = l.set_nonblocking(false);
    // The accepted stream must come back BLOCKING whatever the
    // listener's mode was during the poll (the checked machine's
    // budgets are the socket's own timeouts, not a reactor's).
    if let Ok((s, _)) = &out {
        let _ = s.set_nonblocking(false);
    }
    out
}

struct Ctx<'t> {
    tb: &'t TypedBody,
    node: &'t GreenNode,
    calls: HashMap<Span, &'t CallSig>,
    /// Folded comptime call sites by span (s71): the site evaluates
    /// to this constant; the machine never steps into the callee.
    folds: HashMap<Span, &'t Fold>,
    casts: HashMap<Span, (TyId, TyId, CastKind)>,
    expr_tys: HashMap<Span, TyId>,
    dispatch: HashMap<Span, &'t Dispatch>,
    src_file: usize,
    /// s207 (wolf-lang#541, `[type.unit.discard]`): the `!T` tails
    /// sema accepted in a unit context — the block's value there is
    /// `()`, and the row is lost.
    unit_discards: HashSet<Span>,
}

struct Machine<'t> {
    pkg: &'t Package,
    tc: &'t Typecheck,
    /// body index (into `tc.bodies`) -> resolved AST + tables.
    ctxs: Vec<Option<Ctx<'t>>>,
    /// (module, fn name) -> body index, top-level fns.
    fns: HashMap<(usize, String), usize>,
    /// Defining name-token span -> body index, top-level fns. The
    /// span is the same one the checker records as `CallSig::
    /// decl_span`, so a resolved call site names its body exactly —
    /// never "whichever same-named fn a hash order surfaces first"
    /// (the F-0048 verdict flake).
    fns_by_decl: HashMap<Span, usize>,
    /// (self-type name, method name) -> body index, inherent impls.
    methods: HashMap<(String, String), usize>,
    /// Trait-impl methods, keyed (self type, trait, method) — the
    /// trait in the key keeps two traits' same-named methods on one
    /// type apart (#12).
    trait_methods: HashMap<(String, String, String), usize>,
    /// Trait DEFAULT bodies, keyed (trait module, trait, method):
    /// executed when no impl overrides (s95's `Self ↦ subject`, the
    /// checked twin — the subject rides `self_tys`).
    trait_defaults: HashMap<(usize, String, String), usize>,
    /// Per-frame concrete `Self`, pushed beside `frames`: inside a
    /// trait default body the receiver types as `Rigid("Self")`, and
    /// this stack is what names the subject at nested dispatch.
    self_tys: Vec<Option<String>>,
    /// The next `call_body`'s `Self` — set by dispatch sites,
    /// consumed exactly once at frame push.
    pending_self_ty: Option<String>,
    /// Per-frame generic bindings, name → concrete nominal: built at
    /// the CALL site from the caller's own typed arguments, so a
    /// `Show.show(v)` inside `fn describe[T: Show](v: T)` can name
    /// the type `T` stands for this call (#12). The machine executes
    /// generic bodies directly — this map is its monomorphization.
    frame_rigids: Vec<HashMap<String, String>>,
    /// The next `call_body`'s rigid bindings, like `pending_self_ty`.
    pending_rigids: Option<HashMap<String, String>>,

    /// Every block there has been, in the order of their addresses.
    allocs: Vec<Allocation>,
    /// How many blocks the address lookups have read.
    #[cfg(test)]
    address_probes: u64,
    regions: Vec<DynRegion>,
    shadow: shadow_backing::Ledger,
    owned_backing: Meter,
    lists: Vec<Vec<Value>>,
    /// Each list's BIRTH region (s131, #187): the ambient region at
    /// the site that minted it — the native rule ("growth stays in
    /// the birth region"), so the ledger charges pushes to the region
    /// that owns the storage, not the region open at the push site.
    list_region: Vec<usize>,
    /// Each list's charged slots (s273, wolf-lang#943): the most
    /// elements it has ever held, which is the storage this machine
    /// keeps for it (`reset`, `clear` and `pop` keep the `Vec`'s
    /// capacity). A push charges only past it — the slot below it was
    /// charged when the list first held an element there, and
    /// `[type.list.reset]`'s "the next pushes reuse it" is then what the
    /// ledger says on this machine too.
    list_charged: Vec<usize>,
    /// The map arena (s152): each map's entries in insertion order,
    /// and each map's birth region, as for lists.
    maps: Vec<Vec<(MapKey, Value)>>,
    map_region: Vec<usize>,
    /// Each map's charged entries (s273): its high-water entry count,
    /// the `list_charged` rule for an insert after `clear` or `remove`.
    map_charged: Vec<usize>,
    pools: Vec<Vec<PoolSlot>>,
    /// s226: the scheduler — tasks, scopes, channels (the arena #342
    /// began), mutexes, procs, timers and the race detector's memory.
    /// Plain data: whichever thread holds the machine holds it.
    sched: tasks::Sched<'t>,
    /// s226: where the machine rests while it changes threads, and how
    /// a task's thread is asked for. `None` on a host with no thread to
    /// give (the fallback of [`run_checked_fn`]): one task only.
    hub: Option<std::sync::Arc<tasks::Hub<'t>>>,
    spawner: Option<std::sync::mpsc::Sender<tasks::SpawnReq<'t>>>,
    /// s226: the closure arena — one entry per closure constructed.
    closures: Vec<tasks::ClosureInst<'t>>,
    /// s226 (`[conc.when.nonest]`, `[conc.deadlock.self]`): the mutexes
    /// the running task holds.
    when_held: Vec<usize>,
    /// s226: inside an atomic operation — its two raw halves take the
    /// race detector's atomic path (`[conc.mm.atomic.raw.5]`).
    in_atomic: bool,
    /// s226: where a race on the raw store being run is reported.
    race_span: Option<Span>,
    cells: Vec<RcCell>,
    frames: Vec<Frame<'t>>,
    /// The dynamic ambient-region stack; `[0]` is the run's root
    /// region (never freed while the run lives).
    ambient: Vec<usize>,
    /// s255 (`[mem.region.outer-write]`): the region the next `copy e`
    /// evaluated is charged to — set by a store into an outer value
    /// around its right-hand side (a `Map` store's key too), taken by
    /// the prefix's `copy` arm, cleared after. That copy is `copy_out`'s
    /// materializing one, made with the region ambient, so the bytes of
    /// every `str` reached and every container re-minted charge the
    /// outer value's ledger.
    copy_target: Option<usize>,
    /// What the program wrote to standard output, as BYTES (s200,
    /// wolf-lang#405: `fs_write_chunk(1, …)` writes octets that need not
    /// be UTF-8). Decoded once, lossily, at the end of the run — the
    /// decode the driver applies to a native child's stdout for the
    /// record (`main.rs`), so the two tiers agree by construction.
    stdout: Vec<u8>,
    /// What the program wrote through `eprint`/`eprint_raw` (s38), and
    /// since s200 through `fs_write*` on descriptor 2, as bytes.
    stderr: Vec<u8>,
    /// s250 (wolf-lang#810): the capture above, also echoed as written
    /// ([`Echo`]); every write to either capture goes through
    /// [`Machine::emit`].
    echo: Echo,
    /// s250 (wolf-lang#810): this run is a `wolf test` test
    /// ([`RunOpts::under_test`]).
    under_test: bool,
    /// s200 (#407, `[os.fs.error]`): the host's number for the most recent
    /// fallible fs-family call, 0 when it succeeded or failed before the
    /// host. This machine is one task, so the word is the task's.
    last_os_error: i64,
    /// The program's standard input (s38): a caller-supplied buffer,
    /// consumed by `read_line`. Conform-run supplies none — the
    /// checked lane's default stdin is empty, so `read_line` raises
    /// `eof` deterministically.
    stdin: String,
    stdin_pos: usize,
    /// Has the program called `read_line`? A compiled program's may have
    /// read past its line, so descriptor 0 is not adopted after one
    /// (`[os.proc.adopt.stream]`); this machine's never touches the
    /// descriptor and answers the same row.
    read_line_ran: bool,
    /// Open file handles (s38 fs tier): index = the `int` fd wolf code
    /// holds; `None` after close.
    files: Vec<Option<std::fs::File>>,
    stream_cursors: HashMap<i64, crate::fs_stream_host::Directory>,
    stream_next: i64,
    /// wolf-std#156 (`[os.fs.cursor]`): the live cursors by number, at most
    /// [`checked_cursor::LIVE`]; a number is never reused (`next_cursor`
    /// only goes up), so a closed one misses and answers `io`.
    cursors: Vec<(i64, checked_cursor::Cursor)>,
    next_cursor: i64,
    /// Open sockets (s39 net tier): a separate handle namespace from
    /// `files`, same discipline — index = the `int` fd, `None` after
    /// close, forged/foreign fds are the `io` row.
    socks: Vec<Option<NetSock>>,
    /// Armed LISTENER deadline budgets (s106 `net_deadline`), keyed by
    /// the wolf fd: streams hold their budget on the socket itself
    /// (`set_read_timeout`/`set_write_timeout`), but std's listener
    /// has no timed accept, so the budget lives here and
    /// `accept_deadline` polls it out.
    sock_deadlines: HashMap<i64, std::time::Duration>,
    /// s290 (`[os.ready.set]`): the program's readiness sets, each a list
    /// of entries the machine holds itself (no kernel set: every wait
    /// polls them, O(N)); `ready_next` the next set's number.
    ready_sets: Vec<(i64, Vec<ReadyEntry>)>,
    ready_next: i64,
    /// Spawned OS children (s40 os tier): a third handle namespace,
    /// same discipline — index = the `int` handle, `None` after a
    /// successful `os_wait` (the reap tombstones; double wait is
    /// `io`). `os_kill` does NOT tombstone: kill-then-wait is the
    /// natural pair and the wait observes the `signal` outcome.
    children: Vec<Option<std::process::Child>>,
    /// Complete byte argv, supplied by RunOpts; default empty, never
    /// the compiler process's arguments. Text readers decode on demand.
    args: Vec<Vec<u8>>,
    /// Machine-local environment overlay (s40 `env_set`): checked
    /// writes land HERE, never in the host process's environment —
    /// the checked machine is a threaded test host and `setenv` is
    /// unsound under threads. Reads consult the overlay first, then
    /// the real environment. Documented lane asymmetry: native
    /// `env_set` writes the compiled program's own environment.
    /// s225 (`[os.env.unset]`): `None` is a variable `env_unset`
    /// removed — a tombstone over the real environment — and a spawned
    /// child is handed the real environment with the overlay applied,
    /// sets and removals both, as a native child is handed its parent's.
    env_overlay: HashMap<String, Option<String>>,
    /// Insertion order for the byte view. One record per modified name;
    /// the bit says the old entries were removed before this insertion.
    env_order: Vec<(String, bool)>,
    /// s215 (`[os.fs.chdir]`): the machine-local working directory,
    /// `env_overlay`'s twin and for its reason — the checked machine
    /// runs inside threaded test hosts, where a real `chdir` would move
    /// every other thread's relative paths. `None` until the program's
    /// first `os_chdir`; then every relative path an fs or unix-socket
    /// call takes resolves against it, `os_cwd` answers it, and a
    /// spawned child starts in it. Always the canonical path (what the
    /// host's `getcwd` would answer after the same change).
    cwd: Option<std::path::PathBuf>,
    /// Signal RECEPTION (s114, #126): the checked machine models
    /// signals as a PURE IN-MACHINE queue (like `children`/
    /// `env_overlay`) — it never touches real OS signals, which would
    /// be unsound in a threaded test host (the `env_set` asymmetry).
    /// `os_signal_listen` records the interest set here; `os_signal_
    /// raise` enqueues a meaning if listened; `os_signal_wait` dequeues
    /// the first matching meaning. A wait with NO pending delivery is
    /// refused-by-name (the checked machine is single-threaded, run-to-
    /// completion — it has no concurrency to deliver one later; the
    /// spawn-driven witness likewise refuses at `SpawnExpr`). The
    /// sequential loopback (listen→raise→wait) is fully modeled.
    signal_listening: i64,
    signal_queue: std::collections::VecDeque<i64>,
    /// s248 (wolf-lang#794, `[os.term.restore]`): the registered terminal
    /// restore — a duplicate of the terminal's descriptor, the mode, the
    /// bytes — run on the host's terminal when the machine's run ends,
    /// whatever its verdict ([`Machine::restore_terminal`]).
    term_restore: Option<(std::fs::File, i64, Vec<u8>)>,
    /// s232 (#681): the meanings whose disposition this program has
    /// set (listen, ignore, default). `os_signal_ignored` reads the host
    /// for each, except `BROKEN_PIPE` before the program touches it —
    /// the `wolf` binary's own runtime ignored that one, so the program
    /// is answered what `wolf` inherited (`checked_sig::INHERITED_PIPE`).
    signal_touched: i64,
    /// The monotonic anchor (s40 `time_now_ms`): an arbitrary
    /// process-local epoch, per X12's "monotonic, never wall".
    t0: std::time::Instant,
    steps: u64,
    mem_used: u64,
    budget: BudgetLimits,
    in_defer: bool,
    /// kw09 (`[mem.static]`): module state as ordinary memory — one
    /// slot per module `const`/`let`/`var` with a static value, started
    /// at its compile-time value. A [`Place`] whose frame is
    /// [`STATIC_FRAME`] names slot `local` here.
    statics: Vec<Value>,
    /// (module, item name) → its slot in [`Machine::statics`].
    static_slots: HashMap<(usize, String), usize>,
}

/// The frame index a module-state [`Place`] carries (kw09): no call
/// frame owns module state, so its places name [`Machine::statics`].
const STATIC_FRAME: usize = usize::MAX;

// The ubiquitous helpers.
impl<'t> Machine<'t> {
    /// Append `bytes` to the program's standard output (`err == false`)
    /// or standard error, and echo them as written when the run asked
    /// for it (s250, [`Echo`]). The one door to both captures.
    fn emit(&mut self, err: bool, bytes: &[u8]) {
        use std::io::Write as _;
        if err {
            self.stderr.extend_from_slice(bytes);
        } else {
            self.stdout.extend_from_slice(bytes);
        }
        // An echo that cannot be written is the reader's loss, never
        // the program's: the capture above is the run's truth.
        match (self.echo, err) {
            (Echo::Off, _) => {}
            (Echo::Split, false) => {
                let mut o = std::io::stdout().lock();
                let _ = o.write_all(bytes);
                let _ = o.flush();
            }
            (Echo::Split, true) | (Echo::Stderr, _) => {
                let mut o = std::io::stderr().lock();
                let _ = o.write_all(bytes);
                let _ = o.flush();
            }
        }
    }

    fn refuse<T>(&self, construct: &'static str, span: Span) -> E<T> {
        Err(Stop::Refuse(NotYet { construct, span }))
    }

    fn trap<T>(&self, kind: &'static str, clause: &'static str, span: Span) -> E<T> {
        Err(Stop::Trap(TrapInfo {
            kind,
            clause,
            span,
            message: None,
            compared: None,
        }))
    }

    /// [`Machine::trap`] carrying the program's own message for the
    /// fault (s169, `[proto.record.trap]`).
    fn trap_with<T>(
        &self,
        kind: &'static str,
        clause: &'static str,
        span: Span,
        message: Option<String>,
    ) -> E<T> {
        Err(Stop::Trap(TrapInfo {
            kind,
            clause,
            span,
            message,
            compared: None,
        }))
    }

    /// The origin governing a subscript spelled at `site` (D61,
    /// `[gram.attr.index]`) — 0 everywhere in an unmarked package.
    fn origin_at(&self, site: Span) -> u8 {
        self.tc.sigs.origins.origin_at(site)
    }

    /// The 1-origin index shift (D61 `[gram.expr.index.origin]`),
    /// mirroring the WIR lowering's `isub.chk`: `int.min` traps
    /// `overflow`; every other index shifts down by one and the
    /// ordinary bounds check answers for it.
    fn shift_origin(&self, i: i64, site: Span) -> E<i64> {
        match i.checked_sub(1) {
            Some(v) => Ok(v),
            None => self.trap("overflow", "mem.ub.defined", site),
        }
    }

    /// The concrete nominal a checked expression's TYPE names, seen
    /// through this frame's generic bindings: `Nominal` directly,
    /// `Self` through `self_tys`, any other rigid through
    /// `frame_rigids` — so nested generic calls propagate.
    fn ty_concrete_name(&self, span: Span) -> Option<String> {
        self.concrete_name_of(self.expr_ty(span)?)
    }

    /// [`Self::ty_concrete_name`] for a type already in hand.
    fn concrete_name_of(&self, kind: &TyKind) -> Option<String> {
        match kind {
            TyKind::Nominal { name, .. } => Some(name.clone()),
            // #119 (D49): a primitive is a dispatch target too —
            // `impl Ord for int` keys the trait index by the prim's
            // spelling, the same grammar the lowering mangles with.
            TyKind::Prim(p) => Some(p.name().to_string()),
            TyKind::Rigid(r) if r == "Self" => self.self_tys.last().cloned().flatten(),
            TyKind::Rigid(r) => self.frame_rigids.last().and_then(|m| m.get(r)).cloned(),
            _ => None,
        }
    }

    /// wolf-lang#402 (`[type.generic.bind]`): bind the callee's type
    /// parameters found anywhere inside one parameter's declared type
    /// (`decl`, in the callee body's table `dtab`) against the
    /// argument's checked type at the call site (`arg`, in this frame's
    /// table): `T` itself, and `T` nested in `List[T]`, `Map[K, V]`, a
    /// tuple, a fn type, a `!T`'s ok half or a generic nominal's
    /// arguments. The first position that fixes a parameter binds it
    /// (left to right, as the clause says); a shape that does not line
    /// up binds nothing.
    fn bind_rigids_in(
        &self,
        dtab: &TypeTable,
        decl: TyId,
        arg: TyId,
        gnames: &[String],
        map: &mut HashMap<String, String>,
    ) {
        let atab = &self.ctx().tb.table;
        let akind = atab.kind(arg);
        match (dtab.kind(decl), akind) {
            (TyKind::Rigid(r), _) if gnames.contains(r) => {
                if !map.contains_key(r)
                    && let Some(c) = self.concrete_name_of(akind)
                {
                    map.insert(r.clone(), c);
                }
            }
            (TyKind::List(d), TyKind::List(a))
            | (TyKind::Pool(d), TyKind::Pool(a))
            | (TyKind::Chan(d), TyKind::Chan(a))
            | (TyKind::Mutex(d), TyKind::Mutex(a))
            | (TyKind::Proc(d), TyKind::Proc(a))
            | (TyKind::Range(d), TyKind::Range(a))
            | (TyKind::Wrapping(d), TyKind::Wrapping(a))
            | (TyKind::Shared(d), TyKind::Shared(a))
            | (TyKind::Handle(d), TyKind::Handle(a))
            | (TyKind::Weak(d), TyKind::Weak(a))
            | (TyKind::Ptr(d), TyKind::Ptr(a))
            | (TyKind::ErrUnion(d, _), TyKind::ErrUnion(a, _)) => {
                self.bind_rigids_in(dtab, *d, *a, gnames, map);
            }
            (TyKind::Map(dk, dv), TyKind::Map(ak, av)) => {
                self.bind_rigids_in(dtab, *dk, *ak, gnames, map);
                self.bind_rigids_in(dtab, *dv, *av, gnames, map);
            }
            (TyKind::Tuple(ds), TyKind::Tuple(xs)) if ds.len() == xs.len() => {
                for (d, a) in ds.iter().zip(xs) {
                    self.bind_rigids_in(dtab, *d, *a, gnames, map);
                }
            }
            (TyKind::Fn(dps, dr), TyKind::Fn(aps, ar)) if dps.len() == aps.len() => {
                for (d, a) in dps.iter().zip(aps) {
                    self.bind_rigids_in(dtab, *d, *a, gnames, map);
                }
                self.bind_rigids_in(dtab, *dr, *ar, gnames, map);
            }
            (
                TyKind::Nominal {
                    name: dn, args: ds, ..
                },
                TyKind::Nominal {
                    name: an, args: xs, ..
                },
            ) if dn == an && ds.len() == xs.len() => {
                for (d, a) in ds.iter().zip(xs) {
                    self.bind_rigids_in(dtab, *d, *a, gnames, map);
                }
            }
            _ => {}
        }
    }

    /// The concrete type a trait dispatch lands on (#12). Static when
    /// the checker typed the receiver as a nominal; the `self_tys`
    /// stack when it typed it `Self` (a trait default body's own
    /// receiver); the VALUE when the record says `dyn_call` (D47 —
    /// erasure makes the type a run-time fact, which is the one place
    /// this machine reads a type from a value).
    fn trait_concrete(
        &self,
        recv_span: Span,
        dyn_call: bool,
        recv_val: &Value,
        at: Span,
    ) -> E<String> {
        if dyn_call {
            return match recv_val {
                Value::Dyn { concrete, .. } => Ok(concrete.clone()),
                _ => self.refuse("a dyn dispatch on a non-dyn value", at),
            };
        }
        if let Some(name) = self.ty_concrete_name(recv_span) {
            return Ok(name);
        }
        match self.expr_ty(recv_span) {
            Some(TyKind::Dyn { .. }) => match recv_val {
                Value::Dyn { concrete, .. } => Ok(concrete.clone()),
                _ => self.refuse("a dyn dispatch on a non-dyn value", at),
            },
            _ => self.refuse("trait dispatch on a non-nominal receiver", at),
        }
    }

    /// The body a trait method call executes: the impl's override
    /// first, the trait's default second — s14's resolution order,
    /// read from the indexes `Machine::new` built.
    fn resolve_trait_body(
        &self,
        concrete: &str,
        tr_module: usize,
        tr_name: &str,
        method: &str,
        at: Span,
    ) -> E<usize> {
        if let Some(&b) = self.trait_methods.get(&(
            concrete.to_string(),
            tr_name.to_string(),
            method.to_string(),
        )) {
            return Ok(b);
        }
        if let Some(&b) =
            self.trait_defaults
                .get(&(tr_module, tr_name.to_string(), method.to_string()))
        {
            return Ok(b);
        }
        self.refuse("a trait method with neither an impl body nor a default", at)
    }

    fn ub<T>(&self, row: UbRow, message: String, span: Span, tag_span: Span) -> E<T> {
        Err(Stop::Ub(UbFinding {
            row,
            message,
            span,
            tag_span,
        }))
    }

    fn budget_stop(
        &self,
        kind: BudgetKind,
        span: Option<Span>,
        requested_bytes: Option<u64>,
    ) -> Stop {
        Stop::Budget(BudgetStop {
            kind,
            steps_used: self.steps,
            allocation_bytes_used: self.mem_used,
            limits: self.budget,
            requested_bytes,
            span,
        })
    }

    fn tick(&mut self, span: Span) -> E<()> {
        if self.budget.steps.is_some_and(|limit| self.steps >= limit) {
            return Err(self.budget_stop(BudgetKind::Steps, Some(span), None));
        }
        self.steps = self.steps.saturating_add(1);
        Ok(())
    }

    fn charge_mem(&mut self, bytes: u64) -> E<()> {
        if self
            .budget
            .mem_bytes
            .is_some_and(|limit| bytes > limit.saturating_sub(self.mem_used))
        {
            return Err(self.budget_stop(BudgetKind::Allocation, None, Some(bytes)));
        }
        self.mem_used = self.mem_used.saturating_add(bytes);
        Ok(())
    }

    fn ctx(&self) -> &Ctx<'t> {
        let body = self.frames.last().expect("frame").body;
        self.ctxs[body].as_ref().expect("running body has ctx")
    }

    fn text(&self, span: Span) -> String {
        let src = &self.pkg.files[self.ctx().src_file].raw.src;
        String::from_utf8_lossy(&src[span.lo as usize..span.hi as usize]).into_owned()
    }

    fn expr_ty(&self, span: Span) -> Option<&'t TyKind> {
        let ctx = self.ctx();
        ctx.expr_tys.get(&span).map(|&id| ctx.tb.table.kind(id))
    }
}

// ------------------------------------------------- the tag machine ------

impl<'t> Machine<'t> {
    /// Mint a list in the CURRENT ambient region and charge its
    /// initial elements to that region's ledger (s131, #187): the
    /// checked machine's container twin of the native birth-region
    /// rule. The model's unit is 16 bytes per element slot — the
    /// `charge_mem` unit this machine already uses — so the pinned
    /// relations (`[mem.region.account.1]`) hold without pretending
    /// the two tiers share a layout.
    fn mint_list(&mut self, mut items: Vec<Value>, span: Span) -> E<usize> {
        let rid = self.ambient.last().copied().unwrap_or(0);
        let bytes: u64 = items.iter().map(slot_bytes).sum();
        self.charge_region_bytes(rid, bytes, span)?;
        for value in &mut items {
            self.account_owned_value(value, span)?;
        }
        let id = self.lists.len();
        self.list_charged.push(items.len());
        self.lists.push(items);
        self.list_region.push(rid);
        Ok(id)
    }

    /// `Map[K, V]()` (s152): an empty map born in the ambient region;
    /// each insert charges the birth region one key slot and one
    /// value slot, the `push` rule applied to a keyed store.
    fn mint_map(&mut self, span: Span) -> E<usize> {
        let rid = self.ambient.last().copied().unwrap_or(0);
        self.charge_region_bytes(rid, 0, span)?;
        let id = self.maps.len();
        self.maps.push(Vec::new());
        self.map_region.push(rid);
        self.map_charged.push(0);
        Ok(id)
    }

    /// `m[k]` as a READ (`[mem.map.absent]`): the bound value, or the
    /// payload-free `none` row. Never a trap, never `()`.
    fn map_lookup(&self, id: usize, key: &MapKey) -> Flow {
        match self.maps[id].iter().find(|(k, _)| k == key) {
            Some((_, v)) => Flow::Val(v.clone()),
            None => raise(Value::ErrTag {
                tag: "none".to_string(),
                payload: Vec::new(),
            }),
        }
    }

    /// `m[k] = v` (`[mem.map.absent]`): replace the bound value, or
    /// append a fresh entry — insertion order is the iteration order
    /// `pairs()` reports. The entry's two slots charge only past the
    /// map's high-water count (s273, wolf-lang#943's rule for lists):
    /// after a `clear` or a `remove` the storage is the map's already,
    /// as the native entry buffer keeps its capacity.
    fn map_insert(&mut self, id: usize, key: MapKey, v: Value, span: Span) -> E<()> {
        if let Some(slot) = self.maps[id].iter_mut().find(|(k, _)| *k == key) {
            slot.1 = v;
            return Ok(());
        }
        let len = self.maps[id].len();
        if len >= self.map_charged[id] {
            let bytes = slot_bytes(&key.value()) + slot_bytes(&v);
            self.charge_mem(bytes)?;
            let rid = self.map_region.get(id).copied().unwrap_or(0);
            self.charge_region_bytes(rid, bytes, span)?;
            self.map_charged[id] = len + 1;
        }
        push_payload!(self.maps[id], (key, v));
        Ok(())
    }

    /// s77's byte VIEW on this tier (s136, wolf-lang#232; s153,
    /// wolf-lang#308): `<str>.bytes()` in a position that consumes it
    /// on the spot — iterated, indexed, asked for
    /// `len`/`count`/`is_empty`/`get`/`first`/`last` — is the
    /// receiver's own `{ptr, len}` and allocates nothing
    /// (`[mem.str.view]`). The machine hands the consumer the
    /// receiver's OCTETS and mints nothing: no list, no ledger charge,
    /// nothing retained past the expression — what native and lupin
    /// do, and what the ledger has said since s136. Between s136 and
    /// s153 the ledger said zero while the machine still materialized
    /// a `Vec<Value>` per call and pushed it onto `lists` for the rest
    /// of the run — uncharged AND retained, so a walk re-reading
    /// `rest.bytes()[0]` over a shrinking `rest` held n + (n-1) + …
    /// values: 1.9 GiB at n = 8192, 16.6 GiB on wolf-std's CAVP rows,
    /// under a step budget that could not see it (#308). This is the
    /// invariant `[exec.checked.budget]` states: a view retains nothing
    /// on the host that the ledger does not charge.
    ///
    /// `Some(octets)` when `e` is that call (the receiver read as a
    /// place or evaluated); `None` for every other expression — the
    /// caller evaluates as before, and `let bs = s.bytes()` still
    /// materializes through the `"bytes"` method arm, charged.
    fn eval_bytes_view(&mut self, e: &'t GreenNode) -> E<Found<Text>> {
        let src = &self.pkg.files[self.ctx().src_file].raw.src;
        let Some(recv) = crate::byteview::view_recv(e, src, &|sp| self.expr_ty(sp).cloned()) else {
            return Ok(Found::Not);
        };
        // A receiver whose operand leaves early (`ss[i()?].bytes()`)
        // hands its flow back: answering "no view" made the caller
        // evaluate the receiver again (wolf-lang#481).
        let sv = match self.place_of(recv)? {
            Found::At(place) => self.read_place(&place, recv.span)?,
            Found::Flow(f) => return Ok(Found::Flow(f)),
            Found::Not => match self.eval(recv)? {
                Flow::Val(v) => v,
                f => return Ok(Found::Flow(f)),
            },
        };
        let Value::Str(s) = sv else {
            return Ok(Found::Not);
        };
        Ok(Found::At(s))
    }

    /// The `pairs()` walk as a view (s273, wolf-lang#972): a `for pat in
    /// m.pairs() { body }` whose body never names `m`
    /// ([`crate::pairswalk`], the predicate `wolf_wir` lowers by too),
    /// `m` a local or parameter of this frame (a module-level `var` is
    /// reachable from any callee) and the call the builtin `pairs`. The
    /// walk's items are the map's entries as `pairs()` would have built
    /// them — handed to the loop, never minted into `lists`, never
    /// charged — so a lookup that walks the map (wolf-std's `map.get`)
    /// retains nothing on the host and charges nothing to the ledger,
    /// where it minted and kept a list of every entry per call before
    /// (`[exec.checked.budget]`'s invariant; `[mem.region.account.1]`:
    /// an elided allocation may charge nothing). `Found::Not` for every
    /// other loop: the iterable evaluates as before.
    fn eval_pairs_walk(&mut self, d: ForExpr<'t>) -> E<Found<Vec<Value>>> {
        let src = &self.pkg.files[self.ctx().src_file].raw.src;
        let Some((recv, name)) =
            crate::pairswalk::walk_recv(d, src, &|sp| self.expr_ty(sp).cloned())
        else {
            return Ok(Found::Not);
        };
        if self.lookup(&name).is_none() {
            return Ok(Found::Not);
        }
        let Some(iter) = d.iterable() else {
            return Ok(Found::Not);
        };
        match self.ctx().dispatch.get(&iter.span) {
            None | Some(Dispatch::Home { .. }) | Some(Dispatch::Trait { dyn_call: true, .. }) => {
                return Ok(Found::Not);
            }
            Some(_) => {}
        }
        let mv = match self.place_of(recv)? {
            Found::At(place) => self.read_place(&place, recv.span)?,
            Found::Flow(f) => return Ok(Found::Flow(f)),
            Found::Not => return Ok(Found::Not),
        };
        let Value::Map(id) = mv else {
            return Ok(Found::Not);
        };
        Ok(Found::At(self.map_pair_items(id)))
    }

    /// A map's entries as `pairs()` answers them: `(K, V)` tuples (the
    /// positional struct the TupleExpr evaluator builds), insertion order.
    fn map_pair_items(&self, id: usize) -> Vec<Value> {
        #[cfg(feature = "payload-observe")]
        {
            crate::payload_observer::copying(self.maps[id].len());
            // Both iterators below have exact lengths, as the original collect
            // and vec! do. Evaluate metadata names and values outside scopes.
            let mut items = payload_capacity!(self.maps[id].len());
            for (key, value) in &self.maps[id] {
                let mut fields = payload_capacity!(2);
                fields.push(("0".to_string(), key.value()));
                fields.push(("1".to_string(), value.clone()));
                items.push(Value::Struct {
                    fields: fields.into(),
                });
            }
            items
        }
        #[cfg(not(feature = "payload-observe"))]
        {
            self.maps[id]
                .iter()
                .map(|(k, v)| Value::Struct {
                    fields: vec![("0".to_string(), k.value()), ("1".to_string(), v.clone())].into(),
                })
                .collect()
        }
    }

    /// A fresh `str` built by `+`/`+=` or by an interpolation with a
    /// hole (s153, wolf-lang#308/#310): an allocation in the ambient
    /// region (`[mem.region.escape]`, `[type.str.concat.cost]`),
    /// charged one byte per byte to the shadow budget and to that
    /// region's ledger — what the native strbuf path pays. Until s153
    /// neither ledger moved for a built `str`, so the byte budget was
    /// blind to `s = s + s` the way it was blind to the retained view.
    /// A literal, a slice and every `[mem.str.view]` product allocate
    /// nothing and stay uncharged.
    fn mint_str(&mut self, s: String, span: Span) -> E<Value> {
        self.charge_str(s.len() as u64, span)?;
        Ok(Value::owned_text(s))
    }

    /// Reserve a known-size result before writing into it. The existing
    /// cumulative/region charge is still explicit at the operation site.
    fn build_text(&self, len: usize, span: Span, write: impl FnOnce(&mut String)) -> E<Value> {
        let stop = |err| Self::shadow_stop(err, span);
        self.owned_backing.check_text(len).map_err(stop)?;
        let mut out = String::new();
        out.try_reserve_exact(len)
            .map_err(|_| stop(shadow_backing::Error::Host))?;
        self.owned_backing
            .check_text(out.capacity())
            .map_err(stop)?;
        write(&mut out);
        debug_assert_eq!(out.len(), len);
        let text = Text::from(out);
        text.account(&self.owned_backing).map_err(stop)?;
        Ok(Value::Str(text))
    }

    fn text_len_add(a: usize, b: usize, span: Span) -> E<usize> {
        a.checked_add(b)
            .ok_or_else(|| Self::shadow_stop(shadow_backing::Error::Overflow, span))
    }

    /// Host answers copied into the process root by the runtime still
    /// cost shadow memory, but never spend the current region's cap.
    fn root_text(&mut self, text: String) -> E<Value> {
        self.charge_mem(text.len() as u64)?;
        Ok(Value::owned_text(text))
    }

    /// The charge half of `mint_str`, callable BEFORE the bytes are
    /// built: `+` knows its result's length from its operands, so the
    /// refusal for a build the budget will not admit arrives before
    /// the host allocates it (the doubling witness in the driver's
    /// `checked_budget` test peaks at the operands, not at the
    /// refused result). An interpolation charges after assembling —
    /// one transient string, bounded by its own holes.
    fn charge_str(&mut self, bytes: u64, span: Span) -> E<()> {
        self.charge_mem(bytes)?;
        let rid = self.ambient.last().copied().unwrap_or(0);
        self.charge_region_bytes(rid, bytes, span)
    }

    /// A region's `cap:` budget, evaluated at creation (s132,
    /// `[mem.region.cap.1]`): an `int` byte count. Negative is the
    /// allocation-contract violation at the CREATING site
    /// (`[mem.region.cap.2]` — the compiled tiers' `region_set_cap`
    /// makes the same check).
    fn eval_region_cap(
        &mut self,
        cap: Option<wolf_ast::RegionCap<'t>>,
    ) -> E<Result<Option<u64>, Flow>> {
        let Some(cap) = cap else { return Ok(Ok(None)) };
        let Some(v) = cap.value() else {
            return Ok(Ok(None));
        };
        let span = v.span;
        match self.eval(v)? {
            Flow::Val(Value::Int(n)) => {
                if n < 0 {
                    return self.trap("alloc-contract", "mem.region.cap.2", span);
                }
                Ok(Ok(Some(n as u64)))
            }
            Flow::Val(_) => self.refuse("a non-int region cap", span),
            // Control flow out of a cap expr (a `?` error, a return)
            // — surfaces unchanged, before the region exists.
            other => Ok(Err(other)),
        }
    }

    /// Add to a region's cumulative ledger (never subtracted: the
    /// charge is monotone within the region's lifetime, the native
    /// arena's own rule) — and compare it against the cap
    /// (`[mem.region.cap.1]`, s132): a charge that takes the ledger
    /// PAST the budget is `trap(alloc-contract)` at the charging
    /// site; landing exactly at the cap is not a breach.
    fn charge_region_bytes(&mut self, rid: usize, bytes: u64, span: Span) -> E<()> {
        let mut breach = false;
        if let Some(r) = self.regions.get_mut(rid) {
            r.charged = r.charged.saturating_add(bytes);
            breach = r.cap.is_some_and(|cap| r.charged > cap);
        }
        if breach {
            return self.trap("alloc-contract", "mem.region.cap.1", span);
        }
        Ok(())
    }

    fn shadow_stop(error: shadow_backing::Error, span: Span) -> Stop {
        Stop::Refuse(NotYet {
            construct: error.reason(),
            span,
        })
    }

    fn new_region(&mut self, span: Span, cap: Option<u64>) -> E<usize> {
        let id = self.regions.len();
        let region = DynRegion {
            live: true,
            frozen: false,
            backing: None,
            span,
            charged: 0,
            cap,
        };
        self.shadow
            .push(&mut self.regions, region, 0)
            .map_err(|err| Self::shadow_stop(err, span))?;
        Ok(id)
    }

    fn new_alloc(
        &mut self,
        size: u64,
        region: usize,
        from_malloc: bool,
        zeroed: bool,
        exposed: bool,
        span: Span,
    ) -> E<usize> {
        let public_used = self.mem_used;
        let region_used = self.regions.get(region).map(|r| r.charged);
        self.charge_mem(size).map_err(|stop| stop.at(span))?;
        // C's blocks charge no region ([abi.c.import.own]). Preserve
        // public-budget and regional-cap precedence before reserving.
        if !from_malloc {
            self.charge_region_bytes(region, size, span)?;
        }
        let result = (|| -> Result<usize, shadow_backing::Error> {
            use shadow_backing::{Error, extent, reserve, sum};

            let len = usize::try_from(size).map_err(|_| Error::Overflow)?;
            let byte_extent = extent::<u8>(len)?;
            let init_extent = extent::<bool>(len)?;
            let requested = sum([byte_extent, init_extent, extent::<Tag>(1)?])?;
            self.shadow.preflight_push(&self.allocs, requested)?;
            let base = Allocation::place(self.allocs.last(), size)?;
            let mut bytes = reserve::<u8>(len)?;
            let mut init = reserve::<bool>(len)?;
            let mut tags = reserve::<Tag>(1)?;
            let backing = sum([
                extent::<u8>(bytes.capacity())?,
                extent::<bool>(init.capacity())?,
                extent::<Tag>(tags.capacity())?,
            ])?;
            self.shadow.preflight_push(&self.allocs, backing)?;
            bytes.resize(len, 0);
            init.resize(len, zeroed);
            tags.push(Tag {
                parent: None,
                state: TagState::Active,
                protected: 0,
                exposed,
                origin: span,
            });
            let id = self.allocs.len();
            self.shadow.push(
                &mut self.allocs,
                Allocation {
                    base,
                    size,
                    bytes,
                    init,
                    region,
                    from_malloc,
                    live: true,
                    dead: None,
                    tags,
                    span,
                },
                backing,
            )?;
            Ok(id)
        })();
        result.map_err(|err| {
            // A failed private reservation publishes no allocation and
            // leaves both preexisting ledgers as it found them.
            self.mem_used = public_used;
            if let Some(used) = region_used {
                self.regions[region].charged = used;
            }
            Self::shadow_stop(err, span)
        })
    }

    /// Is `anc` an ancestor of (or equal to) `t` in the tag tree?
    fn is_path(alloc: &Allocation, anc: u32, t: u32) -> bool {
        let mut cur = Some(t);
        while let Some(c) = cur {
            if c == anc {
                return true;
            }
            cur = alloc.tags[c as usize].parent;
        }
        false
    }

    /// One typed access through a pointer: the row-ordered check
    /// (P3 → P4 → P1/P2 → L2 → L1, the published is04 order) plus the
    /// `[mem.prov.state]` transitions. `opdesc` names the operation
    /// for the finding's message.
    fn mem_access(&mut self, p: PtrVal, len: u64, write: bool, span: Span, opdesc: &str) -> E<()> {
        // L2 — no allocation to consult: a wildcard into nothing, or
        // a dangling survivor.
        let Some(aid) = p.alloc else {
            return self.ub(
                UbRow::L2,
                format!(
                    "{opdesc} through a dangling raw pointer (no live allocation at this address)"
                ),
                span,
                span,
            );
        };
        // s226 (`[conc.mm.race.3]`): the race detector first, as lupin
        // orders it — raw memory is exactly `[conc.mm.race.1]`'s
        // surface, and two tasks holding copies of one pointer are the
        // shape that races.
        if self.sched.concurrent {
            let lo = usize::try_from(p.offset.max(0)).unwrap_or(0);
            let hi = lo.saturating_add(usize::try_from(len).unwrap_or(usize::MAX));
            let at = self.race_span.unwrap_or(span);
            self.race_check(tasks::RaceKey::Alloc(aid), lo, hi, write, at)?;
        }
        // P3 — bounds first: an OOB access has no location to have a
        // permission at.
        let (size, alloc_span) = {
            let a = &self.allocs[aid];
            (a.size, a.span)
        };
        if p.offset < 0 || (p.offset as u64).saturating_add(len) > size {
            return self.ub(
                UbRow::P3,
                format!(
                    "{opdesc} at offset {} of a {size}-byte allocation — outside its bounds",
                    p.offset
                ),
                span,
                alloc_span,
            );
        }
        // P4 — the owning region was freed (the more specific fact
        // than the tag; it licenses O3b/O4, not O1).
        if let Some(region) = self.allocs[aid].owner()
            && !self.regions[region].live
        {
            let rspan = self.regions[region].span;
            return self.ub(
                UbRow::P4,
                format!("{opdesc} into an allocation whose region was already freed"),
                span,
                rspan,
            );
        }
        // P1/P2 — the tag tree ([mem.prov.state]): the accessing
        // tag's path must permit the access.
        {
            let a = &self.allocs[aid];
            let mut cur = Some(p.tag);
            while let Some(c) = cur {
                let t = &a.tags[c as usize];
                match t.state {
                    TagState::Disabled => {
                        let origin = t.origin;
                        let why = match a.dead {
                            Some(DeadReason::CFree) => "freed by `c.free`",
                            Some(DeadReason::RegionFreed) => "its region was freed",
                            None => "invalidated by a conflicting access",
                        };
                        return self.ub(
                            UbRow::P1,
                            format!("{opdesc} through a Disabled tag ({why})"),
                            span,
                            origin,
                        );
                    }
                    TagState::Frozen if write => {
                        let origin = t.origin;
                        return self.ub(
                            UbRow::P2,
                            format!("{opdesc}: write through a Frozen tag"),
                            span,
                            origin,
                        );
                    }
                    _ => {}
                }
                cur = t.parent;
            }
        }
        // Foreign transitions + protector escalation.
        let ntags = self.allocs[aid].tags.len() as u32;
        for v in 0..ntags {
            let child = Self::is_path(&self.allocs[aid], v, p.tag);
            if child {
                // Child write activates a Reserved tag on the path.
                if write && self.allocs[aid].tags[v as usize].state == TagState::Reserved {
                    self.allocs[aid].tags[v as usize].state = TagState::Active;
                }
                continue;
            }
            let (state, protected, origin) = {
                let t = &self.allocs[aid].tags[v as usize];
                (t.state, t.protected, t.origin)
            };
            if write {
                if protected > 0 && state != TagState::Disabled {
                    // §6: protected tags escalate the foreign-write
                    // transition to immediate UB; §7 carries it as P1
                    // ("use of an invalidated borrow" — the is04
                    // reading, adopted).
                    return self.ub(
                        UbRow::P1,
                        format!("{opdesc}: foreign write invalidates a protected tag"),
                        span,
                        origin,
                    );
                }
                self.allocs[aid].tags[v as usize].state = TagState::Disabled;
            } else if state == TagState::Active {
                self.allocs[aid].tags[v as usize].state = TagState::Frozen;
            }
        }
        // L1 — uninitialized read, last: "what was written here" is
        // only a question once the access is otherwise legal.
        if !write {
            let a = &self.allocs[aid];
            let lo = p.offset as usize;
            if a.init[lo..lo + len as usize].iter().any(|b| !b) {
                let origin = a.span;
                return self.ub(
                    UbRow::L1,
                    format!("{opdesc} reads uninitialized memory"),
                    span,
                    origin,
                );
            }
        }
        Ok(())
    }

    /// kw07 (`[mem.unsafe.volatile]`): `p.read_volatile()` (`value`
    /// `None`) or `p.write_volatile(v)`. On an allocation it is an
    /// ordinary access of the pointee's width at offset 0 — the same
    /// row-ordered check `p[0]` gets (`[mem.unsafe.volatile.3]`) —
    /// after one more: the address must be a multiple of the width
    /// (row L3; allocations are placed at `ALLOC_ALIGN` multiples, so
    /// the address alone decides it). Signed pointees read back
    /// sign-extended (kw06's [`Self::raw_read_at`]), `byte` as a byte.
    fn volatile_access(
        &mut self,
        p: PtrVal,
        pointee: Prim,
        value: Option<Value>,
        span: Span,
    ) -> E<Flow> {
        let write = value.is_some();
        let opdesc = if write {
            "a volatile write"
        } else {
            "a volatile read"
        };
        let size = prim_size(pointee);
        if p.alloc.is_some() && !p.addr.is_multiple_of(size) {
            let tag_span = p.alloc.map(|a| self.allocs[a].span).unwrap_or(span);
            return self.ub(
                UbRow::L3,
                format!(
                    "{opdesc} of {size} bytes at address {:#x}, which is not a multiple of {size}",
                    p.addr
                ),
                span,
                tag_span,
            );
        }
        // The access itself is kw06's raw read/write at `p` — the same
        // rows, the same sign extension (#561) — with `byte` carried as
        // a byte both ways.
        let signed = matches!(pointee, Prim::I8 | Prim::I16 | Prim::I32 | Prim::I64);
        match value {
            Some(v) => {
                let v = match v {
                    Value::Byte(b) => Value::Int(i64::from(b)),
                    other => other,
                };
                self.raw_write_at(p, size, signed, v, None, span, span)
            }
            None if pointee == Prim::Byte => {
                let bytes = self.raw_read_bytes(p, size, span, opdesc)?;
                Ok(Flow::Val(Value::Byte(bytes[0])))
            }
            None => self.raw_read_at(p, size, signed, span),
        }
    }

    /// kw11 (`[conc.mm.atomic.raw.5]`): an atomic operation on an
    /// allocation, run as `seq_cst` whatever its order — this machine
    /// interleaves whole operations, so every outcome it produces is
    /// one the hardware may produce, and the weaker-order outcomes it
    /// cannot produce are named in the clause as outside its reach. The
    /// access is kw06's raw read/write at `p` (rows P1–P4, L1, L2, T1;
    /// a misaligned address is row L4, `[conc.mm.atomic.raw.4]`); a
    /// read-modify-write reads, computes and writes in one step, its
    /// arithmetic wrapping at the width (`[conc.mm.atomic.raw]`), and
    /// yields the old value; a CAS writes only on a match and yields
    /// `(old, matched)`.
    fn atomic_access(
        &mut self,
        op: wolf_ast::atomic::AtomicOp,
        p: PtrVal,
        pointee: Prim,
        args: &[Value],
        span: Span,
    ) -> E<Flow> {
        // s226: the operation's raw halves take the race detector's
        // atomic path — a sync on the location, a race only against a
        // plain access (`[conc.mm.atomic.raw.5]`).
        self.in_atomic = true;
        let out = self.atomic_access_whole(op, p, pointee, args, span);
        self.in_atomic = false;
        out
    }

    fn atomic_access_whole(
        &mut self,
        op: wolf_ast::atomic::AtomicOp,
        p: PtrVal,
        pointee: Prim,
        args: &[Value],
        span: Span,
    ) -> E<Flow> {
        use wolf_ast::atomic::AtomicOp;
        let size = prim_size(pointee);
        let signed = matches!(pointee, Prim::I8 | Prim::I16 | Prim::I32 | Prim::I64);
        let int = |v: Option<&Value>| match v {
            Some(Value::Int(n)) => Some(*n),
            _ => None,
        };
        if op == AtomicOp::Store {
            let Some(v) = args.first().cloned() else {
                return self.refuse("an atomic store without its value", span);
            };
            return self.raw_write_at(p, size, signed, v, None, span, span);
        }
        let Flow::Val(Value::Int(old)) = self.raw_read_at(p, size, signed, span)? else {
            return self.refuse("an atomic read of a non-integer", span);
        };
        let mask: u64 = if size >= 8 {
            u64::MAX
        } else {
            (1u64 << (8 * size)) - 1
        };
        let new = match op {
            AtomicOp::Load => return Ok(Flow::Val(Value::Int(old))),
            AtomicOp::Cas => {
                let (Some(expected), Some(new)) = (int(args.first()), int(args.get(1))) else {
                    return self.refuse("a compare-and-swap without its operands", span);
                };
                let matched = (old as u64 ^ expected as u64) & mask == 0;
                if matched {
                    self.raw_write_at(p, size, signed, Value::Int(new), None, span, span)?;
                }
                return Ok(Flow::Val(Value::Struct {
                    fields: vec![
                        ("0".to_string(), Value::Int(old)),
                        ("1".to_string(), Value::Bool(matched)),
                    ]
                    .into(),
                }));
            }
            _ => {
                let Some(v) = int(args.first()) else {
                    return self.refuse("an atomic operation without its value", span);
                };
                match op {
                    AtomicOp::Swap => v,
                    AtomicOp::Add => old.wrapping_add(v),
                    AtomicOp::Sub => old.wrapping_sub(v),
                    AtomicOp::And => old & v,
                    AtomicOp::Or => old | v,
                    _ => old ^ v,
                }
            }
        };
        // raw_write_at stores the low `size` bytes: the wrap at the
        // width is the truncation.
        self.raw_write_at(p, size, signed, Value::Int(new), None, span, span)?;
        Ok(Flow::Val(Value::Int(old)))
    }

    fn raw_read_bytes(&mut self, p: PtrVal, len: u64, span: Span, opdesc: &str) -> E<Vec<u8>> {
        self.mem_access(p, len, false, span, opdesc)?;
        let a = &self.allocs[p.alloc.expect("checked")];
        let lo = p.offset as usize;
        Ok(a.bytes[lo..lo + len as usize].to_vec())
    }

    fn raw_write_bytes(&mut self, p: PtrVal, data: &[u8], span: Span, opdesc: &str) -> E<()> {
        self.mem_access(p, data.len() as u64, true, span, opdesc)?;
        let a = &mut self.allocs[p.alloc.expect("checked")];
        let lo = p.offset as usize;
        a.bytes[lo..lo + data.len()].copy_from_slice(data);
        for b in &mut a.init[lo..lo + data.len()] {
            *b = true;
        }
        Ok(())
    }

    /// The block that owns `addr`: one of its bytes, or its
    /// one-past-the-end address. Blocks stand in the order of their
    /// addresses and are never removed, so only the last one that starts
    /// at or below `addr` can.
    fn block_at(&mut self, addr: u64) -> Option<usize> {
        let after = self.allocs.partition_point(|a| {
            #[cfg(test)]
            {
                self.address_probes += 1;
            }
            a.base <= addr
        });
        let id = after.checked_sub(1)?;
        let a = &self.allocs[id];
        (addr - a.base <= a.size).then_some(id)
    }

    /// Resolve an integer address to the live allocation it belongs to, if
    /// that has an exposed tag ([mem.prov.expose]'s angelic resolution: a
    /// defined execution is chosen if one exists).
    fn resolve_exposed(&mut self, addr: u64, span: Span) -> E<PtrVal> {
        if let Some(id) = self.block_at(addr) {
            let a = &mut self.allocs[id];
            if a.live
                && let Some(exp) = a.tags.iter().position(|t| t.exposed)
            {
                let child = a.tags.len() as u32;
                let state = match a.tags[exp].state {
                    TagState::Frozen => TagState::Frozen,
                    _ => TagState::Active,
                };
                let tag = Tag {
                    parent: Some(exp as u32),
                    state,
                    protected: 0,
                    exposed: false,
                    origin: span,
                };
                self.shadow
                    .push(&mut a.tags, tag, 0)
                    .map_err(|err| Self::shadow_stop(err, span))?;
                return Ok(PtrVal {
                    alloc: Some(id),
                    tag: child,
                    offset: (addr - a.base) as i64,
                    addr,
                });
            }
        }
        Ok(PtrVal {
            alloc: None,
            tag: 0,
            offset: 0,
            addr,
        })
    }

    /// Free the shadow backing of a region's own live allocations,
    /// disabling their tag trees (`[mem.prov.region]`). C blocks are
    /// not owned by the region.
    fn free_region(&mut self, rid: usize) {
        self.regions[rid].live = false;
        for a in &mut self.allocs {
            if a.owner() == Some(rid) && a.live {
                self.shadow.release(a.retire(DeadReason::RegionFreed));
            }
        }
    }

    /// A region value whose last owner is gone ends (`[mem.region.intra.2]`)
    /// — unless it is frozen. Any other value is left alone.
    fn end_unowned_region(&mut self, v: &Value) {
        if let Value::Region(rid) = *v
            && self.regions[rid].live
            && !self.regions[rid].frozen
        {
            self.free_region(rid);
        }
    }

    /// `freeze r`: every owned tag transitions to Frozen
    /// (`[mem.prov.region]`); the region is never freed (imm data
    /// outlives every frame).
    fn freeze_region(&mut self, rid: usize) {
        self.regions[rid].frozen = true;
        for a in &mut self.allocs {
            if a.owner() == Some(rid) && a.live {
                for t in &mut a.tags {
                    if t.state != TagState::Disabled {
                        t.state = TagState::Frozen;
                    }
                }
            }
        }
    }

    /// The region's backing base (`r as *u8`): a zero-initialized
    /// arena block, minted on first demand.
    fn region_backing(&mut self, rid: usize, span: Span) -> E<PtrVal> {
        let aid = match self.regions[rid].backing {
            Some(a) => a,
            None => {
                let a = self.new_alloc(REGION_BACKING, rid, false, true, true, span)?;
                if self.regions[rid].frozen {
                    for t in &mut self.allocs[a].tags {
                        t.state = TagState::Frozen;
                    }
                }
                self.regions[rid].backing = Some(a);
                a
            }
        };
        Ok(PtrVal {
            alloc: Some(aid),
            tag: 0,
            offset: 0,
            addr: self.allocs[aid].base,
        })
    }
}

// ------------------------------------------------------- entry points --

/// The assembly roster (kw05, `[abi.asm.machines]`): the routines the
/// program's `wolf.pkg` lists under `asm`, so a call into one is refused
/// naming assembly rather than C. Process-wide, set once by the driver
/// before a run; the refusal is the same verdict either way — only the
/// construct's name differs.
static ASM_ROSTER: std::sync::RwLock<Vec<String>> = std::sync::RwLock::new(Vec::new());

/// Name the assembly routines for later runs ([`ASM_ROSTER`]).
pub fn set_asm_roster(names: Vec<String>) {
    if let Ok(mut r) = ASM_ROSTER.write() {
        *r = names;
    }
}

fn on_asm_roster(name: &str) -> bool {
    ASM_ROSTER
        .read()
        .map(|r| r.iter().any(|n| n == name))
        .unwrap_or(false)
}

/// Execute the package's `main` under the UB machine. `Err(NotYet)` is
/// the honest refusal (construct outside the executable surface, or
/// budget exhaustion); the driver reports `unsupported`.
pub fn run_checked(pkg: &Package, tc: &Typecheck, budget: Budget) -> Result<RunOutcome, NotYet> {
    run_checked_with_input(pkg, tc, budget, "")
}

/// [`run_checked`] with a standard-input buffer for `read_line` (s38).
/// Conform-run has no stdin channel, so the default is empty (every
/// `read_line` raises `eof`); tests feed programs here.
pub fn run_checked_with_input(
    pkg: &Package,
    tc: &Typecheck,
    budget: Budget,
    stdin: &str,
) -> Result<RunOutcome, NotYet> {
    run_checked_fn(pkg, tc, budget, stdin, "main")
}

/// The `wolf test` discovery seam (s39): the entry file's top-level
/// `test_*` functions in declaration order, each with its parameter
/// count (the runner executes zero-parameter tests and reports
/// parameter-carrying ones as unsupported — never silently skipped).
///
/// s248 (wolf-lang#799; yew G10): `entry` names the test file. The
/// package built for it is its directory's non-test files and the test
/// file, in name order, so the test file is not `pkg.files[0]` when a
/// plain file sorts before it — until s248 discovery read that first
/// file, ran `z_test.lu`'s `main` instead of its tests, and took a plain
/// file's helper named `test_*` for a test. A test file's tests are its
/// own `test_*` ([`entry_file`]).
pub fn discover_tests(pkg: &Package, entry: &std::path::Path) -> Vec<(String, usize)> {
    let Some(at) = entry_file(pkg, entry) else {
        return Vec::new();
    };
    let file = &pkg.files[at];
    let src = &file.raw.src;
    let mut out = Vec::new();
    for node in file.parse.root.nodes().filter(|n| n.kind.is_item()) {
        let Some(d) = wolf_ast::FnDecl::cast(node) else {
            continue;
        };
        let Some(tok) = d.name() else { continue };
        let name =
            String::from_utf8_lossy(&src[tok.span.lo as usize..tok.span.hi as usize]).into_owned();
        if !name.starts_with("test_") {
            continue;
        }
        let arity = d.params().map(|p| p.params().count()).unwrap_or(0);
        out.push((name, arity));
    }
    out
}

/// s248 (wolf-lang#799): the index in `pkg.files` of the file `entry`
/// names — the root module's file of that name (a module's file names
/// are unique, and the package around an entry has the entry in its
/// root module).
pub fn entry_file(pkg: &Package, entry: &std::path::Path) -> Option<usize> {
    let want = entry.file_name()?.to_str()?;
    let root = pkg.modules.iter().find(|m| m.path.is_empty())?;
    root.files.iter().copied().find(|&i| {
        pkg.files[i]
            .raw
            .display
            .rsplit(['/', '\\'])
            .next()
            .is_some_and(|n| n == want)
    })
}

/// Does the package declare a top-level `main`? (`wolf test` uses this
/// to run a `_test.lu` file black-box when it carries no `test_*`
/// functions.)
pub fn has_main(pkg: &Package) -> bool {
    for file in &pkg.files {
        let src = &file.raw.src;
        for node in file.parse.root.nodes().filter(|n| n.kind.is_item()) {
            let Some(d) = wolf_ast::FnDecl::cast(node) else {
                continue;
            };
            let Some(tok) = d.name() else { continue };
            if &src[tok.span.lo as usize..tok.span.hi as usize] == b"main" {
                return true;
            }
        }
    }
    false
}

/// Execute one named zero-parameter entry function under the UB
/// machine — the `wolf test` execution seam (s39). `entry == "main"`
/// is exactly [`run_checked_with_input`]; any other name must be a
/// checked, zero-parameter, top-level fn (entry file preferred) or the
/// run refuses honestly.
pub fn run_checked_fn(
    pkg: &Package,
    tc: &Typecheck,
    budget: Budget,
    stdin: &str,
    entry: &str,
) -> Result<RunOutcome, NotYet> {
    run_checked_seeded(pkg, tc, budget, stdin, entry, 0)
}

/// [`run_checked_fn`] with the run's [`RunOpts`] — `wolf test`'s seam
/// (s250, wolf-lang#810): the echo `--nocapture` asks for, and the
/// `os_exe()` refusal every test run carries.
pub fn run_checked_fn_with(
    pkg: &Package,
    tc: &Typecheck,
    budget: Budget,
    stdin: &str,
    entry: &str,
    opts: RunOpts<'_>,
) -> Result<RunOutcome, NotYet> {
    run_checked_with_opts(pkg, tc, budget, stdin, entry, 0, opts)
}

/// [`run_checked_fn`] under a schedule seed (s226, `[exec.checked.sched]`,
/// `[sched.seed]`): 0 takes the first candidate at every decision, any
/// other seed selects one schedule, and equal seeds are equal runs.
pub fn run_checked_seeded(
    pkg: &Package,
    tc: &Typecheck,
    budget: Budget,
    stdin: &str,
    entry: &str,
    seed: u64,
) -> Result<RunOutcome, NotYet> {
    run_checked_with_opts(pkg, tc, budget, stdin, entry, seed, RunOpts::default())
}

pub fn run_checked_with_opts(
    pkg: &Package,
    tc: &Typecheck,
    budget: Budget,
    stdin: &str,
    entry: &str,
    seed: u64,
    opts: RunOpts<'_>,
) -> Result<RunOutcome, NotYet> {
    run_checked_with_limits(pkg, tc, budget.into(), stdin, entry, seed, opts)
        .map_err(|err| err.reason)
}

/// Run with optional limits and retain structured refusal details.
pub fn run_checked_with_limits(
    pkg: &Package,
    tc: &Typecheck,
    budget: BudgetLimits,
    stdin: &str,
    entry: &str,
    seed: u64,
    opts: RunOpts<'_>,
) -> Result<RunOutcome, RunRefusal> {
    // #382: the machine runs on a thread whose stack it sizes itself,
    // never on its caller's. The call-depth budget is a depth the
    // machine ALLOWS, so reaching it must answer `unsupported` on every
    // host; on the caller's stack it answered on a unix main thread
    // (8 MiB) and overflowed a windows one (1 MiB), where three
    // wolf-std json rows reach `CALL_DEPTH_BUDGET` with ~1.2 MiB of
    // host frames.
    //
    // s226: this thread then serves the run's other threads. A task is
    // an evaluator stack and needs a thread to sleep on; only the
    // thread inside `std::thread::scope` can make one that borrows the
    // package, so the machine asks for each over a channel and the
    // loop below ends when the machine — the one sender — is dropped.
    let hub = tasks::Hub::new();
    #[cfg(feature = "payload-observe")]
    let payload_caller = crate::payload_observer::worker_context();
    #[cfg(feature = "payload-observe")]
    let payload_worker = payload_caller.clone();
    // s232 (#691, `[os.signal.checked]`): the twenty catchable signals
    // are blocked on THIS thread while the machine runs, so a signal
    // sent to the process is handed to the machine's own thread — the
    // one that arms them and polls — and not to this one, idle in the
    // loop below, whose handler would run after the machine had looked.
    // The machine's thread puts back the mask this thread had, so what
    // it runs and execs starts as it would have; task threads, made
    // here, keep the block.
    let caller_mask = checked_sig::block_on_caller();
    let machine_mask = checked_sig::machine_mask(caller_mask);
    let out = std::thread::scope(|scope| {
        let (tx, rx) = std::sync::mpsc::channel::<tasks::SpawnReq<'_>>();
        let root_hub = hub.clone();
        let worker = std::thread::Builder::new()
            .name("wolf-checked".into())
            .stack_size(CHECKED_STACK_BYTES)
            .spawn_scoped(scope, move || {
                #[cfg(feature = "payload-observe")]
                let _payload_observation = crate::payload_observer::enter_worker(payload_worker);
                checked_sig::restore_here(machine_mask);
                let conc = Some((root_hub.clone(), tx));
                let run = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    run_checked_fn_here(pkg, tc, budget, stdin, entry, seed, opts, conc)
                }));
                match run {
                    Ok(out) => Some(out),
                    Err(payload) => {
                        root_hub.abandon(payload);
                        None
                    }
                }
            });
        match worker {
            Ok(handle) => {
                for request in rx {
                    let made = std::thread::Builder::new()
                        .name(request.name)
                        .stack_size(tasks::TASK_STACK_BYTES)
                        .spawn_scoped(scope, request.run)
                        .is_ok();
                    let _ = request.reply.send(made);
                }
                handle.join().ok().flatten()
            }
            // No thread to be had (a host at its thread limit): run
            // where we stand, which is exactly the old behavior — and
            // one task only.
            Err(_) => {
                checked_sig::restore_here(machine_mask);
                Some(run_checked_fn_here(
                    pkg, tc, budget, stdin, entry, seed, opts, None,
                ))
            }
        }
    });
    checked_sig::restore_here(caller_mask);
    #[cfg(feature = "payload-observe")]
    crate::payload_observer::join_worker(payload_caller);
    match out {
        Some(out) => out,
        // A thread of the run panicked: the caller sees the first
        // panic, as it did when the machine had one thread.
        None => std::panic::resume_unwind(
            hub.take_panic()
                .unwrap_or_else(|| Box::new("the checked machine panicked")),
        ),
    }
}

/// The deepest call chain the machine executes (`[exec.checked.budget]`):
/// a call past it is `unsupported — call depth budget exhausted`.
pub const CALL_DEPTH_BUDGET: usize = 128;

/// The checked machine's own stack (#382, `[exec.checked.budget]`), the
/// same on EVERY host, so the call-depth budget answers before the host
/// stack runs out. Measured at 0.2.14 (x86-64 linux): the deepest
/// wolf-std rows need ~1.23 MiB at `CALL_DEPTH_BUDGET` in a release
/// build, and a 128-deep recursion needs more than 8 MiB (and no more
/// than 16) in a debug one. Reserved address space; resident memory is
/// only the frames a program reaches.
pub const CHECKED_STACK_BYTES: usize = 64 << 20;

#[allow(clippy::type_complexity, clippy::too_many_arguments)]
fn run_checked_fn_here<'t>(
    pkg: &'t Package,
    tc: &'t Typecheck,
    budget: BudgetLimits,
    stdin: &str,
    entry: &str,
    seed: u64,
    opts: RunOpts<'_>,
    conc: Option<(
        std::sync::Arc<tasks::Hub<'t>>,
        std::sync::mpsc::Sender<tasks::SpawnReq<'t>>,
    )>,
) -> Result<RunOutcome, RunRefusal> {
    let root_span = pkg.files[0].parse.root.span;
    // kw09 (`[abi.link.section]`, `[abi.link.extern]`): this machine
    // has no image and no link, so a program that places a section or
    // names a link-time symbol is refused by name — never run as if the
    // attribute or the symbol were absent.
    if let Some(nyc) = link_refusal(pkg) {
        return Err(nyc.into());
    }
    // kw09 (`[mem.static.3]`): module state of a type that is not
    // static data yet has no value here, read or not — refused by
    // name, as both compiling tiers refuse it.
    for module in &tc.sigs.modules {
        for sig in module.values() {
            if let ItemSig::Global(g) = sig
                && g.kind != wolf_sema::GlobalKind::Extern
                && g.ty
                    .is_some_and(|t| !wolf_sema::is_static_data(&tc.sigs.table, t, g.kind))
            {
                return Err(NotYet {
                    construct: "module state of a type that is not static data ([mem.static.3])",
                    span: g.name_span,
                }
                .into());
            }
        }
    }
    if let Some(reason) = wolf_sema::traits::generic_trait_collision(&tc.sigs) {
        return Err(reason.into());
    }
    let mut m = Machine::new(pkg, tc);
    m.budget = budget;
    m.echo = opts.echo;
    m.under_test = opts.under_test;
    m.args = opts.argv.to_vec();
    m.stdin = stdin.to_string();
    m.sched = tasks::Sched::new(seed);
    if let Some((hub, spawner)) = conc {
        m.hub = Some(hub);
        m.spawner = Some(spawner);
    }
    let main = match m.find_entry(entry) {
        Some(b) => b,
        None => {
            return Err(NotYet {
                construct: if entry == "main" {
                    "checked execution without a `main` entry"
                } else {
                    "checked execution without the requested entry fn"
                },
                span: root_span,
            }
            .into());
        }
    };
    // A parameter-carrying entry has no argument source; refuse rather
    // than invent values.
    if let Some(ctx) = m.ctxs[main].as_ref()
        && let Some(d) = wolf_ast::FnDecl::cast(ctx.node)
        && d.params().map(|p| p.params().count()).unwrap_or(0) != 0
        && entry != "main"
    {
        return Err(NotYet {
            construct: "a test entry with parameters (only zero-parameter tests run)",
            span: ctx.node.span,
        }
        .into());
    }
    let ran = m.call_body(main, Vec::new());
    // s226 (`[conc.task.root]`): whatever is still alive under the root
    // supervisor is reaped before the run answers.
    m.teardown();
    // s248 (`[os.term.restore]`): the machine's end is an exit it owns —
    // every verdict, an `unsupported` one too.
    m.restore_terminal();
    match ran {
        // `[conc.proc.root]`: the root domain died abnormally — a
        // linked partner's abnormal exit killed it. Nonzero,
        // implementation-specified; the native runtime's number.
        Err(Stop::Killed) => Ok(RunOutcome {
            verdict: Verdict::Exit(tasks::ROOT_KILLED_STATUS),
            stdout: String::from_utf8_lossy(&m.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&m.stderr).into_owned(),
        }),
        Ok(v) => {
            let code = match v {
                Value::Int(n) => n.rem_euclid(256) as u8,
                Value::Unit => 0,
                // `main` returned an error value: the documented D30
                // process behavior (s29, matching the interpreter and
                // the native `__wolf_rt_main_err` path) — the tag on
                // stdout, exit 1.
                Value::ErrTag { ref tag, .. } => {
                    m.emit(false, format!("error: {tag}\n").as_bytes());
                    1
                }
                _ => 0,
            };
            Ok(RunOutcome {
                verdict: Verdict::Exit(code),
                stdout: String::from_utf8_lossy(&m.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&m.stderr).into_owned(),
            })
        }
        Err(Stop::Trap(t)) => Ok(RunOutcome {
            verdict: Verdict::Trap(t),
            stdout: String::from_utf8_lossy(&m.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&m.stderr).into_owned(),
        }),
        Err(Stop::Ub(f)) => Ok(RunOutcome {
            verdict: Verdict::Ub(f),
            stdout: String::from_utf8_lossy(&m.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&m.stderr).into_owned(),
        }),
        Err(Stop::Refuse(nyc)) => Err(nyc.into()),
        Err(Stop::Guard(what)) => Err(NotYet {
            construct: what,
            span: root_span,
        }
        .into()),
        Err(Stop::Budget(stop)) => Err(RunRefusal {
            reason: NotYet {
                construct: stop.kind.reason(),
                span: stop.span.unwrap_or(root_span),
            },
            budget: Some(Box::new(stop)),
        }),
        // `os_exit` (s40): everything printed so far stands; the code
        // is the verdict.
        Err(Stop::Exit(code)) => Ok(RunOutcome {
            verdict: Verdict::Exit(code),
            stdout: String::from_utf8_lossy(&m.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&m.stderr).into_owned(),
        }),
    }
}

/// kw09: the first `#[section]` or `extern "c" let` in the package,
/// as the refusal the checked machine answers (see
/// [`run_checked_fn_here`]).
fn link_refusal(pkg: &Package) -> Option<NotYet> {
    fn walk(node: &GreenNode, src: &[u8]) -> Option<NotYet> {
        for child in node.nodes() {
            if matches!(
                child.kind,
                SyntaxKind::FnDecl | SyntaxKind::LetDecl | SyntaxKind::VarDecl
            ) && wolf_sema::attrs::has_section(child, src)
            {
                return Some(NotYet {
                    construct: "section placement",
                    span: child.span,
                });
            }
            if wolf_ast::is_extern_binding(child) {
                return Some(NotYet {
                    construct: "a link-time symbol (`extern \"c\" let`)",
                    span: child.span,
                });
            }
            if let Some(n) = walk(child, src) {
                return Some(n);
            }
        }
        None
    }
    pkg.files
        .iter()
        .find_map(|f| walk(&f.parse.root, &f.raw.src))
}

/// Cross-check a finding against the s22 attribution facts: the
/// recorded raw-tier operation whose span contains the finding's, if
/// any — the fact the verdict is attributed to.
pub fn attribute<'f>(finding: &UbFinding, facts: &'f [crate::FnFacts]) -> Option<(&'f str, Span)> {
    let hit = |s: &Span| s.lo <= finding.span.lo && finding.span.hi <= s.hi;
    for f in facts {
        for (ptr, _, s) in &f.raw_accesses {
            if hit(s) {
                return Some((ptr.as_str(), *s));
            }
        }
        for (ops, s) in &f.assumes {
            if hit(s) {
                return Some((ops.as_str(), *s));
            }
        }
        for (region, _, s) in &f.doors {
            if hit(s) {
                return Some((region.as_str(), *s));
            }
        }
        for (what, _, s) in &f.exposes {
            if hit(s) {
                return Some((what.as_str(), *s));
            }
        }
        for (callee, s) in &f.c_calls {
            if hit(s) {
                return Some((callee.as_str(), *s));
            }
        }
    }
    None
}

impl<'t> Machine<'t> {
    /// A machine with nothing in it (s226): what [`Machine::new`]
    /// fills, and what a task's thread holds in the real machine's
    /// place while another task runs.
    fn blank(pkg: &'t Package, tc: &'t Typecheck) -> Machine<'t> {
        Machine {
            pkg,
            tc,
            ctxs: Vec::new(),
            fns: HashMap::new(),
            fns_by_decl: HashMap::new(),
            methods: HashMap::new(),
            trait_methods: HashMap::new(),
            trait_defaults: HashMap::new(),
            self_tys: Vec::new(),
            pending_self_ty: None,
            frame_rigids: Vec::new(),
            pending_rigids: None,
            allocs: Vec::new(),
            #[cfg(test)]
            address_probes: 0,
            regions: Vec::new(),
            shadow: shadow_backing::Ledger::default(),
            owned_backing: Meter::default(),
            lists: Vec::new(),
            list_region: Vec::new(),
            list_charged: Vec::new(),
            copy_target: None,
            maps: Vec::new(),
            map_region: Vec::new(),
            map_charged: Vec::new(),
            pools: Vec::new(),
            sched: tasks::Sched::new(0),
            hub: None,
            spawner: None,
            closures: Vec::new(),
            when_held: Vec::new(),
            in_atomic: false,
            race_span: None,
            cells: Vec::new(),
            frames: Vec::new(),
            ambient: Vec::new(),
            stdout: Vec::new(),
            stderr: Vec::new(),
            echo: Echo::Off,
            under_test: false,
            last_os_error: 0,
            stdin: String::new(),
            stdin_pos: 0,
            read_line_ran: false,
            files: Vec::new(),
            stream_cursors: HashMap::new(),
            stream_next: -1,
            cursors: Vec::new(),
            next_cursor: 1,
            socks: Vec::new(),
            sock_deadlines: HashMap::new(),
            ready_sets: Vec::new(),
            ready_next: 0,
            children: Vec::new(),
            signal_listening: 0,
            signal_queue: std::collections::VecDeque::new(),
            term_restore: None,
            signal_touched: 0,
            args: Vec::new(),
            env_overlay: HashMap::new(),
            env_order: Vec::new(),
            cwd: None,
            t0: std::time::Instant::now(),
            steps: 0,
            mem_used: 0,
            budget: BudgetLimits::default(),
            in_defer: false,
            statics: Vec::new(),
            static_slots: HashMap::new(),
        }
    }

    fn new(pkg: &'t Package, tc: &'t Typecheck) -> Machine<'t> {
        let mut m = Machine::blank(pkg, tc);
        // kw09 (`[mem.static.3]`): module state starts at the value
        // the comptime engine computed; a `byte` item is a byte.
        for ((module, name), fold) in &tc.statics {
            let Some(ItemSig::Global(g)) = tc.sigs.get(*module, name) else {
                continue;
            };
            let is_byte =
                g.ty.is_some_and(|t| matches!(tc.sigs.table.kind(t), TyKind::Prim(Prim::Byte)));
            let v = match fold {
                Fold::Unit => Value::Unit,
                Fold::Bool(b) => Value::Bool(*b),
                Fold::Int(n) if is_byte => Value::Byte(*n as u8),
                Fold::Int(n) => Value::Int(*n as i64),
                Fold::Float(f) => Value::F64(*f),
                Fold::Str(st) => Value::owned_text(st.clone()),
            };
            m.static_slots
                .insert((*module, name.clone()), m.statics.len());
            m.statics.push(v);
        }
        // The run's root region: `main`'s caller (never freed, never
        // capped — the process root is outside `[mem.region.cap.1]`).
        m.new_region(pkg.files[0].parse.root.span, None)
            .expect("fixed root region");
        m.ambient.push(0);
        // Dispatch names the nominal, not the source spelling `Wrapped[K]`.
        // Use the same declaration identity as the WIR method index.
        let mut generic_heads = HashMap::new();
        for imp in &tc.sigs.impls {
            if imp.trait_ref.is_some()
                && !imp.generics.is_empty()
                && let TyKind::Nominal { name, .. } = tc.sigs.table.kind(imp.self_ty)
            {
                generic_heads.insert((imp.file, imp.decl), name);
            }
        }
        for (i, outcome) in tc.bodies.iter().enumerate() {
            let BodyResult::Checked(tb) = &outcome.result else {
                m.ctxs.push(None);
                continue;
            };
            let b = &outcome.body;
            let root = &pkg.files[b.file].parse.root;
            let Some(node) = root.nodes().filter(|n| n.kind.is_item()).nth(b.decl) else {
                m.ctxs.push(None);
                continue;
            };
            let (node, outer) = match b.member {
                None => (node, None),
                Some(mi) => match node.nodes().filter(|n| n.kind.is_item()).nth(mi) {
                    Some(inner) => (inner, Some(node)),
                    None => {
                        m.ctxs.push(None);
                        continue;
                    }
                },
            };
            if node.kind == SyntaxKind::FnDecl {
                match outer {
                    None => {
                        m.fns.insert((b.module, b.name.clone()), i);
                        if let Some(name) = wolf_ast::FnDecl::cast(node).and_then(|d| d.name()) {
                            m.fns_by_decl.insert(name.span, i);
                        }
                    }
                    Some(o) if o.kind == SyntaxKind::ImplDecl => {
                        // Inherent impls spell the target as the
                        // path (`impl V {`); trait impls carry the
                        // self type after `for`.
                        let d = wolf_ast::ImplDecl::cast(o);
                        let target = d.and_then(|d| {
                            d.self_ty()
                                .map(|t| t.span)
                                .or_else(|| d.trait_path().map(|p| p.syntax().span))
                        });
                        if let Some(span) = target {
                            let src = &pkg.files[b.file].raw.src;
                            let ty =
                                String::from_utf8_lossy(&src[span.lo as usize..span.hi as usize])
                                    .into_owned();
                            // A TRAIT impl (`impl T for V`) also keys
                            // (self, trait, method) so two traits'
                            // same-named methods stay apart (#12).
                            if let Some((tspan, _)) = d.and_then(|d| {
                                d.trait_path().map(|p| p.syntax().span).zip(d.self_ty())
                            }) {
                                let tr = String::from_utf8_lossy(
                                    &src[tspan.lo as usize..tspan.hi as usize],
                                )
                                .into_owned();
                                let tr = tr.rsplit('.').next().unwrap_or(tr.as_str()).to_string();
                                // ONLY the trait index: letting a
                                // trait impl into the inherent index
                                // let its `speak` overwrite `impl
                                // Dog`'s own, and `d.speak()` answered
                                // the trait (ty.method.order says
                                // inherent wins; method_inherent.lu
                                // is the witness).
                                let ty = generic_heads
                                    .get(&(b.file, b.decl))
                                    .copied()
                                    .cloned()
                                    .unwrap_or(ty);
                                m.trait_methods.insert((ty, tr, b.name.clone()), i);
                            } else {
                                m.methods.insert((ty, b.name.clone()), i);
                            }
                        }
                    }
                    Some(o) if o.kind == SyntaxKind::TraitDecl => {
                        // A default body: the trait's own method with
                        // a block, executed for any impl that does not
                        // override (s95's `Self ↦ subject`, checked).
                        if let Some(tok) = wolf_ast::TraitDecl::cast(o).and_then(|t| t.name()) {
                            let src = &pkg.files[b.file].raw.src;
                            let tr = String::from_utf8_lossy(
                                &src[tok.span.lo as usize..tok.span.hi as usize],
                            )
                            .into_owned();
                            m.trait_defaults.insert((b.module, tr, b.name.clone()), i);
                        }
                    }
                    _ => {}
                }
            }
            let ctx = Ctx {
                tb,
                node,
                calls: tb.calls.iter().map(|(s, c)| (*s, c)).collect(),
                folds: tb.comptime_folds.iter().map(|(s, f)| (*s, f)).collect(),
                casts: tb
                    .casts
                    .iter()
                    .map(|(s, a, b2, k)| (*s, (*a, *b2, *k)))
                    .collect(),
                expr_tys: tb.exprs.iter().map(|(s, t)| (*s, *t)).collect(),
                dispatch: tb.dispatch.iter().map(|(s, d)| (*s, d)).collect(),
                src_file: b.file,
                unit_discards: tb.unit_discards.iter().copied().collect(),
            };
            m.ctxs.push(Some(ctx));
        }
        m
    }

    /// Find a top-level entry fn by name, preferring the entry file's
    /// (file 0), else any. `"main"` is the classic caller; `wolf test`
    /// asks for `test_*` names (s39).
    fn find_entry(&self, entry: &str) -> Option<usize> {
        // Deterministic across runs (F-0048): the entry file's match
        // wins; otherwise the smallest body index does — never
        // whichever match a hash order happens to visit last.
        let mut best: Option<usize> = None;
        for ((_, name), &idx) in &self.fns {
            if name == entry {
                let file = self.tc.bodies[idx].body.file;
                if file == 0 {
                    return Some(idx);
                }
                best = Some(best.map_or(idx, |b| b.min(idx)));
            }
        }
        best
    }

    /// Call a body with already-bound argument values (parameters in
    /// declaration order).
    fn call_body(&mut self, body: usize, args: Vec<Value>) -> E<Value> {
        if self.frames.len() > CALL_DEPTH_BUDGET {
            return Err(Stop::Guard("call depth budget exhausted"));
        }
        let ctx = self.ctxs[body].as_ref().expect("callable body has ctx");
        let node = ctx.node;
        let decl = wolf_ast::FnDecl::cast(node).expect("fn body");
        if decl.is_variadic() {
            return self.refuse("a C variadic definition on the checked machine", node.span);
        }
        let Some(block) = decl.body() else {
            return self.refuse("extern fn without a body", node.span);
        };
        let mut frame = Frame {
            body,
            read_roots: Vec::new(),
            read_moves: Vec::new(),
            locals: Vec::new(),
            scopes: vec![Scope {
                names: Vec::new(),
                cleanup: Vec::new(),
            }],
            decl_depth: Vec::new(),
            lent_temporaries: Vec::new(),
        };
        // s255: a parameter is declared at the frame's entry — the
        // caller's current region is the ambient there.
        let entry_depth = self.ambient.len();
        // Parameter names from the declaration, values from the call.
        let mut names: Vec<String> = Vec::new();
        if let Some(params) = decl.params() {
            let src = &self.pkg.files[self.tc.bodies[body].body.file].raw.src;
            for p in params.params() {
                if p.is_self() {
                    names.push("self".to_string());
                } else if let Some(n) = p.name() {
                    names.push(
                        String::from_utf8_lossy(&src[n.span.lo as usize..n.span.hi as usize])
                            .into_owned(),
                    );
                }
            }
        }
        let read_params: Vec<bool> = decl
            .params()
            .into_iter()
            .flat_map(|p| p.params())
            .map(|p| p.mode().is_none())
            .collect();
        for (i, v) in args.into_iter().enumerate() {
            if read_params.get(i) == Some(&true) {
                frame.read_roots.push(v.clone());
            }
            let name = names.get(i).cloned().unwrap_or_else(|| format!("_{i}"));
            frame.scopes[0].names.push((name, frame.locals.len()));
            frame.locals.push(v);
            frame.decl_depth.push(entry_depth);
        }
        self.frames.push(frame);
        self.self_tys.push(self.pending_self_ty.take());
        self.frame_rigids
            .push(self.pending_rigids.take().unwrap_or_default());
        let result = self.eval_block(block, true);
        let out = match result {
            Ok(Flow::Val(v)) => self.exit_scopes_to(0, false).map(|()| v),
            Ok(Flow::Return(v)) => self.exit_scopes_to(0, false).map(|()| v),
            // A raise leaving the body (s15/s37): errdefers run, the
            // tag value crosses to the caller — the call site rewraps
            // it as `Flow::Err` (or `main` reports it, D30's process
            // behavior).
            Ok(Flow::Err(v, _)) => self.exit_scopes_to(0, true).map(|()| v),
            Ok(Flow::Break) | Ok(Flow::Continue) => Ok(Value::Unit),
            Err(e) => Err(e),
        };
        self.frames.pop();
        self.self_tys.pop();
        self.frame_rigids.pop();
        out
    }

    // ------------------------------------------------ frames/scopes --

    fn frame(&mut self) -> &mut Frame<'t> {
        self.frames.last_mut().expect("frame")
    }

    fn push_scope(&mut self) {
        self.frame().scopes.push(Scope {
            names: Vec::new(),
            cleanup: Vec::new(),
        });
    }

    // ------------------------------------ the outer write (s255) ----

    /// s255: is this expression `copy e` (and not `copy region { }`)?
    fn is_copy_prefix(&self, v: &'t GreenNode) -> bool {
        v.kind == SyntaxKind::PrefixExpr
            && PrefixExpr::cast(v).is_some_and(|p| {
                p.op().map(|t| t.kind) == Some(SyntaxKind::CopyKw)
                    && p.operand()
                        .is_some_and(|o| o.kind != SyntaxKind::RegionBlock)
            })
    }

    /// s255 (`[mem.region.outer-write]`): is a store into `place` a
    /// write into an OUTER value — a `mut` parameter's place (a
    /// `Value::Ref` root: the caller's, whatever block is open), or a
    /// local declared when the ambient stack was shorter than it is
    /// now (a `region`/`in` block opened since)?
    fn place_is_outer(&self, place: &Place) -> bool {
        if place.frame == STATIC_FRAME {
            return false;
        }
        let f = &self.frames[place.frame];
        matches!(f.locals.get(place.local), Some(Value::Ref(_)))
            || f.decl_depth
                .get(place.local)
                .is_some_and(|&d| self.ambient.len() > d)
    }

    /// s255: the region a `copy` stored into `place` is charged to —
    /// a container's birth region when the stored value replaces or
    /// grows a `List`/`Map` (`container`: the container's current
    /// value), else the region ambient where the root binding was
    /// declared (a parameter's: the frame's entry ambient).
    fn outer_region(&mut self, place: &Place, container: Option<&Value>, span: Span) -> E<usize> {
        match container {
            Some(Value::List(id)) => return Ok(self.list_region.get(*id).copied().unwrap_or(0)),
            Some(Value::Map(id)) => return Ok(self.map_region.get(*id).copied().unwrap_or(0)),
            _ => {}
        }
        let f = &self.frames[place.frame];
        let depth = f.decl_depth.get(place.local).copied().unwrap_or(1).max(1);
        match self.ambient.get(depth - 1) {
            Some(&r) => Ok(r),
            None => self.refuse("an outer store with no ambient region", span),
        }
    }

    fn declare(&mut self, name: &str, v: Value) -> usize {
        let depth = self.ambient.len();
        let f = self.frames.last_mut().expect("frame");
        let idx = f.locals.len();
        f.locals.push(v);
        f.decl_depth.push(depth);
        f.scopes
            .last_mut()
            .expect("scope")
            .names
            .push((name.to_string(), idx));
        idx
    }

    fn lookup(&self, name: &str) -> Option<(usize, usize)> {
        let fi = self.frames.len() - 1;
        let f = self.frames.last()?;
        for scope in f.scopes.iter().rev() {
            for (n, idx) in scope.names.iter().rev() {
                if n == name {
                    return Some((fi, *idx));
                }
            }
        }
        None
    }

    /// Run one scope's cleanup (LIFO: defers, RC drops, region frees
    /// in reverse declaration order) and pop it.
    fn close_scope(&mut self, error_path: bool) -> E<()> {
        let cleanup: Vec<Cleanup<'t>> = {
            let f = self.frames.last_mut().expect("frame");
            let scope = f.scopes.last_mut().expect("scope");
            std::mem::take(&mut scope.cleanup)
        };
        for c in cleanup.into_iter().rev() {
            match c {
                Cleanup::Defer(node, is_err) => {
                    if is_err && !error_path {
                        continue;
                    }
                    if self.in_defer {
                        continue;
                    }
                    self.in_defer = true;
                    let r = self.eval(node);
                    self.in_defer = false;
                    match r {
                        Ok(_) => {}
                        Err(e) => return Err(e),
                    }
                }
                Cleanup::DropLocal(idx) => {
                    let fi = self.frames.len() - 1;
                    let v = self.frames[fi].locals[idx].clone();
                    match v {
                        Value::Shared(c) => {
                            self.cells[c].strong = self.cells[c].strong.saturating_sub(1);
                        }
                        Value::Weak(c) => {
                            self.cells[c].weak = self.cells[c].weak.saturating_sub(1);
                        }
                        _ => {}
                    }
                }
                Cleanup::FreeRegionLocal(idx) => {
                    let fi = self.frames.len() - 1;
                    let held = self.frames[fi].locals[idx].clone();
                    self.end_unowned_region(&held);
                }
            }
        }
        self.frame().scopes.pop();
        Ok(())
    }

    /// Unwind scopes down to `depth` (exclusive), running cleanups.
    fn exit_scopes_to(&mut self, depth: usize, error_path: bool) -> E<()> {
        while self.frames.last().expect("frame").scopes.len() > depth {
            self.close_scope(error_path)?;
        }
        Ok(())
    }

    // ------------------------------------------------------ places --

    /// Resolve an lvalue-shaped expression to a place. `Not`: not a
    /// place (temporary, item reference). `Flow`: an index operand left
    /// early (wolf-lang#481) — the caller returns it; it never
    /// evaluates the expression again.
    fn place_of(&mut self, e: &'t GreenNode) -> E<Found<Place>> {
        match e.kind {
            SyntaxKind::PathExpr => {
                let name = self.text(e.span);
                if name.contains('.') || name.contains("::") {
                    return Ok(Found::Not);
                }
                match self.lookup(&name) {
                    Some((frame, local)) => Ok(Found::At(Place {
                        frame,
                        local,
                        path: Vec::new(),
                    })),
                    None => self.static_place(&name, e.span),
                }
            }
            SyntaxKind::ParenExpr => match ParenExpr::cast(e).and_then(|p| p.expr()) {
                Some(inner) => self.place_of(inner),
                None => Ok(Found::Not),
            },
            SyntaxKind::MemberExpr => {
                let m = MemberExpr::cast(e).expect("kind");
                let Some(base) = m.base() else {
                    return Ok(Found::Not);
                };
                // `(mut recv)` in receiver position unwraps.
                let base = match ParenExpr::cast(base) {
                    Some(p) if p.mode().is_some() => p.expr().unwrap_or(base),
                    _ => base,
                };
                let Some(member) = m.member() else {
                    return Ok(Found::Not);
                };
                let field = self.text(member.span);
                // s213 (wolf-lang#579, `[mem.static]`): `m.K` — another
                // module's item read (or, a `var`, written) through its
                // module's name is that item's state.
                if let Some(module) = self.bound_module(base)
                    && let Some(ItemSig::Global(_)) = self.tc.sigs.get(module, &field)
                {
                    return self.static_place_in(module, &field, e.span);
                }
                match self.place_of(base)? {
                    Found::At(mut place) => {
                        place.path.push(PStep::Field(field));
                        Ok(Found::At(place))
                    }
                    other => Ok(other),
                }
            }
            SyntaxKind::BracketApply => {
                let b = BracketApply::cast(e).expect("kind");
                let Some(recv) = b.callee() else {
                    return Ok(Found::Not);
                };
                // Raw-pointer indexing is never a place — the raw
                // tier owns it.
                if matches!(self.expr_ty(recv.span), Some(TyKind::Ptr(_))) {
                    return Ok(Found::Not);
                }
                // A slice (`xs[a..b]`, `s[a..b]`) is never a place: it
                // builds a value of its own. Decide that from the
                // syntax, as `eval` does, BEFORE any operand runs —
                // evaluating the endpoints here and then answering
                // "not a place" made every caller's `eval` fallback run
                // them again (wolf-lang#479: `xs[a()..2].len` ran `a`
                // twice, `"{xs[a()..2].len}"` three times).
                if b.args()
                    .into_iter()
                    .flat_map(|l| l.args())
                    .filter_map(Arg::value)
                    .any(|v| v.kind == SyntaxKind::RangeExpr)
                {
                    return Ok(Found::Not);
                }
                // The receiver's own operands run first (outermost
                // first); a flow among them is this place's flow.
                let base = match self.place_of(recv)? {
                    Found::At(p) => p,
                    other => return Ok(other),
                };
                let mut idx_val: Option<Value> = None;
                for a in b.args().into_iter().flat_map(|l| l.args()) {
                    if let Some(v) = Arg::value(a)
                        && wolf_ast::is_expr_kind(v.kind)
                    {
                        // wolf-lang#481: an operand that leaves early
                        // (`xs[idx()?]`, a `return` or `break` inside
                        // it) has RUN; its flow is handed back.
                        // Answering "not a place" here made every
                        // caller's `eval` fallback run it again.
                        idx_val = Some(match self.eval(v)? {
                            Flow::Val(x) => x,
                            f => return Ok(Found::Flow(f)),
                        });
                    }
                }
                let mut place = base;
                // s152: a `Map` receiver keys the place, whatever the
                // key's value shape (an `int` key is not a list index).
                if matches!(self.expr_ty(recv.span), Some(TyKind::Map(..))) {
                    let Some(key) = idx_val.as_ref().and_then(MapKey::of) else {
                        return Ok(Found::Not);
                    };
                    place.path.push(PStep::MapKey { key, span: e.span });
                    return Ok(Found::At(place));
                }
                match idx_val {
                    Some(Value::Int(i)) => {
                        // The origin shift (D61) — the place spelling
                        // shifts exactly as the read form.
                        let i = if self.origin_at(e.span) == 1 {
                            self.shift_origin(i, e.span)?
                        } else {
                            i
                        };
                        place.path.push(PStep::ListIdx {
                            index: i,
                            span: e.span,
                        })
                    }
                    Some(Value::Handle { index, generation }) => place.path.push(PStep::PoolIdx {
                        index,
                        generation,
                        span: e.span,
                    }),
                    _ => return Ok(Found::Not),
                }
                Ok(Found::At(place))
            }
            _ => Ok(Found::Not),
        }
    }

    /// kw09 (`[mem.static]`): a bare name no local binds, read as the
    /// current module's state. `Found::Not` when the name is no module
    /// item (a fn value, a tag — the callers' other readings); a module
    /// item with no static value is refused by name, as is a link-time
    /// symbol, which this machine has no link to resolve.
    fn static_place(&mut self, name: &str, span: Span) -> E<Found<Place>> {
        let Some(frame) = self.frames.last() else {
            return Ok(Found::Not);
        };
        let module = self.tc.bodies[frame.body].body.module;
        self.static_place_in(module, name, span)
    }

    /// s213 (wolf-lang#579): the module an unshadowed bare name `m`
    /// binds in the current file (`use m`), if any.
    fn bound_module(&self, base: &'t GreenNode) -> Option<usize> {
        if base.kind != SyntaxKind::PathExpr {
            return None;
        }
        let bname = self.text(base.span);
        if bname.contains('.') || self.lookup(&bname).is_some() {
            return None;
        }
        let cur = &self.tc.bodies[self.frames.last()?.body].body;
        let md = &self.pkg.modules[cur.module];
        md.files
            .iter()
            .position(|&f| f == cur.file)
            .and_then(|slot| md.bindings[slot].iter().find(|b| b.name == bname))
            .and_then(|b| match b.target {
                wolf_sema::BindTarget::PkgModule(m) => Some(m),
                _ => None,
            })
    }

    /// [`Machine::static_place`] for `module`'s state — the frame's own
    /// module, or (s213, wolf-lang#579) the one a qualified `m.K` names.
    fn static_place_in(&mut self, module: usize, name: &str, span: Span) -> E<Found<Place>> {
        let Some(ItemSig::Global(g)) = self.tc.sigs.get(module, name) else {
            return Ok(Found::Not);
        };
        if g.kind == wolf_sema::GlobalKind::Extern {
            return self.refuse("a link-time symbol (`extern \"c\" let`)", span);
        }
        match self.static_slots.get(&(module, name.to_string())) {
            Some(&local) => Ok(Found::At(Place {
                frame: STATIC_FRAME,
                local,
                path: Vec::new(),
            })),
            None => self.refuse(
                "module state whose value is not static data ([mem.static.3])",
                span,
            ),
        }
    }

    /// Read through a place (bounds and generation checks fire here).
    fn read_place(&mut self, place: &Place, span: Span) -> E<Value> {
        if place.frame == STATIC_FRAME {
            self.race_check(tasks::RaceKey::Static(place.local), 0, 1, false, span)?;
            let root = self.statics[place.local].clone();
            return self.walk_read(root, &place.path, span);
        }
        let root = self.frames[place.frame].locals[place.local].clone();
        // A `mut` parameter aliases the caller's place.
        if let Value::Ref(inner) = root {
            let mut chained = inner.clone();
            chained.path.extend(place.path.iter().cloned());
            return self.read_place(&chained, span);
        }
        self.walk_read(root, &place.path, span)
    }

    fn walk_read(&mut self, cur: Value, path: &[PStep], span: Span) -> E<Value> {
        // An empty projection reads a container header, not its elements
        // (count/is_empty and nested header reads, [mem.model.place.elem]).
        if !path.is_empty()
            && let Some(storage) = read_storage(&cur)
            && self.frames.last().is_some_and(|f| {
                f.read_moves.iter().any(|(s, moved)| {
                    *s == storage && moved.iter().zip(path).all(|(a, b)| same_step(a, b))
                })
            })
        {
            return self.trap("use-after-move", "mem.tier0.move.2", span);
        }
        let Some(step) = path.first() else {
            return Ok(cur);
        };
        let rest = &path[1..];
        match (step, cur) {
            (PStep::Field(f), Value::Struct { fields }) => {
                match fields.into_iter().find(|(n, _)| n == f) {
                    Some((_, v)) => self.walk_read(v, rest, span),
                    None => self.refuse("field access outside the modelled surface", span),
                }
            }
            (PStep::Field(f), Value::Shared(cell)) => {
                // Cell auto-deref: the payload's field.
                let v = self.cells[cell].value.clone();
                match v {
                    Value::Struct { fields } => match fields.into_iter().find(|(n, _)| n == f) {
                        Some((_, v)) => self.walk_read(v, rest, span),
                        None => self.refuse("field access outside the modelled surface", span),
                    },
                    _ => self.refuse("field access through this cell shape", span),
                }
            }
            (PStep::Field(f), Value::List(id)) if f == "len" => {
                let n = self.lists[id].len() as i64;
                self.walk_read(Value::Int(n), rest, span)
            }
            // s158 (`[type.range.accessor]`): a range's two endpoints.
            // `end` is exclusive here because it is exclusive
            // everywhere — this machine has normalized `a..=b` at
            // construction since its first range arm, which is the
            // clause's own argument for the rule.
            (PStep::Field(f), Value::Range { start, end, chars }) if f == "start" || f == "end" => {
                let v = if f == "start" { start } else { end };
                let v = match (chars, u32::try_from(v).ok().and_then(char::from_u32)) {
                    (true, Some(c)) => Value::Char(c),
                    _ => Value::Int(v),
                };
                self.walk_read(v, rest, span)
            }
            (PStep::Field(f), Value::Map(id)) if f == "len" => {
                let n = self.maps[id].len() as i64;
                self.walk_read(Value::Int(n), rest, span)
            }
            // A `Map` entry through a place PATH — an interpolation
            // hole reads `{m[k]}` as a place so the map is not moved
            // (`[type.interp.union]` renders the row when the key is
            // absent), and `m[k].field` walks on through the bound
            // value. An absent key at the end of the path is the
            // `none` row VALUE (#122's binding rule: a raw row value
            // reads like the err flow); deeper, nothing can answer.
            (PStep::MapKey { key, .. }, Value::Map(id)) => {
                match self.maps[id].iter().find(|(k, _)| k == key) {
                    Some((_, v)) => {
                        let v = v.clone();
                        self.walk_read(v, rest, span)
                    }
                    None if rest.is_empty() => Ok(Value::ErrTag {
                        tag: "none".to_string(),
                        payload: Vec::new(),
                    }),
                    None => self.refuse("reading through an absent Map entry's field", span),
                }
            }
            // s37: `s.len` through a place — bytes, O(1) (D24/D25).
            (PStep::Field(f), Value::Str(s)) if f == "len" => {
                let n = s.len() as i64;
                self.walk_read(Value::Int(n), rest, span)
            }
            (PStep::ListIdx { index, span: isp }, Value::List(id)) => {
                let list = &self.lists[id];
                if *index < 0 || *index as usize >= list.len() {
                    return self.trap("bounds", "mem.ub.defined", *isp);
                }
                let v = list[*index as usize].clone();
                self.walk_read(v, rest, span)
            }
            (
                PStep::PoolIdx {
                    index,
                    generation,
                    span: isp,
                },
                Value::Pool(id),
            ) => {
                // s226: a pool slot is memory two tasks can both reach.
                self.race_check(tasks::RaceKey::Pool(id, *index), 0, 1, false, *isp)?;
                let pool = &self.pools[id];
                let stale = *index >= pool.len()
                    || pool[*index].generation != *generation
                    || !pool[*index].live;
                if stale {
                    return self.trap("stale-handle", "mem.shared.handle.2", *isp);
                }
                let v = pool[*index].value.clone();
                self.walk_read(v, rest, span)
            }
            (_, Value::Moved) => self.trap("use-after-move", "mem.tier0.move.2", span),
            _ => self.refuse("place projection outside the modelled surface", span),
        }
    }

    /// Write through a place.
    fn write_place(&mut self, place: &Place, v: Value, span: Span) -> E<()> {
        if place.frame == STATIC_FRAME {
            // Module state holds scalars only (`[mem.static.3]`), so a
            // write is the whole slot.
            if !place.path.is_empty() {
                return self.refuse("a write into part of module state", span);
            }
            // s226: module state is one word every task reaches.
            self.race_check(tasks::RaceKey::Static(place.local), 0, 1, true, span)?;
            self.statics[place.local] = v;
            return Ok(());
        }
        let root = self.frames[place.frame].locals[place.local].clone();
        if let Value::Ref(inner) = root {
            let mut chained = inner.clone();
            chained.path.extend(place.path.iter().cloned());
            return self.write_place(&chained, v, span);
        }
        if place.path.is_empty() {
            self.frames[place.frame].locals[place.local] = v;
            return Ok(());
        }
        // In-place update via a take/patch cycle (containers are
        // machine-arena values, so struct paths are frame-local).
        let mut root = std::mem::replace(
            &mut self.frames[place.frame].locals[place.local],
            Value::Moved,
        );
        let r = self.patch(&mut root, &place.path, v, span);
        self.frames[place.frame].locals[place.local] = root;
        r
    }

    fn patch(&mut self, cur: &mut Value, path: &[PStep], v: Value, span: Span) -> E<()> {
        let Some(step) = path.first() else {
            *cur = v;
            return Ok(());
        };
        let rest = &path[1..];
        match (step, &mut *cur) {
            (PStep::Field(f), Value::Struct { fields }) => {
                match fields.iter_mut().find(|(n, _)| n == f) {
                    Some((_, slot)) => self.patch_slot(slot, rest, v, span),
                    None => self.refuse("field write outside the modelled surface", span),
                }
            }
            (PStep::ListIdx { index, span: isp }, Value::List(id)) => {
                let id = *id;
                let (index, isp) = (*index, *isp);
                if index < 0 || index as usize >= self.lists[id].len() {
                    return self.trap("bounds", "mem.ub.defined", isp);
                }
                let mut elem = std::mem::replace(&mut self.lists[id][index as usize], Value::Moved);
                let r = self.patch(&mut elem, rest, v, span);
                self.lists[id][index as usize] = elem;
                r
            }
            // s152 (`[mem.map.absent]`): the whole-entry write inserts
            // or replaces; a deeper path patches a bound entry.
            (PStep::MapKey { key, span: ksp }, Value::Map(id)) => {
                let id = *id;
                let (key, ksp) = (key.clone(), *ksp);
                if rest.is_empty() {
                    return self.map_insert(id, key, v, ksp);
                }
                let Some(pos) = self.maps[id].iter().position(|(k, _)| *k == key) else {
                    return self.refuse("writing through an absent Map entry's field", span);
                };
                let mut elem = std::mem::replace(&mut self.maps[id][pos].1, Value::Moved);
                let r = self.patch(&mut elem, rest, v, span);
                self.maps[id][pos].1 = elem;
                r
            }
            (
                PStep::PoolIdx {
                    index,
                    generation,
                    span: isp,
                },
                Value::Pool(id),
            ) => {
                let id = *id;
                let (index, generation, isp) = (*index, *generation, *isp);
                self.race_check(tasks::RaceKey::Pool(id, index), 0, 1, true, isp)?;
                let stale = index >= self.pools[id].len()
                    || self.pools[id][index].generation != generation
                    || !self.pools[id][index].live;
                if stale {
                    return self.trap("stale-handle", "mem.shared.handle.2", isp);
                }
                let mut elem = std::mem::replace(&mut self.pools[id][index].value, Value::Moved);
                let r = self.patch(&mut elem, rest, v, span);
                self.pools[id][index].value = elem;
                r
            }
            _ => self.refuse("place write outside the modelled surface", span),
        }
    }

    fn patch_slot(&mut self, slot: &mut Value, path: &[PStep], v: Value, span: Span) -> E<()> {
        if path.is_empty() {
            *slot = v;
            return Ok(());
        }
        let mut taken = std::mem::replace(slot, Value::Moved);
        let r = self.patch(&mut taken, path, v, span);
        *slot = taken;
        r
    }

    /// Whether an arena belongs to this activation's read views. Most
    /// hits are at the first List handle; an alias to a nested container
    /// may require walking its ancestors. Iterative and cycle-safe, and
    /// only asked on a partial move, never on ordinary reads or calls.
    fn lent_storage(&self, storage: ReadStorage) -> bool {
        let Some(frame) = self.frames.last() else {
            return false;
        };
        let mut todo: Vec<&Value> = frame.read_roots.iter().collect();
        let mut seen = std::collections::HashSet::new();
        while let Some(v) = todo.pop() {
            if let Some(key) = read_storage(v) {
                if key == storage {
                    return true;
                }
                if !seen.insert(key) {
                    continue;
                }
            }
            match v {
                Value::Struct { fields } => todo.extend(fields.iter().map(|(_, v)| v)),
                Value::Enum { payload, .. } | Value::ErrTag { payload, .. } => todo.extend(payload),
                Value::Dyn { inner, .. } => todo.push(inner),
                Value::List(id) => todo.extend(&self.lists[*id]),
                Value::Map(id) => todo.extend(self.maps[*id].iter().map(|(_, v)| v)),
                Value::Pool(id) => {
                    todo.extend(self.pools[*id].iter().filter(|s| s.live).map(|s| &s.value))
                }
                _ => {}
            }
        }
        false
    }

    /// Canonicalize the last container crossing, so aliases and different
    /// source spans still name one moved place. `read_place` has already
    /// checked every bound and the liveness of this exact path.
    fn lent_move(&self, place: &Place) -> Option<(ReadStorage, Vec<PStep>)> {
        let mut cur = self.frames[place.frame].locals[place.local].clone();
        if matches!(cur, Value::Ref(_)) {
            return None;
        }
        let mut found = None;
        for (i, step) in place.path.iter().enumerate() {
            if let Some(key) = read_storage(&cur) {
                found = Some((key, i));
            }
            cur = match (step, cur) {
                (PStep::Field(f), Value::Struct { fields }) => {
                    fields.into_iter().find(|(n, _)| n == f)?.1
                }
                (PStep::ListIdx { index, .. }, Value::List(id)) => {
                    self.lists[id].get(*index as usize)?.clone()
                }
                (PStep::MapKey { key, .. }, Value::Map(id)) => {
                    self.maps[id].iter().find(|(k, _)| k == key)?.1.clone()
                }
                (PStep::PoolIdx { index, .. }, Value::Pool(id)) => {
                    self.pools[id].get(*index)?.value.clone()
                }
                _ => return None,
            };
        }
        let (storage, start) = found?;
        self.lent_storage(storage)
            .then(|| (storage, place.path[start..].to_vec()))
    }

    /// Use a place in value position: `Copy` copies, everything else
    /// moves out (`[mem.tier0.move.1]`; the static tier already
    /// guaranteed no later use).
    fn take_value(&mut self, place: &Place, span: Span) -> E<Value> {
        let v = self.read_place(place, span)?;
        if place.frame == STATIC_FRAME {
            // Module state is scalar: every read copies.
            return Ok(v);
        }
        if !v.is_copy() && place.path.is_empty() {
            // Whole-local move: mark the slot.
            let root = &mut self.frames[place.frame].locals[place.local];
            if !matches!(root, Value::Ref(_)) {
                *root = Value::Moved;
            }
        } else if !v.is_copy() {
            if let Some(mark) = self.lent_move(place) {
                self.frame().read_moves.push(mark);
            } else {
                // An owned/mut place really is emptied; only read views
                // keep their tombstones off the shared arena.
                self.write_place(place, Value::Moved, span)?;
            }
        }
        Ok(v)
    }
}

// ---------------------------------------------------------- evaluator --

impl<'t> Machine<'t> {
    fn eval_block(&mut self, b: AstBlock<'t>, want_value: bool) -> E<Flow> {
        self.push_scope();
        let last_value = if want_value {
            b.trailing_expr().map(|e| e.span)
        } else {
            None
        };
        let mut out = Value::Unit;
        let stmts: Vec<&'t GreenNode> = b.statements().collect();
        let last = stmts.len().saturating_sub(1);
        for (i, stmt) in stmts.into_iter().enumerate() {
            self.tick(stmt.span)?;
            match stmt.kind {
                SyntaxKind::ExprStmt => {
                    let d = ExprStmt::cast(stmt).expect("kind");
                    if let Some(e) = d.expr() {
                        // s207 (wolf-lang#541): a non-trailing `!T`
                        // statement is W0601's other half — consumed
                        // by no one, so its raw row is discarded and
                        // the block goes on.
                        let discarded =
                            i != last && matches!(self.expr_ty(e.span), Some(TyKind::ErrUnion(..)));
                        match self.eval(e)? {
                            Flow::Val(v) => {
                                if Some(e.span) == last_value {
                                    out = v;
                                } else {
                                    // wolf-lang#1092: nobody owns it now.
                                    self.end_unowned_region(&v);
                                }
                            }
                            Flow::Err(_, false) if discarded => {}
                            other => {
                                self.close_scope(matches!(other, Flow::Err(..)))?;
                                return Ok(other);
                            }
                        }
                    }
                }
                SyntaxKind::LetDecl | SyntaxKind::VarDecl => {
                    // A comma group binds in sequence, left to right
                    // (D63).
                    for b in wolf_ast::binding_binders(stmt) {
                        match self.bind_decl(b.pattern, b.init)? {
                            Flow::Val(_) => {}
                            other => {
                                self.close_scope(matches!(other, Flow::Err(..)))?;
                                return Ok(other);
                            }
                        }
                    }
                }
                SyntaxKind::ConstDecl => {
                    let d = wolf_ast::ConstDecl::cast(stmt).expect("kind");
                    let flow = match d.init() {
                        Some(init) => self.eval(init)?,
                        None => Flow::Val(Value::Uninit),
                    };
                    match flow {
                        Flow::Val(v) => {
                            if let Some(name) = d.name() {
                                let n = self.text(name.span);
                                self.declare(&n, v);
                            }
                        }
                        other => {
                            self.close_scope(matches!(other, Flow::Err(..)))?;
                            return Ok(other);
                        }
                    }
                }
                SyntaxKind::AssignStmt => match self.eval_assign(stmt)? {
                    Flow::Val(_) => {}
                    other => {
                        self.close_scope(matches!(other, Flow::Err(..)))?;
                        return Ok(other);
                    }
                },
                SyntaxKind::DeferStmt => {
                    let d = DeferStmt::cast(stmt).expect("kind");
                    if let Some(e) = d.expr() {
                        let is_err = d.is_errdefer();
                        self.frame()
                            .scopes
                            .last_mut()
                            .expect("scope")
                            .cleanup
                            .push(Cleanup::Defer(e, is_err));
                    }
                }
                SyntaxKind::AssumeStmt => match self.eval_assume(stmt)? {
                    Flow::Val(_) => {}
                    other => {
                        self.close_scope(matches!(other, Flow::Err(..)))?;
                        return Ok(other);
                    }
                },
                // #116b: nested named fns lift on the native tiers;
                // the checked executor still refuses the closure
                // family by name (#12), and a nested fn is a named
                // capture-free closure.
                SyntaxKind::FnDecl => {
                    return self.refuse("a nested fn in checked execution", stmt.span);
                }
                k if k.is_item() => {
                    return self.refuse("nested item declarations", stmt.span);
                }
                _ => {}
            }
        }
        self.close_scope(false)?;
        Ok(Flow::Val(out))
    }

    fn bind_decl(&mut self, pat: Option<&'t GreenNode>, init: Option<&'t GreenNode>) -> E<Flow> {
        // s128 (#173): a tuple pattern over a PLACE moves each bound
        // element out of its own sub-place (partial moves — the static
        // tier's element story, mirrored dynamically); `_` leaves its
        // element untouched, so the source stays element-wise live.
        if let (Some(pat), Some(e)) = (pat, init)
            && pat.kind == SyntaxKind::TuplePat
            && let Some(base) = found!(self.place_of(e))
        {
            self.bind_tuple_from_place(pat, &base)?;
            return Ok(Flow::Val(Value::Unit));
        }
        // s129 (#179): a struct pattern over a PLACE — the tuple
        // discipline over NAMED fields: each named field is taken
        // from `base.name` (copy or partial move); omission and `..`
        // leave the source field-wise live.
        if let (Some(pat), Some(e)) = (pat, init)
            && pat.kind == SyntaxKind::StructPat
            && let Some(base) = found!(self.place_of(e))
        {
            self.bind_struct_from_place(pat, &base)?;
            return Ok(Flow::Val(Value::Unit));
        }
        let v = match init {
            Some(e) => match self.eval(e)? {
                Flow::Val(v) => v,
                // #122: a RAW row value at `let`/`var` BINDS — the
                // spec's reading (D52 declared-row-first; rows are
                // values), which native and lupin already implement.
                // Only a `?`-propagated error keeps unwinding.
                Flow::Err(v, false) => v,
                other => return Ok(other),
            },
            None => Value::Uninit,
        };
        if let Some(pat) = pat {
            if pat.kind == SyntaxKind::WildcardPat {
                // wolf-lang#1092: `_` names no owner.
                self.end_unowned_region(&v);
            }
            self.bind_pattern(pat, v)?;
        }
        Ok(Flow::Val(Value::Unit))
    }

    /// `else |Tag(p)|` (s71, #43): destructure the caught error at
    /// the handler. Sema proved coverage (E0809), so a tag mismatch
    /// here is unreachable for checked programs; it stays a defensive
    /// refusal rather than a silent bind.
    fn bind_handler_path(&mut self, pat: &'t GreenNode, err: Value) -> E<()> {
        let Value::ErrTag { tag, payload } = err else {
            return self.refuse("a payload handler over this error value", pat.span);
        };
        let dotted = pat
            .nodes()
            .find(|n| n.kind == SyntaxKind::Path)
            .map(|p| self.text(p.span))
            .unwrap_or_default();
        let last = dotted.rsplit('.').next().unwrap_or(dotted.as_str());
        if tag != dotted && tag != last {
            return self.refuse("a handler tag the row did not prove", pat.span);
        }
        let subs: Vec<&GreenNode> = pat.nodes().filter(|n| is_pattern_kind(n.kind)).collect();
        for (k, sub) in subs.iter().enumerate() {
            let Some(v) = payload.get(k) else {
                return self.refuse("a payload the tag does not carry", sub.span);
            };
            match sub.kind {
                SyntaxKind::WildcardPat => {}
                SyntaxKind::IdentPat | SyntaxKind::BindingPat => {
                    self.bind_pattern(sub, v.clone())?;
                }
                _ => {
                    return self.refuse(
                        "nested handler payload patterns in checked execution",
                        sub.span,
                    );
                }
            }
        }
        Ok(())
    }

    /// Element-wise destructure of a tuple PLACE (s128, #173): each
    /// bound element is taken from `base.i` — a copy for Copy values,
    /// a partial move otherwise; wildcards touch nothing; nested tuple
    /// patterns recurse into deeper sub-places.
    fn bind_tuple_from_place(&mut self, pat: &'t GreenNode, base: &Place) -> E<()> {
        let subs: Vec<&'t GreenNode> = pat.nodes().filter(|n| is_pattern_kind(n.kind)).collect();
        for (i, sub) in subs.iter().enumerate() {
            if sub.kind == SyntaxKind::WildcardPat {
                continue;
            }
            let mut ep = base.clone();
            ep.path.push(PStep::Field(i.to_string()));
            if sub.kind == SyntaxKind::TuplePat {
                self.bind_tuple_from_place(sub, &ep)?;
                continue;
            }
            if sub.kind == SyntaxKind::StructPat {
                self.bind_struct_from_place(sub, &ep)?;
                continue;
            }
            let v = self.take_value(&ep, sub.span)?;
            self.bind_pattern(sub, v)?;
        }
        Ok(())
    }

    /// Field-wise destructure of a struct PLACE (s129, #179): each
    /// field the pattern names is taken from `base.name` — a copy for
    /// Copy values, a partial move otherwise; omitted fields and `..`
    /// touch nothing; nested tuple/struct patterns recurse.
    fn bind_struct_from_place(&mut self, pat: &'t GreenNode, base: &Place) -> E<()> {
        let Some(d) = wolf_ast::StructPat::cast(pat) else {
            return self.refuse("this pattern shape", pat.span);
        };
        for f in d.fields() {
            let Some(nspan) = f.name_span() else { continue };
            let fname = self.text(nspan);
            let Some(sub) = f.pattern() else { continue };
            if sub.kind == SyntaxKind::WildcardPat {
                continue;
            }
            let mut ep = base.clone();
            ep.path.push(PStep::Field(fname));
            if sub.kind == SyntaxKind::TuplePat {
                self.bind_tuple_from_place(sub, &ep)?;
                continue;
            }
            if sub.kind == SyntaxKind::StructPat {
                self.bind_struct_from_place(sub, &ep)?;
                continue;
            }
            let v = self.take_value(&ep, sub.span)?;
            self.bind_pattern(sub, v)?;
        }
        Ok(())
    }

    fn bind_pattern(&mut self, pat: &'t GreenNode, v: Value) -> E<()> {
        // s128 (#173): tuple patterns bind element-wise — `_`
        // discards, nested tuples recurse. Tuples arrive as the
        // positional Struct value the TupleExpr evaluator builds.
        if pat.kind == SyntaxKind::TuplePat {
            let subs: Vec<&'t GreenNode> =
                pat.nodes().filter(|n| is_pattern_kind(n.kind)).collect();
            let Value::Struct { fields } = v else {
                return self.refuse(
                    "a tuple pattern over a non-tuple value in checked execution",
                    pat.span,
                );
            };
            if fields.len() != subs.len() {
                return self.refuse(
                    "a tuple pattern with a mismatched arity in checked execution",
                    pat.span,
                );
            }
            for (sub, (_, ev)) in subs.iter().zip(fields) {
                self.bind_pattern(sub, ev)?;
            }
            return Ok(());
        }
        // s129 (#179): a struct pattern binds by FIELD NAME over the
        // named Struct value — shorthand and explicit alike; omitted
        // fields and `..` are simply not read.
        if pat.kind == SyntaxKind::StructPat {
            let Some(d) = wolf_ast::StructPat::cast(pat) else {
                return self.refuse("this pattern shape", pat.span);
            };
            let Value::Struct { fields } = v else {
                return self.refuse(
                    "a struct pattern over a non-struct value in checked execution",
                    pat.span,
                );
            };
            for f in d.fields() {
                let Some(nspan) = f.name_span() else { continue };
                let fname = self.text(nspan);
                let Some(sub) = f.pattern() else { continue };
                let Some((_, ev)) = fields.iter().find(|(n, _)| *n == fname) else {
                    // Sema owns the unknown-field report (E0403);
                    // reaching here is a defensive refusal.
                    return self.refuse("a field the struct does not carry", nspan);
                };
                self.bind_pattern(sub, ev.clone())?;
            }
            return Ok(());
        }
        let mut binds = Vec::new();
        collect_binding_spans(pat, &mut binds);
        if binds.is_empty() {
            return Ok(()); // wildcard
        }
        if binds.len() > 1 {
            return self.refuse("destructuring bindings in checked execution", pat.span);
        }
        let name = self.text(binds[0]);
        let idx = self.declare(&name, v);
        // Scope-exit obligations by value shape.
        let cleanup = match &self.frames.last().expect("frame").locals[idx] {
            Value::Shared(_) | Value::Weak(_) => Some(Cleanup::DropLocal(idx)),
            Value::Region(_) => Some(Cleanup::FreeRegionLocal(idx)),
            _ => None,
        };
        if let Some(c) = cleanup {
            self.frame()
                .scopes
                .last_mut()
                .expect("scope")
                .cleanup
                .push(c);
        }
        Ok(())
    }

    fn eval_assign(&mut self, stmt: &'t GreenNode) -> E<Flow> {
        let d = AssignStmt::cast(stmt).expect("kind");
        let Some(place_expr) = d.place() else {
            return Ok(Flow::Val(Value::Unit));
        };
        let compound = d.op().map(|t| t.kind != SyntaxKind::Eq).unwrap_or(false);
        // Raw-pointer element write: the raw tier owns it.
        if place_expr.kind == SyntaxKind::BracketApply
            && let Some(b) = BracketApply::cast(place_expr)
            && let Some(recv) = b.callee()
            && matches!(self.expr_ty(recv.span), Some(TyKind::Ptr(_)))
        {
            // wolf-lang#452 (ruled 2026-09-26, `[mem.model.place.rhs]`):
            // the place's operands — pointer, then index — run before
            // the right-hand side; the byte write lands after it.
            let (p, idx) = self.raw_index_parts(place_expr)?;
            let v = match d.value() {
                Some(e) => val!(self.eval(e)),
                None => Value::Unit,
            };
            let op = d.op().map(|t| t.kind).filter(|_| compound);
            let ty_span = d.value().map(|x| x.span).unwrap_or(place_expr.span);
            // s226: a race on this store is reported at the assignment
            // itself, place through value — the span lupin gives it.
            self.race_span = Some(Span {
                hi: d.value().map_or(stmt.span.hi, |x| x.span.hi),
                ..stmt.span
            });
            let out = self.raw_index_write(place_expr, (p, idx), v, op, ty_span, stmt.span);
            self.race_span = None;
            return out;
        }
        // s213 (wolf-lang#577): `p[i].f = v`, `(*p).f = v` and nested
        // paths — the element's operands (pointer, then index) run
        // before the right-hand side (`[mem.model.place.rhs]`); row L4
        // is asked on the struct's alignment at the element, then the
        // field's bytes are written at its offset.
        if place_expr.kind == SyntaxKind::MemberExpr
            && let Some((elem, path, lay)) = self.raw_field_path(place_expr)
        {
            let base = self.raw_field_elem(elem, &lay)?;
            let v = match d.value() {
                Some(e) => val!(self.eval(e)),
                None => Value::Unit,
            };
            let op = d.op().map(|t| t.kind).filter(|_| compound);
            let ty_span = d.value().map(|x| x.span).unwrap_or(place_expr.span);
            let prim = self.raw_field_prim(elem, &path);
            let (at, size) = self.raw_field_at(base, &lay, &path, prim, true, stmt.span)?;
            let signed = Self::raw_field_signed(prim);
            return self.raw_write_unchecked(at, size, signed, v, op, ty_span, stmt.span);
        }
        // kw06: `*p = v` / `*p op= v` — the raw tier's write at offset
        // zero. The pointer runs before the right-hand side, as the
        // index form's operands do (`[mem.model.place.rhs]`).
        if place_expr.kind == SyntaxKind::PrefixExpr
            && let Some(pre) = PrefixExpr::cast(place_expr)
            && pre.op().is_some_and(|t| t.kind == SyntaxKind::Star)
            && let Some(operand) = pre.operand()
        {
            let p = self.raw_deref_ptr(place_expr)?;
            let v = match d.value() {
                Some(e) => val!(self.eval(e)),
                None => Value::Unit,
            };
            let op = d.op().map(|t| t.kind).filter(|_| compound);
            let ty_span = d.value().map(|x| x.span).unwrap_or(place_expr.span);
            let size = self.raw_ptr_size(operand, place_expr.span);
            let signed = self.raw_ptr_signed(operand);
            return self.raw_write_at(p, size, signed, v, op, ty_span, stmt.span);
        }
        // wolf-lang#438 (`[mem.region.edge.elem]`): a plain `=` through
        // a container index COPIES a place's value in, as a plain
        // `push` does (the static tier treats it as `xs[i] = copy v`);
        // `xs[i] = take v` moves it.
        //
        // wolf-lang#452 (ruled 2026-09-26: index first, then value;
        // `[mem.model.place.rhs]`): the place's OPERANDS — every index
        // and key, outermost first — are evaluated here, before the
        // right-hand side, as native, release and lupin do. A `Place`
        // carries their values, not an address: the element is found
        // by `write_place` at the store, after the right-hand side has
        // run, so a right-hand side that grows or rehashes the
        // container still stores into the container as it is after
        // the call.
        // s255 (`[mem.region.outer-write]`): `m[copy k] = v` into an
        // outer map — the map keeps its key (s227), so the key's copy is
        // charged to the map's own region. The container is read
        // before the key runs; the place itself resolves below as
        // before.
        self.copy_target = None;
        if place_expr.kind == SyntaxKind::BracketApply
            && let Some(b) = BracketApply::cast(place_expr)
            && let Some(recv) = b.callee()
            && let Some(key) = b
                .args()
                .into_iter()
                .flat_map(|l| l.args())
                .find_map(Arg::value)
            && self.is_copy_prefix(key)
            && let Found::At(cplace) = self.place_of(recv)?
            && self.place_is_outer(&cplace)
        {
            let cval = self.read_place(&cplace, recv.span)?;
            self.copy_target = Some(self.outer_region(&cplace, Some(&cval), place_expr.span)?);
        }
        let resolved = self.place_of(place_expr);
        self.copy_target = None;
        let Some(place) = found!(resolved) else {
            return self.refuse("assignment through this place shape", place_expr.span);
        };
        let elem_store = !compound && place_expr.kind == SyntaxKind::BracketApply;
        // s255: `p.f = copy e`, `p = copy e`, `xs[i] = copy e` into an
        // outer value — the copy charges the outer value's region: a
        // container's own when the value replaces or grows one, else
        // the root binding's ambient.
        if let Some(e) = d.value()
            && !compound
            && self.is_copy_prefix(e)
            && self.place_is_outer(&place)
        {
            let container = if elem_store {
                let mut cplace = place.clone();
                cplace.path.pop();
                Some(self.read_place(&cplace, place_expr.span)?)
            } else {
                match self.read_place(&place, place_expr.span) {
                    Ok(v @ (Value::List(_) | Value::Map(_))) => Some(v),
                    _ => None,
                }
            };
            self.copy_target =
                Some(self.outer_region(&place, container.as_ref(), place_expr.span)?);
        }
        let copied = match d.value() {
            Some(e) if elem_store && !d.takes() => self.eval_elem_copy(e)?,
            _ => None,
        };
        let v = match (copied, d.value()) {
            (Some(Flow::Val(v)), _) => v,
            (Some(other), _) => return Ok(other),
            (None, Some(e)) => match self.eval(e)? {
                Flow::Val(v) => v,
                // #122's assignment sibling, measured in the same
                // sweep: a RAW row value assigned to a row-typed
                // place binds exactly as it does at `let` (native
                // does); only a `?`-propagated error unwinds. The
                // compound path below never sees rows (arith owns
                // it).
                Flow::Err(v, false) if !compound => v,
                other => return Ok(other),
            },
            (None, None) => Value::Unit,
        };
        self.copy_target = None;
        if compound {
            let cur = self.read_place(&place, place_expr.span)?;
            let op = d.op().map(|t| t.kind).expect("compound op");
            // The value expression's recorded type carries the
            // checked range (the place itself may not be a recorded
            // expression).
            let ty_span = d.value().map(|x| x.span).unwrap_or(place_expr.span);
            let combined = self.arith_binop(op, cur, v, stmt.span, ty_span)?;
            self.write_place(&place, combined, place_expr.span)?;
        } else {
            self.write_place(&place, v, place_expr.span)?;
        }
        Ok(Flow::Val(Value::Unit))
    }

    /// The copied right-hand side of a plain container-index store
    /// (wolf-lang#438): a PLACE is read — never moved — and deep-copied,
    /// exactly as a plain `push` element is, so the stored element and
    /// the binding it came from are independent; `deep_copy` hands a
    /// scalar, a `str` and every other non-heap value straight back, so
    /// `Copy` elements stay free (`[mem.tier0.move.3]`). `None` is a
    /// temporary — or a bracket read that is not a `List` element (a
    /// `Map` row, a slice), which builds a value of its own — evaluated
    /// by the caller exactly as before: it has no other owner.
    fn eval_elem_copy(&mut self, e: &'t GreenNode) -> E<Option<Flow>> {
        let mut inner = e;
        while inner.kind == SyntaxKind::ParenExpr {
            match ParenExpr::cast(inner).and_then(|p| p.expr()) {
                Some(x) => inner = x,
                None => return Ok(None),
            }
        }
        let list_elem = inner.kind == SyntaxKind::BracketApply
            && BracketApply::cast(inner).is_some_and(|b| {
                b.callee()
                    .is_some_and(|r| matches!(self.expr_ty(r.span), Some(TyKind::List(_))))
                    && !b
                        .args()
                        .into_iter()
                        .flat_map(|l| l.args())
                        .filter_map(Arg::value)
                        .any(|v| v.kind == SyntaxKind::RangeExpr)
            });
        let v = match inner.kind {
            SyntaxKind::PathExpr | SyntaxKind::MemberExpr => match self.place_of(inner)? {
                Found::At(place) => self.read_place(&place, inner.span)?,
                // A module item or a member of a temporary: read by
                // `eval` (neither is move-tracked), then copied.
                Found::Not => match self.eval(inner)? {
                    Flow::Val(v) => v,
                    other => return Ok(Some(other)),
                },
                Found::Flow(f) => return Ok(Some(f)),
            },
            SyntaxKind::BracketApply if list_elem => match self.place_of(inner)? {
                Found::At(place) => self.read_place(&place, inner.span)?,
                Found::Not => return Ok(None),
                // wolf-lang#481: `xs[i] = ys[j()?]` — the operand ran.
                Found::Flow(f) => return Ok(Some(f)),
            },
            _ => return Ok(None),
        };
        Ok(Some(Flow::Val(self.deep_copy(v, inner.span)?)))
    }

    fn eval(&mut self, e: &'t GreenNode) -> E<Flow> {
        #[cfg(feature = "payload-observe")]
        let _payload_window = crate::payload_observer::enter_expression(e.span);
        // s207 (wolf-lang#541, `[type.unit.discard]`): "A `!T` tail in
        // a unit context is a discard, warned (W0601), never a
        // mismatch. The value's row is lost — and, when T is not `()`,
        // the value with it." Sema records each such tail; here its
        // value and its raw row both become `()`. A `?` that fired
        // inside it (`Flow::Err(_, true)`) still leaves: that row was
        // consumed, not discarded. Until s207 this machine handed the
        // row on — a unit fn's raising tail left `main` with
        // `error: bad` where native, release and lupin printed the
        // next line.
        let discarded = self
            .frames
            .last()
            .and_then(|f| self.ctxs[f.body].as_ref())
            .is_some_and(|c| c.unit_discards.contains(&e.span));
        if discarded {
            return match self.eval_expr(e)? {
                Flow::Val(_) | Flow::Err(_, false) => Ok(Flow::Val(Value::Unit)),
                other => Ok(other),
            };
        }
        self.eval_expr(e)
    }

    fn account_owned_value(&self, value: &mut Value, span: Span) -> E<()> {
        fn account(meter: &Meter, value: &mut Value) -> Result<(), shadow_backing::Error> {
            match value {
                Value::Str(text) => text.account(meter)?,
                Value::Struct { fields } => {
                    let names = fields.iter().try_fold(0, |n, (name, _)| {
                        shadow_backing::sum([n, shadow_backing::extent::<u8>(name.capacity())?])
                    })?;
                    fields.account(meter, names)?;
                    for (_, value) in fields {
                        account(meter, value)?;
                    }
                }
                Value::Enum { payload, .. } | Value::ErrTag { payload, .. } => {
                    for value in payload {
                        account(meter, value)?;
                    }
                }
                Value::Dyn { inner, .. } => account(meter, inner)?,
                _ => {}
            }
            Ok(())
        }
        account(&self.owned_backing, value).map_err(|err| Self::shadow_stop(err, span))
    }

    fn eval_expr(&mut self, e: &'t GreenNode) -> E<Flow> {
        self.tick(e.span)?;
        let mut flow = self
            .eval_expr_after_tick(e)
            .map_err(|stop| stop.at(e.span))?;
        if let Flow::Val(v) | Flow::Return(v) | Flow::Err(v, _) = &mut flow {
            self.account_owned_value(v, e.span)?;
        }
        Ok(flow)
    }

    fn eval_expr_after_tick(&mut self, e: &'t GreenNode) -> E<Flow> {
        match e.kind {
            SyntaxKind::LiteralExpr => Ok(Flow::Val(self.literal(e)?)),
            SyntaxKind::StringExpr => self.eval_string(e),
            SyntaxKind::ParenExpr => match ParenExpr::cast(e).and_then(|p| p.expr()) {
                Some(inner) => self.eval(inner),
                None => Ok(Flow::Val(Value::Unit)),
            },
            SyntaxKind::PathExpr | SyntaxKind::MemberExpr => {
                // s226 — `1.s`, `20.ms` (`[conc.select.timeout]`): a
                // duration member on an integer literal scales into
                // nanoseconds, the `int` currency `timeout` takes.
                if let Some(m) = MemberExpr::cast(e)
                    && let (Some(base), Some(member)) = (m.base(), m.member())
                    && base.kind == SyntaxKind::LiteralExpr
                    && base
                        .tokens()
                        .next()
                        .is_some_and(|t| t.kind == SyntaxKind::Int)
                {
                    let scale: Option<i64> = match self.text(member.span).as_str() {
                        "s" => Some(1_000_000_000),
                        "ms" => Some(1_000_000),
                        "us" => Some(1_000),
                        "ns" => Some(1),
                        _ => None,
                    };
                    if let Some(scale) = scale {
                        let Value::Int(n) = self.literal(base)? else {
                            return self.refuse("a duration on a non-integer literal", e.span);
                        };
                        return match n.checked_mul(scale) {
                            Some(ns) => Ok(Flow::Val(Value::Int(ns))),
                            None => self.trap("overflow", "mem.ub.defined", e.span),
                        };
                    }
                }
                if let Some(place) = found!(self.place_of(e)) {
                    let v = self.take_value(&place, e.span)?;
                    return Ok(Flow::Val(v));
                }
                // A raise site (s15/s37): the checker injected a row
                // tag here — the recorded type is the `!T` union and
                // the bare name is one of its declared tags. The
                // declared row wins over the value namespace
                // (wolf-lang#30), so this fires before the module-item
                // fallback.
                if e.kind == SyntaxKind::PathExpr
                    && let Some(tag) = self.raised_tag(e)
                {
                    return Ok(raise(Value::ErrTag {
                        tag,
                        payload: Vec::new(),
                    }));
                }
                // Not a local place: a module item (global const) or
                // an unmodelled member.
                self.item_value(e)
            }
            SyntaxKind::BracketApply => {
                let b = BracketApply::cast(e).expect("kind");
                if let Some(recv) = b.callee()
                    && matches!(self.expr_ty(recv.span), Some(TyKind::Ptr(_)))
                {
                    return self.raw_index_read(e);
                }
                // s152 — `m[k]` reads as `V ! {none}` ([mem.map.absent]):
                // the receiver is read in place (never moved), the key
                // evaluated once, and a miss is the row — not a trap,
                // not `()`.
                if let Some(recv) = b.callee()
                    && matches!(self.expr_ty(recv.span), Some(TyKind::Map(..)))
                {
                    let mv = match found!(self.place_of(recv)) {
                        Some(place) => self.read_place(&place, recv.span)?,
                        None => val!(self.eval(recv)),
                    };
                    let Value::Map(id) = mv else {
                        return self.refuse("Map index on a non-map", e.span);
                    };
                    let Some(kx) = b
                        .args()
                        .into_iter()
                        .flat_map(|l| l.args())
                        .find_map(Arg::value)
                    else {
                        return self.refuse("Map index without a key", e.span);
                    };
                    let kv = val!(self.eval(kx));
                    let Some(key) = MapKey::of(&kv) else {
                        return self.refuse("a Map key outside the four admitted types", kx.span);
                    };
                    return Ok(self.map_lookup(id, &key));
                }
                // s37 — `s[a..b]` byte-offset checked slicing (D25).
                if let Some(recv) = b.callee()
                    && matches!(self.expr_ty(recv.span), Some(TyKind::Prim(Prim::Str)))
                {
                    return self.eval_str_slice(e);
                }
                // s128 (#171) — `cs[a..b]` List slicing, same endpoint
                // surface, fresh-List value.
                if let Some(recv) = b.callee()
                    && matches!(self.expr_ty(recv.span), Some(TyKind::List(_)))
                    && b.args()
                        .into_iter()
                        .flat_map(|l| l.args())
                        .filter_map(Arg::value)
                        .any(|v| v.kind == SyntaxKind::RangeExpr)
                {
                    return self.eval_list_slice(e);
                }
                if let Some(place) = found!(self.place_of(e)) {
                    let v = self.read_place(&place, e.span)?;
                    return Ok(Flow::Val(v));
                }
                // s89 (#85): the receiver is not a place — `s.bytes()[i]`,
                // `mk()[i]`. `place_of` roots an index in a frame local
                // and a temporary has none, but the ELEMENT read never
                // needed one: `walk_read` takes a plain value, so the
                // same `PStep::ListIdx` walk (and the same bounds trap)
                // runs over the evaluated receiver. This is the
                // indexing half of s77's byte view, which the checked
                // tier could not reach before.
                if let Some(recv) = b.callee()
                    && matches!(self.expr_ty(recv.span), Some(TyKind::List(_)))
                {
                    // `s.bytes()[i]` reads the view (#232; s153,
                    // #308): the receiver's octets — uncharged, and
                    // unretained: the byte is read off the `str`'s
                    // own storage and no list is minted.
                    let view = found!(self.eval_bytes_view(recv));
                    let base = match view {
                        Some(_) => None,
                        None => Some(val!(self.eval(recv))),
                    };
                    let Some(ix) = b
                        .args()
                        .into_iter()
                        .flat_map(|l| l.args())
                        .find_map(Arg::value)
                    else {
                        return self.refuse("an index without an operand", e.span);
                    };
                    let isp = ix.span;
                    let Value::Int(i) = val!(self.eval(ix)) else {
                        return self.refuse("indexing a List with a non-int", e.span);
                    };
                    let i = if self.origin_at(e.span) == 1 {
                        self.shift_origin(i, e.span)?
                    } else {
                        i
                    };
                    if let Some(octets) = view {
                        let Some(b) = usize::try_from(i)
                            .ok()
                            .and_then(|i| octets.as_bytes().get(i))
                        else {
                            return self.trap("bounds", "mem.ub.defined", isp);
                        };
                        return Ok(Flow::Val(Value::Byte(*b)));
                    }
                    let step = [PStep::ListIdx {
                        index: i,
                        span: isp,
                    }];
                    let base = base.expect("a non-view receiver was evaluated");
                    let v = self.walk_read(base, &step, e.span)?;
                    return Ok(Flow::Val(v));
                }
                self.refuse("indexing outside the modelled surface", e.span)
            }
            SyntaxKind::Block => {
                let b = AstBlock::cast(e).expect("kind");
                self.eval_block(b, true)
            }
            SyntaxKind::TupleExpr => {
                let mut fields = Vec::new();
                for (i, elem) in TupleExpr::cast(e).expect("kind").elems().enumerate() {
                    let v = val!(self.eval_bound_value(elem));
                    push_payload!(fields, (format!("{i}"), v));
                }
                Ok(Flow::Val(Value::Struct {
                    fields: fields.into(),
                }))
            }
            // `[a, b, c]` (s158, `[type.list.lit.value]`): elements
            // left to right, once each, then a fresh list minted into
            // the ambient region and charged for — the same value
            // `List[T]()` plus a `push` per element produces, and the
            // same accounting.
            SyntaxKind::ListLit => {
                let mut items = Vec::new();
                for item in wolf_ast::ListLit::cast(e).expect("kind").elems() {
                    push_payload!(items, val!(self.eval_bound_value(item)));
                }
                let id = self.mint_list(items, e.span)?;
                Ok(Flow::Val(Value::List(id)))
            }
            SyntaxKind::PrefixExpr => self.eval_prefix(e),
            SyntaxKind::BinExpr => self.eval_bin(e),
            SyntaxKind::CastExpr => self.eval_cast(e),
            SyntaxKind::RangeExpr => self.eval_range(e, true),
            SyntaxKind::TryExpr => {
                let d = wolf_ast::TryExpr::cast(e).expect("kind");
                let inner = match d.expr() {
                    Some(x) => self.eval(x)?,
                    None => Flow::Val(Value::Unit),
                };
                match inner {
                    // `?` is the one PROPAGATING consumer (#122): a
                    // row error reaching it — as a flow or as a bound
                    // row VALUE — unwinds toward the caller (D30),
                    // through any `let` on the way.
                    Flow::Err(err, _) => Ok(Flow::Err(err, true)),
                    Flow::Val(v @ Value::ErrTag { .. }) => Ok(Flow::Err(v, true)),
                    other => Ok(other),
                }
            }
            SyntaxKind::CallExpr => self.eval_call(e),
            SyntaxKind::StructLit => {
                let d = StructLit::cast(e).expect("kind");
                let mut fields = Vec::new();
                for f in d.fields() {
                    if let Some(v) = FieldInit::value(f) {
                        let fv = val!(self.eval_bound_value(v));
                        let name = f
                            .name()
                            .map(|t| self.text(t.span))
                            .unwrap_or_else(|| format!("{}", fields.len()));
                        push_payload!(fields, (name, fv));
                    }
                }
                Ok(Flow::Val(Value::Struct {
                    fields: fields.into(),
                }))
            }
            SyntaxKind::IfExpr => self.eval_if(e),
            SyntaxKind::MatchExpr => self.eval_match(e),
            SyntaxKind::WhileExpr => self.eval_while(e),
            SyntaxKind::ForExpr => self.eval_for(e),
            SyntaxKind::LoopExpr => {
                let d = wolf_ast::LoopExpr::cast(e).expect("kind");
                loop {
                    self.tick(e.span)?;
                    if let Some(b) = d.body() {
                        match self.eval_block(b, false)? {
                            Flow::Break => break,
                            Flow::Continue | Flow::Val(_) => {}
                            other => return Ok(other),
                        }
                    }
                }
                Ok(Flow::Val(Value::Unit))
            }
            SyntaxKind::ElseExpr => self.eval_else(e),
            SyntaxKind::ReturnExpr => {
                let d = ReturnExpr::cast(e).expect("kind");
                let v = match d.value() {
                    Some(x) => match self.eval(x)? {
                        Flow::Val(v) => v,
                        // #139: `return <error row>` (e.g. `return tag`)
                        // — the value expression is itself a raise. It
                        // must UNWIND as a returned error (propagating,
                        // so errdefers run and it crosses the call as the
                        // error flow), NEVER a raw row that a surrounding
                        // `else`/`let` swallows via the #122 raw-row-binds
                        // rule. Without this, a diverging `else` handler's
                        // `return tag` binds the tag to the `let` and
                        // execution falls through past it (the sc20
                        // `reject_tampered_row` finding: the bound row
                        // then fails to iterate at the mem tier).
                        Flow::Err(v, _) => return Ok(Flow::Err(v, true)),
                        other => return Ok(other),
                    },
                    None => Value::Unit,
                };
                // Scopes close (defers run, LIFO) as the flow unwinds
                // through each block; call_body closes the remainder.
                Ok(Flow::Return(v))
            }
            SyntaxKind::BreakExpr => Ok(Flow::Break),
            SyntaxKind::ContinueExpr => Ok(Flow::Continue),
            SyntaxKind::UnsafeBlock => {
                let d = UnsafeBlock::cast(e).expect("kind");
                match d.body() {
                    Some(b) => self.eval_block(b, true),
                    None => Ok(Flow::Val(Value::Unit)),
                }
            }
            SyntaxKind::RegionBlock => self.eval_region_block(e),
            SyntaxKind::RegionValue => {
                // The cap evaluates FIRST ([mem.model.order]; it may
                // itself touch the region table), the id is minted
                // after.
                let cap = match self
                    .eval_region_cap(wolf_ast::RegionValue::cast(e).expect("kind").cap())?
                {
                    Ok(c) => c,
                    Err(flow) => return Ok(flow),
                };
                let rid = self.new_region(e.span, cap)?;
                Ok(Flow::Val(Value::Region(rid)))
            }
            SyntaxKind::InBlock => {
                let d = InBlock::cast(e).expect("kind");
                let rid = match d.region() {
                    Some(r) => match val!(self.eval_region_ref(r)) {
                        Value::Region(rid) => rid,
                        _ => return self.refuse("`in` over a non-region value", e.span),
                    },
                    None => return self.refuse("`in` without a region", e.span),
                };
                self.ambient.push(rid);
                let out = match d.body() {
                    Some(b) => self.eval_block(b, true),
                    None => Ok(Flow::Val(Value::Unit)),
                };
                self.ambient.pop();
                out
            }
            SyntaxKind::FreezeExpr => {
                let d = wolf_ast::FreezeExpr::cast(e).expect("kind");
                let Some(operand) = d.expr() else {
                    return Ok(Flow::Val(Value::Unit));
                };
                // s226 — `freeze region { … }` (`[mem.region.freeze.1]`):
                // the block's region is frozen where the plain block
                // frees it, and the block's value is the `imm` data
                // every task may read (`[conc.mm.hb.freeze]`).
                if operand.kind == SyntaxKind::RegionBlock {
                    return self.eval_region_block_as(operand, true);
                }
                let v = val!(self.eval(operand));
                match v {
                    Value::Region(rid) => {
                        self.freeze_region(rid);
                        Ok(Flow::Val(Value::Region(rid)))
                    }
                    _ => self.refuse("freeze of a non-region value", e.span),
                }
            }
            SyntaxKind::BorrowExpr => self.eval_door(e),
            // s226 (C1): closures, scopes, `select`, `when` and procs
            // run — `tasks.rs`.
            SyntaxKind::ClosureExpr => self.eval_closure(e),
            SyntaxKind::ScopeExpr => self.eval_scope(e),
            SyntaxKind::SelectExpr => self.eval_select(e),
            SyntaxKind::WhenExpr => self.eval_when(e),
            SyntaxKind::SpawnExpr => self.eval_spawn_proc(e),
            SyntaxKind::InlineC | SyntaxKind::AsmExpr => self.refuse("inline C / asm", e.span),
            _ => self.refuse("this expression shape in checked execution", e.span),
        }
    }

    /// A region-denoting expression (`in r { }`'s target): a place
    /// read that does NOT move the affine value (opening is not
    /// consumption).
    fn eval_region_ref(&mut self, e: &'t GreenNode) -> E<Flow> {
        if let Some(place) = found!(self.place_of(e)) {
            let v = self.read_place(&place, e.span)?;
            return Ok(Flow::Val(v));
        }
        self.eval(e)
    }

    fn eval_region_block(&mut self, e: &'t GreenNode) -> E<Flow> {
        self.eval_region_block_as(e, false)
    }

    fn eval_region_block_as(&mut self, e: &'t GreenNode, freeze: bool) -> E<Flow> {
        let d = RegionBlock::cast(e).expect("kind");
        // The cap evaluates at creation, before the region opens
        // (s132, [mem.region.cap.1]).
        let cap = match self.eval_region_cap(d.cap())? {
            Ok(c) => c,
            Err(flow) => return Ok(flow),
        };
        let rid = self.new_region(e.span, cap)?;
        self.ambient.push(rid);
        // The sugar block's name is usable inside it (`in a { }`
        // re-opens); the block itself owns the free, so the binding
        // carries no cleanup.
        self.push_scope();
        if let Some(name) = d.name() {
            let n = self.text(name.span);
            self.declare(&n, Value::Region(rid));
        }
        let out = match d.body() {
            Some(b) => self.eval_block(b, true),
            None => Ok(Flow::Val(Value::Unit)),
        };
        match &out {
            Ok(Flow::Err(..)) => self.close_scope(true)?,
            _ => self.close_scope(false)?,
        }
        self.ambient.pop();
        // The sugar-block exit is the wholesale free
        // ([mem.region.intra.2]) — or, under `freeze`, the freeze: the
        // region lives on, immutable.
        if freeze && matches!(out, Ok(Flow::Val(_))) {
            self.freeze_region(rid);
        } else {
            self.free_region(rid);
        }
        out
    }

    /// `copy region name? { … }` (s216, `[mem.region.copyout]`): the
    /// block runs as `region { … }` does; on the fall-through edge its
    /// value is deep-copied with the ENCLOSING region ambient — every
    /// list and map re-minted there, every `str` charged there — while
    /// the block's region is still live, and only then is the region
    /// freed. Every other edge (`return`, `?`, `break`) frees and
    /// leaves exactly as the plain block does: the static tier already
    /// refused what such an edge could carry out.
    fn eval_copied_block(&mut self, e: &'t GreenNode) -> E<Flow> {
        let d = RegionBlock::cast(e).expect("kind");
        let cap = match self.eval_region_cap(d.cap())? {
            Ok(c) => c,
            Err(flow) => return Ok(flow),
        };
        let rid = self.new_region(e.span, cap)?;
        self.ambient.push(rid);
        self.push_scope();
        if let Some(name) = d.name() {
            let n = self.text(name.span);
            self.declare(&n, Value::Region(rid));
        }
        let out = match d.body() {
            Some(b) => self.eval_block(b, true),
            None => Ok(Flow::Val(Value::Unit)),
        };
        match &out {
            Ok(Flow::Err(..)) => self.close_scope(true)?,
            _ => self.close_scope(false)?,
        }
        self.ambient.pop();
        let out = match out {
            Ok(Flow::Val(v)) => self.copy_out(v, e.span).map(Flow::Val),
            // A raw error binds just like a success. A `?` that has
            // already propagated the error is an exit, not a result.
            Ok(Flow::Err(v, false)) => self.copy_out(v, e.span).map(raise),
            other => other,
        };
        self.free_region(rid);
        out
    }

    /// The copy `copy region { … }` makes (s216): `deep_copy`'s rule,
    /// plus the parts a plain `copy` shares — a `str`'s bytes are
    /// charged to the ambient region as a fresh materialization, and
    /// enum, row and tuple payloads are copied too — so nothing in the
    /// result is the dying region's.
    fn copy_out(&mut self, v: Value, span: Span) -> E<Value> {
        Ok(match v {
            Value::Str(s) => {
                self.charge_str(s.len() as u64, span)?;
                Value::Str(s)
            }
            Value::List(id) => {
                #[cfg(feature = "payload-observe")]
                crate::payload_observer::copying(self.lists[id].len());
                let elems = clone_payload_vec!(self.lists[id]);
                let mut copied = payload_capacity!(elems.len());
                for e in elems {
                    copied.push(self.copy_out(e, span)?);
                }
                Value::List(self.mint_list(copied, span)?)
            }
            Value::Map(id) => {
                #[cfg(feature = "payload-observe")]
                crate::payload_observer::copying(self.maps[id].len());
                let entries = clone_payload_vec!(self.maps[id]);
                let nid = self.mint_map(span)?;
                for (k, v) in entries {
                    let cv = self.copy_out(v, span)?;
                    self.map_insert(nid, k, cv, span)?;
                }
                Value::Map(nid)
            }
            Value::Struct { fields } => {
                #[cfg(feature = "payload-observe")]
                crate::payload_observer::copying(fields.len());
                let mut out = payload_capacity!(fields.len());
                for (n, fv) in fields {
                    out.push((n, self.copy_out(fv, span)?));
                }
                Value::Struct { fields: out.into() }
            }
            Value::Enum { variant, payload } => {
                #[cfg(feature = "payload-observe")]
                crate::payload_observer::copying(payload.len());
                let mut out = payload_capacity!(payload.len());
                for p in payload {
                    out.push(self.copy_out(p, span)?);
                }
                Value::Enum {
                    variant,
                    payload: out,
                }
            }
            Value::ErrTag { tag, payload } => {
                #[cfg(feature = "payload-observe")]
                crate::payload_observer::copying(payload.len());
                let mut out = payload_capacity!(payload.len());
                for p in payload {
                    out.push(self.copy_out(p, span)?);
                }
                Value::ErrTag { tag, payload: out }
            }
            other => self.deep_copy(other, span)?,
        })
    }

    fn eval_if(&mut self, e: &'t GreenNode) -> E<Flow> {
        let d = IfExpr::cast(e).expect("kind");
        let Some(header) = d.header() else {
            return self.eval_if_inner(e);
        };
        self.push_scope();
        let flow = (|| {
            for binding in wolf_ast::binding_binders(header) {
                val!(self.bind_decl(binding.pattern, binding.init));
            }
            self.eval_if_inner(e)
        })()?;
        self.close_scope(matches!(flow, Flow::Err(..)))?;
        Ok(flow)
    }

    fn eval_if_inner(&mut self, e: &'t GreenNode) -> E<Flow> {
        let d = IfExpr::cast(e).expect("kind");
        let cond = match d.condition() {
            Some(c) => val!(self.eval(c)),
            None => Value::Bool(false),
        };
        let Value::Bool(b) = cond else {
            return self.refuse("non-boolean condition", e.span);
        };
        if b {
            match d.then_block() {
                Some(tb) => self.eval_block(tb, true),
                None => Ok(Flow::Val(Value::Unit)),
            }
        } else {
            match d.else_branch() {
                Some(el) if el.kind == SyntaxKind::Block => {
                    self.eval_block(AstBlock::cast(el).expect("kind"), true)
                }
                Some(el) => self.eval(el),
                None => Ok(Flow::Val(Value::Unit)),
            }
        }
    }

    fn eval_match(&mut self, e: &'t GreenNode) -> E<Flow> {
        let d = MatchExpr::cast(e).expect("kind");
        // The #30 rule on the handler side (#48): the scrutinee's
        // row/enum type names the identifiers that are TAG TESTS in
        // arm position — everything else is a binding. Resolved once,
        // statically, from the recorded scrutinee type.
        //
        // `[type.row.match]` (s197, #497, ruling #21): over a fallible
        // scrutinee the two halves are dispatched apart. A raw row
        // (`Flow::Err(_, false)`: the call's own failure) and a bound
        // row value (`Value::ErrTag`, #122's `let`-bound shape) go to
        // the row arms with the row's tags as the test domain; a value
        // goes to the value arms with the ok type's own domain; a
        // propagating row (`Flow::Err(_, true)`, a `?` that fired
        // inside the scrutinee) leaves past the arms exactly as it
        // leaves past an `else` (`[type.row.else]`, #492).
        let fallible = d
            .scrutinee()
            .and_then(|s| self.fallible_match_names(s.span));
        let domain = match &fallible {
            Some(_) => None,
            None => d.scrutinee().and_then(|s| self.match_domain_names(s.span)),
        };
        let flow = match d.scrutinee() {
            // wolf-lang#882: a place scrutinee is READ, not spent. Only
            // assignment, initialization, `take` and `return` move
            // (`[mem.tier0.move.1]`), so after a tag arm that does not
            // match, a `_` arm may read the place again (std.json's
            // `render_pretty` passes it on).
            Some(s) => match found!(self.place_of(s)) {
                Some(place) => Flow::Val(self.read_place(&place, s.span)?),
                None => self.eval(s)?,
            },
            None => Flow::Val(Value::Unit),
        };
        let (scrut, row_half, domain) = match (&fallible, flow) {
            (Some((tags, _)), Flow::Err(err, false)) => (err, true, Some(tags.clone())),
            (Some((tags, _)), Flow::Val(v @ Value::ErrTag { .. })) => (v, true, Some(tags.clone())),
            (Some((_, value_names)), Flow::Val(v)) => (v, false, value_names.clone()),
            (None, Flow::Val(v)) => (v, false, domain),
            (_, other) => return Ok(other),
        };
        for arm in d.arms() {
            let Some(pat) = arm.pattern() else { continue };
            if let Some((tags, _)) = &fallible {
                let half = {
                    let text = |s: Span| self.text(s);
                    let is_tag = |n: &str| tags.iter().any(|t| t == n);
                    wolf_sema::check::fallible_arm_half(pat, &text, &is_tag)
                };
                match half {
                    Ok(h) if h.admits(row_half) => {}
                    Ok(_) => continue,
                    Err(construct) => return self.refuse(construct, pat.span),
                }
            }
            let binds = match self.match_pattern(pat, &scrut, domain.as_deref(), false)? {
                Some(b) => b,
                None => continue,
            };
            self.push_scope();
            for (name, v) in binds {
                self.declare(&name, v);
            }
            if let Some(guard) = arm.guard() {
                // The guard node WRAPS its condition (the s27 lesson,
                // relearned here at s130): evaluate the condition
                // expression, not the wrapper.
                let Some(cond) = guard.nodes().find(|n| wolf_ast::is_expr_kind(n.kind)) else {
                    self.close_scope(false)?;
                    return self.refuse("a guard without a condition", guard.span);
                };
                let g = match self.eval(cond)? {
                    Flow::Val(Value::Bool(g)) => g,
                    Flow::Val(_) => false,
                    other => {
                        self.close_scope(false)?;
                        return Ok(other);
                    }
                };
                if !g {
                    self.close_scope(false)?;
                    continue;
                }
            }
            let out = match arm.body() {
                Some(body) => self.eval(body)?,
                None => Flow::Val(Value::Unit),
            };
            self.close_scope(matches!(out, Flow::Err(..)))?;
            return Ok(out);
        }
        Ok(Flow::Val(Value::Unit))
    }

    /// The scrutinee's tag/variant names, when its recorded type is a
    /// row or an enum — the identifiers a bare arm pattern resolves
    /// against BEFORE it may bind (the #30 rule, handler side). `None`
    /// for scalar scrutinees: every identifier arm binds there.
    fn match_domain_names(&self, span: Span) -> Option<Vec<String>> {
        let ctx = self.ctx();
        let id = *ctx.expr_tys.get(&span)?;
        self.case_names_of(id)
    }

    /// `[type.row.match]` (s197): for a scrutinee recorded as
    /// `T ! {row}`, the row's tag names (the row arms' test domain)
    /// and `T`'s own case names, if it has any (the value arms'
    /// domain). `None` for every other scrutinee.
    #[allow(clippy::type_complexity)]
    fn fallible_match_names(&self, span: Span) -> Option<(Vec<String>, Option<Vec<String>>)> {
        let ctx = self.ctx();
        let mut id = *ctx.expr_tys.get(&span)?;
        for _ in 0..32 {
            match ctx.tb.table.kind(id) {
                TyKind::Distinct(inner) => id = *inner,
                _ => break,
            }
        }
        let TyKind::ErrUnion(ok, row) = ctx.tb.table.kind(id) else {
            return None;
        };
        let tags = match ctx.tb.table.kind(*row) {
            TyKind::Row { tags, .. } => tags.iter().map(|(n, _)| n.clone()).collect(),
            _ => Vec::new(),
        };
        Some((tags, self.case_names_of(*ok)))
    }

    /// The tag/variant names of a type id, through `distinct`
    /// wrappers: a row's tags or a (non-generic) enum's variants.
    fn case_names_of(&self, mut id: TyId) -> Option<Vec<String>> {
        let ctx = self.ctx();
        for _ in 0..32 {
            match ctx.tb.table.kind(id) {
                TyKind::Distinct(inner) => id = *inner,
                _ => break,
            }
        }
        match ctx.tb.table.kind(id) {
            TyKind::Row { tags, .. } => Some(tags.iter().map(|(n, _)| n.clone()).collect()),
            TyKind::Nominal { module, name, .. } => {
                match self.tc.sigs.get(*module as usize, name) {
                    Some(ItemSig::Enum { variants, .. }) => {
                        Some(variants.iter().map(|v| v.name.clone()).collect())
                    }
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// Match a pattern against a value: `None` = no match;
    /// `Some(binds)` = matched, with the (name, value) pairs the arm
    /// binds. The product match domain (s130) executes here — tuple
    /// and struct patterns element-/field-wise over the positional
    /// and named `Value::Struct` shapes, `Tag(products…)` through
    /// enum/row payloads, literals at any product depth, and
    /// `@`-bindings. `domain` carries the scrutinee row/enum's tag
    /// names: a bare identifier naming one is a tag TEST (match iff
    /// the value carries that tag), mirroring native lowering's
    /// `domain_test` — never a catch-all binding. `nested` marks
    /// sub-value positions, where bind-vs-test for a bare name is
    /// answered by sema's OWN record (`tb.locals`): a name the
    /// checker did not bind is a case test on the sub-value.
    #[allow(clippy::type_complexity)]
    fn match_pattern(
        &mut self,
        pat: &'t GreenNode,
        scrut: &Value,
        domain: Option<&[String]>,
        nested: bool,
    ) -> E<Option<Vec<(String, Value)>>> {
        match pat.kind {
            SyntaxKind::WildcardPat => Ok(Some(Vec::new())),
            SyntaxKind::LiteralPat => {
                let text = self.text(pat.span);
                let matched = match scrut {
                    Value::Int(n) => pattern_int_bits(&text) == Some(*n as u64),
                    Value::Bool(b) => text == if *b { "true" } else { "false" },
                    // A char arm (s121): THE shared decoder, so all
                    // lanes agree on every escape spelling.
                    Value::Char(c) => wolf_sema::check::cook_char_literal(&text) == Some(*c),
                    // Cook the pattern exactly as string expressions
                    // cook (escapes, brace doubling, `"""` dedent) so
                    // both lanes compare the same bytes (#54).
                    Value::Str(s) => cooked_str_pattern(&text) == s.as_bytes(),
                    _ => false,
                };
                Ok(if matched { Some(Vec::new()) } else { None })
            }
            // `[gram.pat.range]` (s147, #287): `lo..hi` / `lo..=hi` over
            // an integer or `char` scrutinee — membership by scalar,
            // THE shared char decoder, the exclusive high end excluded.
            // The checker validated the endpoints and refused the
            // empty range (E0815), so a bad end here is a refusal.
            SyntaxKind::RangePat => {
                let d = wolf_ast::RangePat::cast(pat).expect("kind");
                let (Some(lo), Some(hi)) = (d.lo(), d.hi()) else {
                    return self.refuse("a range pattern with a missing end", pat.span);
                };
                // Literal patterns never have a sign. Compare unsigned bits:
                // a negative signed scrutinee is then above every endpoint
                // its signed type admits. This also works inside products,
                // where a field has no scrutinee expression of its own.
                let end = |this: &Self, n: &'t GreenNode| -> Option<u64> {
                    let text = this.text(n.span);
                    if text.starts_with('\'') {
                        wolf_sema::check::cook_char_literal(&text).map(|c| u64::from(u32::from(c)))
                    } else {
                        pattern_int_bits(&text)
                    }
                };
                let (Some(lo_v), Some(hi_v)) = (end(self, lo), end(self, hi)) else {
                    return self.refuse("this range pattern's end", pat.span);
                };
                let v = match scrut {
                    Value::Int(n) => *n as u64,
                    Value::Char(c) => u64::from(u32::from(*c)),
                    _ => return Ok(None),
                };
                let hit = lo_v <= v && if d.inclusive() { v <= hi_v } else { v < hi_v };
                Ok(if hit { Some(Vec::new()) } else { None })
            }
            SyntaxKind::IdentPat => {
                let name = self.text(pat.span);
                let last = name.rsplit('.').next().unwrap_or(name.as_str());
                if let Some(names) = domain
                    && let Some(tag) = names.iter().find(|n| *n == &name || n.as_str() == last)
                {
                    // The value's tag may carry its type qualifier
                    // (`Pairs.Pair` from a qualified ctor) — native
                    // compares tag IDS, so the checked twin compares
                    // spelling-blind by last segment.
                    let hit = match scrut {
                        Value::ErrTag { tag: t, .. } => tag_name_matches(t, tag),
                        Value::Enum { variant, .. } => tag_name_matches(variant, tag),
                        _ => false,
                    };
                    return Ok(if hit { Some(Vec::new()) } else { None });
                }
                if nested {
                    // Inside a product: sema's record is the ruling —
                    // an ident it bound is a binding, one it did not
                    // is a case test on the sub-value (#4's rule,
                    // decided by the checker, replayed here).
                    let tok = pat
                        .tokens()
                        .find(|t| t.kind == SyntaxKind::Ident)
                        .map(|t| t.span)
                        .unwrap_or(pat.span);
                    let bound = self.ctx().tb.locals.iter().any(|(_, s, _)| *s == tok);
                    if !bound {
                        let hit = match scrut {
                            Value::Enum { variant, .. } => tag_name_matches(variant, last),
                            Value::ErrTag { tag, .. } => tag_name_matches(tag, last),
                            _ => {
                                return self
                                    .refuse("a bare name the checker did not bind", pat.span);
                            }
                        };
                        return Ok(if hit { Some(Vec::new()) } else { None });
                    }
                }
                Ok(Some(vec![(name, scrut.clone())]))
            }
            SyntaxKind::BindingPat => {
                // `name @ pat`: the whole value binds under the name
                // AND the sub-pattern must match it.
                let Some(tok) = pat.tokens().find(|t| t.kind == SyntaxKind::Ident) else {
                    return self.refuse("an `@`-binding without a name", pat.span);
                };
                let mut binds = vec![(self.text(tok.span), scrut.clone())];
                if let Some(inner) = pat.nodes().find(|n| is_pattern_kind(n.kind)) {
                    match self.match_pattern(inner, scrut, domain, nested)? {
                        Some(bs) => binds.extend(bs),
                        None => return Ok(None),
                    }
                }
                Ok(Some(binds))
            }
            SyntaxKind::OrPat => {
                // First matching alternative wins; or-alternatives
                // never carry bindings (native lowering's rule).
                for alt in pat.nodes().filter(|n| is_pattern_kind(n.kind)) {
                    if let Some(bs) = self.match_pattern(alt, scrut, domain, nested)? {
                        if !bs.is_empty() {
                            return self.refuse(
                                "or-patterns with bindings in checked execution",
                                alt.span,
                            );
                        }
                        return Ok(Some(Vec::new()));
                    }
                }
                Ok(None)
            }
            // s130: tuple patterns in arm position — element-wise over
            // the positional Struct value the TupleExpr evaluator
            // builds, refutable sub-patterns and all.
            SyntaxKind::TuplePat => {
                let subs: Vec<&'t GreenNode> =
                    pat.nodes().filter(|n| is_pattern_kind(n.kind)).collect();
                let Value::Struct { fields } = scrut else {
                    return self.refuse(
                        "a tuple pattern over a non-tuple value in checked execution",
                        pat.span,
                    );
                };
                if fields.len() != subs.len() {
                    return self.refuse(
                        "a tuple pattern with a mismatched arity in checked execution",
                        pat.span,
                    );
                }
                let mut binds = Vec::new();
                for (sub, (_, ev)) in subs.iter().zip(fields) {
                    match self.match_pattern(sub, ev, None, true)? {
                        Some(bs) => binds.extend(bs),
                        None => return Ok(None),
                    }
                }
                Ok(Some(binds))
            }
            // s130: struct patterns in arm position — by FIELD NAME
            // over the named Struct value; omitted fields and `..`
            // are simply not read.
            SyntaxKind::StructPat => {
                let Some(d) = wolf_ast::StructPat::cast(pat) else {
                    return self.refuse("this pattern shape", pat.span);
                };
                let Value::Struct { fields } = scrut else {
                    return self.refuse(
                        "a struct pattern over a non-struct value in checked execution",
                        pat.span,
                    );
                };
                let mut binds = Vec::new();
                for f in d.fields() {
                    let Some(nspan) = f.name_span() else { continue };
                    let fname = self.text(nspan);
                    let Some(sub) = f.pattern() else { continue };
                    let Some((_, ev)) = fields.iter().find(|(n, _)| *n == fname) else {
                        // Sema owns the unknown-field report (E0403);
                        // reaching here is a defensive refusal.
                        return self.refuse("a field the struct does not carry", nspan);
                    };
                    match self.match_pattern(sub, &ev.clone(), None, true)? {
                        Some(bs) => binds.extend(bs),
                        None => return Ok(None),
                    }
                }
                Ok(Some(binds))
            }
            // s130: `Tag(sub…)` — the tag test plus payload
            // sub-patterns, the nesting the c06 family held out
            // (products, literals and `@`-bindings in payload slots).
            SyntaxKind::PathPat => {
                let end = pat
                    .nodes()
                    .find(|n| is_pattern_kind(n.kind))
                    .map(|n| n.span.lo)
                    .unwrap_or(pat.span.hi);
                let ctx = self.ctx();
                let src = &self.pkg.files[ctx.src_file].raw.src;
                let raw =
                    String::from_utf8_lossy(&src[pat.span.lo as usize..end as usize]).into_owned();
                let name: String = raw.trim_end().trim_end_matches('(').trim_end().to_string();
                let last = name.rsplit('.').next().unwrap_or(name.as_str()).to_string();
                let subs: Vec<&'t GreenNode> =
                    pat.nodes().filter(|n| is_pattern_kind(n.kind)).collect();
                let (tag, payload) = match scrut {
                    Value::Enum { variant, payload } => (variant, payload),
                    Value::ErrTag { tag, payload } => (tag, payload),
                    _ => {
                        return self.refuse(
                            "a tag pattern over this value in checked execution",
                            pat.span,
                        );
                    }
                };
                if !tag_name_matches(tag, &last) {
                    return Ok(None);
                }
                if subs.len() != payload.len() {
                    return self.refuse("payload arity in a pattern (checker contract)", pat.span);
                }
                let payload = payload.clone();
                let mut binds = Vec::new();
                for (sub, ev) in subs.iter().zip(&payload) {
                    match self.match_pattern(sub, ev, None, true)? {
                        Some(bs) => binds.extend(bs),
                        None => return Ok(None),
                    }
                }
                Ok(Some(binds))
            }
            _ => self.refuse("this pattern shape in checked execution", pat.span),
        }
    }

    fn eval_while(&mut self, e: &'t GreenNode) -> E<Flow> {
        let d = WhileExpr::cast(e).expect("kind");
        let Some(header) = d.header() else {
            return self.eval_while_plain(e);
        };
        loop {
            self.tick(e.span)?;
            self.push_scope();
            let flow = (|| {
                for binding in wolf_ast::binding_binders(header) {
                    val!(self.bind_decl(binding.pattern, binding.init));
                }
                let cond = match d.condition() {
                    Some(c) => val!(self.eval(c)),
                    None => Value::Bool(false),
                };
                let Value::Bool(b) = cond else {
                    return self.refuse("non-boolean condition", e.span);
                };
                if !b {
                    return Ok(Flow::Break);
                }
                match d.body() {
                    Some(body) => self.eval_block(body, false),
                    None => Ok(Flow::Val(Value::Unit)),
                }
            })()?;
            self.close_scope(matches!(flow, Flow::Err(..)))?;
            match flow {
                Flow::Break => break,
                Flow::Continue | Flow::Val(_) => {}
                other => return Ok(other),
            }
        }
        Ok(Flow::Val(Value::Unit))
    }

    fn eval_while_plain(&mut self, e: &'t GreenNode) -> E<Flow> {
        let d = WhileExpr::cast(e).expect("kind");
        loop {
            self.tick(e.span)?;
            let cond = match d.condition() {
                Some(c) => val!(self.eval(c)),
                None => Value::Bool(false),
            };
            let Value::Bool(b) = cond else {
                return self.refuse("non-boolean condition", e.span);
            };
            if !b {
                break;
            }
            if let Some(body) = d.body() {
                match self.eval_block(body, false)? {
                    Flow::Break => break,
                    Flow::Continue | Flow::Val(_) => {}
                    other => return Ok(other),
                }
            }
        }
        Ok(Flow::Val(Value::Unit))
    }

    /// Build a range from its expression. `normalize` is the VALUE
    /// form (`[type.range.accessor]`): `a..=b` becomes the exclusive
    /// `b + 1` under checked arithmetic, and `0..=int.MAX` traps where
    /// it is built. A `for` HEADER passes `false` (#381): the header
    /// never materializes a range (`[type.range.value]`), so its
    /// inclusive end rides back un-normalized and the loop walks
    /// `a..=b` itself, the native rung's do-while over the inclusive
    /// bound.
    fn eval_range(&mut self, e: &'t GreenNode, normalize: bool) -> E<Flow> {
        let d = RangeExpr::cast(e).expect("kind");
        let mut ends = d.endpoints();
        let start = match ends.next() {
            Some(x) => val!(self.eval(x)),
            None => Value::Int(0),
        };
        let end = match ends.next() {
            Some(x) => val!(self.eval(x)),
            None => Value::Int(0),
        };
        // s158 (`[type.range.name]`): the closed family is
        // `int` and `char`. A char range carries its endpoints
        // as scalar values and remembers to read them back as
        // chars.
        let (s, mut en, chars) = match (start, end) {
            (Value::Int(a), Value::Int(b)) => (a, b, false),
            (Value::Char(a), Value::Char(b)) => (a as i64, b as i64, true),
            _ => return self.refuse("non-integer ranges", e.span),
        };
        if normalize && d.is_inclusive() {
            // `a..=b` normalizes to the exclusive `b + 1` HERE,
            // where the range is built (`[type.range.accessor]`,
            // s158) — under the checked arithmetic
            // `[mem.iter.range]` already rules, so `0..=int.MAX`
            // traps `overflow` at its construction. It was a
            // Rust `+= 1` until s158 made the value reachable
            // without a `for` header to defend it.
            match en.checked_add(1) {
                Some(v) => en = v,
                None => return self.trap("overflow", "mem.iter.range", e.span),
            }
        }
        Ok(Flow::Val(Value::Range {
            start: s,
            end: en,
            chars,
        }))
    }

    fn eval_for(&mut self, e: &'t GreenNode) -> E<Flow> {
        let d = ForExpr::cast(e).expect("kind");
        let mut view_items: Option<Vec<Value>> = None;
        let mut byte_view = None;
        // A `for` over a range header (#381): endpoints evaluated once,
        // left to right, and never normalized — `a..=b` is walked as
        // itself, so `0..=int.MAX` in a header does not trap.
        let mut header_inclusive = false;
        let iter = match d.iterable() {
            Some(it) if it.kind == SyntaxKind::RangeExpr => {
                header_inclusive = RangeExpr::cast(it).expect("kind").is_inclusive();
                val!(self.eval_range(it, false))
            }
            // s72, D40 ([mem.iter.excl]): iterating a place is a
            // READ, never a move — the container stays live behind
            // the walk and after it, exactly as the static tier now
            // guarantees. The machine keeps its loop-entry snapshot
            // (the items clone below); the dynamic claim-and-trap
            // mirror is the v0.1.8 interpreter's scope, and the
            // static E1013 rejects the mutating shapes before this
            // lane ever runs them.
            // `for b in s.bytes()` is the canonical consumed position
            // (#232): the view, uncharged — and since s153 (#308)
            // unretained: the octets ARE the loop's items, and no
            // list is minted for them.
            Some(it) => match found!(self.eval_bytes_view(it)) {
                Some(octets) => {
                    byte_view = Some(octets);
                    Value::Unit
                }
                // s273 (wolf-lang#972): `for pat in m.pairs()` whose
                // body never names `m` walks the map's entries — the
                // loop's items, minted into no list and charged nothing
                // (`wolf_mem::pairswalk`, the predicate native and
                // release lower by).
                None => match found!(self.eval_pairs_walk(d)) {
                    Some(items) => {
                        view_items = Some(items);
                        Value::Unit
                    }
                    None => match found!(self.place_of(it)) {
                        Some(place) => self.read_place(&place, it.span)?,
                        None => val!(self.eval(it)),
                    },
                },
            },
            None => Value::Unit,
        };
        // A range is walked, never collected (#381): the items come
        // off the endpoints one step at a time, so a range as wide as
        // the integer line costs one `Value` at a time, and a loop
        // that does not leave early runs into the step budget
        // (`[exec.checked.budget]`) — `unsupported`, never a host
        // allocation the byte ledger did not charge.
        let scalar = move |chars: bool, v: i64| match (
            chars,
            u32::try_from(v).ok().and_then(char::from_u32),
        ) {
            (true, Some(c)) => Value::Char(c),
            _ => Value::Int(v),
        };
        // `for v in ch` (#342, `[conc.chan.close]`): one receive per
        // step, ending at drained-close.
        let mut chan: Option<usize> = None;
        let mut items: Box<dyn Iterator<Item = Value>> = match (byte_view, view_items, iter) {
            (Some(text), _, _) => {
                let len = text.len();
                Box::new((0..len).map(move |i| Value::Byte(text.as_bytes()[i])))
            }
            (_, Some(items), _) => Box::new(items.into_iter()),
            (_, None, Value::Chan(id)) => {
                chan = Some(id);
                Box::new(std::iter::empty())
            }
            (_, None, Value::Range { start, end, chars }) if header_inclusive => {
                Box::new((start..=end).map(move |v| scalar(chars, v)))
            }
            (_, None, Value::Range { start, end, chars }) => {
                Box::new((start..end).map(move |v| scalar(chars, v)))
            }
            (_, None, Value::List(id)) => Box::new(clone_payload_vec!(self.lists[id]).into_iter()),
            (_, None, Value::Map(_)) => {
                return self.refuse("iterating a `Map` directly (walk `m.pairs()`)", e.span);
            }
            _ => return self.refuse("iteration outside ranges and List", e.span),
        };
        // wolf-lang#1169 (`[gram.pat.let]`, `[mem.iter.for]`): the
        // binding holds its own value. A body that provably only reads it
        // ([`crate::forcopy`], the predicate `wolf_wir` lowers by too)
        // binds the item itself; any other body binds a deep copy of each
        // item, so no store, lend, move or escape through the binding
        // reaches the list. A channel's items are the loop's own already.
        // A copy the body only writes and lets nothing keep is made in a
        // region of the iteration's own, freed when the iteration ends.
        let own = if chan.is_none() && d.pattern().is_some() {
            let src = &self.pkg.files[self.ctx().src_file].raw.src;
            // The element's type, from the iterable's: a List's element, or
            // (no List type recorded) the answer that keeps the copy.
            let ctx = self.ctx();
            let holds_str = match d
                .iterable()
                .and_then(|it| ctx.expr_tys.get(&it.span))
                .map(|&id| ctx.tb.table.kind(id))
            {
                Some(TyKind::List(el)) => {
                    crate::forcopy::reaches_str(&self.tc.sigs, &ctx.tb.table, *el, 0)
                }
                _ => true,
            };
            crate::forcopy::own_copy(
                d,
                src,
                &|sp| self.expr_ty(sp).cloned(),
                &|sp| {
                    self.ctx()
                        .calls
                        .get(&sp)
                        .is_some_and(|c| crate::forcopy::declared_call(c))
                },
                holds_str,
            )
        } else {
            crate::forcopy::OwnCopy::Element
        };
        loop {
            let item = match chan {
                Some(id) => match self.chan_recv(id, e.span)? {
                    Flow::Val(v) => v,
                    // s226: cancellation at the loop's blocking point
                    // leaves by ordinary return (`[conc.cancel.defer]`);
                    // drained-close ends the loop.
                    Flow::Err(Value::ErrTag { tag, payload }, _) if tag == "cancelled" => {
                        return Ok(Flow::Err(Value::ErrTag { tag, payload }, true));
                    }
                    _ => break,
                },
                None => match items.next() {
                    Some(v) => v,
                    None => break,
                },
            };
            self.tick(e.span)?;
            let mut local = None;
            let item = match own {
                crate::forcopy::OwnCopy::Element => item,
                crate::forcopy::OwnCopy::Kept => self.deep_copy(item, e.span)?,
                crate::forcopy::OwnCopy::Local => {
                    // The iteration's region is ambient for the copy alone:
                    // the body allocates where it did before.
                    let rid = self.new_region(e.span, None)?;
                    local = Some(rid);
                    self.ambient.push(rid);
                    let c = self.deep_copy(item, e.span);
                    self.ambient.pop();
                    c?
                }
            };
            self.push_scope();
            if let Some(pat) = d.pattern() {
                self.bind_pattern(pat, item)?;
            }
            let flow = match d.body() {
                Some(body) => self.eval_block(body, false)?,
                None => Flow::Val(Value::Unit),
            };
            // Every exit of the iteration closes its scope (its defers
            // run), then frees the iteration's copy region.
            let leave = match flow {
                Flow::Break => Some(Flow::Val(Value::Unit)),
                Flow::Continue | Flow::Val(_) => None,
                other => Some(other),
            };
            self.close_scope(matches!(leave, Some(Flow::Err(..))))?;
            if let Some(rid) = local {
                self.free_region(rid);
            }
            if let Some(out) = leave {
                return Ok(out);
            }
        }
        Ok(Flow::Val(Value::Unit))
    }

    fn eval_else(&mut self, e: &'t GreenNode) -> E<Flow> {
        let d = ElseExpr::cast(e).expect("kind");
        let scrut = match d.scrutinized() {
            Some(s) => self.eval(s)?,
            None => Flow::Val(Value::Unit),
        };
        // A bound row VALUE scrutinizes exactly like the err flow
        // (#122: `let`-bound rows reach their handlers).
        let scrut = match scrut {
            Flow::Val(v @ Value::ErrTag { .. }) => raise(v),
            other => other,
        };
        match scrut {
            // `[type.row.else]` (#492, ruling #18): the handler runs for
            // the scrutinee's OWN row only — a raw row (a fallible
            // call's failure, an absent key, a block whose value is a
            // row). A `?` that fired inside the scrutinee, or a row
            // `return`ed from inside it, is already propagating
            // (`Flow::Err(_, true)`) and leaves past the `else`, as on
            // native, release and lupin; it falls to `other` below.
            Flow::Err(err, false) => {
                self.push_scope();
                if let Some(pat) = d.handler_pattern() {
                    if pat.kind == SyntaxKind::PathPat {
                        // `else |Tag(p)|` (s71, #43): sema proved the
                        // pattern covers the row, so the tag test
                        // cannot miss; the sub-patterns bind the
                        // payload slots, exactly as a match arm's
                        // would.
                        self.bind_handler_path(pat, err)?;
                    } else {
                        self.bind_pattern(pat, err)?;
                    }
                }
                let out = match d.fallback() {
                    Some(fb) => self.eval(fb)?,
                    None => Flow::Val(Value::Unit),
                };
                self.close_scope(matches!(out, Flow::Err(..)))?;
                Ok(out)
            }
            other => Ok(other),
        }
    }

    fn eval_prefix(&mut self, e: &'t GreenNode) -> E<Flow> {
        let d = PrefixExpr::cast(e).expect("kind");
        let Some(operand) = d.operand() else {
            return Ok(Flow::Val(Value::Unit));
        };
        match d.op().map(|t| t.kind) {
            // kw06: `*p` reads through a raw pointer.
            Some(SyntaxKind::Star) => self.raw_deref_read(e),
            // s216 (`[mem.region.copyout]`, wolf-lang#612): `copy
            // region { … }` — the value is copied into the enclosing
            // region before the block's region is freed.
            Some(SyntaxKind::CopyKw) if operand.kind == SyntaxKind::RegionBlock => {
                self.eval_copied_block(operand)
            }
            Some(SyntaxKind::CopyKw) => {
                // s255 (`[mem.region.outer-write]`): aimed by the store
                // this copy is the right-hand side of — a write into an
                // outer value — the copy is `copy_out`'s materializing
                // one, charged to the outer value's region. Taken before
                // the operand runs, so a `copy` nested in it is today's.
                let aimed = self.copy_target.take();
                // `copy x`: an independent deep duplicate.
                let v = if let Some(place) = found!(self.place_of(operand)) {
                    self.read_place(&place, operand.span)?
                } else {
                    val!(self.eval(operand))
                };
                if let Some(target) = aimed {
                    self.ambient.push(target);
                    let copied = self.copy_out(v, operand.span);
                    self.ambient.pop();
                    return Ok(Flow::Val(copied?));
                }
                let copied = self.deep_copy(v, operand.span)?;
                Ok(Flow::Val(copied))
            }
            Some(SyntaxKind::MoveKw) => {
                if let Some(place) = found!(self.place_of(operand)) {
                    let v = self.take_value(&place, operand.span)?;
                    Ok(Flow::Val(v))
                } else {
                    self.eval(operand)
                }
            }
            Some(SyntaxKind::SharedKw) => {
                #[cfg(feature = "payload-observe")]
                crate::payload_observer::enter_execution("shared-cell", false);
                let v = val!(self.eval(operand));
                let cell = self.cells.len();
                self.cells.push(RcCell {
                    strong: 1,
                    weak: 0,
                    value: v,
                });
                Ok(Flow::Val(Value::Shared(cell)))
            }
            Some(SyntaxKind::Minus) => {
                // s155 (`[type.trait.op]`): `-x` on a user type or a
                // type parameter runs `Neg.neg`.
                if let Some(Dispatch::Trait {
                    module,
                    name,
                    method,
                    ..
                }) = self.ctx().dispatch.get(&e.span).cloned()
                {
                    let v = val!(self.eval_arg(operand, None));
                    return self.op_dispatch_call(
                        operand,
                        v,
                        Vec::new(),
                        *module,
                        name,
                        method,
                        e.span,
                    );
                }
                // The direct `-<int literal>` spelling decodes as the
                // NEGATED value in one step (#151, mirroring WIR
                // lowering's rule): `i64::MIN` has no positive half,
                // so evaluating the literal first could only refuse.
                if operand.kind == SyntaxKind::LiteralExpr
                    && !matches!(
                        self.expr_ty(operand.span),
                        Some(TyKind::Prim(Prim::F64 | Prim::F32))
                    )
                    && self.wrapping_width(operand.span).is_none()
                {
                    let text = self.text(operand.span);
                    let plain = !text.starts_with('\'') && text != "true" && text != "false";
                    if plain && let Some(bits) = parse_uint_literal(&text) {
                        let neg = -i128::from(bits);
                        return match i64::try_from(neg) {
                            Ok(m) => Ok(Flow::Val(Value::Int(m))),
                            // Below i64::MIN: sema's E0415 owns this; a
                            // stray arrival refuses, never aborts.
                            Err(_) => {
                                self.refuse("this literal shape in checked execution", e.span)
                            }
                        };
                    }
                }
                let v = val!(self.eval(operand));
                // s220: `-x` at a wrapping type wraps at its width, and at
                // a plain unsigned type is `0 - x` there (any `x` but 0
                // traps `overflow`) — lupin's answers; both were the
                // signed negation before (`-(5 as u8)` was -5).
                if let Value::Int(n) = v {
                    if let Some((mask, bits, unsigned)) = self.wrapping_width(e.span) {
                        return Ok(Flow::Val(Value::Int(wrap_held(
                            n.wrapping_neg(),
                            mask,
                            bits,
                            unsigned,
                        ))));
                    }
                    if self.unsigned_at(e.span) {
                        if n != 0 {
                            return self.trap("overflow", "mem.ub.defined", e.span);
                        }
                        return Ok(Flow::Val(Value::Int(0)));
                    }
                }
                match v {
                    Value::Int(n) => match n.checked_neg() {
                        Some(m) => Ok(Flow::Val(Value::Int(m))),
                        None => self.trap("overflow", "mem.ub.defined", e.span),
                    },
                    // `-b` widens first (D72): int's negation of the octet.
                    Value::Byte(b) => Ok(Flow::Val(Value::Int(-i64::from(b)))),
                    // IEEE negation flips the sign bit; `-0.0` exists.
                    Value::F64(x) => Ok(Flow::Val(Value::F64(-x))),
                    _ => self.refuse("negation outside integers", e.span),
                }
            }
            Some(SyntaxKind::Not) => {
                let v = val!(self.eval(operand));
                match v {
                    Value::Bool(b) => Ok(Flow::Val(Value::Bool(!b))),
                    // s213 (wolf-lang#575, `[type.int.not]`): a byte
                    // widens to `int` first (`[type.byte.op]`).
                    Value::Byte(b) => Ok(Flow::Val(Value::Int(!i64::from(b)))),
                    Value::Int(n) => self.int_complement(n, operand.span),
                    _ => self.refuse("`!` outside booleans and integers", e.span),
                }
            }
            _ => self.eval(operand),
        }
    }

    /// wolf-lang#1184 (`[mem.list.pop]`, `[mem.model.value]`): what a hit of
    /// `get`, `first` or `last` answers, a value of its own. The element is
    /// copied out whole, as native's `deep_copy_in` copies it, so no write
    /// through the answer reaches the list and no later write to the list
    /// reaches the answer; `deep_copy` hands back a scalar or a `str` as it
    /// is. The three reads answer through here and nowhere else.
    fn list_read_answer(&mut self, v: Value, span: Span) -> E<Flow> {
        Ok(Flow::Val(self.deep_copy(v, span)?))
    }

    fn deep_copy(&mut self, v: Value, span: Span) -> E<Value> {
        Ok(match v {
            Value::List(id) => {
                #[cfg(feature = "payload-observe")]
                crate::payload_observer::copying(self.lists[id].len());
                let elems = clone_payload_vec!(self.lists[id]);
                let mut copied = payload_capacity!(elems.len());
                for e in elems {
                    copied.push(self.deep_copy(e, span)?);
                }
                let nid = self.mint_list(copied, span)?;
                Value::List(nid)
            }
            Value::Pool(id) => {
                #[cfg(feature = "payload-observe")]
                crate::payload_observer::copying(0);
                let slots = clone_payload_vec!(self.pools[id]);
                let nid = self.pools.len();
                self.pools.push(slots);
                Value::Pool(nid)
            }
            Value::Map(id) => {
                #[cfg(feature = "payload-observe")]
                crate::payload_observer::copying(self.maps[id].len());
                let entries = clone_payload_vec!(self.maps[id]);
                let nid = self.mint_map(span)?;
                for (k, v) in entries {
                    let cv = self.deep_copy(v, span)?;
                    self.map_insert(nid, k, cv, span)?;
                }
                Value::Map(nid)
            }
            Value::Struct { fields } => {
                #[cfg(feature = "payload-observe")]
                crate::payload_observer::copying(fields.len());
                let mut out = payload_capacity!(fields.len());
                for (n, fv) in fields {
                    out.push((n, self.deep_copy(fv, span)?));
                }
                Value::Struct { fields: out.into() }
            }
            // An enum's payload is the value's own, as a struct's fields
            // are: native's `deep_copy_in` rebuilds it (`enum_copy_call`),
            // and so does this copy.
            Value::Enum { variant, payload } => {
                #[cfg(feature = "payload-observe")]
                crate::payload_observer::copying(payload.len());
                let mut out = payload_capacity!(payload.len());
                for p in payload {
                    out.push(self.deep_copy(p, span)?);
                }
                Value::Enum {
                    variant,
                    payload: out,
                }
            }
            Value::Shared(c) => {
                self.cells[c].strong += 1;
                Value::Shared(c)
            }
            other => other,
        })
    }

    fn eval_bin(&mut self, e: &'t GreenNode) -> E<Flow> {
        self.eval_bin_capture(e, None)
    }

    fn eval_bin_capture(
        &mut self,
        e: &'t GreenNode,
        compared: Option<&mut Option<AssertionOperands>>,
    ) -> E<Flow> {
        let d = wolf_ast::BinExpr::cast(e).expect("kind");
        let op = d.op().map(|t| t.kind);
        // Short-circuit forms first.
        if matches!(op, Some(SyntaxKind::AmpAmp | SyntaxKind::PipePipe)) {
            let l = match d.lhs() {
                Some(l) => val!(self.eval(l)),
                None => Value::Bool(false),
            };
            let Value::Bool(lb) = l else {
                return self.refuse("non-boolean logic operand", e.span);
            };
            let and = op == Some(SyntaxKind::AmpAmp);
            if (and && !lb) || (!and && lb) {
                return Ok(Flow::Val(Value::Bool(lb)));
            }
            let r = match d.rhs() {
                Some(r) => val!(self.eval(r)),
                None => Value::Bool(false),
            };
            return Ok(Flow::Val(r));
        }
        // s155 (`[type.trait.op]`): an operator carrying a dispatch
        // record runs the impl — the operands are its `read`
        // arguments, the answer is read back the way the operator
        // means it.
        if let Some(Dispatch::Trait {
            module,
            name,
            method,
            ..
        }) = self.ctx().dispatch.get(&e.span).cloned()
            && let (Some(le), Some(re), Some(op)) = (d.lhs(), d.rhs(), op)
        {
            let l = val!(self.eval_arg(le, None));
            let r = val!(self.eval_arg(re, None));
            if op == SyntaxKind::EqEq
                && let Some(compared) = compared
            {
                *compared = Some([
                    (l.clone(), self.ctx().expr_tys.get(&le.span).copied()),
                    (r.clone(), self.ctx().expr_tys.get(&re.span).copied()),
                ]);
            }
            let out = self.op_dispatch_call(le, l, vec![r], *module, name, method, e.span)?;
            let Flow::Val(out) = out else {
                return Ok(out);
            };
            return Ok(Flow::Val(match (op, out) {
                (SyntaxKind::NotEq, Value::Bool(b)) => Value::Bool(!b),
                (
                    SyntaxKind::Lt | SyntaxKind::Gt | SyntaxKind::LtEq | SyntaxKind::GtEq,
                    Value::Enum { variant, .. },
                ) => Value::Bool(match op {
                    SyntaxKind::Lt => variant == "Less",
                    SyntaxKind::Gt => variant == "Greater",
                    SyntaxKind::LtEq => variant != "Greater",
                    _ => variant != "Less",
                }),
                (SyntaxKind::Lt | SyntaxKind::Gt | SyntaxKind::LtEq | SyntaxKind::GtEq, _) => {
                    return self.refuse("an ordering dispatch answering a non-enum", e.span);
                }
                (_, out) => out,
            }));
        }
        let l = match d.lhs() {
            Some(l) => val!(self.eval(l)),
            None => Value::Unit,
        };
        let r = match d.rhs() {
            Some(r) => val!(self.eval(r)),
            None => Value::Unit,
        };
        let Some(op) = op else {
            return Ok(Flow::Val(l));
        };
        match op {
            SyntaxKind::Plus
            | SyntaxKind::Minus
            | SyntaxKind::Star
            | SyntaxKind::Slash
            | SyntaxKind::Percent
            | SyntaxKind::Amp
            | SyntaxKind::Pipe
            | SyntaxKind::Caret
            | SyntaxKind::Shl
            | SyntaxKind::Shr => {
                let v = self.arith_binop_at(op, l, r, e.span, e.span)?;
                Ok(Flow::Val(v))
            }
            SyntaxKind::EqEq | SyntaxKind::NotEq => {
                let eq = values_equal(&l, &r);
                if !eq
                    && op == SyntaxKind::EqEq
                    && let Some(compared) = compared
                {
                    let ty = |node: Option<&GreenNode>| {
                        node.and_then(|n| self.ctx().expr_tys.get(&n.span).copied())
                    };
                    *compared = Some([(l, ty(d.lhs())), (r, ty(d.rhs()))]);
                }
                let want = op == SyntaxKind::EqEq;
                Ok(Flow::Val(Value::Bool(eq == want)))
            }
            SyntaxKind::Lt | SyntaxKind::Gt | SyntaxKind::LtEq | SyntaxKind::GtEq => match (l, r) {
                // s220 (wolf-lang#538, #551): a 64-bit unsigned operand
                // is held as its bit pattern, so it orders as `u64` —
                // the compiled tiers' `icmp u*`.
                (Value::Int(a), Value::Int(b))
                    if d.lhs().is_some_and(|l| self.wide_unsigned_at(l.span)) =>
                {
                    let (a, b) = (a as u64, b as u64);
                    let out = match op {
                        SyntaxKind::Lt => a < b,
                        SyntaxKind::Gt => a > b,
                        SyntaxKind::LtEq => a <= b,
                        _ => a >= b,
                    };
                    Ok(Flow::Val(Value::Bool(out)))
                }
                (Value::Int(a), Value::Int(b)) => {
                    let out = match op {
                        SyntaxKind::Lt => a < b,
                        SyntaxKind::Gt => a > b,
                        SyntaxKind::LtEq => a <= b,
                        _ => a >= b,
                    };
                    Ok(Flow::Val(Value::Bool(out)))
                }
                // IEEE partial order (s38): any comparison against
                // nan is false.
                (Value::F64(a), Value::F64(b)) => {
                    let out = match op {
                        SyntaxKind::Lt => a < b,
                        SyntaxKind::Gt => a > b,
                        SyntaxKind::LtEq => a <= b,
                        _ => a >= b,
                    };
                    Ok(Flow::Val(Value::Bool(out)))
                }
                // `[mem.str.order]` (s37): byte-lexicographic over the
                // UTF-8 bytes, unsigned compare, shorter-first on a
                // shared prefix — exactly Rust's `str` ordering.
                (Value::Str(a), Value::Str(b)) => {
                    let (a, b) = (a.as_str(), b.as_str());
                    let out = match op {
                        SyntaxKind::Lt => a < b,
                        SyntaxKind::Gt => a > b,
                        SyntaxKind::LtEq => a <= b,
                        _ => a >= b,
                    };
                    Ok(Flow::Val(Value::Bool(out)))
                }
                // `char` orders by scalar value (D58) — Rust's `char`
                // order IS scalar order, so the host compare is the
                // reference the compiled lanes' i32 icmp answers to.
                (Value::Char(a), Value::Char(b)) => {
                    let out = match op {
                        SyntaxKind::Lt => a < b,
                        SyntaxKind::Gt => a > b,
                        SyntaxKind::LtEq => a <= b,
                        _ => a >= b,
                    };
                    Ok(Flow::Val(Value::Bool(out)))
                }
                // `byte` orders by octet value (D72) — the unsigned
                // compare the compiled lanes' `icmp u*` answers to.
                (Value::Byte(a), Value::Byte(b)) => {
                    let out = match op {
                        SyntaxKind::Lt => a < b,
                        SyntaxKind::Gt => a > b,
                        SyntaxKind::LtEq => a <= b,
                        _ => a >= b,
                    };
                    Ok(Flow::Val(Value::Bool(out)))
                }
                _ => self.refuse("ordering outside integers, `char`, `byte` and str", e.span),
            },
            _ => self.refuse("this operator in checked execution", e.span),
        }
    }

    /// Run the impl an operator dispatches through (`[type.trait.op]`):
    /// the receiver's concrete type names the body (the impl's, else
    /// the trait's default), exactly as a qualified `Trait.method`
    /// call resolves; a raised row comes back as the raise.
    #[allow(clippy::too_many_arguments)]
    fn op_dispatch_call(
        &mut self,
        recv_expr: &'t GreenNode,
        recv: Value,
        rest: Vec<Value>,
        module: usize,
        name: &str,
        method: &str,
        at: Span,
    ) -> E<Flow> {
        let concrete = self.trait_concrete(recv_expr.span, false, &recv, at)?;
        let body = self.resolve_trait_body(&concrete, module, name, method, at)?;
        let mut call_args = vec![recv];
        call_args.extend(rest);
        self.pending_self_ty = Some(concrete);
        let out = self.call_body(body, call_args)?;
        if let Value::ErrTag { .. } = out {
            return Ok(raise(out));
        }
        Ok(Flow::Val(out))
    }

    /// Compound-assignment arithmetic reuses the checked core with the
    /// statement's span for the trap site.
    fn arith_binop(
        &mut self,
        op: SyntaxKind,
        l: Value,
        r: Value,
        span: Span,
        ty_span: Span,
    ) -> E<Value> {
        let op = match op {
            SyntaxKind::PlusEq => SyntaxKind::Plus,
            SyntaxKind::MinusEq => SyntaxKind::Minus,
            SyntaxKind::StarEq => SyntaxKind::Star,
            SyntaxKind::SlashEq => SyntaxKind::Slash,
            SyntaxKind::PercentEq => SyntaxKind::Percent,
            SyntaxKind::AmpEq => SyntaxKind::Amp,
            SyntaxKind::PipeEq => SyntaxKind::Pipe,
            SyntaxKind::CaretEq => SyntaxKind::Caret,
            SyntaxKind::ShlEq => SyntaxKind::Shl,
            SyntaxKind::ShrEq => SyntaxKind::Shr,
            other => other,
        };
        self.arith_binop_at(op, l, r, span, ty_span)
    }

    fn arith_binop_at(
        &mut self,
        op: SyntaxKind,
        l: Value,
        r: Value,
        span: Span,
        ty_span: Span,
    ) -> E<Value> {
        // A byte operand widens to int before any operator (D72,
        // [type.byte.op]); the term is int-typed, so the checked int
        // rails below are exactly the compiled lanes' zext + op.
        let widen = |v: Value| match v {
            Value::Byte(b) => Value::Int(i64::from(b)),
            other => other,
        };
        let (l, r) = (widen(l), widen(r));
        match (l, r) {
            // D62 (s128): `+` on two strs is `"{s}{u}"` — UTF-8
            // concatenation, a fresh str per application. #278
            // (`[type.str.concat]`): a char on either side is the
            // same append, the scalar's UTF-8 bytes — `{c}`'s
            // rendering. Sema admits no other mix, so any other pair
            // here falls through to the modelled-surface refusal.
            // s153 (#308/#310): the fresh str is an allocation in the
            // ambient region — charged (`mint_str`).
            (Value::Str(a), Value::Str(b)) if op == SyntaxKind::Plus => {
                let len = Self::text_len_add(a.len(), b.len(), span)?;
                self.charge_str(len as u64, span)?;
                self.build_text(len, span, |out| {
                    out.push_str(&a);
                    out.push_str(&b);
                })
            }
            (Value::Str(a), Value::Char(c)) if op == SyntaxKind::Plus => {
                let len = Self::text_len_add(a.len(), c.len_utf8(), span)?;
                self.charge_str(len as u64, span)?;
                self.build_text(len, span, |out| {
                    out.push_str(&a);
                    out.push(c);
                })
            }
            (Value::Char(c), Value::Str(b)) if op == SyntaxKind::Plus => {
                let len = Self::text_len_add(c.len_utf8(), b.len(), span)?;
                self.charge_str(len as u64, span)?;
                self.build_text(len, span, |out| {
                    out.push(c);
                    out.push_str(&b);
                })
            }
            (Value::Int(a), Value::Int(b)) => {
                // Wrapping types wrap at their width; checked prims
                // trap (X3).
                if let Some((mask, bits, unsigned)) = self
                    .wrapping_width(ty_span)
                    .or_else(|| self.wrapping_width(span))
                {
                    let out = match op {
                        SyntaxKind::Plus => a.wrapping_add(b),
                        SyntaxKind::Minus => a.wrapping_sub(b),
                        SyntaxKind::Star => a.wrapping_mul(b),
                        // s220 (wolf-lang#538, `[type.wrap.div]`): the
                        // VALUES divide. A `wrapping[u64]` above
                        // `i64::MAX` is held as its bit pattern, so it
                        // divides as `u64`; every narrower value is
                        // held as itself (unsigned masked, signed
                        // sign-extended), so `i64`'s division is the
                        // width's, and `MIN / -1` wraps below.
                        SyntaxKind::Slash => {
                            if b == 0 {
                                return self.trap("div-zero", "mem.ub.defined", span);
                            }
                            if unsigned && bits == 64 {
                                ((a as u64) / (b as u64)) as i64
                            } else {
                                a.wrapping_div(b)
                            }
                        }
                        SyntaxKind::Percent => {
                            if b == 0 {
                                return self.trap("div-zero", "mem.ub.defined", span);
                            }
                            if unsigned && bits == 64 {
                                ((a as u64) % (b as u64)) as i64
                            } else {
                                a.wrapping_rem(b)
                            }
                        }
                        // Bitwise/shift arms mirror the native rung
                        // (#130): band/bor/bxor on the width's bits;
                        // shift amounts mask to the bit width (the
                        // WIR `shl`/`lshr`/`ashr` contract); `>>` is
                        // logical for unsigned wrapping types and
                        // arithmetic for signed ones (`sema_unsigned`,
                        // the s26 decision).
                        SyntaxKind::Amp => a & b,
                        SyntaxKind::Pipe => a | b,
                        SyntaxKind::Caret => a ^ b,
                        SyntaxKind::Shl => {
                            let c = (b as u64 & u64::from(bits - 1)) as u32;
                            a.wrapping_shl(c)
                        }
                        SyntaxKind::Shr => {
                            let c = (b as u64 & u64::from(bits - 1)) as u32;
                            if unsigned {
                                ((a as u64 & mask as u64) >> c) as i64
                            } else {
                                // Sign-extend from the wrap width,
                                // then shift arithmetically.
                                let sh = 64 - bits;
                                (a.wrapping_shl(sh) >> sh) >> c
                            }
                        }
                        _ => a,
                    };
                    return Ok(Value::Int(wrap_held(out, mask, bits, unsigned)));
                }
                // s213 (wolf-lang#575): `&`, `|` and `^` on CHECKED
                // (non-wrapping) integers are total and closed over
                // every range this machine holds — a signed width's
                // two's-complement bits stay sign-extended, an unsigned
                // width's stay in `0..=max` — so they are the bits'
                // own answer, as on every other machine (the mask
                // idiom `x & !m` needs them).
                match op {
                    SyntaxKind::Amp => return Ok(Value::Int(a & b)),
                    SyntaxKind::Pipe => return Ok(Value::Int(a | b)),
                    SyntaxKind::Caret => return Ok(Value::Int(a ^ b)),
                    SyntaxKind::Shl | SyntaxKind::Shr => {
                        return self.plain_shift(op, a, b, span, ty_span);
                    }
                    _ => {}
                }
                // s220 (wolf-lang#551): a `u64`/`uint` is held as its bit
                // pattern (the compiled tiers' register), so its checked
                // arithmetic is `u64`'s: in range up to `2^64 - 1`,
                // `overflow` past it or below 0, exactly X3's rails.
                if self.wide_unsigned_at(ty_span) || self.wide_unsigned_at(span) {
                    let (x, y) = (a as u64, b as u64);
                    let out = match op {
                        SyntaxKind::Plus => x.checked_add(y),
                        SyntaxKind::Minus => x.checked_sub(y),
                        SyntaxKind::Star => x.checked_mul(y),
                        SyntaxKind::Slash | SyntaxKind::Percent => {
                            if y == 0 {
                                return self.trap("div-zero", "mem.ub.defined", span);
                            }
                            Some(if op == SyntaxKind::Slash {
                                x / y
                            } else {
                                x % y
                            })
                        }
                        _ => Some(x),
                    };
                    let Some(out) = out else {
                        return self.trap("overflow", "mem.ub.defined", span);
                    };
                    return Ok(Value::Int(out as i64));
                }
                let out = match op {
                    SyntaxKind::Plus => a.checked_add(b),
                    SyntaxKind::Minus => a.checked_sub(b),
                    SyntaxKind::Star => a.checked_mul(b),
                    SyntaxKind::Slash => {
                        if b == 0 {
                            return self.trap("div-zero", "mem.ub.defined", span);
                        }
                        a.checked_div(b)
                    }
                    SyntaxKind::Percent => {
                        if b == 0 {
                            return self.trap("div-zero", "mem.ub.defined", span);
                        }
                        a.checked_rem(b)
                    }
                    _ => Some(a),
                };
                let Some(out) = out else {
                    return self.trap("overflow", "mem.ub.defined", span);
                };
                // Narrow prim ranges trap too.
                if let Some((lo, hi)) = self.prim_range(ty_span).or_else(|| self.prim_range(span))
                    && (out < lo || out > hi)
                {
                    return self.trap("overflow", "mem.ub.defined", span);
                }
                Ok(Value::Int(out))
            }
            // Floats are IEEE (s38): arithmetic never traps — inf and
            // nan are VALUES; X3's trap law is integer law. `%` is C
            // `fmod` (`[type.float.rem]`, s156) — which is exactly
            // what Rust's `f64 % f64` computes, what LLVM's `frem`
            // lowers to, and what CTFE has folded all along.
            (Value::F64(a), Value::F64(b)) => {
                let out = match op {
                    SyntaxKind::Plus => a + b,
                    SyntaxKind::Minus => a - b,
                    SyntaxKind::Star => a * b,
                    SyntaxKind::Slash => a / b,
                    SyntaxKind::Percent => a % b,
                    _ => a,
                };
                Ok(Value::F64(out))
            }
            (Value::Str(a), Value::Str(b)) if op == SyntaxKind::Plus => {
                let len = Self::text_len_add(a.len(), b.len(), span)?;
                self.charge_str(len as u64, span)?;
                self.build_text(len, span, |out| {
                    out.push_str(&a);
                    out.push_str(&b);
                })
            }
            _ => self.refuse("arithmetic outside integers", span),
        }
    }

    /// s237 (wolf-lang#736, `[type.int.shift]`): a shift on a plain
    /// (non-wrapping) integer is X3 arithmetic on the VALUE. `a << n`
    /// is `a * 2^n` and traps `overflow` when that leaves the type;
    /// `a >> n` is the floor of `a / 2^n` (arithmetic on a signed
    /// type, logical on an unsigned one) and cannot leave it; a
    /// negative count traps `overflow`. A count at or past the width
    /// is no special case of the rule: every bit has left, so `>>`
    /// answers 0 (-1 for a negative value) and `<<` answers 0 for a
    /// zero value and traps for any other. Computed in `i128`, which
    /// holds every operand and every in-range product of every width,
    /// so nothing here depends on how the host shifts. A `u64`/`uint`
    /// is read back from its held bit pattern (`wide_unsigned`).
    fn plain_shift(
        &mut self,
        op: SyntaxKind,
        a: i64,
        b: i64,
        span: Span,
        ty_span: Span,
    ) -> E<Value> {
        let wide = self.wide_unsigned_at(ty_span) || self.wide_unsigned_at(span);
        let (lo, hi): (i128, i128) = if wide {
            (0, i128::from(u64::MAX))
        } else {
            match self
                .narrow_range_at(ty_span)
                .or_else(|| self.narrow_range_at(span))
            {
                Some((lo, hi)) => (i128::from(lo), i128::from(hi)),
                None => (i128::from(i64::MIN), i128::from(i64::MAX)),
            }
        };
        // The width is the range's: `hi - lo + 1` is `2^width`.
        let width = i128::from((hi - lo + 1).trailing_zeros());
        let read = |v: i64| {
            if wide {
                i128::from(v as u64)
            } else {
                i128::from(v)
            }
        };
        let (x, n) = (read(a), read(b));
        if n < 0 {
            return self.trap("overflow", "mem.ub.defined", span);
        }
        let out = match (op == SyntaxKind::Shl, n >= width) {
            (true, false) => x << n,
            (true, true) if x == 0 => 0,
            (true, true) => return self.trap("overflow", "mem.ub.defined", span),
            (false, false) => x >> n,
            (false, true) => {
                if x < 0 {
                    -1
                } else {
                    0
                }
            }
        };
        if out < lo || out > hi {
            return self.trap("overflow", "mem.ub.defined", span);
        }
        Ok(Value::Int(if wide {
            out as u64 as i64
        } else {
            out as i64
        }))
    }

    /// The range of the integer prim at `span` when it is narrower
    /// than 64 bits, read through `distinct` (a `distinct u8` shifts
    /// at eight bits).
    fn narrow_range_at(&self, span: Span) -> Option<(i64, i64)> {
        let ctx = self.ctx();
        let mut id = ctx.expr_tys.get(&span).copied()?;
        for _ in 0..32 {
            match ctx.tb.table.kind(id) {
                TyKind::Distinct(i) => id = *i,
                _ => break,
            }
        }
        match ctx.tb.table.kind(id) {
            TyKind::Prim(p) => prim_range(*p),
            _ => None,
        }
    }

    /// s213 (wolf-lang#575, `[type.int.not]`): `!n`, the bitwise
    /// complement at the operand's type — total, never a trap. A
    /// signed width's complement is `-n - 1` (its range is symmetric
    /// about that map); an unsigned width's is `max - n`; a
    /// `wrapping[T]` is the complement at its width, held as the
    /// machine holds that width (`wrap_held`). A `u64`/`uint` is held
    /// as its bit pattern (s220, wolf-lang#551), so its complement is
    /// the pattern's; until s220 it lay past this machine's range and
    /// was refused by name.
    fn int_complement(&mut self, n: i64, operand: Span) -> E<Flow> {
        if let Some((mask, bits, unsigned)) = self.wrapping_width(operand) {
            return Ok(Flow::Val(Value::Int(wrap_held(!n, mask, bits, unsigned))));
        }
        let prim = {
            let ctx = self.ctx();
            ctx.expr_tys
                .get(&operand)
                .and_then(|id| match ctx.tb.table.kind(*id) {
                    TyKind::Prim(p) => Some(*p),
                    _ => None,
                })
        };
        match prim {
            // s220 (wolf-lang#551): the complement of the held bit
            // pattern is the complement of the `u64` value.
            Some(Prim::U64 | Prim::Uint) => Ok(Flow::Val(Value::Int(!n))),
            Some(p @ (Prim::U8 | Prim::U16 | Prim::U32)) => {
                let (_, hi) = prim_range(p).expect("a narrow unsigned width");
                Ok(Flow::Val(Value::Int(hi - n)))
            }
            _ => Ok(Flow::Val(Value::Int(!n))),
        }
    }

    /// Is the expression at `span` a `wrapping[T]`? Returns
    /// `(mask, bits, unsigned)` when so — the wrap mask, the wrap
    /// width, and the inner prim's signedness (mirrors the native
    /// rung's `sema_unsigned`: `uint`/`u8`/`u16`/`u32`/`u64`).
    fn wrapping_width(&self, span: Span) -> Option<(i64, u32, bool)> {
        let ctx = self.ctx();
        let id = ctx.expr_tys.get(&span)?;
        if let TyKind::Wrapping(inner) = ctx.tb.table.kind(*id)
            && let TyKind::Prim(p) = ctx.tb.table.kind(*inner)
        {
            let bits = prim_bits(*p)?;
            let mask = if bits >= 64 {
                -1i64
            } else {
                (1i64 << bits) - 1
            };
            let unsigned = matches!(p, Prim::Uint | Prim::U8 | Prim::U16 | Prim::U32 | Prim::U64);
            return Some((mask, bits, unsigned));
        }
        None
    }

    /// The checked range of the expression's prim type, when narrower
    /// than i64.
    fn prim_range(&self, span: Span) -> Option<(i64, i64)> {
        let ctx = self.ctx();
        let id = ctx.expr_tys.get(&span)?;
        if let TyKind::Prim(p) = ctx.tb.table.kind(*id) {
            return prim_range(*p);
        }
        None
    }

    /// s220 (wolf-lang#551, #538): is the integer at `span` a 64-bit
    /// unsigned one — `u64` or `uint`, through `wrapping` and
    /// `distinct`? Such a value is held as its BIT PATTERN in the
    /// machine's `i64` cell (the compiled tiers' register convention),
    /// so a value above `i64::MAX` is a negative cell; every reader that
    /// cares about magnitude (literal, arithmetic, order, render, cast)
    /// reads it back as `u64`. Every other integer is held as its value.
    fn wide_unsigned_at(&self, span: Span) -> bool {
        let ctx = self.ctx();
        ctx.expr_tys
            .get(&span)
            .is_some_and(|id| wide_unsigned(&ctx.tb.table, *id))
    }

    /// s220: is the integer at `span` unsigned (`uint`, `u8`…`u64`,
    /// through `distinct`; a `wrapping` type answers through
    /// [`Self::wrapping_width`] instead)?
    fn unsigned_at(&self, span: Span) -> bool {
        let ctx = self.ctx();
        let Some(mut id) = ctx.expr_tys.get(&span).copied() else {
            return false;
        };
        for _ in 0..32 {
            match ctx.tb.table.kind(id) {
                TyKind::Distinct(i) => id = *i,
                _ => break,
            }
        }
        matches!(
            ctx.tb.table.kind(id),
            TyKind::Prim(Prim::Uint | Prim::U8 | Prim::U16 | Prim::U32 | Prim::U64)
        )
    }

    /// s220: the target range of an integer cast to the prim at `span`,
    /// as `i128` so the whole of `u64` fits; `None` off the integer prims.
    fn int_target_range(&self, span: Span) -> Option<(i128, i128)> {
        let ctx = self.ctx();
        let id = ctx.expr_tys.get(&span)?;
        match ctx.tb.table.kind(*id) {
            TyKind::Prim(Prim::U64 | Prim::Uint) => Some((0, i128::from(u64::MAX))),
            TyKind::Prim(Prim::I64 | Prim::Int) => {
                Some((i128::from(i64::MIN), i128::from(i64::MAX)))
            }
            TyKind::Prim(p) => prim_range(*p).map(|(lo, hi)| (i128::from(lo), i128::from(hi))),
            _ => None,
        }
    }

    fn literal(&mut self, e: &'t GreenNode) -> E<Value> {
        let text = self.text(e.span);
        if text == "true" {
            return Ok(Value::Bool(true));
        }
        if text == "false" {
            return Ok(Value::Bool(false));
        }
        // `'a'` (s121, D58): THE shared decoder — the same cook WIR
        // lowering uses, so the lanes cannot drift on an escape.
        if text.starts_with('\'') {
            return match wolf_sema::check::cook_char_literal(&text) {
                Some(c) => Ok(Value::Char(c)),
                None => self.refuse("this char literal shape in checked execution", e.span),
            };
        }
        // Type-driven float literals (s38): a literal the checker
        // typed `f64` is a float even when its spelling is integral
        // (`let x: f64 = 3`). `f32` refuses until its rounding story
        // is ruled.
        match self.expr_ty(e.span) {
            Some(TyKind::Prim(Prim::F64)) => {
                let t: String = text.chars().filter(|&c| c != '_').collect();
                return match t.parse::<f64>() {
                    Ok(x) => Ok(Value::F64(x)),
                    Err(_) => self.refuse("this float literal shape", e.span),
                };
            }
            Some(TyKind::Prim(Prim::F32)) => {
                return self.refuse(
                    "`f32` in checked execution (f64 is the supported float)",
                    e.span,
                );
            }
            _ => {}
        }
        // Unsigned WRAPPING literals are bit patterns on the wrap
        // width (#130, mirroring the native rung's s26 rule): the
        // full u64 range is admissible at `wrapping[u64]`
        // (`0xc19bf174cf692694` is a value, not an overflow), and a
        // literal beyond a narrower wrap width refuses exactly as
        // WIR lowering does. Storage keeps this machine's masked
        // convention (`arith_binop_at` masks every result the same
        // way).
        if let Some((mask, bits, true)) = self.wrapping_width(e.span)
            && let Some(v) = parse_uint_literal(&text)
        {
            if bits < 64 && v >= (1u64 << bits) {
                return self.refuse("an unsigned literal beyond its type's width", e.span);
            }
            return Ok(Value::Int((v as i64) & mask));
        }
        // A signed narrow WRAPPING literal is held as its value at the
        // width (`wrap_held`, s220): the identity on every literal sema
        // admits.
        if let Some((mask, bits, false)) = self.wrapping_width(e.span)
            && let Some(n) = parse_int_literal(&text)
        {
            return Ok(Value::Int(wrap_held(n, mask, bits, false)));
        }
        // s220 (wolf-lang#551): a `u64`/`uint` literal is admissible over
        // the type's whole range and is held as its bit pattern
        // (`wide_unsigned_at`); sema has already refused one past
        // `2^64 - 1`.
        if self.wide_unsigned_at(e.span)
            && let Some(v) = parse_uint_literal(&text)
        {
            return Ok(Value::Int(v as i64));
        }
        match parse_int_literal(&text) {
            Some(n) => Ok(Value::Int(n)),
            None => self.refuse("this literal shape in checked execution", e.span),
        }
    }

    fn eval_string(&mut self, e: &'t GreenNode) -> E<Flow> {
        let d = StringExpr::cast(e).expect("kind");
        // Rebuild: literal segments from source, values spliced at
        // interpolation holes ({x} f-strings, D26). Format specs
        // (`{x:>8}`) apply per s38's amendment candidate (#28): the
        // implemented subset is `[[fill]align][width]` — width in
        // BYTES (D25), default alignment left for `str`/`bool` and
        // right for numbers; everything beyond it refuses honestly
        // (the wolf-lang#10 rule: a spec is never silently ignored).
        let raw = self.text(e.span);
        let base = e.span.lo;
        let mut holes: Vec<(u32, u32, String)> = Vec::new();
        for i in d.interps() {
            let ispan = i.syntax().span;
            let v = match i.expr() {
                Some(hole) => {
                    // wolf-lang#1050 (`[type.interp.union]`): a hole READS
                    // a `!T` value, its ok payload or else its row, as a
                    // binding does (#122): a raw row (a fallible call's own
                    // failure) renders. Only a `?` that fired inside the
                    // hole keeps unwinding.
                    let hv = if let Some(place) = found!(self.place_of(hole)) {
                        self.read_place(&place, hole.span)?
                    } else {
                        match self.eval(hole)? {
                            Flow::Val(v) | Flow::Err(v, false) => v,
                            other => return Ok(other),
                        }
                    };
                    let rendered = self.render(&hv, self.ctx().expr_tys.get(&hole.span).copied());
                    match i.format_spec() {
                        Some(spec) => {
                            let unsigned = self.wide_unsigned_at(hole.span);
                            self.apply_format_spec(spec, &hv, unsigned, rendered)?
                        }
                        None => rendered,
                    }
                }
                None => String::new(),
            };
            holes.push((ispan.lo - base, ispan.hi - base, v));
        }
        // AST access and hole evaluation above are outside this allocation
        // scope. Below, only the literal's owned byte/string buffers are built.
        #[cfg(feature = "payload-observe")]
        let _payload_allocation = crate::payload_observer::AllocationScope::start();
        let bytes = raw.as_bytes();
        // `"""` multiline strings dedent by the closing delimiter's
        // column (D26). Holes inside one shift every offset after
        // dedent, so that combination refuses honestly for now
        // (printing undedented text was a silent wrong answer).
        if bytes.starts_with(b"\"\"\"") {
            if !holes.is_empty() {
                return Err(Stop::Refuse(NotYet {
                    construct: "interpolation inside a multiline string",
                    span: e.span,
                }));
            }
            let inner = &bytes[3..bytes.len().saturating_sub(3).max(3)];
            let dedented = dedent_multiline(inner);
            let decoded = decode_escapes(&dedented);
            let out = String::from_utf8_lossy(&decoded).into_owned();
            return Ok(Flow::Val(Value::owned_text(out)));
        }
        // Raw literal (#76): the whole opening delimiter — `r"`,
        // `r#"`, … — strips, and the inner bytes are the value
        // verbatim ([gram.lex.str.raw]: no escapes, no interpolation;
        // the lexer emits no `Interp` inside one, so `holes` is empty).
        if let Some(inner) = raw_str_inner(bytes) {
            let out = String::from_utf8_lossy(inner).into_owned();
            return Ok(Flow::Val(Value::owned_text(out)));
        }
        // Byte-accurate rebuild: literal segments are copied as UTF-8
        // *bytes* (a per-byte `as char` push double-encoded every
        // non-ASCII literal — the c06 latin-1 divergence, retired
        // here), escapes push their single byte, holes splice their
        // rendered text.
        let mut outb: Vec<u8> = Vec::new();
        let mut i = 0usize;
        // Strip the surrounding quotes.
        let (start, end) = if bytes.len() >= 2 {
            (1usize, bytes.len() - 1)
        } else {
            (0, bytes.len())
        };
        i = i.max(start);
        while i < end {
            if let Some((_, hi, v)) = holes.iter().find(|(lo, _, _)| *lo as usize == i) {
                outb.extend_from_slice(v.as_bytes());
                i = *hi as usize;
                continue;
            }
            let c = bytes[i];
            if c == b'\\' && i + 1 < end {
                // Code-point escapes: `\xNN` and `\u{…}` (s37 — the
                // wolf-std whitespace-set pin exercises both).
                if let Some((ch, consumed)) = decode_codepoint_escape(&bytes[i..end]) {
                    let mut buf = [0u8; 4];
                    outb.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                    i += consumed;
                    continue;
                }
                let esc = bytes[i + 1];
                outb.push(match esc {
                    b'n' => b'\n',
                    b't' => b'\t',
                    b'r' => b'\r',
                    b'\\' => b'\\',
                    b'"' => b'"',
                    b'{' => b'{',
                    b'}' => b'}',
                    b'0' => b'\0',
                    other => other,
                });
                i += 2;
                continue;
            }
            // `{{` / `}}` are literal braces ([gram.lex.str]).
            if (c == b'{' || c == b'}') && i + 1 < end && bytes[i + 1] == c {
                outb.push(c);
                i += 2;
                continue;
            }
            outb.push(c);
            i += 1;
        }
        let out = String::from_utf8_lossy(&outb).into_owned();
        if holes.is_empty() {
            // A plain literal has no region-byte charge. This machine still
            // owns its Vec/String representation; the payload observer sees it.
            return Ok(Flow::Val(Value::owned_text(out)));
        }
        // s153 (#308/#310): a hole makes this a BUILT str — the same
        // fresh allocation `+` is ([type.str.concat]), charged.
        Ok(Flow::Val(self.mint_str(out, e.span)?))
    }

    /// The checked tier's format-spec application (s38): the full
    /// §7.4 candidate grammar — `[[fill]align][+][0][width]
    /// [.precision][type]` — through `wolf_sema::fmtspec`, the single
    /// reference implementation (semantics member-by-member the
    /// wolf-std sc05 functions; the native shims mirror it and the
    /// driver's parity test pins the two). Malformed and mismatched
    /// specs never reach here: sema diagnoses them (E0412/E0413) and
    /// the ladder stops. What still refuses, honestly: a computed
    /// spec (`{x:{w}}`, no pinned semantics — a #28 question), and a
    /// spec whose hole type the checker could not classify.
    fn apply_format_spec(
        &mut self,
        spec: &'t GreenNode,
        val: &Value,
        unsigned: bool,
        rendered: String,
    ) -> Result<String, Stop> {
        use wolf_sema::fmtspec::{self, FmtValue};
        // A computed spec (`{x:{w}}`) has no pinned semantics.
        if spec.nodes().any(|n| n.kind == SyntaxKind::Interp) {
            return Err(Stop::Refuse(NotYet {
                construct: "a computed format spec",
                span: spec.span,
            }));
        }
        let text = self.text(spec.span);
        let s = text.strip_prefix(':').unwrap_or(&text);
        let Ok(parsed) = fmtspec::parse(s) else {
            // Sema diagnosed E0412; execution never starts. Defensive
            // honesty if a path ever slips.
            return Err(Stop::Refuse(NotYet {
                construct: "a format spec outside the ruled grammar (E0412)",
                span: spec.span,
            }));
        };
        if parsed.is_default() {
            return Ok(rendered);
        }
        // A char hole takes the str spec surface (D58): render the
        // character, then fill/align/width apply to its UTF-8 bytes.
        let char_buf;
        let fv = match val {
            Value::Str(s) => FmtValue::Str(s),
            Value::Char(c) => {
                char_buf = c.to_string();
                FmtValue::Str(&char_buf)
            }
            Value::Bool(b) => FmtValue::Bool(*b),
            // Every integer is held as its value except a 64-bit
            // unsigned one, held as its bit pattern (s220,
            // wolf-lang#551): the hole's type says which, exactly the
            // native lane's PACK_UNSIGNED.
            Value::Int(n) => FmtValue::Int { v: *n, unsigned },
            // `{b:x}` takes the integer spec surface (D72): the octet
            // widened, `ff` at most.
            Value::Byte(b) => FmtValue::Int {
                v: i64::from(*b),
                unsigned: false,
            },
            Value::F64(x) => FmtValue::F64(*x),
            _ => {
                return Err(Stop::Refuse(NotYet {
                    construct: "a format spec on a non-primitive value",
                    span: spec.span,
                }));
            }
        };
        match fmtspec::apply(&parsed, fv) {
            Ok(out) => Ok(out),
            // A mismatch the checker skipped (unresolved hole class).
            Err(_) => Err(Stop::Refuse(NotYet {
                construct: "a format spec the checker did not rule on for this value",
                span: spec.span,
            })),
        }
    }

    /// The s38 io/fs builtin tier (checked lane): real host
    /// operations with D30 row errors — `not_found`/`denied`/`io` per
    /// `io::ErrorKind`, `utf8` on text-decode failure, `eof` where an
    /// end is an outcome. An error outside a builtin's declared row
    /// coarsens to `io` (rule 3 of the wolf-std taxonomy: one tag per
    /// actionable response, never per internal cause). File handles
    /// are plain `int` fds into the machine's table; every operation
    /// on a closed or foreign fd is the `io` row, never a trap — a
    /// forged fd is a checkable condition, not a contract violation.
    /// The fs family's entry: [`Self::io_fs_builtin_call`] with the
    /// task's host code kept (s200, wolf-lang#407, `[os.fs.error]`) — every
    /// fallible call clears it on entry, and a host refusal leaves its
    /// number behind ([`fs_host_error`]); the total predicates
    /// (`fs_exists`, `fs_is_file`, `fs_is_dir`) leave it alone.
    fn io_fs_builtin(&mut self, name: &str, argv: Vec<Value>, span: Span) -> E<Flow> {
        if matches!(name, "fs_exists" | "fs_is_file" | "fs_is_dir") {
            return self.io_fs_builtin_call(name, argv, span);
        }
        FS_HOST_ERROR.with(|c| c.set(0));
        let r = self.io_fs_builtin_call(name, argv, span);
        self.last_os_error = FS_HOST_ERROR.with(std::cell::Cell::get);
        r
    }

    fn io_fs_builtin_call(&mut self, name: &str, argv: Vec<Value>, span: Span) -> E<Flow> {
        use std::io::{Read as _, Write as _};
        fn tag(t: &str) -> Flow {
            raise(Value::ErrTag {
                tag: t.to_string(),
                payload: Vec::new(),
            })
        }
        let stream_tag = |e: crate::fs_stream_host::Failure| -> Flow {
            FS_HOST_ERROR.with(|c| c.set(i64::from(e.errno)));
            let allowed: &[&str] = match name {
                "fs_dir_stream_open" | "fs_dir_stream_next" => {
                    &["not_found", "denied", "invalid", "unsupported", "io"]
                }
                "fs_dir_stream_close" => &["invalid", "unsupported", "io"],
                "fs_set_times_fd" => &["denied", "invalid", "unsupported", "io"],
                "fs_open_regular" => &[
                    "not_found",
                    "denied",
                    "exists",
                    "invalid",
                    "unsupported",
                    "io",
                ],
                "fs_rename_noreplace" => &[
                    "not_found",
                    "denied",
                    "exists",
                    "cross_device",
                    "invalid",
                    "unsupported",
                    "io",
                ],
                _ => &["io"],
            };
            tag(if allowed.contains(&e.tag) {
                e.tag
            } else {
                "io"
            })
        };
        // s90 widens the map with `exists` (AlreadyExists) and
        // `cross_device` (EXDEV / ERROR_NOT_SAME_DEVICE). Both arrive
        // from `io::ErrorKind` like `not_found`/`denied`, so both take
        // the SAME coarsening: a builtin whose row does not declare
        // the tag reports `io`. (`invalid` is never produced here — it
        // is a caller mistake the machine decides itself, before the
        // host is touched, exactly as the native runtime does.)
        fn errtag(e: &std::io::Error, declared: &[&str]) -> String {
            fs_host_error(e);
            let t = match e.kind() {
                std::io::ErrorKind::NotFound => "not_found",
                std::io::ErrorKind::PermissionDenied => "denied",
                std::io::ErrorKind::AlreadyExists => "exists",
                std::io::ErrorKind::CrossesDevices => "cross_device",
                _ => "io",
            };
            if declared.contains(&t) { t } else { "io" }.to_string()
        }
        // s277 (`[os.fs.at]`): at a held directory, `ENOTDIR` and `ELOOP`
        // are `invalid` (the host's number kept); the rest `errtag`'s.
        fn at_errtag(e: &std::io::Error, declared: &[&str]) -> String {
            if checked_at::not_dir_or_loop(e) {
                fs_host_error(e);
                return "invalid".to_string();
            }
            errtag(e, declared)
        }
        /// A `SystemTime` as ms from the Unix epoch, negative before
        /// it — `time_unix_ms`'s unit, so the two compare. `None` when
        /// it does not fit an `i64` (the `io` row). Identical to
        /// `wolf_rt::fs::unix_ms`.
        fn unix_ms(t: std::time::SystemTime) -> Option<i64> {
            match t.duration_since(std::time::UNIX_EPOCH) {
                Ok(d) => i64::try_from(d.as_millis()).ok(),
                Err(before) => i64::try_from(before.duration().as_millis())
                    .ok()
                    .map(|ms| -ms),
            }
        }
        let str_arg = |i: usize| -> Option<String> {
            match argv.get(i) {
                Some(Value::Str(s)) => Some(s.to_string()),
                _ => None,
            }
        };
        let int_arg = |i: usize| -> Option<i64> {
            match argv.get(i) {
                Some(Value::Int(n)) => Some(*n),
                _ => None,
            }
        };
        // s215 (`[os.fs.chdir]`): a path argument, resolved against the
        // machine-local working directory once the program has moved it.
        let base = self.cwd.clone();
        let path_arg = |i: usize| -> Option<String> { str_arg(i).map(|p| resolve_in(&base, p)) };
        match name {
            "read_line" => {
                self.read_line_ran = true;
                if self.stdin_pos >= self.stdin.len() {
                    return Ok(tag("eof"));
                }
                // Bytes, not chars: since s200 (#405) a byte read of
                // descriptor 0 shares this buffer and may stop inside a
                // scalar, so a line here can begin mid-sequence — the
                // `utf8` row, as the native `read_line` answers it.
                let rest = &self.stdin.as_bytes()[self.stdin_pos..];
                let (line, consumed) = match rest.iter().position(|&b| b == b'\n') {
                    Some(i) => (&rest[..i], i + 1),
                    None => (rest, rest.len()),
                };
                let line = line.strip_suffix(b"\r").unwrap_or(line).to_vec();
                self.stdin_pos += consumed;
                let Ok(line) = String::from_utf8(line) else {
                    return Ok(tag("utf8"));
                };
                self.charge_mem(line.len() as u64)?;
                Ok(Flow::Val(Value::owned_text(line)))
            }
            "fs_dir_stream_open" => {
                let Some(path) = path_arg(0) else {
                    return self.refuse("this directory stream call shape", span);
                };
                if path.as_bytes().contains(&0) {
                    return Ok(tag("invalid"));
                }
                let next = match self.stream_next.checked_sub(1) {
                    Some(n) => n,
                    None => return Ok(tag("io")),
                };
                match crate::fs_stream_host::Directory::open(&path) {
                    Err(e) => Ok(stream_tag(e)),
                    Ok(d) => {
                        let id = self.stream_next;
                        self.stream_next = next;
                        self.stream_cursors.insert(id, d);
                        Ok(Flow::Val(Value::Int(id)))
                    }
                }
            }
            "fs_dir_stream_close" => {
                let Some(id) = int_arg(0) else {
                    return self.refuse("this directory stream call shape", span);
                };
                if !crate::fs_stream_host::SUPPORTED {
                    return Ok(tag("unsupported"));
                }
                let Some(d) = self.stream_cursors.remove(&id) else {
                    return Ok(tag("invalid"));
                };
                if self.stream_cursors.capacity() > 64
                    && self.stream_cursors.len() * 4 < self.stream_cursors.capacity()
                {
                    self.stream_cursors.shrink_to(16);
                }
                match d.close() {
                    Ok(()) => Ok(Flow::Val(Value::Unit)),
                    Err(e) => Ok(stream_tag(e)),
                }
            }
            "fs_dir_stream_next" => {
                let Some(id) = int_arg(0) else {
                    return self.refuse("this directory stream call shape", span);
                };
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                {
                    use std::os::fd::AsRawFd;
                    let Some(d) = self.stream_cursors.get_mut(&id) else {
                        return Ok(tag("invalid"));
                    };
                    let mut name = match d.next_name() {
                        Ok(Some(n)) => n,
                        Ok(None) => return Ok(tag("eof")),
                        Err(e) => return Ok(stream_tag(e)),
                    };
                    if name.try_reserve_exact(1).is_err() {
                        return Ok(tag("io"));
                    }
                    name.push(0);
                    let Ok(c) = std::ffi::CStr::from_bytes_with_nul(&name) else {
                        return Ok(tag("io"));
                    };
                    let words = match checked_at::fstatat_words(d.file().as_raw_fd(), c, false) {
                        Ok(w) => w,
                        Err(e) => return Ok(stream_tag(crate::fs_stream_host::Failure::host(e))),
                    };
                    let Some(record) = checked_at::record_of(&words) else {
                        return Ok(tag("io"));
                    };
                    name.pop();
                    let bytes = self.byte_list_value(&name, span)?;
                    self.charge_mem(8 * record.len() as u64)?;
                    let items = record.into_iter().map(Value::Int).collect();
                    let list = self.mint_list(items, span)?;
                    Ok(Flow::Val(Value::Struct {
                        fields: vec![("0".into(), bytes), ("1".into(), Value::List(list))].into(),
                    }))
                }
                #[cfg(not(any(target_os = "linux", target_os = "macos")))]
                {
                    let _ = id;
                    Ok(tag("unsupported"))
                }
            }
            "fs_open_regular" => {
                let (Some(path), Some(mode)) = (path_arg(0), int_arg(8)) else {
                    return self.refuse("this regular open call shape", span);
                };
                let mut bits = [false; 7];
                for (i, bit) in bits.iter_mut().enumerate() {
                    let Some(Value::Bool(b)) = argv.get(i + 1) else {
                        return self.refuse("this regular open call shape", span);
                    };
                    *bit = *b;
                }
                let options = match crate::fs_stream_host::RegularOptions::new(bits, mode) {
                    Ok(o) => o,
                    Err(e) => return Ok(stream_tag(e)),
                };
                if path.as_bytes().contains(&0) {
                    return Ok(tag("invalid"));
                }
                match crate::fs_stream_host::open_regular(&path, options) {
                    Err(e) => Ok(stream_tag(e)),
                    Ok(f) => {
                        if self.files.len() < FS_FIRST_HANDLE {
                            self.files.resize_with(FS_FIRST_HANDLE, || None);
                        }
                        let id = self.files.len() as i64;
                        self.files.push(Some(f));
                        Ok(Flow::Val(Value::Int(id)))
                    }
                }
            }
            "fs_set_times_fd" => {
                let (Some(fd), Some(as_), Some(an), Some(ms), Some(mn)) =
                    (int_arg(0), int_arg(1), int_arg(2), int_arg(3), int_arg(4))
                else {
                    return self.refuse("this descriptor time call shape", span);
                };
                let times = [(as_, an), (ms, mn)];
                if let Err(e) =
                    crate::fs_stream_host::time_shape(times, checked_host::words().0 == "pax")
                {
                    return Ok(stream_tag(e));
                }
                if !crate::fs_stream_host::SUPPORTED {
                    return Ok(tag("unsupported"));
                }
                let Some(f) = self.fs_handle(fd) else {
                    return Ok(tag("io"));
                };
                match crate::fs_stream_host::set_times(&f, times) {
                    Ok(()) => Ok(Flow::Val(Value::Unit)),
                    Err(e) => Ok(stream_tag(e)),
                }
            }
            "fs_rename_noreplace" => {
                let (Some(from), Some(to)) = (path_arg(0), path_arg(1)) else {
                    return self.refuse("this no-replace rename call shape", span);
                };
                if from.as_bytes().contains(&0) || to.as_bytes().contains(&0) {
                    return Ok(tag("invalid"));
                }
                match crate::fs_stream_host::rename_noreplace(
                    &from,
                    &to,
                    checked_host::words().0 == "pax",
                ) {
                    Ok(()) => Ok(Flow::Val(Value::Unit)),
                    Err(e) => Ok(stream_tag(e)),
                }
            }
            "fs_read_text" => {
                let Some(path) = path_arg(0) else {
                    return self.refuse("this fs call shape", span);
                };
                match std::fs::read(&path) {
                    Err(e) => Ok(tag(&errtag(&e, &["not_found", "denied", "io"]))),
                    Ok(bytes) => {
                        self.charge_mem(bytes.len() as u64)?;
                        match String::from_utf8(bytes) {
                            Ok(s) => {
                                let rid = self.ambient.last().copied().unwrap_or(0);
                                self.charge_region_bytes(rid, s.len() as u64, span)?;
                                Ok(Flow::Val(Value::owned_text(s)))
                            }
                            Err(_) => Ok(tag("utf8")),
                        }
                    }
                }
            }
            "fs_write_text" => {
                let (Some(path), Some(contents)) = (path_arg(0), str_arg(1)) else {
                    return self.refuse("this fs call shape", span);
                };
                match std::fs::write(&path, contents.as_bytes()) {
                    Err(e) => Ok(tag(&errtag(&e, &["not_found", "denied", "io"]))),
                    Ok(()) => Ok(Flow::Val(Value::Unit)),
                }
            }
            // s90/#52: one moded open under three spellings.
            // `fs_open`/`fs_create` ARE modes 0 and 1 — they were the
            // two modes s38 happened to have — so widening the entry
            // left every existing call site exact. Mode 2 is a real
            // append handle, which is what stops `std.fs.append_text`
            // reading the file it appends to.
            "fs_open" | "fs_create" | "fs_open_mode" => {
                let Some(path) = path_arg(0) else {
                    return self.refuse("this fs call shape", span);
                };
                let mode = match name {
                    "fs_open" => 0,
                    "fs_create" => 1,
                    _ => match int_arg(1) {
                        Some(m) => m,
                        None => return self.refuse("this fs call shape", span),
                    },
                };
                // Decided before the filesystem is touched, and
                // `invalid` is only in `fs_open_mode`'s row: the
                // 1-argument spellings cannot reach it.
                let Some(opts) = fs_open_options(mode) else {
                    return Ok(tag("invalid"));
                };
                let declared: &[&str] = match name {
                    "fs_open" => &["not_found", "denied", "io"],
                    "fs_create" => &["denied", "io"],
                    _ => &["not_found", "denied", "exists", "invalid", "io"],
                };
                match opts.open(&path) {
                    // s254 (`[os.fs.open.nofollow]`): a final link refused
                    // under the bit is `invalid`, the runtime's
                    // `open_code`.
                    Err(e) if fs_open_flag_refused(&e, mode) => {
                        fs_host_error(&e);
                        Ok(tag("invalid"))
                    }
                    Err(e) => Ok(tag(&errtag(&e, declared))),
                    Ok(f) => {
                        // s199 (#424, `[os.fs.std]`): 0, 1 and 2 are the
                        // standard streams, so the first open is 3 —
                        // `wolf_rt::fs::FIRST_HANDLE`, the same table.
                        if self.files.len() < FS_FIRST_HANDLE {
                            self.files.resize_with(FS_FIRST_HANDLE, || None);
                        }
                        let fd = self.files.len() as i64;
                        self.files.push(Some(f));
                        Ok(Flow::Val(Value::Int(fd)))
                    }
                }
            }
            "fs_read" => {
                let (Some(fd), Some(max)) = (int_arg(0), int_arg(1)) else {
                    return self.refuse("this fs call shape", span);
                };
                // s200 (#405, `[os.fs.std]`): 0, 1 and 2 are the
                // standard streams ([`Self::std_read`]).
                if fs_is_std(fd) {
                    if max <= 0 {
                        return Ok(Flow::Val(Value::owned_text(String::new())));
                    }
                    return match self.std_read(fd, (max as u64).min(1 << 20) as usize) {
                        None => Ok(tag("io")),
                        Some(Err(e)) => Ok(tag(&errtag(&e, &["io"]))),
                        Some(Ok(buf)) if buf.is_empty() => Ok(tag("eof")),
                        Some(Ok(buf)) => {
                            self.charge_mem(buf.len() as u64)?;
                            match String::from_utf8(buf) {
                                Ok(s) => Ok(Flow::Val(Value::owned_text(s))),
                                Err(_) => Ok(tag("utf8")),
                            }
                        }
                    };
                }
                let Some(Some(f)) = usize::try_from(fd).ok().and_then(|i| self.files.get_mut(i))
                else {
                    return Ok(tag("io"));
                };
                if max <= 0 {
                    return Ok(Flow::Val(Value::owned_text(String::new())));
                }
                let mut buf = vec![0u8; (max as u64).min(1 << 20) as usize];
                match f.read(&mut buf) {
                    Err(e) => Ok(tag(&errtag(&e, &["io"]))),
                    Ok(0) => Ok(tag("eof")),
                    Ok(n) => {
                        buf.truncate(n);
                        self.charge_mem(n as u64)?;
                        match String::from_utf8(buf) {
                            Ok(s) => Ok(Flow::Val(Value::owned_text(s))),
                            Err(_) => Ok(tag("utf8")),
                        }
                    }
                }
            }
            "fs_write" => {
                let (Some(fd), Some(s)) = (int_arg(0), str_arg(1)) else {
                    return self.refuse("this fs call shape", span);
                };
                // s200 (#405, `[os.fs.std]`): [`Self::std_write`].
                if fs_is_std(fd) {
                    return match self.std_write(fd, s.as_bytes()) {
                        None => Ok(tag("io")),
                        Some(Err(e)) => Ok(tag(&errtag(&e, &["io"]))),
                        Some(Ok(())) => Ok(Flow::Val(Value::Unit)),
                    };
                }
                let Some(Some(f)) = usize::try_from(fd).ok().and_then(|i| self.files.get_mut(i))
                else {
                    return Ok(tag("io"));
                };
                match f.write_all(s.as_bytes()) {
                    Err(e) => Ok(tag(&errtag(&e, &["io"]))),
                    Ok(()) => Ok(Flow::Val(Value::Unit)),
                }
            }
            "fs_close" => {
                let Some(fd) = int_arg(0) else {
                    return self.refuse("this fs call shape", span);
                };
                let Some(file) = usize::try_from(fd)
                    .ok()
                    .and_then(|i| self.files.get_mut(i))
                    .and_then(Option::take)
                else {
                    return Ok(tag("io")); // a double close, or forged
                };
                // s290 (`[os.ready.set]`): it leaves every set.
                self.ready_forget(false, fd);
                // wolf-lang#1399: the host's close, with its answer.
                match close_reporting(file) {
                    Ok(()) => Ok(Flow::Val(Value::Unit)),
                    Err(e) => Ok(tag(&errtag(&e, &["io"]))),
                }
            }
            "fs_remove" => {
                let Some(path) = path_arg(0) else {
                    return self.refuse("this fs call shape", span);
                };
                match std::fs::remove_file(&path) {
                    Err(e) => Ok(tag(&errtag(&e, &["not_found", "denied", "io"]))),
                    Ok(()) => Ok(Flow::Val(Value::Unit)),
                }
            }
            "fs_exists" => {
                let Some(path) = path_arg(0) else {
                    return self.refuse("this fs call shape", span);
                };
                Ok(Flow::Val(Value::Bool(std::path::Path::new(&path).exists())))
            }
            // --------------------------------- s90 (#51): bytes --
            "fs_read_bytes" => {
                let Some(path) = path_arg(0) else {
                    return self.refuse("this fs call shape", span);
                };
                match std::fs::read(&path) {
                    Err(e) => Ok(tag(&errtag(&e, &["not_found", "denied", "io"]))),
                    Ok(bytes) => {
                        self.charge_mem(bytes.len() as u64)?;
                        // No UTF-8 gate: bytes are bytes. This is the
                        // entry `copy_file` should always have had.
                        Ok(Flow::Val(self.byte_list_value(&bytes, span)?))
                    }
                }
            }
            "fs_write_bytes" => {
                let Some(path) = path_arg(0) else {
                    return self.refuse("this fs call shape", span);
                };
                let bytes = match self.bytes_of(argv.get(1)) {
                    None => return self.refuse("this fs call shape", span),
                    Some(Err(())) => return Ok(tag("invalid")),
                    Some(Ok(b)) => b,
                };
                match std::fs::write(&path, &bytes) {
                    Err(e) => Ok(tag(&errtag(&e, &["not_found", "denied", "io"]))),
                    Ok(()) => Ok(Flow::Val(Value::Unit)),
                }
            }
            "fs_read_chunk" => {
                let (Some(fd), Some(max)) = (int_arg(0), int_arg(1)) else {
                    return self.refuse("this fs call shape", span);
                };
                // The HANDLE before the size, `fs_read`'s order: a
                // forged fd is `io` whatever `max` says. (The native
                // shim checks in the same order — s90 aligned the two
                // after finding `fs_read` disagreed with itself
                // across the lanes at `max <= 0`.)
                // s200 (#405, `[os.fs.std]`): 0, 1 and 2 are the
                // standard streams ([`Self::std_read`]).
                if fs_is_std(fd) {
                    if max <= 0 {
                        return Ok(Flow::Val(self.byte_list_value(&[], span)?));
                    }
                    return match self.std_read(fd, (max as u64).min(1 << 20) as usize) {
                        None => Ok(tag("io")),
                        Some(Err(e)) => Ok(tag(&errtag(&e, &["io"]))),
                        Some(Ok(buf)) if buf.is_empty() => Ok(tag("eof")),
                        Some(Ok(buf)) => {
                            self.charge_mem(buf.len() as u64)?;
                            Ok(Flow::Val(self.byte_list_value(&buf, span)?))
                        }
                    };
                }
                if !self.fd_open(fd) {
                    return Ok(tag("io"));
                }
                if max <= 0 {
                    return Ok(Flow::Val(self.byte_list_value(&[], span)?));
                }
                let Some(Some(f)) = usize::try_from(fd).ok().and_then(|i| self.files.get_mut(i))
                else {
                    return Ok(tag("io"));
                };
                // The `fs_read` clamp, byte for byte — the only
                // difference is that a boundary here cannot land
                // inside a code point.
                let mut buf = vec![0u8; (max as u64).min(1 << 20) as usize];
                match f.read(&mut buf) {
                    Err(e) => Ok(tag(&errtag(&e, &["io"]))),
                    Ok(0) => Ok(tag("eof")),
                    Ok(n) => {
                        buf.truncate(n);
                        self.charge_mem(n as u64)?;
                        Ok(Flow::Val(self.byte_list_value(&buf, span)?))
                    }
                }
            }
            "fs_write_chunk" => {
                let Some(fd) = int_arg(0) else {
                    return self.refuse("this fs call shape", span);
                };
                let bytes = match self.bytes_of(argv.get(1)) {
                    None => return self.refuse("this fs call shape", span),
                    Some(Err(())) => return Ok(tag("invalid")),
                    Some(Ok(b)) => b,
                };
                // s200 (#405, `[os.fs.std]`): [`Self::std_write`].
                if fs_is_std(fd) {
                    return match self.std_write(fd, &bytes) {
                        None => Ok(tag("io")),
                        Some(Err(e)) => Ok(tag(&errtag(&e, &["io"]))),
                        Some(Ok(())) => Ok(Flow::Val(Value::Unit)),
                    };
                }
                let Some(Some(f)) = usize::try_from(fd).ok().and_then(|i| self.files.get_mut(i))
                else {
                    return Ok(tag("io"));
                };
                match f.write_all(&bytes) {
                    Err(e) => Ok(tag(&errtag(&e, &["io"]))),
                    Ok(()) => Ok(Flow::Val(Value::Unit)),
                }
            }
            // ---------------------------- s90 (#51): directories --
            "fs_read_dir" => {
                let Some(path) = path_arg(0) else {
                    return self.refuse("this fs call shape", span);
                };
                let entries = match std::fs::read_dir(&path) {
                    Err(e) => return Ok(tag(&errtag(&e, &["not_found", "denied", "io"]))),
                    Ok(rd) => rd,
                };
                let mut names: Vec<String> = Vec::new();
                for entry in entries {
                    match entry {
                        Err(e) => return Ok(tag(&errtag(&e, &["not_found", "denied", "io"]))),
                        Ok(e) => match e.file_name().into_string() {
                            Ok(n) => names.push(n),
                            // A name this str tier cannot hold fails
                            // the listing rather than vanishing from
                            // it (see `wolf_rt::fs`'s decision note).
                            Err(_) => return Ok(tag("utf8")),
                        },
                    }
                }
                // SORTED — the decision, in both lanes, for the same
                // reason: filesystem order is not a property a test
                // can depend on.
                names.sort();
                self.charge_mem(names.iter().map(|n| n.len() as u64).sum())?;
                let items: Vec<Value> = names.into_iter().map(Value::owned_text).collect();
                let id = self.mint_list(items, span)?;
                Ok(Flow::Val(Value::List(id)))
            }
            "fs_create_dir" | "fs_create_dir_all" => {
                let Some(path) = path_arg(0) else {
                    return self.refuse("this fs call shape", span);
                };
                let (r, declared): (_, &[&str]) = if name == "fs_create_dir" {
                    (
                        std::fs::create_dir(&path),
                        &["exists", "not_found", "denied", "io"],
                    )
                } else {
                    (std::fs::create_dir_all(&path), &["denied", "io"])
                };
                match r {
                    Err(e) => Ok(tag(&errtag(&e, declared))),
                    Ok(()) => Ok(Flow::Val(Value::Unit)),
                }
            }
            "fs_remove_dir" | "fs_remove_dir_all" => {
                let Some(path) = path_arg(0) else {
                    return self.refuse("this fs call shape", span);
                };
                let r = if name == "fs_remove_dir" {
                    std::fs::remove_dir(&path)
                } else {
                    std::fs::remove_dir_all(&path)
                };
                match r {
                    Err(e) => Ok(tag(&errtag(&e, &["not_found", "denied", "io"]))),
                    Ok(()) => Ok(Flow::Val(Value::Unit)),
                }
            }
            // -------------------------------- s90 (#51): rename --
            "fs_rename" => {
                let (Some(from), Some(to)) = (path_arg(0), path_arg(1)) else {
                    return self.refuse("this fs call shape", span);
                };
                match std::fs::rename(&from, &to) {
                    Err(e) => Ok(tag(&errtag(
                        &e,
                        &["not_found", "denied", "cross_device", "exists", "io"],
                    ))),
                    Ok(()) => Ok(Flow::Val(Value::Unit)),
                }
            }
            // ------------------------------ s90 (#51): metadata --
            "fs_is_file" | "fs_is_dir" => {
                let Some(path) = path_arg(0) else {
                    return self.refuse("this fs call shape", span);
                };
                // TOTAL like `fs_exists`: an unreadable path is
                // neither, and never a row.
                let md = std::fs::metadata(&path);
                let yes = md
                    .map(|m| {
                        if name == "fs_is_file" {
                            m.is_file()
                        } else {
                            m.is_dir()
                        }
                    })
                    .unwrap_or(false);
                Ok(Flow::Val(Value::Bool(yes)))
            }
            "fs_size" | "fs_modified_ms" => {
                let Some(path) = path_arg(0) else {
                    return self.refuse("this fs call shape", span);
                };
                let md = match std::fs::metadata(&path) {
                    Err(e) => return Ok(tag(&errtag(&e, &["not_found", "denied", "io"]))),
                    Ok(m) => m,
                };
                let v = if name == "fs_size" {
                    i64::try_from(md.len()).ok()
                } else {
                    md.modified().ok().and_then(unix_ms)
                };
                match v {
                    Some(n) => Ok(Flow::Val(Value::Int(n))),
                    None => Ok(tag("io")),
                }
            }
            // s142 (#261, `[os.fs.fstat]`): `fs_fstat(fd) -> List[int]
            // ! {not_found, denied, io}` — `[kind, size, modified_ms]`
            // from ONE `metadata()` on the handle (kind 0 file, 1
            // directory, 2 anything else). A closed or forged handle
            // is `io`, the family's rule; a size or a time outside
            // `i64` is `io`, `fs_size`/`fs_modified_ms`'s rule.
            "fs_fstat" => {
                let Some(fd) = int_arg(0) else {
                    return self.refuse("this fs call shape", span);
                };
                // s199 (#424): 0, 1 and 2 are the standard streams.
                let Some(f) = self.fs_handle(fd) else {
                    return Ok(tag("io"));
                };
                let md = match f.metadata() {
                    Err(e) => return Ok(tag(&errtag(&e, &["not_found", "denied", "io"]))),
                    Ok(m) => m,
                };
                // windows: a handle that is not a disk file is `kind` 2
                // whatever std's metadata calls it (`fs_is_disk`).
                let kind = if md.is_file() && fs_is_disk(&f) {
                    0
                } else if md.is_dir() {
                    1
                } else {
                    2
                };
                let (Ok(size), Some(ms)) = (
                    i64::try_from(md.len()),
                    md.modified().ok().and_then(unix_ms),
                ) else {
                    return Ok(tag("io"));
                };
                let items = vec![Value::Int(kind), Value::Int(size), Value::Int(ms)];
                self.charge_mem(24)?;
                let id = self.mint_list(items, span)?;
                Ok(Flow::Val(Value::List(id)))
            }
            // s218 (#625, #536, `[os.fs.stat]`): the 20-word record by
            // path from ONE host call — `fs_stat` follows a final link,
            // `fs_lstat` answers the link itself. `wolf_rt::fs`'s
            // `__wolf_rt_fs_stat_record`, word for word
            // (`fs_stat_record`, below).
            // s272 (#686, `[os.fs.statfs]`): the twelve words of the file system
            // that holds a path, the path resolved against the machine's own
            // working directory — `wolf_rt::statfs::record`, word for word
            // (`checked_surface::statfs_record`).
            "fs_statfs" => {
                let Some(path) = path_arg(0) else {
                    return self.refuse("this fs call shape", span);
                };
                let rec = match checked_surface::statfs_record(&path) {
                    Err(e) => return Ok(tag(&errtag(&e, &["not_found", "denied", "io"]))),
                    Ok(r) => r,
                };
                self.charge_mem(8 * rec.len() as u64)?;
                let items: Vec<Value> = rec.into_iter().map(Value::Int).collect();
                let id = self.mint_list(items, span)?;
                Ok(Flow::Val(Value::List(id)))
            }
            "fs_stat" | "fs_lstat" => {
                let Some(path) = path_arg(0) else {
                    return self.refuse("this fs call shape", span);
                };
                let md = if name == "fs_lstat" {
                    std::fs::symlink_metadata(&path)
                } else {
                    std::fs::metadata(&path)
                };
                let md = match md {
                    Err(e) => return Ok(tag(&errtag(&e, &["not_found", "denied", "io"]))),
                    Ok(m) => m,
                };
                let Some(rec) = fs_stat_record(&md) else {
                    return Ok(tag("io"));
                };
                self.charge_mem(8 * rec.len() as u64)?;
                let items: Vec<Value> = rec.into_iter().map(Value::Int).collect();
                let id = self.mint_list(items, span)?;
                Ok(Flow::Val(Value::List(id)))
            }
            // s218 (#625, `[os.fs.readlink]`): the target's bytes as the
            // host stored them; a path that is not a link is `invalid`.
            "fs_read_link" => {
                let Some(path) = path_arg(0) else {
                    return self.refuse("this fs call shape", span);
                };
                match std::fs::read_link(&path) {
                    Err(e) if fs_not_a_link(&e) => {
                        fs_host_error(&e);
                        Ok(tag("invalid"))
                    }
                    Err(e) => Ok(tag(&errtag(&e, &["not_found", "denied", "invalid", "io"]))),
                    Ok(t) => {
                        let bytes = t.as_os_str().as_encoded_bytes().to_vec();
                        self.charge_mem(bytes.len() as u64)?;
                        Ok(Flow::Val(self.byte_list_value(&bytes, span)?))
                    }
                }
            }
            // s218 (#626, `[os.fs.readdir]`): the directory in the
            // host's order — NOT sorted, unlike `fs_read_dir` — each
            // entry `[kind] ++ name bytes`, a non-UTF-8 name included.
            "fs_read_dir_entries" => {
                let Some(path) = path_arg(0) else {
                    return self.refuse("this fs call shape", span);
                };
                let entries = match std::fs::read_dir(&path) {
                    Err(e) => return Ok(tag(&errtag(&e, &["not_found", "denied", "io"]))),
                    Ok(rd) => rd,
                };
                let mut rows: Vec<Vec<u8>> = Vec::new();
                for entry in entries {
                    let e = match entry {
                        Err(e) => return Ok(tag(&errtag(&e, &["not_found", "denied", "io"]))),
                        Ok(e) => e,
                    };
                    let kind = e.file_type().map_or(2, fs_stat_kind);
                    let name = e.file_name();
                    let mut row = vec![kind as u8];
                    row.extend_from_slice(name.as_encoded_bytes());
                    rows.push(row);
                }
                self.charge_mem(rows.iter().map(|r| r.len() as u64).sum())?;
                let mut items = Vec::with_capacity(rows.len());
                for row in &rows {
                    items.push(self.byte_list_value(row, span)?);
                }
                let id = self.mint_list(items, span)?;
                Ok(Flow::Val(Value::List(id)))
            }
            // s230 (wolf-lang#346, `[os.fs.mode]`): `chmod` by path,
            // following a final link — `wolf_rt::fs_change`'s call, in
            // its order: shape, host, the host's one call.
            "fs_set_mode" => {
                let (Some(path), Some(mode)) = (path_arg(0), int_arg(1)) else {
                    return self.refuse("this fs call shape", span);
                };
                if !(0..=0o7777).contains(&mode) {
                    return Ok(tag("invalid"));
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt as _;
                    let perm = std::fs::Permissions::from_mode(mode as u32);
                    match std::fs::set_permissions(&path, perm) {
                        Err(e) => Ok(tag(&errtag(&e, &["not_found", "denied", "io"]))),
                        Ok(()) => Ok(Flow::Val(Value::Unit)),
                    }
                }
                #[cfg(not(unix))]
                {
                    let _ = path;
                    Ok(tag("unsupported"))
                }
            }
            // s230 (wolf-lang#346, `[os.fs.create.mode]`): the open with
            // a creation's permission bits. The open mode is judged
            // first, then the bits, then the host.
            "fs_open_perm" => {
                let (Some(path), Some(open), Some(mode)) = (path_arg(0), int_arg(1), int_arg(2))
                else {
                    return self.refuse("this fs call shape", span);
                };
                let Some(opts) = fs_open_options(open) else {
                    return Ok(tag("invalid"));
                };
                if !(0..=0o777).contains(&mode) {
                    return Ok(tag("invalid"));
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::OpenOptionsExt as _;
                    let mut opts = opts;
                    match opts.mode(mode as u32).open(&path) {
                        Err(e) if fs_open_flag_refused(&e, open) => {
                            fs_host_error(&e);
                            Ok(tag("invalid"))
                        }
                        Err(e) => Ok(tag(&errtag(&e, &["not_found", "denied", "exists", "io"]))),
                        Ok(f) => {
                            if self.files.len() < FS_FIRST_HANDLE {
                                self.files.resize_with(FS_FIRST_HANDLE, || None);
                            }
                            let fd = self.files.len() as i64;
                            self.files.push(Some(f));
                            Ok(Flow::Val(Value::Int(fd)))
                        }
                    }
                }
                #[cfg(not(unix))]
                {
                    let _ = (path, opts);
                    Ok(tag("unsupported"))
                }
            }
            "fs_create_dir_mode" => {
                let (Some(path), Some(mode)) = (path_arg(0), int_arg(1)) else {
                    return self.refuse("this fs call shape", span);
                };
                if !(0..=0o777).contains(&mode) {
                    return Ok(tag("invalid"));
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::DirBuilderExt as _;
                    match std::fs::DirBuilder::new().mode(mode as u32).create(&path) {
                        Err(e) => Ok(tag(&errtag(&e, &["not_found", "denied", "exists", "io"]))),
                        Ok(()) => Ok(Flow::Val(Value::Unit)),
                    }
                }
                #[cfg(not(unix))]
                {
                    let _ = path;
                    Ok(tag("unsupported"))
                }
            }
            // s230 (wolf-lang#698, `[os.fs.symlink]`): the target is
            // stored VERBATIM — it is not a path this machine resolves,
            // so the machine-local directory joins only `path`.
            "fs_symlink" => {
                let (Some(target), Some(path)) = (str_arg(0), path_arg(1)) else {
                    return self.refuse("this fs call shape", span);
                };
                if target.is_empty() {
                    return Ok(tag("invalid"));
                }
                #[cfg(unix)]
                {
                    match std::os::unix::fs::symlink(&target, &path) {
                        Err(e) => Ok(tag(&errtag(&e, &["not_found", "denied", "exists", "io"]))),
                        Ok(()) => Ok(Flow::Val(Value::Unit)),
                    }
                }
                #[cfg(not(unix))]
                {
                    let _ = path;
                    Ok(tag("unsupported"))
                }
            }
            // s230 (wolf-lang#699, `[os.fs.link]`): a second name;
            // `linkat` with no flag, so a final link is not followed.
            "fs_link" => {
                let (Some(existing), Some(path)) = (path_arg(0), path_arg(1)) else {
                    return self.refuse("this fs call shape", span);
                };
                match std::fs::hard_link(&existing, &path) {
                    Err(e) => Ok(tag(&errtag(
                        &e,
                        &["not_found", "denied", "exists", "cross_device", "io"],
                    ))),
                    Ok(()) => Ok(Flow::Val(Value::Unit)),
                }
            }
            // s230 (wolf-lang#700, `[os.fs.times]`): one `utimensat`.
            "fs_set_times" => {
                let (Some(path), Some(a_s), Some(a_ns), Some(m_s), Some(m_ns)) =
                    (path_arg(0), int_arg(1), int_arg(2), int_arg(3), int_arg(4))
                else {
                    return self.refuse("this fs call shape", span);
                };
                let Some(Value::Bool(follow)) = argv.get(5) else {
                    return self.refuse("this fs call shape", span);
                };
                let (Some(a), Some(m)) = (fs_time_arg(a_s, a_ns), fs_time_arg(m_s, m_ns)) else {
                    return Ok(tag("invalid"));
                };
                match fs_set_times(&path, a, m, *follow) {
                    Err(e) => Ok(tag(&errtag(&e, &["not_found", "denied", "io"]))),
                    Ok(()) => Ok(Flow::Val(Value::Unit)),
                }
            }
            // s236 (wolf-lang#701, `[os.fs.owner]`): one `fchownat` —
            // `wolf_rt::ids`'s call, in its order: the shape of the two
            // ids, then the host, then the call. The host's `EINVAL`
            // (an id with no mapping in this user namespace) is
            // `invalid`.
            "fs_set_owner" => {
                let (Some(path), Some(uid), Some(gid)) = (path_arg(0), int_arg(1), int_arg(2))
                else {
                    return self.refuse("this fs call shape", span);
                };
                let Some(Value::Bool(follow)) = argv.get(3) else {
                    return self.refuse("this fs call shape", span);
                };
                let (Some(u), Some(g)) = (checked_ids::owner_arg(uid), checked_ids::owner_arg(gid))
                else {
                    return Ok(tag("invalid"));
                };
                #[cfg(unix)]
                {
                    match checked_ids::set_owner(&path, u, g, *follow) {
                        Err(e) => {
                            let t = errtag(&e, &["not_found", "denied", "io"]);
                            Ok(tag(if checked_ids::no_such_id(&e) {
                                "invalid"
                            } else {
                                &t
                            }))
                        }
                        Ok(()) => Ok(Flow::Val(Value::Unit)),
                    }
                }
                #[cfg(not(unix))]
                {
                    let _ = (path, u, g, follow);
                    Ok(tag("unsupported"))
                }
            }
            // s236 (`[os.fs.owner]`): the same change on a handle —
            // `fchown`; a closed or forged handle is `io`.
            "fs_set_owner_fd" => {
                let (Some(fd), Some(uid), Some(gid)) = (int_arg(0), int_arg(1), int_arg(2)) else {
                    return self.refuse("this fs call shape", span);
                };
                let (Some(u), Some(g)) = (checked_ids::owner_arg(uid), checked_ids::owner_arg(gid))
                else {
                    return Ok(tag("invalid"));
                };
                #[cfg(unix)]
                {
                    let Some(f) = self.fs_handle(fd) else {
                        return Ok(tag("io"));
                    };
                    match checked_ids::set_owner_fd(&f, u, g) {
                        Err(e) => {
                            let t = errtag(&e, &["denied", "io"]);
                            Ok(tag(if checked_ids::no_such_id(&e) {
                                "invalid"
                            } else {
                                &t
                            }))
                        }
                        Ok(()) => Ok(Flow::Val(Value::Unit)),
                    }
                }
                #[cfg(not(unix))]
                {
                    let _ = (fd, u, g);
                    Ok(tag("unsupported"))
                }
            }
            // s248 (wolf-lang#796, `[os.fs.sync]`): the bytes of the file
            // behind a handle on the disk — the host's own sync, as the
            // runtime (`File::sync_all`) — every refusal `io`.
            // s253 (wolf-lang#815, `[os.proc.adopt]`): a descriptor the
            // `wolf` process inherited — it is the process the program runs
            // as — made a handle of this machine's table, as the runtime
            // does: 0..2 and a number past i32 `invalid`; one not open, or
            // close-on-exec (every descriptor this process made, and one
            // adopted before), `io`; then marked close-on-exec and owned by
            // the handle. Windows `unsupported` after the shape.
            "fs_adopt" => {
                let Some(fd) = int_arg(0) else {
                    return self.refuse("this fs call shape", span);
                };
                if fd < FS_FIRST_HANDLE as i64 || fd > i64::from(i32::MAX) {
                    return Ok(tag("invalid"));
                }
                #[cfg(unix)]
                {
                    use std::os::fd::FromRawFd as _;
                    let raw = fd as std::os::fd::RawFd;
                    // SAFETY: F_GETFD reads the descriptor's flags.
                    let flags = unsafe { libc::fcntl(raw, libc::F_GETFD) };
                    if flags < 0 {
                        fs_host_error(&std::io::Error::last_os_error());
                        return Ok(tag("io"));
                    }
                    if flags & libc::FD_CLOEXEC != 0 {
                        return Ok(tag("io"));
                    }
                    // SAFETY: F_SETFD on a descriptor the kernel just said is
                    // open.
                    if unsafe { libc::fcntl(raw, libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0 {
                        fs_host_error(&std::io::Error::last_os_error());
                        return Ok(tag("io"));
                    }
                    // SAFETY: an open descriptor nothing in this process held
                    // (it was not close-on-exec until the line above); the
                    // table becomes its one owner.
                    let f = unsafe { std::fs::File::from_raw_fd(raw) };
                    if self.files.len() < FS_FIRST_HANDLE {
                        self.files.resize_with(FS_FIRST_HANDLE, || None);
                    }
                    let h = self.files.len() as i64;
                    self.files.push(Some(f));
                    Ok(Flow::Val(Value::Int(h)))
                }
                #[cfg(not(unix))]
                {
                    Ok(tag("unsupported"))
                }
            }
            "fs_sync" => {
                let Some(fd) = int_arg(0) else {
                    return self.refuse("this fs call shape", span);
                };
                let Some(f) = self.fs_handle(fd) else {
                    return Ok(tag("io"));
                };
                match f.sync_all() {
                    Err(e) => Ok(tag(&errtag(&e, &["io"]))),
                    Ok(()) => Ok(Flow::Val(Value::Unit)),
                }
            }
            // s248 (`[os.fs.sync]`): a directory's entries on the disk, its
            // path against the machine's own working directory; a name
            // that is no directory `invalid`; windows `unsupported` by name.
            "fs_sync_dir" => {
                let Some(path) = path_arg(0) else {
                    return self.refuse("this fs call shape", span);
                };
                #[cfg(unix)]
                {
                    use std::os::unix::fs::OpenOptionsExt as _;
                    let opened = std::fs::OpenOptions::new()
                        .read(true)
                        .custom_flags(libc::O_DIRECTORY | libc::O_CLOEXEC)
                        .open(&path);
                    let d = match opened {
                        Ok(d) => d,
                        Err(e) if e.raw_os_error() == Some(libc::ENOTDIR) => {
                            fs_host_error(&e);
                            return Ok(tag("invalid"));
                        }
                        Err(e) => {
                            return Ok(tag(&errtag(&e, &["not_found", "denied", "io"])));
                        }
                    };
                    match d.sync_all() {
                        Err(e) => Ok(tag(&errtag(&e, &["io"]))),
                        Ok(()) => Ok(Flow::Val(Value::Unit)),
                    }
                }
                #[cfg(not(unix))]
                {
                    let _ = path;
                    Ok(tag("unsupported"))
                }
            }
            // s248 (wolf-lang#797, `[os.fs.realpath]`): the canonical path,
            // as realpath(3) resolves it, a relative path against the
            // machine's own working directory; a missing name (a dangling
            // link too) `not_found`, every other refusal and an answer that
            // is not UTF-8 `io`.
            "fs_realpath" => {
                let Some(path) = path_arg(0) else {
                    return self.refuse("this fs call shape", span);
                };
                match std::fs::canonicalize(&path) {
                    Err(e) => Ok(tag(&errtag(&e, &["not_found", "io"]))),
                    Ok(p) => match p.to_str() {
                        None => Ok(tag("io")),
                        Some(s) => {
                            self.charge_mem(s.len() as u64)?;
                            Ok(Flow::Val(Value::owned_text(s)))
                        }
                    },
                }
            }
            // s254 (wolf-lang#820, `[os.fs.access]`): access(2) with the
            // real ids, the path against the machine's own working
            // directory; the runtime's rows, mode first; windows
            // `unsupported` by name.
            "fs_access" => {
                let (Some(path), Some(mode)) = (path_arg(0), int_arg(1)) else {
                    return self.refuse("this fs call shape", span);
                };
                if !(0..=7).contains(&mode) {
                    return Ok(tag("invalid"));
                }
                #[cfg(unix)]
                {
                    let Ok(c) = std::ffi::CString::new(path) else {
                        return Ok(tag("io"));
                    };
                    let mut want = 0;
                    if mode & 4 != 0 {
                        want |= libc::R_OK;
                    }
                    if mode & 2 != 0 {
                        want |= libc::W_OK;
                    }
                    if mode & 1 != 0 {
                        want |= libc::X_OK;
                    }
                    if mode == 0 {
                        want = libc::F_OK;
                    }
                    // SAFETY: a NUL-terminated path this arm owns.
                    if unsafe { libc::access(c.as_ptr(), want) } == 0 {
                        return Ok(Flow::Val(Value::Unit));
                    }
                    let e = std::io::Error::last_os_error();
                    fs_host_error(&e);
                    Ok(tag(match e.raw_os_error() {
                        Some(libc::EACCES | libc::EPERM | libc::EROFS | libc::ETXTBSY) => "denied",
                        Some(libc::ENOENT) => "not_found",
                        _ => "io",
                    }))
                }
                #[cfg(not(unix))]
                {
                    let _ = path;
                    Ok(tag("unsupported"))
                }
            }
            // s254 (#820, `[os.fs.lock]`): the advisory lock on the file
            // behind a handle, tried once — Rust's `File::try_lock` family,
            // as the runtime: `busy` with the host's `EWOULDBLOCK`, `ENOSYS`
            // and `EOPNOTSUPP` `unsupported`; the kind first.
            "fs_lock" | "fs_unlock" => {
                let Some(fd) = int_arg(0) else {
                    return self.refuse("this fs call shape", span);
                };
                let kind = if name == "fs_lock" {
                    match int_arg(1) {
                        Some(k @ (1 | 2)) => k,
                        Some(_) => return Ok(tag("invalid")),
                        None => return self.refuse("this fs call shape", span),
                    }
                } else {
                    0
                };
                let Some(f) = self.fs_handle(fd) else {
                    return Ok(tag("io"));
                };
                let lock_tag = |e: &std::io::Error| -> &'static str {
                    fs_host_error(e);
                    #[cfg(unix)]
                    if matches!(e.raw_os_error(), Some(libc::ENOSYS | libc::EOPNOTSUPP)) {
                        return "unsupported";
                    }
                    "io"
                };
                let r = match kind {
                    0 => match f.unlock() {
                        Ok(()) => Ok(()),
                        Err(e) if cfg!(windows) && e.raw_os_error() == Some(158) => Ok(()),
                        Err(e) => Err(lock_tag(&e)),
                    },
                    k => match if k == 1 {
                        f.try_lock_shared()
                    } else {
                        f.try_lock()
                    } {
                        Ok(()) => Ok(()),
                        Err(std::fs::TryLockError::WouldBlock) => {
                            #[cfg(unix)]
                            let n = i64::from(libc::EWOULDBLOCK);
                            #[cfg(not(unix))]
                            let n = 33;
                            FS_HOST_ERROR.with(|c| c.set(n));
                            Err("busy")
                        }
                        Err(std::fs::TryLockError::Error(e)) => Err(lock_tag(&e)),
                    },
                };
                match r {
                    Ok(()) => Ok(Flow::Val(Value::Unit)),
                    Err(t) => Ok(tag(t)),
                }
            }
            // s254 (#820, `[os.fs.fstat.record]`): `fs_stat`'s twenty words
            // from the handle's one metadata read (`fs_stat_record`); a
            // handle that is no disk file is kind 2 on windows; every
            // refusal `io`.
            "fs_fstat_record" => {
                let Some(fd) = int_arg(0) else {
                    return self.refuse("this fs call shape", span);
                };
                let Some(f) = self.fs_handle(fd) else {
                    return Ok(tag("io"));
                };
                let md = match f.metadata() {
                    Err(e) => return Ok(tag(&errtag(&e, &["io"]))),
                    Ok(m) => m,
                };
                let disk = fs_is_disk(&f);
                drop(f);
                let Some(mut rec) = fs_stat_record(&md) else {
                    return Ok(tag("io"));
                };
                if !disk && rec[0] == 0 {
                    rec[0] = 2;
                }
                self.charge_mem(8 * rec.len() as u64)?;
                let items: Vec<Value> = rec.into_iter().map(Value::Int).collect();
                let id = self.mint_list(items, span)?;
                Ok(Flow::Val(Value::List(id)))
            }
            // s277 (#707, `[os.fs.at.open]`): `openat` relative to a held
            // directory — `wolf_rt::fs_at`'s call, in its order: the open
            // word, the permission, the name, the host. The open may park
            // (a fifo, no writer), as `fs_open_mode`'s may here.
            "fs_open_at" => {
                let (Some(dir), Some(nm), Some(open), Some(perm)) =
                    (int_arg(0), str_arg(1), int_arg(2), int_arg(3))
                else {
                    return self.refuse("this fs call shape", span);
                };
                let Some(word) = checked_at::open_word(open) else {
                    return Ok(tag("invalid"));
                };
                if !(0..=0o777).contains(&perm) || !checked_at::name_ok(&nm) {
                    return Ok(tag("invalid"));
                }
                #[cfg(unix)]
                {
                    use std::os::fd::AsRawFd as _;
                    let Ok(c) = std::ffi::CString::new(nm) else {
                        return Ok(tag("io"));
                    };
                    let r = {
                        let Some(d) = self.fs_handle(dir) else {
                            return Ok(tag("io"));
                        };
                        checked_at::open_at(d.as_raw_fd(), &c, word, perm)
                    };
                    match r {
                        Err(e) if fs_open_flag_refused(&e, open) => {
                            fs_host_error(&e);
                            Ok(tag("invalid"))
                        }
                        Err(e) => Ok(tag(&at_errtag(
                            &e,
                            &["not_found", "denied", "exists", "io"],
                        ))),
                        Ok(f) => {
                            if self.files.len() < FS_FIRST_HANDLE {
                                self.files.resize_with(FS_FIRST_HANDLE, || None);
                            }
                            let fd = self.files.len() as i64;
                            self.files.push(Some(f));
                            Ok(Flow::Val(Value::Int(fd)))
                        }
                    }
                }
                #[cfg(not(unix))]
                {
                    let _ = (dir, word);
                    Ok(tag("unsupported"))
                }
            }
            // s277 (#707, `[os.fs.at.stat]`, `[os.fs.at.lstat]`): the record
            // of a name relative to a held directory — `statx` on linux,
            // `fstatat` elsewhere, the runtime's words.
            "fs_stat_at" | "fs_lstat_at" => {
                let (Some(dir), Some(nm)) = (int_arg(0), str_arg(1)) else {
                    return self.refuse("this fs call shape", span);
                };
                if !checked_at::name_ok(&nm) {
                    return Ok(tag("invalid"));
                }
                #[cfg(unix)]
                {
                    use std::os::fd::AsRawFd as _;
                    let Ok(c) = std::ffi::CString::new(nm) else {
                        return Ok(tag("io"));
                    };
                    let r = {
                        let Some(d) = self.fs_handle(dir) else {
                            return Ok(tag("io"));
                        };
                        checked_at::stat_words(d.as_raw_fd(), &c, name == "fs_stat_at")
                    };
                    let w = match r {
                        Err(e) => return Ok(tag(&at_errtag(&e, &["not_found", "denied", "io"]))),
                        Ok(w) => w,
                    };
                    let Some(rec) = checked_at::record_of(&w) else {
                        return Ok(tag("io"));
                    };
                    self.charge_mem(8 * rec.len() as u64)?;
                    let items: Vec<Value> = rec.into_iter().map(Value::Int).collect();
                    let id = self.mint_list(items, span)?;
                    Ok(Flow::Val(Value::List(id)))
                }
                #[cfg(not(unix))]
                {
                    let _ = dir;
                    Ok(tag("unsupported"))
                }
            }
            // s277 (#707, `[os.fs.at.remove]`, `[os.fs.at.remove.dir]`):
            // `unlinkat`, plain and with `AT_REMOVEDIR`.
            "fs_remove_at" | "fs_remove_dir_at" => {
                let (Some(dir), Some(nm)) = (int_arg(0), str_arg(1)) else {
                    return self.refuse("this fs call shape", span);
                };
                if !checked_at::name_ok(&nm) {
                    return Ok(tag("invalid"));
                }
                #[cfg(unix)]
                {
                    use std::os::fd::AsRawFd as _;
                    let Ok(c) = std::ffi::CString::new(nm) else {
                        return Ok(tag("io"));
                    };
                    let Some(d) = self.fs_handle(dir) else {
                        return Ok(tag("io"));
                    };
                    match checked_at::unlink_at(d.as_raw_fd(), &c, name == "fs_remove_dir_at") {
                        Err(e) => Ok(tag(&at_errtag(&e, &["not_found", "denied", "io"]))),
                        Ok(()) => Ok(Flow::Val(Value::Unit)),
                    }
                }
                #[cfg(not(unix))]
                {
                    let _ = dir;
                    Ok(tag("unsupported"))
                }
            }
            // s277 (#1029, `[os.fs.at.mkdir]`): `mkdirat`, the mode first.
            "fs_create_dir_at" => {
                let (Some(dir), Some(nm), Some(mode)) = (int_arg(0), str_arg(1), int_arg(2)) else {
                    return self.refuse("this fs call shape", span);
                };
                if !(0..=0o777).contains(&mode) || !checked_at::name_ok(&nm) {
                    return Ok(tag("invalid"));
                }
                #[cfg(unix)]
                {
                    use std::os::fd::AsRawFd as _;
                    let Ok(c) = std::ffi::CString::new(nm) else {
                        return Ok(tag("io"));
                    };
                    let Some(d) = self.fs_handle(dir) else {
                        return Ok(tag("io"));
                    };
                    match checked_at::mkdir_at(d.as_raw_fd(), &c, mode) {
                        Err(e) => Ok(tag(&at_errtag(
                            &e,
                            &["not_found", "denied", "exists", "io"],
                        ))),
                        Ok(()) => Ok(Flow::Val(Value::Unit)),
                    }
                }
                #[cfg(not(unix))]
                {
                    let _ = dir;
                    Ok(tag("unsupported"))
                }
            }
            // s277 (#1030, `[os.fs.at.symlink]`): `symlinkat`, the target
            // verbatim (an empty one `invalid`), then the name.
            "fs_symlink_at" => {
                let (Some(target), Some(dir), Some(nm)) = (str_arg(0), int_arg(1), str_arg(2))
                else {
                    return self.refuse("this fs call shape", span);
                };
                if target.is_empty() || !checked_at::name_ok(&nm) {
                    return Ok(tag("invalid"));
                }
                #[cfg(unix)]
                {
                    use std::os::fd::AsRawFd as _;
                    let (Ok(c), Ok(t)) =
                        (std::ffi::CString::new(nm), std::ffi::CString::new(target))
                    else {
                        return Ok(tag("io"));
                    };
                    let Some(d) = self.fs_handle(dir) else {
                        return Ok(tag("io"));
                    };
                    match checked_at::symlink_at(&t, d.as_raw_fd(), &c) {
                        Err(e) => Ok(tag(&at_errtag(
                            &e,
                            &["not_found", "denied", "exists", "io"],
                        ))),
                        Ok(()) => Ok(Flow::Val(Value::Unit)),
                    }
                }
                #[cfg(not(unix))]
                {
                    let _ = dir;
                    Ok(tag("unsupported"))
                }
            }
            // s277 (#1031, #910, `[os.fs.at.link]`): `linkat` between two
            // held directories, `follow` the final link's choice.
            "fs_link_at" => {
                let (Some(sd), Some(src), Some(dd), Some(dst)) =
                    (int_arg(0), str_arg(1), int_arg(2), str_arg(3))
                else {
                    return self.refuse("this fs call shape", span);
                };
                let Some(Value::Bool(follow)) = argv.get(4) else {
                    return self.refuse("this fs call shape", span);
                };
                if !checked_at::name_ok(&src) || !checked_at::name_ok(&dst) {
                    return Ok(tag("invalid"));
                }
                #[cfg(unix)]
                {
                    use std::os::fd::AsRawFd as _;
                    let (Ok(s), Ok(t)) = (std::ffi::CString::new(src), std::ffi::CString::new(dst))
                    else {
                        return Ok(tag("io"));
                    };
                    let (Some(a), Some(b)) = (self.fs_handle(sd), self.fs_handle(dd)) else {
                        return Ok(tag("io"));
                    };
                    match checked_at::link_at(a.as_raw_fd(), &s, b.as_raw_fd(), &t, *follow) {
                        Err(e) => Ok(tag(&at_errtag(
                            &e,
                            &["not_found", "denied", "exists", "cross_device", "io"],
                        ))),
                        Ok(()) => Ok(Flow::Val(Value::Unit)),
                    }
                }
                #[cfg(not(unix))]
                {
                    let _ = (sd, dd, follow);
                    Ok(tag("unsupported"))
                }
            }
            // s277 (#707, `[os.fs.at.readdir]`): the held directory's own
            // entries through a duplicate of the handle, rewound first —
            // `fs_read_dir_entries`' shape.
            "fs_read_dir_entries_at" => {
                let Some(dir) = int_arg(0) else {
                    return self.refuse("this fs call shape", span);
                };
                #[cfg(unix)]
                {
                    let dup = {
                        let Some(d) = self.fs_handle(dir) else {
                            return Ok(tag("io"));
                        };
                        d.try_clone()
                    };
                    let dup = match dup {
                        Err(e) => return Ok(tag(&errtag(&e, &["io"]))),
                        Ok(f) => f,
                    };
                    let rows = match checked_at::list_held(dup) {
                        Err(e) => return Ok(tag(&at_errtag(&e, &["not_found", "denied", "io"]))),
                        Ok(r) => r,
                    };
                    self.charge_mem(rows.iter().map(|r| r.len() as u64).sum())?;
                    let mut items = Vec::with_capacity(rows.len());
                    for row in &rows {
                        items.push(self.byte_list_value(row, span)?);
                    }
                    let id = self.mint_list(items, span)?;
                    Ok(Flow::Val(Value::List(id)))
                }
                #[cfg(not(unix))]
                {
                    let _ = dir;
                    Ok(tag("unsupported"))
                }
            }
            // wolf-std#156 (`[os.fs.cursor.open]`): a cursor over a held
            // directory — the limits, the live ceiling, then the host
            // (`wolf_rt::fs_cursor`'s order).
            "fs_dir_cursor_open" => {
                let (Some(dir), Some(a), Some(b), Some(c), Some(d)) =
                    (int_arg(0), int_arg(1), int_arg(2), int_arg(3), int_arg(4))
                else {
                    return self.refuse("this fs call shape", span);
                };
                if [a, b, c, d].iter().any(|v| *v < 0) {
                    return Ok(tag("invalid"));
                }
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                {
                    use std::os::fd::AsRawFd as _;
                    if self.cursors.len() >= checked_cursor::LIVE {
                        return Ok(tag("budget"));
                    }
                    let Some(next_id) = self.next_cursor.checked_add(1) else {
                        return Ok(tag("io"));
                    };
                    let additional = checked_cursor::LIVE - self.cursors.len();
                    if self.cursors.try_reserve_exact(additional).is_err() {
                        return Ok(tag("io"));
                    }
                    let r = {
                        let Some(h) = self.fs_handle(dir) else {
                            return Ok(tag("io"));
                        };
                        checked_cursor::open(h.as_raw_fd(), [a, b, c, d])
                    };
                    match r {
                        Err(e) => Ok(tag(&at_errtag(&e, &["not_found", "denied", "io"]))),
                        Ok(cur) => {
                            let id = self.next_cursor;
                            self.next_cursor = next_id;
                            self.cursors.push((id, cur));
                            Ok(Flow::Val(Value::Int(id)))
                        }
                    }
                }
                #[cfg(not(any(target_os = "linux", target_os = "macos")))]
                {
                    let _ = dir;
                    Ok(tag("unsupported"))
                }
            }
            // wolf-std#156 (`[os.fs.cursor.next]`): the next admitted entry,
            // `[kind] ++ name bytes`; `budget` past a limit, `eof` the end.
            "fs_dir_cursor_next" => {
                let Some(c) = int_arg(0) else {
                    return self.refuse("this fs call shape", span);
                };
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                {
                    let r = {
                        let Some((_, cur)) = self.cursors.iter_mut().find(|(n, _)| *n == c) else {
                            return Ok(tag("io"));
                        };
                        checked_cursor::next(cur)
                    };
                    match r {
                        Err(checked_cursor::Refusal::Tag(t, e)) => {
                            if let Some(e) = e {
                                fs_host_error(&e);
                            }
                            Ok(tag(t))
                        }
                        Err(checked_cursor::Refusal::At(e) | checked_cursor::Refusal::Plain(e)) => {
                            Ok(tag(&errtag(&e, &["io"])))
                        }
                        Ok(None) => Ok(tag("eof")),
                        Ok(Some(row)) => {
                            self.charge_mem(row.len() as u64)?;
                            Ok(Flow::Val(self.byte_list_value(&row, span)?))
                        }
                    }
                }
                #[cfg(not(any(target_os = "linux", target_os = "macos")))]
                {
                    let _ = c;
                    Ok(tag("io"))
                }
            }
            // wolf-std#156 (`[os.fs.cursor.close]`): the stream closed, the
            // number retired; a closed or forged cursor `io`.
            "fs_dir_cursor_close" => {
                let Some(c) = int_arg(0) else {
                    return self.refuse("this fs call shape", span);
                };
                match self.cursors.iter().position(|(n, _)| *n == c) {
                    Some(i) => {
                        // The stream closes as the entry drops.
                        let (_, cursor) = self.cursors.swap_remove(i);
                        #[cfg(any(target_os = "linux", target_os = "macos"))]
                        {
                            match checked_cursor::close(cursor) {
                                Ok(()) => Ok(Flow::Val(Value::Unit)),
                                Err(e) => {
                                    fs_host_error(&e);
                                    Ok(tag("io"))
                                }
                            }
                        }
                        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
                        {
                            let _ = cursor;
                            Ok(tag("io"))
                        }
                    }
                    None => Ok(tag("io")),
                }
            }
            // wolf-std#156 (`[os.fs.component.lstat]`, `[os.fs.component.open]`,
            // `[os.fs.component.readlink]`): one component given as bytes —
            // its shape first, then the host relative to the held handle.
            "fs_lstat_component" | "fs_open_component" | "fs_read_link_component" => {
                let Some(dir) = int_arg(0) else {
                    return self.refuse("this fs call shape", span);
                };
                let Some(bytes) = self.bytes_of(argv.get(1)) else {
                    return self.refuse("this fs call shape", span);
                };
                let rest = (int_arg(2), int_arg(3), int_arg(4));
                let word = match (name, rest.0) {
                    ("fs_open_component", Some(open)) => match checked_cursor::open_word(open) {
                        Some(w) => Some(w),
                        None => return Ok(tag("invalid")),
                    },
                    ("fs_lstat_component", _) => None,
                    ("fs_read_link_component", Some(max)) => {
                        if !(0..=checked_cursor::LINK_MAX).contains(&max) {
                            return Ok(tag("invalid"));
                        }
                        None
                    }
                    _ => return self.refuse("this fs call shape", span),
                };
                let Ok(bytes) = bytes else {
                    return Ok(tag("invalid"));
                };
                if !checked_cursor::component_ok(&bytes) {
                    return Ok(tag("invalid"));
                }
                #[cfg(unix)]
                {
                    use std::os::fd::AsRawFd as _;
                    let Ok(c) = std::ffi::CString::new(bytes) else {
                        return Ok(tag("invalid"));
                    };
                    let declared: &[&str] = &["not_found", "denied", "io"];
                    let refused = |r: checked_cursor::Refusal| -> Flow {
                        match r {
                            checked_cursor::Refusal::Tag(t, e) => {
                                if let Some(e) = e {
                                    fs_host_error(&e);
                                }
                                tag(t)
                            }
                            checked_cursor::Refusal::At(e) => tag(&at_errtag(&e, declared)),
                            checked_cursor::Refusal::Plain(e) => tag(&errtag(&e, declared)),
                        }
                    };
                    match name {
                        "fs_lstat_component" => {
                            let r = {
                                let Some(d) = self.fs_handle(dir) else {
                                    return Ok(tag("io"));
                                };
                                checked_at::stat_words(d.as_raw_fd(), &c, false)
                            };
                            let w = match r {
                                Err(e) => return Ok(tag(&at_errtag(&e, declared))),
                                Ok(w) => w,
                            };
                            let Some(rec) = checked_at::record_of(&w) else {
                                return Ok(tag("io"));
                            };
                            self.charge_mem(8 * rec.len() as u64)?;
                            let items: Vec<Value> = rec.into_iter().map(Value::Int).collect();
                            let id = self.mint_list(items, span)?;
                            Ok(Flow::Val(Value::List(id)))
                        }
                        "fs_open_component" => {
                            let (Some(dev), Some(ino)) = (rest.1, rest.2) else {
                                return self.refuse("this fs call shape", span);
                            };
                            let r = {
                                let Some(d) = self.fs_handle(dir) else {
                                    return Ok(tag("io"));
                                };
                                checked_cursor::open_component(
                                    d.as_raw_fd(),
                                    &c,
                                    word.unwrap_or((false, false)),
                                    dev,
                                    ino,
                                )
                            };
                            match r {
                                Err(r) => Ok(refused(r)),
                                Ok(f) => {
                                    if self.files.len() < FS_FIRST_HANDLE {
                                        self.files.resize_with(FS_FIRST_HANDLE, || None);
                                    }
                                    let fd = self.files.len() as i64;
                                    self.files.push(Some(f));
                                    Ok(Flow::Val(Value::Int(fd)))
                                }
                            }
                        }
                        _ => {
                            let (Some(max), Some(dev), Some(ino)) = rest else {
                                return self.refuse("this fs call shape", span);
                            };
                            let r = {
                                let Some(d) = self.fs_handle(dir) else {
                                    return Ok(tag("io"));
                                };
                                checked_cursor::read_link_component(
                                    d.as_raw_fd(),
                                    &c,
                                    max,
                                    dev,
                                    ino,
                                )
                            };
                            match r {
                                Err(r) => Ok(refused(r)),
                                Ok(target) => {
                                    self.charge_mem(target.len() as u64)?;
                                    Ok(Flow::Val(self.byte_list_value(&target, span)?))
                                }
                            }
                        }
                    }
                }
                #[cfg(not(unix))]
                {
                    let _ = (dir, word, rest);
                    Ok(tag("unsupported"))
                }
            }
            // s277 (#1033, `[os.fs.mode.fd]`): `fchmod` — the mode of the
            // file a handle holds (std's `set_permissions`), the bits first.
            "fs_set_mode_fd" => {
                let (Some(fd), Some(mode)) = (int_arg(0), int_arg(1)) else {
                    return self.refuse("this fs call shape", span);
                };
                if !(0..=0o7777).contains(&mode) {
                    return Ok(tag("invalid"));
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt as _;
                    let Some(f) = self.fs_handle(fd) else {
                        return Ok(tag("io"));
                    };
                    match f.set_permissions(std::fs::Permissions::from_mode(mode as u32)) {
                        Err(e) => Ok(tag(&errtag(&e, &["denied", "io"]))),
                        Ok(()) => Ok(Flow::Val(Value::Unit)),
                    }
                }
                #[cfg(not(unix))]
                {
                    let _ = fd;
                    Ok(tag("unsupported"))
                }
            }
            // s254 (#820, `[os.fs.mkfifo]`): mkfifo(3), the bits first;
            // a file system or kernel that makes none `unsupported`;
            // windows `unsupported` by name.
            "fs_mkfifo" => {
                let (Some(path), Some(perm)) = (path_arg(0), int_arg(1)) else {
                    return self.refuse("this fs call shape", span);
                };
                if !(0..=0o777).contains(&perm) {
                    return Ok(tag("invalid"));
                }
                #[cfg(unix)]
                {
                    let Ok(c) = std::ffi::CString::new(path) else {
                        return Ok(tag("io"));
                    };
                    // SAFETY: a NUL-terminated path this arm owns.
                    if unsafe { libc::mkfifo(c.as_ptr(), perm as libc::mode_t) } == 0 {
                        return Ok(Flow::Val(Value::Unit));
                    }
                    // `EPERM` (a file system that makes no fifo: PAX
                    // too), `ENOSYS` and `EOPNOTSUPP` are `unsupported`,
                    // the runtime's `mkfifo_code`.
                    let e = std::io::Error::last_os_error();
                    if matches!(
                        e.raw_os_error(),
                        Some(libc::EPERM | libc::ENOSYS | libc::EOPNOTSUPP)
                    ) {
                        fs_host_error(&e);
                        return Ok(tag("unsupported"));
                    }
                    Ok(tag(&errtag(&e, &["not_found", "denied", "exists", "io"])))
                }
                #[cfg(not(unix))]
                {
                    let _ = path;
                    Ok(tag("unsupported"))
                }
            }
            // s254 (#818, `[os.fs.nonblock]`): O_NONBLOCK on the open file
            // behind a table handle; 0..2 `invalid` by name; windows
            // `unsupported`.
            "fs_set_nonblock" => {
                let (Some(fd), Some(Value::Bool(on))) = (int_arg(0), argv.get(1)) else {
                    return self.refuse("this fs call shape", span);
                };
                let on = *on;
                if fs_is_std(fd) {
                    return Ok(tag("invalid"));
                }
                #[cfg(unix)]
                {
                    use std::os::fd::AsRawFd as _;
                    let Some(f) = self.fs_handle(fd) else {
                        return Ok(tag("io"));
                    };
                    let raw = f.as_raw_fd();
                    // SAFETY: the machine's own live descriptor.
                    let fl = unsafe { libc::fcntl(raw, libc::F_GETFL) };
                    let want = if on {
                        fl | libc::O_NONBLOCK
                    } else {
                        fl & !libc::O_NONBLOCK
                    };
                    // SAFETY: as above; only the status flag changes.
                    if fl < 0
                        || (want != fl && unsafe { libc::fcntl(raw, libc::F_SETFL, want) } < 0)
                    {
                        fs_host_error(&std::io::Error::last_os_error());
                        return Ok(tag("io"));
                    }
                    Ok(Flow::Val(Value::Unit))
                }
                #[cfg(not(unix))]
                {
                    let _ = on;
                    Ok(tag("unsupported"))
                }
            }
            // s254 (#818, `[os.fs.nonblock]`): ONE write, the count taken;
            // `busy` a non-blocking handle that takes nothing. 1 and 2 are
            // the machine's record (`std_write`): a buffer takes it all.
            "fs_write_some" => {
                let Some(fd) = int_arg(0) else {
                    return self.refuse("this fs call shape", span);
                };
                let bytes = match self.bytes_of(argv.get(1)) {
                    None => return self.refuse("this fs call shape", span),
                    Some(Err(())) => return Ok(tag("invalid")),
                    Some(Ok(b)) => b,
                };
                if fd == 1 || fd == 2 {
                    return match self.std_write(fd, &bytes) {
                        None => Ok(tag("io")),
                        Some(Err(e)) => Ok(tag(&errtag(&e, &["io"]))),
                        Some(Ok(())) => Ok(Flow::Val(Value::Int(bytes.len() as i64))),
                    };
                }
                let Some(f) = self.fs_handle(fd) else {
                    return Ok(tag("io"));
                };
                if bytes.is_empty() {
                    return Ok(Flow::Val(Value::Int(0)));
                }
                let r = loop {
                    use std::io::Write as _;
                    match (&*f).write(&bytes) {
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                        r => break r,
                    }
                };
                match r {
                    Ok(n) => Ok(Flow::Val(Value::Int(n as i64))),
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        fs_host_error(&e);
                        Ok(tag("busy"))
                    }
                    Err(e) => Ok(tag(&errtag(&e, &["io"]))),
                }
            }
            // s230 (wolf-lang#702, `[os.fs.truncate]`): the length of
            // the file behind a handle; every host refusal is `io`.
            "fs_truncate" => {
                let (Some(fd), Some(len)) = (int_arg(0), int_arg(1)) else {
                    return self.refuse("this fs call shape", span);
                };
                let Ok(len) = u64::try_from(len) else {
                    return Ok(tag("invalid"));
                };
                let Some(f) = self.fs_handle(fd) else {
                    return Ok(tag("io"));
                };
                match f.set_len(len) {
                    Err(e) => Ok(tag(&errtag(&e, &["io"]))),
                    Ok(()) => Ok(Flow::Val(Value::Unit)),
                }
            }
            // s199 (#426, `[os.fs.seek]`, `[os.fs.tell]`,
            // `[os.fs.read_at]`): the handle's offset, `wolf_rt::fs`'s
            // three calls row for row. `unseekable` is `ESPIPE`
            // (`ErrorKind::NotSeekable`); a whence outside {0, 1, 2}
            // or a start offset below zero is `invalid` before the
            // host is touched, a result below zero is the host's
            // `EINVAL` (`InvalidInput`), also `invalid`.
            "fs_seek" | "fs_tell" => {
                use std::io::{Seek as _, SeekFrom};
                let Some(fd) = int_arg(0) else {
                    return self.refuse("this fs call shape", span);
                };
                // `fs_tell` is a seek of nothing from the cursor.
                let (off, whence) = if name == "fs_tell" {
                    (0, 1)
                } else {
                    let (Some(off), Some(whence)) = (int_arg(1), int_arg(2)) else {
                        return self.refuse("this fs call shape", span);
                    };
                    (off, whence)
                };
                // The handle first, the whence second — the runtime's
                // order, so a forged handle is `io` whatever `whence`.
                let Some(f) = self.fs_handle(fd) else {
                    return Ok(tag("io"));
                };
                let to = match whence {
                    0 => match u64::try_from(off) {
                        Ok(o) => SeekFrom::Start(o),
                        Err(_) => return Ok(tag("invalid")),
                    },
                    1 => SeekFrom::Current(off),
                    2 => SeekFrom::End(off),
                    _ => return Ok(tag("invalid")),
                };
                #[cfg(windows)]
                {
                    if !fs_is_disk(&f) {
                        return Ok(tag("unseekable"));
                    }
                    let base = match to {
                        SeekFrom::Start(_) => 0,
                        SeekFrom::Current(_) => match (&*f).stream_position() {
                            Ok(p) => i128::from(p),
                            Err(_) => return Ok(tag("io")),
                        },
                        SeekFrom::End(_) => match f.metadata() {
                            Ok(m) => i128::from(m.len()),
                            Err(_) => return Ok(tag("io")),
                        },
                    };
                    if let SeekFrom::Current(o) | SeekFrom::End(o) = to
                        && base + i128::from(o) < 0
                    {
                        return Ok(tag("invalid"));
                    }
                }
                let r = (&*f).seek(to);
                drop(f);
                match r {
                    Err(e) => {
                        fs_host_error(&e);
                        Ok(tag(match e.kind() {
                            std::io::ErrorKind::NotSeekable => "unseekable",
                            std::io::ErrorKind::InvalidInput if name == "fs_seek" => "invalid",
                            _ => "io",
                        }))
                    }
                    Ok(at) => match i64::try_from(at) {
                        Ok(at) => Ok(Flow::Val(Value::Int(at))),
                        Err(_) => Ok(tag("io")),
                    },
                }
            }
            "fs_read_at" => {
                let (Some(fd), Some(off), Some(max)) = (int_arg(0), int_arg(1), int_arg(2)) else {
                    return self.refuse("this fs call shape", span);
                };
                // The family's order: the handle, the offset, `max`.
                let Some(f) = self.fs_handle(fd) else {
                    return Ok(tag("io"));
                };
                let Ok(off) = u64::try_from(off) else {
                    return Ok(tag("invalid"));
                };
                if max <= 0 {
                    drop(f);
                    return Ok(Flow::Val(self.byte_list_value(&[], span)?));
                }
                #[cfg(windows)]
                {
                    if !fs_is_disk(&f) {
                        return Ok(tag("unseekable"));
                    }
                }
                let mut buf = vec![0u8; (max as u64).min(1 << 20) as usize];
                let r = fs_read_at_host(&f, &mut buf, off);
                drop(f);
                match r {
                    Err(e) => {
                        fs_host_error(&e);
                        Ok(tag(match e.kind() {
                            std::io::ErrorKind::NotSeekable => "unseekable",
                            _ => "io",
                        }))
                    }
                    Ok(0) => Ok(tag("eof")),
                    Ok(n) => {
                        buf.truncate(n);
                        self.charge_mem(n as u64)?;
                        Ok(Flow::Val(self.byte_list_value(&buf, span)?))
                    }
                }
            }
            // s200 (#417, `[os.fs.copy]`): one transfer through this
            // machine's own buffer — the observable bytes and offsets of
            // the native rungs, without a kernel path (the host process
            // is the checked program; its capture of 1 and 2 is the
            // record's). The count per call may differ from a native
            // rung's, which the clause leaves unpinned: at least one
            // byte, at most `max`, `eof` at the end.
            "fs_copy_chunk" => {
                let (Some(src), Some(dst), Some(max)) = (int_arg(0), int_arg(1), int_arg(2)) else {
                    return self.refuse("this fs call shape", span);
                };
                // Both handles first, then `max` — the family's order.
                if !(fs_is_std(src) || self.fd_open(src)) || !(fs_is_std(dst) || self.fd_open(dst))
                {
                    return Ok(tag("io"));
                }
                if max <= 0 {
                    return Ok(Flow::Val(Value::Int(0)));
                }
                let want = (max as u64).min(1 << 20) as usize;
                let bytes = if fs_is_std(src) {
                    match self.std_read(src, want) {
                        None => return Ok(tag("io")),
                        Some(Err(e)) => return Ok(tag(&errtag(&e, &["io"]))),
                        Some(Ok(b)) => b,
                    }
                } else {
                    let Some(Some(f)) = usize::try_from(src)
                        .ok()
                        .and_then(|i| self.files.get_mut(i))
                    else {
                        return Ok(tag("io"));
                    };
                    let mut buf = vec![0u8; want];
                    match f.read(&mut buf) {
                        Err(e) => return Ok(tag(&errtag(&e, &["io"]))),
                        Ok(n) => {
                            buf.truncate(n);
                            buf
                        }
                    }
                };
                if bytes.is_empty() {
                    return Ok(tag("eof"));
                }
                // s260 (#642, `[os.fs.copy]`, R-s260-1): the sink takes
                // what it takes, and a failed write puts the source back
                // by the shortfall — the native read/write rung's answer.
                let taken = if matches!(dst, 1 | 2) {
                    self.std_write(dst, &bytes).map(|r| match r {
                        Ok(()) => (bytes.len(), None),
                        Err(e) => (0, Some(e)),
                    })
                } else if fs_is_std(dst) {
                    std_stream_dup(dst).map(|f| write_counted(&f, &bytes))
                } else {
                    usize::try_from(dst)
                        .ok()
                        .and_then(|i| self.files.get_mut(i))
                        .and_then(Option::as_mut)
                        .map(|f| write_counted(f, &bytes))
                };
                match taken {
                    None => Ok(tag("io")),
                    Some((n, None)) => Ok(Flow::Val(Value::Int(n as i64))),
                    Some((n, Some(e))) => {
                        self.copy_put_back(src, bytes.len() - n);
                        Ok(tag(&errtag(&e, &["io"])))
                    }
                }
            }
            _ => self.refuse("this io/fs builtin", span),
        }
    }

    /// s200 (#405, `[os.fs.std]`): one read of at most `want` bytes from
    /// standard stream `fd`. Descriptor 0 is the input buffer a test
    /// hands the machine when it hands one (`read_line`'s, shared, so
    /// the two never disagree about where input stands), and the `wolf`
    /// process's own descriptor 0 otherwise — every production caller
    /// hands none, so `conform-run --checked` reads the real stream,
    /// as `[os.fs.std]`'s offset calls already do. `None` is a stream
    /// the process does not have (`io`); an interrupted read retries.
    fn std_read(&mut self, fd: i64, want: usize) -> Option<std::io::Result<Vec<u8>>> {
        use std::io::Read as _;
        if fd == 0 && !self.stdin.is_empty() {
            let rest = &self.stdin.as_bytes()[self.stdin_pos.min(self.stdin.len())..];
            let n = rest.len().min(want);
            let out = rest[..n].to_vec();
            self.stdin_pos += n;
            return Some(Ok(out));
        }
        let f = std_stream_dup(fd)?;
        let mut buf = vec![0u8; want];
        let mut g = &f;
        loop {
            match g.read(&mut buf) {
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Some(Err(e)),
                Ok(n) => {
                    buf.truncate(n);
                    return Some(Ok(buf));
                }
            }
        }
    }

    /// s200 (#405, `[os.fs.std]`): write all of `bytes` to standard
    /// stream `fd`. 1 and 2 are this machine's CAPTURE (the record's
    /// stdout and the `eprint` channel), in program order with `print`
    /// by construction; 0 is the `wolf` process's descriptor.
    /// s260 (#642, `[os.fs.copy]`): put a copy's source back by the
    /// `short` bytes it read and the sink did not take. Descriptor 0's
    /// handed input buffer moves its own position back; a real stream or
    /// a table file seeks (best effort: a source that cannot seek keeps
    /// its offset, and the shortfall is lost, as the clause says).
    fn copy_put_back(&mut self, src: i64, short: usize) {
        use std::io::{Seek as _, SeekFrom};
        if short == 0 {
            return;
        }
        let back = SeekFrom::Current(-(short as i64));
        if src == 0 && !self.stdin.is_empty() {
            self.stdin_pos = self.stdin_pos.saturating_sub(short);
        } else if fs_is_std(src) {
            if let Some(f) = std_stream_dup(src) {
                let _ = (&f).seek(back);
            }
        } else if let Some(f) = usize::try_from(src)
            .ok()
            .and_then(|i| self.files.get_mut(i))
            .and_then(Option::as_mut)
        {
            let _ = f.seek(back);
        }
    }

    fn std_write(&mut self, fd: i64, bytes: &[u8]) -> Option<std::io::Result<()>> {
        use std::io::Write as _;
        match fd {
            1 => {
                self.emit(false, bytes);
                Some(Ok(()))
            }
            2 => {
                self.emit(true, bytes);
                Some(Ok(()))
            }
            _ => {
                let f = std_stream_dup(fd)?;
                let mut g = &f;
                Some(g.write_all(bytes))
            }
        }
    }

    /// s200 (#411, `[mem.list.bytes]`): `bytes_find(xs, b, from) -> int
    /// ! {none}` and `bytes_count(xs, b) -> int` over this machine's
    /// list — the native shims' answers element for element: `none` for
    /// an absent byte or a `from` outside `0..len`.
    fn byte_scan(&mut self, name: &str, argv: Vec<Value>, span: Span) -> E<Flow> {
        let Some(Ok(xs)) = self.bytes_of(argv.first()) else {
            return self.refuse("this byte-scan call shape", span);
        };
        let Some(Value::Byte(b)) = argv.get(1) else {
            return self.refuse("this byte-scan call shape", span);
        };
        if name == "bytes_count" {
            let n = xs.iter().filter(|&&x| x == *b).count();
            return Ok(Flow::Val(Value::Int(n as i64)));
        }
        let Some(Value::Int(from)) = argv.get(2) else {
            return self.refuse("this byte-scan call shape", span);
        };
        let hit = usize::try_from(*from)
            .ok()
            .filter(|&f| f < xs.len())
            .and_then(|f| xs[f..].iter().position(|&x| x == *b).map(|i| f + i));
        match hit {
            Some(i) => Ok(Flow::Val(Value::Int(i as i64))),
            None => Ok(raise(Value::ErrTag {
                tag: "none".to_string(),
                payload: Vec::new(),
            })),
        }
    }

    /// s199 (#424, `[os.fs.std]`): the file `fd` names — for 0, 1 and
    /// 2 the machine's own standard stream (the `wolf` process's, which
    /// is the checked program's), duplicated for this one call so the
    /// offset is shared and nothing the machine holds is ever closed;
    /// the table's slot otherwise. `None` is a closed or forged handle,
    /// or a standard stream the process does not have (`io`).
    /// s248 (wolf-lang#794, `[os.term.restore]`): the registered restore, on
    /// the host's terminal, once — the mode set as `os_term_set_mode` sets
    /// it, then the bytes. Nothing registered, nothing done.
    fn restore_terminal(&mut self) {
        use std::io::Write as _;
        if let Some((mut f, mode, bytes)) = self.term_restore.take() {
            let _ = checked_term::set_mode(&f, mode);
            let _ = f.write_all(&bytes);
        }
    }

    fn fs_handle(&self, fd: i64) -> Option<FsHandle<'_>> {
        if (0..FS_FIRST_HANDLE as i64).contains(&fd) {
            return std_stream_dup(fd).map(FsHandle::Std);
        }
        match usize::try_from(fd).ok().and_then(|i| self.files.get(i)) {
            Some(Some(f)) => Some(FsHandle::Table(f)),
            _ => None,
        }
    }

    /// One source of a descriptor map as a duplicate the spawn holds
    /// (`[os.proc.fds]`, `wolf_rt::os::source_of`'s twin): a file handle's,
    /// or with bit 61 set a net handle's. `None` is the `io` row.
    fn map_source(&mut self, h: i64) -> Option<std::fs::File> {
        #[cfg(unix)]
        if h & READY_NET != 0 {
            // A socket whose connect is still to be finished is not
            // handed on (`[os.net.connect.start]`).
            if self.is_dialling(h & !READY_NET) {
                return None;
            }
            return self.sock(h & !READY_NET)?.duplicate().ok();
        }
        self.fs_handle(h).and_then(|f| f.try_clone().ok())
    }

    /// Is `fd` a live handle in the machine's table? A closed or
    /// forged one is the `io` row, never a trap.
    fn fd_open(&self, fd: i64) -> bool {
        usize::try_from(fd)
            .ok()
            .and_then(|i| self.files.get(i))
            .is_some_and(Option::is_some)
    }

    /// A `List[int]` argument as bytes. `None` is a call shape sema
    /// rules out; `Some(Err(()))` is an element that is not a byte —
    /// the `invalid` row, and the same refusal `str_from_utf8` makes
    /// with a different name on it (writing is not decoding).
    /// The octets of a `List[byte]` argument (s136, wolf-lang#231): a
    /// `Value::Byte` element IS a byte, so typed code can never reach
    /// the `invalid` row here — it stays for an `int` element (the
    /// pre-s136 carrier, unreachable through sema now) outside
    /// `0..=255`, the native shim's wrong-width refusal mirrored.
    fn bytes_of(&self, v: Option<&Value>) -> Option<Result<Vec<u8>, ()>> {
        let Some(Value::List(id)) = v else {
            return None;
        };
        let mut out = Vec::with_capacity(self.lists[*id].len());
        for e in &self.lists[*id] {
            match e {
                Value::Byte(b) => out.push(*b),
                Value::Int(n) => match u8::try_from(*n) {
                    Ok(b) => out.push(b),
                    Err(_) => return Some(Err(())),
                },
                _ => return None,
            }
        }
        Some(Ok(out))
    }

    /// Bytes as a fresh `List[byte]` value (s136): one `Value::Byte`
    /// per octet, so the list charges its region one byte per byte
    /// (`slot_bytes`) — the 1x wolf-lang#203 asked this tier for.
    fn byte_list_value(&mut self, bytes: &[u8], span: Span) -> E<Value> {
        let items: Vec<Value> = bytes.iter().map(|&b| Value::Byte(b)).collect();
        let id = self.mint_list(items, span)?;
        Ok(Value::List(id))
    }

    /// Bytes as a fresh `List[int]` value — the pre-s136 carrier, kept
    /// for the one producer whose clause still says `List[int]`:
    /// `os_random` (`[os.random]`; not a byte surface, not one of
    /// #231's eight).
    fn int_list_value(&mut self, bytes: &[u8], span: Span) -> E<Value> {
        let items: Vec<Value> = bytes.iter().map(|&b| Value::Int(i64::from(b))).collect();
        let id = self.mint_list(items, span)?;
        Ok(Value::List(id))
    }

    /// The s39 net builtin tier (checked lane): REAL blocking TCP over
    /// the host's loopback-capable stack, D30 rows only — `refused`,
    /// `timeout`, `closed` (the peer's finish: the socket `eof`),
    /// `utf8` on text decode, everything else coarsened to `io`. A
    /// forged, foreign, or wrong-kind fd is `io`, never a trap. v0 is
    /// blocking-syscall-shaped: the interpreter thread blocks in the
    /// kernel, so no schedule point exists here (spec/07 untouched);
    /// the s35 reactor owns the async story and appends its own
    /// completion-arrival kind when it lands.
    fn net_builtin(&mut self, name: &str, argv: Vec<Value>, span: Span) -> E<Flow> {
        fn tag(t: &str) -> Flow {
            raise(Value::ErrTag {
                tag: t.to_string(),
                payload: Vec::new(),
            })
        }
        // s239 (#751, `[os.fs.error]`): a host refusal leaves its number
        // in the task's word, as the fs family's does — the runtime's
        // `net::host_err`, mirrored. `WouldBlock` is a budget the machine
        // armed running out (std's socket timeouts), never the host
        // refusing: 0, as the runtime's timer answers.
        fn coarse(e: &std::io::Error, declared: &[&str]) -> String {
            if e.kind() == std::io::ErrorKind::WouldBlock {
                FS_HOST_ERROR.with(|c| c.set(0));
            } else {
                fs_host_error(e);
            }
            let t = net_err_tag(e.kind());
            if declared.contains(&t) { t } else { "io" }.to_string()
        }
        let str_arg = |i: usize| -> Option<String> {
            match argv.get(i) {
                Some(Value::Str(s)) => Some(s.to_string()),
                _ => None,
            }
        };
        let int_arg = |i: usize| -> Option<i64> {
            match argv.get(i) {
                Some(Value::Int(n)) => Some(*n),
                _ => None,
            }
        };
        // s215: a unix-domain path resolves like an fs path.
        let base = self.cwd.clone();
        let path_arg = |i: usize| -> Option<String> { str_arg(i).map(|p| resolve_in(&base, p)) };
        // wolf-lang#835 (`[os.net.connect.start]`): a connect still to be
        // finished is no stream and no listener, so every call that takes
        // one answers `io` for it before it asks or waits for anything. The
        // adopts take a number of the host's, not of this table.
        if !matches!(
            name,
            "net_connect_finish" | "net_close" | "net_adopt_listener" | "net_adopt_stream"
        ) && int_arg(0).is_some_and(|fd| self.is_dialling(fd))
        {
            return Ok(tag("io"));
        }
        match name {
            "net_listen" => {
                let Some(addr) = str_arg(0) else {
                    return self.refuse("this net call shape", span);
                };
                match std::net::TcpListener::bind(&addr) {
                    Err(e) => Ok(tag(&coarse(&e, &["io"]))),
                    Ok(l) => {
                        let fd = self.socks.len() as i64;
                        self.socks.push(Some(NetSock::Listener(l)));
                        Ok(Flow::Val(Value::Int(fd)))
                    }
                }
            }
            // s136 (#227, `[os.net.unix]`): the unix-domain family —
            // real `AF_UNIX` sockets on a unix host, the rows by name
            // (`exists` for a stale path at bind, `not_found` for no
            // path at dial, `denied`, `refused` for a path nobody
            // listens on); on a host the machine does not serve,
            // `unsupported`, by name — never a bare `io`.
            "net_listen_unix" => {
                let Some(path) = path_arg(0) else {
                    return self.refuse("this net call shape", span);
                };
                #[cfg(unix)]
                {
                    match std::os::unix::net::UnixListener::bind(&path) {
                        Err(e) => Ok(tag(&coarse(&e, &["exists", "not_found", "denied", "io"]))),
                        Ok(l) => {
                            let fd = self.socks.len() as i64;
                            self.socks.push(Some(NetSock::UnixListener(
                                l,
                                std::path::PathBuf::from(path),
                            )));
                            Ok(Flow::Val(Value::Int(fd)))
                        }
                    }
                }
                #[cfg(not(unix))]
                {
                    let _ = path;
                    Ok(tag("unsupported"))
                }
            }
            "net_connect_unix" => {
                let Some(path) = path_arg(0) else {
                    return self.refuse("this net call shape", span);
                };
                #[cfg(unix)]
                {
                    match std::os::unix::net::UnixStream::connect(&path) {
                        Err(e) => Ok(tag(&coarse(&e, &["refused", "not_found", "denied", "io"]))),
                        Ok(s) => {
                            let fd = self.socks.len() as i64;
                            self.socks.push(Some(NetSock::UnixStream(s)));
                            Ok(Flow::Val(Value::Int(fd)))
                        }
                    }
                }
                #[cfg(not(unix))]
                {
                    let _ = path;
                    Ok(tag("unsupported"))
                }
            }
            // s137 (#234, `[os.net.listen.opts]`): the listener
            // options, served — a socket option is host state the
            // checked machine holds like any other; the hand mirror of
            // `wolf_rt::net::bind_with` sets `SO_REUSEPORT` before the
            // bind. Rows by name: `exists` for a held address, `denied`
            // for a privileged port; windows refuses `reuse_port` by
            // name (`SO_REUSEADDR` is not it) and serves the option-
            // less shape through std's bind.
            "net_listen_with" => {
                let (Some(addr), Some(Value::Bool(reuse)), Some(backlog)) =
                    (str_arg(0), argv.get(1), int_arg(2))
                else {
                    return self.refuse("this net call shape", span);
                };
                #[cfg(unix)]
                let bound = checked_bind_with(&addr, *reuse, backlog);
                #[cfg(not(unix))]
                let bound = {
                    let _ = backlog;
                    if *reuse {
                        return Ok(tag("unsupported"));
                    }
                    std::net::TcpListener::bind(&addr)
                };
                match bound {
                    Err(e) => Ok(tag(&coarse(&e, &["exists", "denied", "io"]))),
                    Ok(l) => {
                        let fd = self.socks.len() as i64;
                        self.socks.push(Some(NetSock::Listener(l)));
                        Ok(Flow::Val(Value::Int(fd)))
                    }
                }
            }
            // s137 (#235, `[os.proc.inherit]`): the checked machine
            // runs no descriptor handoff — it is the `wolf` binary
            // interpreting a program, so a "child of this program"
            // would be a child of the compiler — and says so BY NAME
            // (the s134 records rule: the record names the construct;
            // `os_spawn_with`'s non-empty set is the other half).
            "net_adopt_listener" => self.refuse("listener adoption in checked execution", span),
            // `[os.proc.adopt.stream]`: the `wolf` process's own inherited
            // connection into this machine's socket table, as `fs_adopt`
            // takes a file: a child this program was handed one by, or was
            // started with one by, is this process. The rows are
            // `wolf_rt::net::adopt_stream`'s, in its order.
            "net_adopt_stream" => {
                let Some(fd) = int_arg(0) else {
                    return self.refuse("this net call shape", span);
                };
                if fd < 0 || fd == 1 || fd == 2 || fd > i64::from(i32::MAX) {
                    return Ok(tag("invalid"));
                }
                #[cfg(unix)]
                {
                    match checked_adopt_stream(fd as std::os::fd::RawFd, self.read_line_ran) {
                        Err(e) => {
                            if let Some(e) = e {
                                fs_host_error(&e);
                            }
                            Ok(tag("io"))
                        }
                        Ok(s) => {
                            let h = self.socks.len() as i64;
                            self.socks.push(Some(s));
                            Ok(Flow::Val(Value::Int(h)))
                        }
                    }
                }
                #[cfg(not(unix))]
                {
                    Ok(tag("unsupported"))
                }
            }
            // `[os.net.pair]`: a real host pair, both ends in the machine's
            // socket table (close-on-exec, as std makes them), so every
            // stream call serves them. The pair is `os_pipe`'s tuple.
            "net_pair" => {
                #[cfg(unix)]
                {
                    match std::os::unix::net::UnixStream::pair() {
                        Err(e) => {
                            fs_host_error(&e);
                            Ok(tag("io"))
                        }
                        Ok((a, b)) => {
                            let h = self.socks.len() as i64;
                            self.socks.push(Some(NetSock::UnixStream(a)));
                            self.socks.push(Some(NetSock::UnixStream(b)));
                            Ok(Flow::Val(Value::Struct {
                                fields: vec![
                                    ("0".to_string(), Value::Int(h)),
                                    ("1".to_string(), Value::Int(h + 1)),
                                ]
                                .into(),
                            }))
                        }
                    }
                }
                #[cfg(not(unix))]
                {
                    Ok(tag("unsupported"))
                }
            }
            // s137 (#127, `[os.net.wait]`): readiness over a SET — the
            // primitive a spawn-free serving loop blocks on instead of
            // time-slicing every socket. Served here like every other
            // net call: real host operations, D30 rows, the comptime
            // sandbox the one refusal site. The empty answer is the
            // deadline expiring with nothing ready — an answer, not a
            // row; `io` is a forged handle or a wait nothing could
            // end. Every tier-1 host answers this question, so unlike
            // the rest of s137 there is no per-host row: `poll(2)` on
            // unix, `WSAPoll` on windows.
            "net_wait" => {
                let (Some(Value::List(set_id)), Some(deadline)) = (argv.first(), int_arg(1)) else {
                    return self.refuse("this net call shape", span);
                };
                let mut handles: Vec<i64> = Vec::new();
                for v in self.lists.get(*set_id).into_iter().flatten() {
                    match v {
                        Value::Int(h) => handles.push(*h),
                        _ => return self.refuse("a non-int handle in a net_wait set", span),
                    }
                }
                if handles.is_empty() {
                    if deadline < 0 {
                        return Ok(tag("io"));
                    }
                    let id = self.mint_list(Vec::new(), span)?;
                    return Ok(Flow::Val(Value::List(id)));
                }
                // s244 (wolf-lang#720): beside other tasks the wait is a
                // park, as an accept's or a read's is (`net_park`,
                // `[exec.checked.task]`): the set is polled a millisecond
                // at a time and the other tasks run between polls. Until
                // s244 it was one poll(2) for the whole deadline on the
                // thread that holds the baton, so a task the wait was
                // waiting FOR (a caller that would connect) never ran, the
                // deadline answered the empty list, and a serving loop
                // asked again for ever (wolf-book ex33-7). `0` asks once
                // and hands nothing on, as lupin's does; with nobody else
                // to run, the rest of the deadline is one poll, as before.
                let started = std::time::Instant::now();
                let wait = self.host_wait();
                let mut alone = !self.sched.concurrent || deadline == 0;
                loop {
                    // Re-read each pass: a task that ran between polls
                    // may have closed a handle in the set (`io`).
                    let Some(raws) = self.wait_raws(&handles) else {
                        return Ok(tag("io"));
                    };
                    // `[os.net.wait]`: a started connect is ready when its
                    // finish would not answer `busy`.
                    let raws: Vec<_> = handles
                        .iter()
                        .zip(raws)
                        .map(|(&h, raw)| (raw, self.is_dialling(h)))
                        .collect();
                    let left = if deadline < 0 {
                        -1
                    } else {
                        let spent =
                            i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX);
                        i32::try_from(deadline.saturating_sub(spent).max(0)).unwrap_or(i32::MAX)
                    };
                    let slice = if alone {
                        left
                    } else if left < 0 {
                        1
                    } else {
                        left.min(1)
                    };
                    let flags = match checked_poll_readable(&raws, slice) {
                        Ok(flags) => flags,
                        Err(e) => {
                            fs_host_error(&e);
                            return Ok(tag("io"));
                        }
                    };
                    let expired = deadline >= 0
                        && started.elapsed()
                            >= std::time::Duration::from_millis(deadline.unsigned_abs());
                    if alone || expired || flags.iter().any(|&r| r) {
                        let ready: Vec<Value> = handles
                            .iter()
                            .zip(flags)
                            .filter_map(|(&h, r)| r.then_some(Value::Int(h)))
                            .collect();
                        let id = self.mint_list(ready, span)?;
                        return Ok(Flow::Val(Value::List(id)));
                    }
                    if !self.yield_now(&wait, span)? {
                        alone = true;
                    }
                }
            }
            "net_port" => {
                let Some(fd) = int_arg(0) else {
                    return self.refuse("this net call shape", span);
                };
                let addr = match self.sock(fd) {
                    Some(NetSock::Listener(l)) => l.local_addr(),
                    Some(NetSock::Stream(s)) => s.local_addr(),
                    // A unix-domain socket has no port: `io`.
                    _ => return Ok(tag("io")),
                };
                match addr {
                    Ok(a) => Ok(Flow::Val(Value::Int(i64::from(a.port())))),
                    Err(e) => Ok(tag(&coarse(&e, &["io"]))),
                }
            }
            "net_accept" => {
                let Some(fd) = int_arg(0) else {
                    return self.refuse("this net call shape", span);
                };
                let budget = self.sock_deadlines.get(&fd).copied();
                if self.net_park(fd, budget, span)? {
                    return Ok(tag("timeout"));
                }
                let accepted = match self.sock(fd) {
                    // s106: an armed budget bounds the park — the
                    // `timeout` tag, reachable. Either family (s136).
                    Some(l) if !l.is_stream() => l.accept_with(budget),
                    _ => return Ok(tag("io")),
                };
                match accepted.and_then(NetSock::under_posture) {
                    Err(e) => Ok(tag(&coarse(&e, &["timeout", "io"]))),
                    Ok(s) => {
                        let fd = self.socks.len() as i64;
                        self.socks.push(Some(s));
                        Ok(Flow::Val(Value::Int(fd)))
                    }
                }
            }
            "net_connect" => {
                let Some(addr) = str_arg(0) else {
                    return self.refuse("this net call shape", span);
                };
                // wolf-lang#718: beside other tasks the dial waits as an
                // accept does (`dial_parked`).
                let dialled =
                    self.dial_parked(move || std::net::TcpStream::connect(&addr), span)?;
                match dialled.and_then(|s| NetSock::Stream(s).under_posture()) {
                    Err(e) => Ok(tag(&coarse(&e, &["refused", "timeout", "io"]))),
                    Ok(s) => {
                        let fd = self.socks.len() as i64;
                        self.socks.push(Some(s));
                        Ok(Flow::Val(Value::Int(fd)))
                    }
                }
            }
            // wolf-lang#1146 (`[os.net.connect.within]`): the dial with a
            // budget. Zero or less is `invalid`, before any lookup; one
            // budget covers every resolved address in turn
            // (`checked_dial_within`), and the dial waits beside other
            // tasks as `net_connect`'s does.
            "net_connect_within" => {
                let (Some(addr), Some(within)) = (str_arg(0), int_arg(1)) else {
                    return self.refuse("this net call shape", span);
                };
                let Some(ms) = u64::try_from(within).ok().filter(|&m| m > 0) else {
                    return Ok(tag("invalid"));
                };
                let budget = std::time::Duration::from_millis(ms);
                let dialled = self.dial_parked(move || checked_dial_within(&addr, budget), span)?;
                match dialled.and_then(|s| NetSock::Stream(s).under_posture()) {
                    Err(e) => Ok(tag(&coarse(&e, &["refused", "timeout", "io"]))),
                    Ok(s) => {
                        let fd = self.socks.len() as i64;
                        self.socks.push(Some(s));
                        Ok(Flow::Val(Value::Int(fd)))
                    }
                }
            }
            // `[os.net.resolve]`: the name checked first, then the end;
            // a literal answers itself, any other name waits on a worker
            // of the machine's own four slots while the other tasks run
            // (`crate::net_resolve`, the runtime's hand mirror).
            "net_resolve" | "net_resolve_until" => {
                let (Some(host), Some(n)) = (str_arg(0), int_arg(1)) else {
                    return self.refuse("this net call shape", span);
                };
                if let Err(t) = crate::net_resolve::check_name(&host) {
                    return Ok(tag(t));
                }
                let end = if name == "net_resolve" {
                    match crate::net_resolve::end_within(n) {
                        Some(e) => e,
                        None => return Ok(tag("invalid")),
                    }
                } else {
                    match crate::net_resolve::end_of(self.t0, n) {
                        Some(e) => e,
                        None => {
                            FS_HOST_ERROR.with(|c| c.set(0));
                            return Ok(tag("timeout"));
                        }
                    }
                };
                let answer = match crate::net_resolve::begin(
                    &crate::net_resolve::POOL,
                    crate::net_resolve::host_lookup,
                    &host,
                ) {
                    Err(t) => return Ok(tag(t)),
                    Ok(crate::net_resolve::Begun::Literal(ip)) => {
                        crate::net_resolve::Answer::Got(Ok(vec![ip]))
                    }
                    Ok(crate::net_resolve::Begun::Pending(rx)) => {
                        self.resolve_wait(&rx, end, span)?
                    }
                };
                match crate::net_resolve::finish(answer, end) {
                    Err(t) => Ok(tag(t)),
                    Ok(addrs) => {
                        self.charge_mem(addrs.iter().map(|a| a.len() as u64).sum())?;
                        let items: Vec<Value> = addrs.into_iter().map(Value::owned_text).collect();
                        let id = self.mint_list(items, span)?;
                        Ok(Flow::Val(Value::List(id)))
                    }
                }
            }
            // `[os.net.connect.addrs]`: the whole list checked first, then
            // the end; the dial runs as `net_connect_within`'s does, on a
            // host thread while the other tasks run.
            "net_connect_addrs_within" | "net_connect_addrs_until" => {
                let (Some(Value::List(id)), Some(port), Some(n)) =
                    (argv.first(), int_arg(1), int_arg(2))
                else {
                    return self.refuse("this net call shape", span);
                };
                let mut texts = Vec::new();
                for v in self.lists.get(*id).into_iter().flatten() {
                    match v {
                        Value::Str(s) => texts.push(s.to_string()),
                        _ => return self.refuse("a non-str address", span),
                    }
                }
                let refs: Vec<&str> = texts.iter().map(String::as_str).collect();
                let targets = match crate::net_resolve::check_addrs(&refs, port) {
                    Ok(t) => t,
                    Err(t) => return Ok(tag(t)),
                };
                let end = if name == "net_connect_addrs_within" {
                    match crate::net_resolve::end_within(n) {
                        Some(e) => e,
                        None => return Ok(tag("invalid")),
                    }
                } else {
                    match crate::net_resolve::end_of(self.t0, n) {
                        Some(e) => e,
                        None => {
                            FS_HOST_ERROR.with(|c| c.set(0));
                            return Ok(tag("timeout"));
                        }
                    }
                };
                let dialled = self.dial_parked(
                    move || {
                        Ok(crate::net_resolve::dial_by(
                            &targets,
                            end,
                            &mut |sa, left| std::net::TcpStream::connect_timeout(&sa, left),
                        ))
                    },
                    span,
                )?;
                match dialled {
                    Err(e) => Ok(tag(&coarse(&e, &["io"]))),
                    Ok(Err((t, last))) => {
                        match last {
                            Some(e) => fs_host_error(&e),
                            None => FS_HOST_ERROR.with(|c| c.set(0)),
                        }
                        Ok(tag(t))
                    }
                    Ok(Ok(s)) => match NetSock::Stream(s).under_posture() {
                        Err(e) => Ok(tag(&coarse(&e, &["io"]))),
                        Ok(s) => {
                            let fd = self.socks.len() as i64;
                            self.socks.push(Some(s));
                            Ok(Flow::Val(Value::Int(fd)))
                        }
                    },
                }
            }
            // wolf-lang#835 (`[os.net.connect.start]`): the address and the
            // port checked first, then the socket made and its connect begun,
            // not waited for, on the machine's own thread.
            "net_connect_start" => {
                let (Some(addr), Some(port)) = (str_arg(0), int_arg(1)) else {
                    return self.refuse("this net call shape", span);
                };
                let target = match crate::net_resolve::check_addrs(&[addr.as_str()], port) {
                    Ok(t) => t[0],
                    Err(t) => return Ok(tag(t)),
                };
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                {
                    match checked_start_dial(target) {
                        Err(e) => {
                            fs_host_error(&e);
                            let rows = ["refused", "unreachable", "unsupported"];
                            Ok(tag(checked_dial_tag(&e, &rows)))
                        }
                        Ok(s) => {
                            let fd = self.socks.len() as i64;
                            self.socks.push(Some(NetSock::Dialling(s, None)));
                            Ok(Flow::Val(Value::Int(fd)))
                        }
                    }
                }
                #[cfg(not(any(target_os = "linux", target_os = "macos")))]
                {
                    let _ = target;
                    Ok(tag("unsupported"))
                }
            }
            // Its end, asked and never waited for; `io` for a handle no
            // start made. A connect made is a stream of the machine's from
            // here, blocking as they all are.
            "net_connect_finish" => {
                let Some(fd) = int_arg(0) else {
                    return self.refuse("this net call shape", span);
                };
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                {
                    let slot = usize::try_from(fd).ok().and_then(|i| self.socks.get_mut(i));
                    let Some(slot @ Some(NetSock::Dialling(..))) = slot else {
                        return Ok(tag("io"));
                    };
                    let Some(NetSock::Dialling(s, failed)) = slot.as_mut() else {
                        return Ok(tag("io"));
                    };
                    if let Some((t, number)) = *failed {
                        FS_HOST_ERROR.with(|c| c.set(number));
                        return Ok(tag(t));
                    }
                    match checked_dial_ended(s) {
                        Ok(false) => Ok(tag("busy")),
                        Ok(true) => {
                            if let Some(NetSock::Dialling(s, _)) = slot.take() {
                                let _ = s.set_nonblocking(false);
                                // The family's default; a connection already
                                // over refuses it, and has no write to hold.
                                let _ = s.set_nodelay(true);
                                *slot = Some(NetSock::Stream(s));
                            }
                            Ok(Flow::Val(Value::Unit))
                        }
                        Err(e) => {
                            let rows = ["refused", "timeout", "unreachable"];
                            let t = checked_dial_tag(&e, &rows);
                            fs_host_error(&e);
                            *failed = Some((t, FS_HOST_ERROR.with(std::cell::Cell::get)));
                            Ok(tag(t))
                        }
                    }
                }
                #[cfg(not(any(target_os = "linux", target_os = "macos")))]
                {
                    let _ = fd;
                    Ok(tag("io"))
                }
            }
            // `[os.net.io.until]`: the handle checked first, then the end;
            // the read waits for readiness until the earlier of the end
            // and the armed budget, never changing the budget.
            "net_read_bytes_until" => {
                let (Some(fd), Some(max), Some(until)) = (int_arg(0), int_arg(1), int_arg(2))
                else {
                    return self.refuse("this net call shape", span);
                };
                if !self.sock(fd).is_some_and(|s| s.is_stream()) {
                    return Ok(tag("io"));
                }
                let Some(end) = crate::net_resolve::end_of(self.t0, until) else {
                    FS_HOST_ERROR.with(|c| c.set(0));
                    return Ok(tag("timeout"));
                };
                let budget = self.sock(fd).and_then(|s| s.read_budget());
                let deadline = crate::net_resolve::earlier(
                    budget.map(|b| std::time::Instant::now() + b),
                    Some(end),
                )
                .unwrap_or(end);
                if max <= 0 {
                    return Ok(Flow::Val(self.byte_list_value(&[], span)?));
                }
                if !self.net_until_ready(fd, deadline, false, span)? {
                    FS_HOST_ERROR.with(|c| c.set(0));
                    return Ok(tag("timeout"));
                }
                let Some(s) = self.sock(fd).filter(|s| s.is_stream()) else {
                    return Ok(tag("io"));
                };
                let mut buf = vec![0u8; (max as u64).min(1 << 20) as usize];
                match s.read(&mut buf) {
                    Err(e) => Ok(tag(&coarse(&e, &["closed", "timeout", "io"]))),
                    Ok(0) => Ok(tag("closed")),
                    Ok(n) => {
                        buf.truncate(n);
                        self.charge_mem(n as u64)?;
                        Ok(Flow::Val(self.byte_list_value(&buf, span)?))
                    }
                }
            }
            // `[os.net.io.until]`: a list of the wrong width is `invalid`;
            // then the handle, then the end; what the socket takes goes at
            // once, and each wait for room is against the same deadline.
            "net_write_bytes_until" => {
                let (Some(fd), Some(until)) = (int_arg(0), int_arg(2)) else {
                    return self.refuse("this net call shape", span);
                };
                let bytes = match self.bytes_of(argv.get(1)) {
                    None => return self.refuse("this net call shape", span),
                    Some(Err(())) => return Ok(tag("invalid")),
                    Some(Ok(b)) => b,
                };
                if !self.sock(fd).is_some_and(|s| s.is_stream()) {
                    return Ok(tag("io"));
                }
                let Some(end) = crate::net_resolve::end_of(self.t0, until) else {
                    FS_HOST_ERROR.with(|c| c.set(0));
                    return Ok(tag("timeout"));
                };
                let budget = self.sock(fd).and_then(|s| s.write_budget());
                let deadline = crate::net_resolve::earlier(
                    budget.map(|b| std::time::Instant::now() + b),
                    Some(end),
                )
                .unwrap_or(end);
                let mut at = 0usize;
                while at < bytes.len() {
                    if !self.net_until_ready(fd, deadline, true, span)? {
                        FS_HOST_ERROR.with(|c| c.set(0));
                        return Ok(tag("timeout"));
                    }
                    let Some(s) = self.sock(fd) else {
                        return Ok(tag("io"));
                    };
                    match s.write_now(&[std::io::IoSlice::new(&bytes[at..])]) {
                        Ok(0) => return Ok(tag("io")),
                        Ok(n) => at += n,
                        Err(e)
                            if matches!(
                                e.kind(),
                                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                            ) => {}
                        Err(e) => return Ok(tag(&coarse(&e, &["closed", "io"]))),
                    }
                }
                Ok(Flow::Val(Value::Unit))
            }
            "net_read" => {
                let (Some(fd), Some(max)) = (int_arg(0), int_arg(1)) else {
                    return self.refuse("this net call shape", span);
                };
                if max > 0 {
                    let budget = self.sock(fd).and_then(|s| s.read_budget());
                    if self.net_park(fd, budget, span)? {
                        return Ok(tag("timeout"));
                    }
                }
                let Some(s) = self.sock(fd).filter(|s| s.is_stream()) else {
                    return Ok(tag("io"));
                };
                if max <= 0 {
                    return Ok(Flow::Val(Value::owned_text(String::new())));
                }
                let mut buf = vec![0u8; (max as u64).min(1 << 20) as usize];
                match s.read(&mut buf) {
                    Err(e) => Ok(tag(&coarse(&e, &["closed", "timeout", "io"]))),
                    Ok(0) => Ok(tag("closed")),
                    Ok(n) => {
                        buf.truncate(n);
                        self.charge_mem(n as u64)?;
                        match String::from_utf8(buf) {
                            Ok(s) => {
                                // s228 (wolf-lang#374): the read is a
                                // materialization in the ambient region
                                // (`[mem.region.escape]`), charged to
                                // its ledger as the native tiers charge
                                // it — so a `cap:` breach traps here
                                // too (`mint_str`'s region half; the
                                // budget half is charged above).
                                let rid = self.ambient.last().copied().unwrap_or(0);
                                self.charge_region_bytes(rid, n as u64, span)?;
                                Ok(Flow::Val(Value::owned_text(s)))
                            }
                            Err(_) => Ok(tag("utf8")),
                        }
                    }
                }
            }
            "net_write" => {
                let (Some(fd), Some(payload)) = (int_arg(0), str_arg(1)) else {
                    return self.refuse("this net call shape", span);
                };
                if !self.sock(fd).is_some_and(|s| s.is_stream()) {
                    return Ok(tag("io"));
                }
                // s245 (#777): beside other tasks the write parks.
                let wrote = if self.sched.concurrent {
                    match self.net_write_parked(fd, &[payload.as_bytes()], span)? {
                        Some(r) => r,
                        None => return Ok(tag("io")),
                    }
                } else {
                    match self.sock(fd) {
                        Some(s) => s.write_all(payload.as_bytes()),
                        None => return Ok(tag("io")),
                    }
                };
                match wrote {
                    Err(e) => Ok(tag(&coarse(&e, &["closed", "io"]))),
                    Ok(()) => Ok(Flow::Val(Value::Unit)),
                }
            }
            // s115/#137: the byte twins. No UTF-8 gate on read (bytes
            // are bytes — a `List[int]`); the write refuses an
            // out-of-range element as `invalid` before any syscall, the
            // `fs_write_bytes` posture over the socket.
            "net_read_bytes" => {
                let (Some(fd), Some(max)) = (int_arg(0), int_arg(1)) else {
                    return self.refuse("this net call shape", span);
                };
                if max > 0 {
                    let budget = self.sock(fd).and_then(|s| s.read_budget());
                    if self.net_park(fd, budget, span)? {
                        return Ok(tag("timeout"));
                    }
                }
                let Some(s) = self.sock(fd).filter(|s| s.is_stream()) else {
                    return Ok(tag("io"));
                };
                if max <= 0 {
                    return Ok(Flow::Val(self.byte_list_value(&[], span)?));
                }
                let mut buf = vec![0u8; (max as u64).min(1 << 20) as usize];
                match s.read(&mut buf) {
                    Err(e) => Ok(tag(&coarse(&e, &["closed", "timeout", "io"]))),
                    Ok(0) => Ok(tag("closed")),
                    Ok(n) => {
                        buf.truncate(n);
                        self.charge_mem(n as u64)?;
                        Ok(Flow::Val(self.byte_list_value(&buf, span)?))
                    }
                }
            }
            "net_write_bytes" => {
                let Some(fd) = int_arg(0) else {
                    return self.refuse("this net call shape", span);
                };
                let bytes = match self.bytes_of(argv.get(1)) {
                    None => return self.refuse("this net call shape", span),
                    Some(Err(())) => return Ok(tag("invalid")),
                    Some(Ok(b)) => b,
                };
                if !self.sock(fd).is_some_and(|s| s.is_stream()) {
                    return Ok(tag("io"));
                }
                // s245 (#777): beside other tasks the write parks.
                let wrote = if self.sched.concurrent {
                    match self.net_write_parked(fd, &[&bytes], span)? {
                        Some(r) => r,
                        None => return Ok(tag("io")),
                    }
                } else {
                    match self.sock(fd) {
                        Some(s) => s.write_all(&bytes),
                        None => return Ok(tag("io")),
                    }
                };
                match wrote {
                    Err(e) => Ok(tag(&coarse(&e, &["closed", "io"]))),
                    Ok(()) => Ok(Flow::Val(Value::Unit)),
                }
            }
            // s141 (#254, `[os.net.writev]`): the gather — every
            // element of the `List[List[byte]]` read as a byte list,
            // in order, then one vectored write. The rows are
            // `net_write`'s; a nested list of the wrong shape cannot
            // arrive from typed code, and refuses the call shape.
            "net_writev" => {
                let Some(fd) = int_arg(0) else {
                    return self.refuse("this net call shape", span);
                };
                let Some(Value::List(outer)) = argv.get(1) else {
                    return self.refuse("this net call shape", span);
                };
                let heads: Vec<Value> = clone_payload_vec!(self.lists[*outer]);
                let mut parts = Vec::with_capacity(heads.len());
                for h in &heads {
                    match self.bytes_of(Some(h)) {
                        Some(Ok(b)) => parts.push(b),
                        _ => return self.refuse("this net call shape", span),
                    }
                }
                if !self.sock(fd).is_some_and(|s| s.is_stream()) {
                    return Ok(tag("io"));
                }
                // s245 (#777): beside other tasks the write parks.
                let wrote = if self.sched.concurrent {
                    let views: Vec<&[u8]> = parts.iter().map(Vec::as_slice).collect();
                    match self.net_write_parked(fd, &views, span)? {
                        Some(r) => r,
                        None => return Ok(tag("io")),
                    }
                } else {
                    match self.sock(fd) {
                        Some(s) => s.write_all_vectored(&parts),
                        None => return Ok(tag("io")),
                    }
                };
                match wrote {
                    Err(e) => Ok(tag(&coarse(&e, &["closed", "io"]))),
                    Ok(()) => Ok(Flow::Val(Value::Unit)),
                }
            }
            // s160 (#299, `[os.net.writev.head]`): the gather with a
            // `str` head — the head's bytes first, then every part, in
            // one vectored write. `net_writev`'s rows exactly.
            "net_writev_head" => {
                let Some(fd) = int_arg(0) else {
                    return self.refuse("this net call shape", span);
                };
                let Some(head) = str_arg(1) else {
                    return self.refuse("this net call shape", span);
                };
                let Some(Value::List(outer)) = argv.get(2) else {
                    return self.refuse("this net call shape", span);
                };
                let heads: Vec<Value> = clone_payload_vec!(self.lists[*outer]);
                let mut parts: Vec<Vec<u8>> = Vec::with_capacity(heads.len() + 1);
                if !head.is_empty() {
                    parts.push(head.into_bytes());
                }
                for h in &heads {
                    match self.bytes_of(Some(h)) {
                        Some(Ok(b)) => parts.push(b),
                        _ => return self.refuse("this net call shape", span),
                    }
                }
                if !self.sock(fd).is_some_and(|s| s.is_stream()) {
                    return Ok(tag("io"));
                }
                // s245 (#777): beside other tasks the write parks.
                let wrote = if self.sched.concurrent {
                    let views: Vec<&[u8]> = parts.iter().map(Vec::as_slice).collect();
                    match self.net_write_parked(fd, &views, span)? {
                        Some(r) => r,
                        None => return Ok(tag("io")),
                    }
                } else {
                    match self.sock(fd) {
                        Some(s) => s.write_all_vectored(&parts),
                        None => return Ok(tag("io")),
                    }
                };
                match wrote {
                    Err(e) => Ok(tag(&coarse(&e, &["closed", "io"]))),
                    Ok(()) => Ok(Flow::Val(Value::Unit)),
                }
            }
            // s141 (#254, `[os.net.nodelay]`): Nagle off or on for a
            // TCP stream; anything else is `io`, never a trap.
            "net_nodelay" => {
                let (Some(fd), Some(Value::Bool(on))) = (int_arg(0), argv.get(1)) else {
                    return self.refuse("this net call shape", span);
                };
                let Some(s) = self.sock(fd).filter(|s| s.is_stream()) else {
                    return Ok(tag("io"));
                };
                match s.set_nodelay(*on) {
                    Err(e) => {
                        fs_host_error(&e);
                        Ok(tag("io"))
                    }
                    Ok(()) => Ok(Flow::Val(Value::Unit)),
                }
            }
            // s290 (`[os.net.write.some]`): ONE send that never parks —
            // `send(2)` with `MSG_DONTWAIT` (and `MSG_NOSIGNAL` where the host
            // has it) on the machine's own socket, whatever its mode; the
            // count, `busy` (the host's EAGAIN kept), `closed`, `invalid`,
            // `io`, as the runtime answers them. An empty list is 0.
            "net_write_some" => {
                let Some(fd) = int_arg(0) else {
                    return self.refuse("this net call shape", span);
                };
                let bytes = match self.bytes_of(argv.get(1)) {
                    None => return self.refuse("this net call shape", span),
                    Some(Err(())) => return Ok(tag("invalid")),
                    Some(Ok(b)) => b,
                };
                let Some(sock) = self.sock(fd).filter(|s| s.is_stream()) else {
                    return Ok(tag("io"));
                };
                if bytes.is_empty() {
                    return Ok(Flow::Val(Value::Int(0)));
                }
                match checked_send_now(sock, &bytes) {
                    Ok(0) => Ok(tag("io")),
                    Ok(n) => Ok(Flow::Val(Value::Int(n as i64))),
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        fs_host_error(&e);
                        Ok(tag("busy"))
                    }
                    Err(e) => Ok(tag(&coarse(&e, &["closed", "io"]))),
                }
            }
            // s290 (`[os.net.peer.cred]`): the peer's (pid, uid, gid) of a
            // Unix-domain stream, the runtime's options asked of the
            // machine's own socket; any other kind `io`; windows
            // `unsupported`.
            "net_peer_cred" => {
                let Some(fd) = int_arg(0) else {
                    return self.refuse("this net call shape", span);
                };
                #[cfg(unix)]
                {
                    use std::os::fd::AsRawFd as _;
                    let raw = match self.sock(fd) {
                        Some(NetSock::UnixStream(s)) => s.as_raw_fd(),
                        _ => return Ok(tag("io")),
                    };
                    match checked_peer_cred(raw) {
                        Ok((pid, uid, gid)) => Ok(Flow::Val(Value::Struct {
                            fields: vec![
                                ("0".to_string(), Value::Int(pid)),
                                ("1".to_string(), Value::Int(uid)),
                                ("2".to_string(), Value::Int(gid)),
                            ]
                            .into(),
                        })),
                        Err(e) => {
                            fs_host_error(&e);
                            Ok(tag("io"))
                        }
                    }
                }
                #[cfg(not(unix))]
                {
                    let _ = fd;
                    Ok(tag("unsupported"))
                }
            }
            "net_close" => {
                let Some(fd) = int_arg(0) else {
                    return self.refuse("this net call shape", span);
                };
                self.sock_deadlines.remove(&fd);
                match usize::try_from(fd).ok().and_then(|i| self.socks.get_mut(i)) {
                    Some(slot @ Some(_)) => {
                        // drop closes; double close is `io`. A unix
                        // listener's path is unlinked (s136, the
                        // runtime's cleanup posture, mirrored).
                        let gone = slot.take();
                        // s290 (`[os.ready.set]`): it leaves every set.
                        self.ready_forget(true, fd);
                        #[cfg(unix)]
                        if let Some(NetSock::UnixListener(l, path)) = gone {
                            drop(l);
                            let _ = std::fs::remove_file(path);
                        }
                        #[cfg(not(unix))]
                        drop(gone);
                        Ok(Flow::Val(Value::Unit))
                    }
                    _ => Ok(tag("io")),
                }
            }
            // s106 (#45's builtin half): arm (`ms > 0`) or clear
            // (`ms <= 0`) the socket's deadline budget. Streams hold
            // it on the socket (std's own read/write timeouts — a
            // fired one is `WouldBlock`/`TimedOut`, the `timeout` row
            // via `net_err_tag`); listeners hold it in the side table
            // `accept_deadline` polls. A forged or closed fd is `io`,
            // never a trap.
            "net_deadline" => {
                let (Some(fd), Some(ms)) = (int_arg(0), int_arg(1)) else {
                    return self.refuse("this net call shape", span);
                };
                let budget = u64::try_from(ms)
                    .ok()
                    .filter(|&m| m > 0)
                    .map(std::time::Duration::from_millis);
                if self.sock(fd).is_some_and(|l| !l.is_stream()) {
                    match budget {
                        Some(b) => self.sock_deadlines.insert(fd, b),
                        None => self.sock_deadlines.remove(&fd),
                    };
                    return Ok(Flow::Val(Value::Unit));
                }
                let Some(s) = self.sock(fd).filter(|s| s.is_stream()) else {
                    return Ok(tag("io"));
                };
                match s.set_timeouts(budget) {
                    Ok(()) => Ok(Flow::Val(Value::Unit)),
                    // wolf-lang#224: a peer that closed over UNREAD
                    // receive data reset the connection, and on macOS
                    // `setsockopt(SO_RCVTIMEO/SO_SNDTIMEO)` answers
                    // EINVAL on a reset socket (linux keeps answering
                    // 0) while the bytes the peer wrote before its
                    // close are still readable. That is not an `io`
                    // row — the handle is live and its next read
                    // cannot park: it returns the buffered bytes and
                    // then the `closed` row (ConnectionReset). The
                    // budget is therefore honoured trivially; record
                    // it and report the deadline ARMED, which is what
                    // the native reactor's timer wheel (never a
                    // setsockopt) reports on the same socket. A
                    // genuinely dead fd still fails `local_addr`
                    // (EBADF) and stays `io`.
                    Err(e) if e.kind() == std::io::ErrorKind::InvalidInput && s.alive() => {
                        match budget {
                            Some(b) => self.sock_deadlines.insert(fd, b),
                            None => self.sock_deadlines.remove(&fd),
                        };
                        Ok(Flow::Val(Value::Unit))
                    }
                    Err(e) => Ok(tag(&coarse(&e, &["io"]))),
                }
            }
            _ => self.refuse("this net builtin", span),
        }
    }

    /// s226: a host call that would park the machine's one running
    /// thread (an accept, a read) waits here first while other tasks
    /// exist — a one-millisecond readiness poll, then the other tasks
    /// run — so the peer that will resolve it gets the cpu
    /// (`net/spawn_accept.lu`). `true` is the socket's armed budget
    /// running out: the `timeout` row. With no other task this returns
    /// at once and the call parks as it always did.
    fn net_park(&mut self, fd: i64, budget: Option<std::time::Duration>, span: Span) -> E<bool> {
        if !self.sched.concurrent {
            return Ok(false);
        }
        let started = std::time::Instant::now();
        let wait = self.host_wait();
        loop {
            let ready = match self.sock(fd) {
                Some(s) => s.poll_readable(1),
                None => return Ok(false),
            };
            match ready {
                Ok(false) => {}
                // Ready, or a poll the host refused: let the call say.
                Ok(true) | Err(_) => return Ok(false),
            }
            if budget.is_some_and(|b| started.elapsed() >= b) {
                return Ok(true);
            }
            if !self.yield_now(&wait, span)? {
                return Ok(false);
            }
        }
    }

    /// wolf-lang#718: a dial beside other tasks waits as an accept or a
    /// read does (`net_park`, `[exec.checked.task]`). Until #718 the dial
    /// was one blocking connect on the thread that holds the baton, so a
    /// dial the kernel held (a listener whose backlog was full) held the
    /// whole machine, and the task whose accept would have made room never
    /// ran: `waitwolf loop 0 130` stopped. Now the connect is made on a
    /// host thread of its own, as the runtime makes its dial beside a
    /// waiting worker, and the task asks for the answer a millisecond at a
    /// time while the other tasks run between asks. That thread holds the
    /// connect and its end of a channel, nothing of the machine. It is
    /// detached, outside the run's thread scope, so nothing ever joins
    /// it: a task killed while its dial waits drops the other end and
    /// unwinds at once, the thread finishes when the connect answers and
    /// the socket it made closes, and a run that ends first does not wait
    /// for it (`checked_net_dials.rs`). Alone, or with no thread to give,
    /// the dial is the one blocking connect it always was.
    fn dial_parked<S: Send + 'static>(
        &mut self,
        dial: impl FnOnce() -> std::io::Result<S> + Clone + Send + 'static,
        span: Span,
    ) -> E<std::io::Result<S>> {
        if !self.sched.concurrent {
            return Ok(dial());
        }
        let Ok(rx) = crate::net_resolve::dial_thread(dial.clone()) else {
            return Ok(dial());
        };
        let lost = || std::io::Error::other("the dial's host thread ended without an answer");
        let wait = self.host_wait();
        loop {
            match rx.recv_timeout(std::time::Duration::from_millis(1)) {
                Ok(answer) => return Ok(answer),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return Ok(Err(lost())),
            }
            if !self.yield_now(&wait, span)? {
                // Nobody else to run: wait for the answer, as the one
                // blocking connect did.
                return Ok(rx.recv().unwrap_or_else(|_| Err(lost())));
            }
        }
    }

    /// `[os.net.resolve]`: the machine's wait on a lookup's worker until
    /// `end`. Beside other tasks it asks a millisecond at a time and lets
    /// them run between asks (`dial_parked`'s posture); alone, it waits
    /// for what is left of the end in one ask.
    fn resolve_wait(
        &mut self,
        rx: &crate::net_resolve::Pending,
        end: std::time::Instant,
        span: Span,
    ) -> E<crate::net_resolve::Answer> {
        use crate::net_resolve::Answer;
        use std::sync::mpsc::RecvTimeoutError;
        let mut concurrent = self.sched.concurrent;
        let wait = self.host_wait();
        loop {
            let now = std::time::Instant::now();
            if now >= end {
                return Ok(Answer::Late);
            }
            let left = end - now;
            let step = if concurrent {
                left.min(std::time::Duration::from_millis(1))
            } else {
                left
            };
            match rx.recv_timeout(step) {
                Ok(a) => return Ok(Answer::Got(a)),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return Ok(Answer::Lost),
            }
            if concurrent && !self.yield_now(&wait, span)? {
                concurrent = false;
            }
        }
    }

    /// `[os.net.io.until]`: wait until `fd` can be read (or written, with
    /// `write`) or `deadline` passes; `false` is the deadline. Each poll is
    /// against what is left of the SAME deadline, so a wake that finds
    /// nothing, or an interrupted poll, renews nothing. Beside other tasks
    /// the polls are a millisecond each and the tasks run between them.
    fn net_until_ready(
        &mut self,
        fd: i64,
        deadline: std::time::Instant,
        write: bool,
        span: Span,
    ) -> E<bool> {
        let mut concurrent = self.sched.concurrent;
        let wait = self.host_wait();
        loop {
            let now = std::time::Instant::now();
            if now >= deadline {
                return Ok(false);
            }
            let ms = (deadline - now).as_millis().clamp(1, i32::MAX as u128) as i32;
            let step = if concurrent { 1 } else { ms };
            let ready = match self.sock(fd) {
                Some(s) if write => s.poll_writable(step),
                Some(s) => s.poll_readable(step),
                None => return Ok(true),
            };
            match ready {
                Ok(true) | Err(_) => return Ok(true),
                Ok(false) => {}
            }
            if concurrent && !self.yield_now(&wait, span)? {
                concurrent = false;
            }
        }
    }

    /// s245 (wolf-lang#777): a write beside other tasks parks as a read
    /// does (`net_park`, `[exec.checked.task]`). Until s245 the four
    /// writes were one blocking `write(2)`/`writev(2)` of everything on
    /// the thread that holds the baton, so past the socket's buffers it
    /// waited for a reader that was a task of the same machine and never
    /// ran (an 8 MiB write to a spawned reader was killed at 30 s). Now
    /// the socket is polled for room a millisecond at a time; what it
    /// takes goes at once, without blocking; and the other tasks run
    /// between polls. An armed write budget still ends it: no byte taken
    /// for the budget is `WouldBlock`, the row the blocking write's
    /// `SO_SNDTIMEO` gave. When nobody else is left the rest is the one
    /// blocking write it always was. `None`: the handle was closed
    /// meanwhile (`io`).
    fn net_write_parked(
        &mut self,
        fd: i64,
        parts: &[&[u8]],
        span: Span,
    ) -> E<Option<std::io::Result<()>>> {
        let budget = self.sock(fd).and_then(|s| s.write_budget());
        let mut slices: Vec<std::io::IoSlice<'_>> = parts
            .iter()
            .filter(|p| !p.is_empty())
            .map(|p| std::io::IoSlice::new(p))
            .collect();
        let mut bufs: &mut [std::io::IoSlice<'_>] = &mut slices;
        let mut moved = std::time::Instant::now();
        let wait = self.host_wait();
        while !bufs.is_empty() {
            let Some(s) = self.sock(fd) else {
                return Ok(None);
            };
            match s.poll_writable(1) {
                Ok(false) => {}
                Err(e) => return Ok(Some(Err(e))),
                Ok(true) => match s.write_now(bufs) {
                    Ok(0) => {
                        return Ok(Some(Err(std::io::Error::from(
                            std::io::ErrorKind::WriteZero,
                        ))));
                    }
                    Ok(n) => {
                        std::io::IoSlice::advance_slices(&mut bufs, n);
                        moved = std::time::Instant::now();
                        continue;
                    }
                    Err(e)
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                        ) => {}
                    Err(e) => return Ok(Some(Err(e))),
                },
            }
            if budget.is_some_and(|b| moved.elapsed() >= b) {
                return Ok(Some(Err(std::io::Error::from(
                    std::io::ErrorKind::WouldBlock,
                ))));
            }
            if !self.yield_now(&wait, span)? {
                // Nobody else to run: the rest blocks, as it always did.
                let rest: Vec<Vec<u8>> = bufs.iter().map(|b| b.to_vec()).collect();
                let Some(s) = self.sock(fd) else {
                    return Ok(None);
                };
                return Ok(Some(s.write_all_vectored(&rest)));
            }
        }
        Ok(Some(Ok(())))
    }

    /// s244: the host handles of a `net_wait` set, or `None` when one
    /// of them is forged or closed (the `io` row).
    #[cfg(unix)]
    fn wait_raws(&self, handles: &[i64]) -> Option<Vec<std::os::fd::RawFd>> {
        use std::os::fd::AsRawFd as _;
        handles
            .iter()
            .map(|&h| {
                let sock = usize::try_from(h)
                    .ok()
                    .and_then(|i| self.socks.get(i))
                    .and_then(|s| s.as_ref())?;
                Some(match sock {
                    NetSock::Listener(l) => l.as_raw_fd(),
                    NetSock::Stream(st) => st.as_raw_fd(),
                    NetSock::UnixListener(l, _) => l.as_raw_fd(),
                    NetSock::UnixStream(st) => st.as_raw_fd(),
                    #[cfg(any(target_os = "linux", target_os = "macos"))]
                    NetSock::Dialling(st, _) => st.as_raw_fd(),
                })
            })
            .collect()
    }

    /// s290 (`[os.ready.set]`): a closed handle leaves every set.
    fn ready_forget(&mut self, net: bool, h: i64) {
        for (_, es) in &mut self.ready_sets {
            es.retain(|e| !(e.net == net && e.handle == h));
        }
    }

    /// s290: whether `h` is a live handle of its table.
    fn ready_live(&self, net: bool, h: i64) -> bool {
        if net {
            usize::try_from(h)
                .ok()
                .and_then(|i| self.socks.get(i))
                .is_some_and(Option::is_some)
        } else {
            self.fs_handle(h).is_some()
        }
    }

    /// s290 (`[os.ready.wait]`): a duplicate of the descriptor behind a
    /// handle of either table, held for the wait so the machine's table
    /// stays free for the tasks the wait lets run; `None` a closed or
    /// forged handle.
    #[cfg(unix)]
    fn ready_dup(&self, net: bool, h: i64) -> Option<std::fs::File> {
        use std::os::fd::FromRawFd as _;
        if !net {
            return self.fs_handle(h).and_then(|f| f.try_clone().ok());
        }
        let raw = self.wait_raws(&[h])?.pop()?;
        // SAFETY: a live descriptor of the machine's own socket.
        let fd = unsafe { libc::fcntl(raw, libc::F_DUPFD_CLOEXEC, 3) };
        if fd < 0 {
            return None;
        }
        // SAFETY: a fresh descriptor this call owns.
        Some(unsafe { std::fs::File::from_raw_fd(fd) })
    }

    /// s290 (`[os.ready.wait]`, `[os.ready.set]`): the one wait over
    /// `files` (each a duplicate, its interest and the label the answer
    /// names it by: an index or a key) — every ready one answered with its
    /// facts beside one meaning of `want` (0: none asked). The runtime's
    /// answers on the machine's own queue: a meaning taken looks once more
    /// with no park; entries found take a meaning that came with them.
    /// Beside other tasks the wait is a park a millisecond at a time
    /// (`os_signal_wait_fds`'s posture). `Err` is a row tag.
    #[cfg(unix)]
    fn ready_wait(
        &mut self,
        files: Vec<(std::fs::File, i64, i64)>,
        want: i64,
        deadline: i64,
        span: Span,
    ) -> E<Result<(Vec<i64>, i64), &'static str>> {
        use std::os::fd::AsRawFd as _;
        let fds: Vec<(libc::c_int, libc::c_short)> = files
            .iter()
            .map(|(f, i, _)| (f.as_raw_fd(), checked_ready_events(*i)))
            .collect();
        let pairs = |re: &[libc::c_short]| -> Vec<i64> {
            files
                .iter()
                .zip(re)
                .filter_map(|((_, i, label), &r)| {
                    let f = checked_ready_facts(r, *i);
                    (f != 0).then_some([*label, f])
                })
                .flatten()
                .collect()
        };
        let end = u64::try_from(deadline)
            .ok()
            .map(|ms| std::time::Instant::now() + std::time::Duration::from_millis(ms));
        let wait = self.host_wait();
        loop {
            let mut meaning = 0;
            if want != 0 {
                meaning = self.ready_take(want);
            }
            if meaning != 0 {
                return Ok(match checked_sig::wait_ready_many(&fds, 0, 0) {
                    Err(t) => Err(t),
                    Ok(re) => Ok((re.map(|re| pairs(&re)).unwrap_or_default(), meaning)),
                });
            }
            let left = end.map(|e| e.saturating_duration_since(std::time::Instant::now()));
            let left_ms =
                left.map(|d| i32::try_from(d.as_micros().div_ceil(1000)).unwrap_or(i32::MAX));
            let others = if left_ms == Some(0) {
                false
            } else {
                self.yield_now(&wait, span)?
            };
            let timeout = match (left_ms, others) {
                (Some(0), _) => 0,
                (Some(ms), true) => ms.min(1),
                (Some(ms), false) => ms,
                (None, true) => 1,
                (None, false) => -1,
            };
            match checked_sig::wait_ready_many(&fds, want & self.signal_listening, timeout) {
                Err(t) => return Ok(Err(t)),
                Ok(Some(re)) => {
                    let found = pairs(&re);
                    if !found.is_empty() {
                        let m = if want != 0 { self.ready_take(want) } else { 0 };
                        return Ok(Ok((found, m)));
                    }
                }
                Ok(None) => {}
            }
            if left_ms == Some(0) {
                let m = if want != 0 { self.ready_take(want) } else { 0 };
                return Ok(Ok((Vec::new(), m)));
            }
        }
    }

    /// s290: the oldest meaning of `want` the machine holds, taken (0:
    /// none) — the queue, then the host's delivered set.
    fn ready_take(&mut self, want: i64) -> i64 {
        checked_sig::settle(self.signal_listening);
        if let Some(pos) = self.signal_queue.iter().position(|&m| m & want != 0) {
            return self.signal_queue.remove(pos).unwrap_or(0);
        }
        checked_sig::take(want & self.signal_listening).unwrap_or(0)
    }

    /// s290: the wait's answer, `(List[int], int)`.
    fn ready_answer(&mut self, pairs: Vec<i64>, meaning: i64, span: Span) -> E<Flow> {
        let id = self.mint_list(pairs.into_iter().map(Value::Int).collect(), span)?;
        Ok(Flow::Val(Value::Struct {
            fields: vec![
                ("0".to_string(), Value::List(id)),
                ("1".to_string(), Value::Int(meaning)),
            ]
            .into(),
        }))
    }

    /// s244: the windows twin of the unix `wait_raws`.
    #[cfg(windows)]
    fn wait_raws(&self, handles: &[i64]) -> Option<Vec<std::os::windows::io::RawSocket>> {
        use std::os::windows::io::AsRawSocket as _;
        handles
            .iter()
            .map(|&h| {
                let sock = usize::try_from(h)
                    .ok()
                    .and_then(|i| self.socks.get(i))
                    .and_then(|s| s.as_ref())?;
                Some(match sock {
                    NetSock::Listener(l) => l.as_raw_socket(),
                    NetSock::Stream(st) => st.as_raw_socket(),
                })
            })
            .collect()
    }

    /// A handle whose connect was started and is still to be finished
    /// (`[os.net.connect.start]`).
    fn is_dialling(&self, fd: i64) -> bool {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            usize::try_from(fd)
                .ok()
                .and_then(|i| self.socks.get(i))
                .is_some_and(|s| matches!(s, Some(NetSock::Dialling(..))))
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = fd;
            false
        }
    }

    fn sock(&mut self, fd: i64) -> Option<&mut NetSock> {
        usize::try_from(fd)
            .ok()
            .and_then(|i| self.socks.get_mut(i))
            .and_then(Option::as_mut)
    }

    /// The s40 os/env builtin tier (checked lane): real host argv/
    /// env/cwd/processes, D30 rows only. `env_set` writes the
    /// machine-local overlay (never the threaded host process's
    /// environment — the struct field documents the asymmetry);
    /// `os_spawn` is argv-array only; child stdout/stderr INHERIT
    /// (write-through, #129 — the native runtime's wiring, mirrored),
    /// stdin stays null-wired; every
    /// operation on a reaped or foreign child handle is `io`, never a
    /// trap.
    /// s232: whether the program ignores `BROKEN_PIPE` now — the host's
    /// disposition once the program has set it, and before that the one
    /// `wolf` was started with (Rust's runtime ignored it in `wolf`
    /// itself; `[os.signal.checked]`).
    fn program_pipe_ignored(&self) -> bool {
        if self.signal_touched & 2048 != 0 {
            checked_sig::host_pipe_ignored()
        } else {
            checked_sig::INHERITED_PIPE.load(std::sync::atomic::Ordering::SeqCst) == 1
        }
    }

    /// A replacement keeps its position. An unset followed by a set is
    /// a new insertion, even if the host still has an entry for the key.
    fn edit_environment(&mut self, key: String, value: Option<String>) {
        let prior = self
            .env_order
            .iter()
            .position(|(k, _)| env_key_cmp(k.as_bytes(), &key).is_eq());
        if let Some(i) = prior {
            if value.is_none() || self.env_overlay[&self.env_order[i].0].is_none() {
                self.env_order.remove(i);
                self.env_order.push((key.clone(), true));
            } else {
                self.env_order[i].0.clone_from(&key);
            }
        } else {
            self.env_order.push((key.clone(), value.is_none()));
        }
        self.env_overlay.insert(key, value);
    }

    /// Do not round-trip the live vector through a map. In particular,
    /// undecodable bytes, duplicate entries and malformed lines survive.
    fn apply_environment_edits(&self, entries: &mut Vec<Vec<u8>>) {
        for (name, removed) in &self.env_order {
            let matches = |entry: &Vec<u8>| {
                entry
                    .iter()
                    .position(|&b| b == b'=')
                    .is_some_and(|end| end != 0 && env_key_cmp(&entry[..end], name).is_eq())
            };
            if *removed {
                entries.retain(|entry| !matches(entry));
            }
            let Some(value) = &self.env_overlay[name] else {
                continue;
            };
            let entry = format!("{name}={value}").into_bytes();
            if let Some(i) = entries.iter().position(matches) {
                entries[i] = entry;
            } else {
                #[cfg(windows)]
                let at = entries
                    .iter()
                    .position(|row| {
                        row.iter()
                            .position(|&b| b == b'=')
                            .is_some_and(|end| end != 0 && env_key_cmp(&row[..end], name).is_gt())
                    })
                    .unwrap_or(entries.len());
                #[cfg(not(windows))]
                let at = entries.len();
                entries.insert(at, entry);
            }
        }
    }

    fn os_builtin(&mut self, name: &str, argv: Vec<Value>, span: Span) -> E<Flow> {
        fn tag(t: &str) -> Flow {
            raise(Value::ErrTag {
                tag: t.to_string(),
                payload: Vec::new(),
            })
        }
        let str_arg = |i: usize| -> Option<String> {
            match argv.get(i) {
                Some(Value::Str(s)) => Some(s.to_string()),
                _ => None,
            }
        };
        let int_arg = |i: usize| -> Option<i64> {
            match argv.get(i) {
                Some(Value::Int(n)) => Some(*n),
                _ => None,
            }
        };
        match name {
            "env_arg0" | "env_args" => {
                let range = if name == "env_arg0" {
                    0..self.args.len().min(1)
                } else {
                    self.args.len().min(1)..self.args.len()
                };
                let mut items = Vec::new();
                for index in range {
                    let text =
                        match std::str::from_utf8(&self.args[index]) {
                            Ok(text) => text.to_string(),
                            Err(_) => return self.trap_with(
                                "argument-utf8",
                                "os.env.argv",
                                span,
                                Some(format!(
                                    "argument {index} is not UTF-8; read it with env_args_bytes()"
                                )),
                            ),
                        };
                    self.charge_mem(text.len() as u64)?;
                    items.push(Value::owned_text(text));
                }
                if name == "env_arg0" {
                    let value = items.pop().unwrap_or(Value::owned_text(String::new()));
                    let rid = self.ambient.last().copied().unwrap_or(0);
                    if let Value::Str(text) = &value {
                        self.charge_region_bytes(rid, text.len() as u64, span)?;
                    }
                    return Ok(Flow::Val(value));
                }
                let id = self.mint_list(items, span)?;
                Ok(Flow::Val(Value::List(id)))
            }
            "env_args_bytes" => {
                self.charge_mem(self.args.iter().map(|a| a.len() as u64).sum())?;
                let mut items = Vec::new();
                for index in 0..self.args.len() {
                    let bytes = self.args[index].iter().copied().map(Value::Byte).collect();
                    let inner = self.mint_list(bytes, span)?;
                    items.push(Value::List(inner));
                }
                let id = self.mint_list(items, span)?;
                Ok(Flow::Val(Value::List(id)))
            }
            "env_get" => {
                let Some(key) = str_arg(0) else {
                    return self.refuse("this os call shape", span);
                };
                match self.env_overlay.get(&key) {
                    Some(Some(v)) => {
                        let v = v.clone();
                        self.charge_mem(v.len() as u64)?;
                        let rid = self.ambient.last().copied().unwrap_or(0);
                        self.charge_region_bytes(rid, v.len() as u64, span)?;
                        return Ok(Flow::Val(Value::owned_text(v)));
                    }
                    // s225: removed by `env_unset`.
                    Some(None) => return Ok(tag("missing")),
                    None => {}
                }
                match std::env::var(&key) {
                    Ok(v) => {
                        self.charge_mem(v.len() as u64)?;
                        let rid = self.ambient.last().copied().unwrap_or(0);
                        self.charge_region_bytes(rid, v.len() as u64, span)?;
                        Ok(Flow::Val(Value::owned_text(v)))
                    }
                    Err(std::env::VarError::NotPresent) => Ok(tag("missing")),
                    Err(std::env::VarError::NotUnicode(_)) => Ok(tag("utf8")),
                }
            }
            "env_set" => {
                let (Some(key), Some(val)) = (str_arg(0), str_arg(1)) else {
                    return self.refuse("this os call shape", span);
                };
                if key.is_empty() || key.contains('=') || key.contains('\0') || val.contains('\0') {
                    return Ok(tag("invalid"));
                }
                self.charge_mem((key.len() + val.len()) as u64)?;
                self.edit_environment(key, Some(val));
                Ok(Flow::Val(Value::Unit))
            }
            // s225 (`[os.env.unset]`): a tombstone in the overlay — the
            // host environment is the threaded host's and is not
            // written (the field's reason). Absent is not an error;
            // `env_set`'s names are `invalid`.
            "env_unset" => {
                let Some(key) = str_arg(0) else {
                    return self.refuse("this os call shape", span);
                };
                if key.is_empty() || key.contains('=') || key.contains('\0') {
                    return Ok(tag("invalid"));
                }
                self.charge_mem(key.len() as u64)?;
                self.edit_environment(key, None);
                Ok(Flow::Val(Value::Unit))
            }
            "env_vars_bytes" => {
                let Some(mut entries) = environment_entries() else {
                    return self.trap("alloc-contract", "os.env.bytes", span);
                };
                self.apply_environment_edits(&mut entries);
                self.charge_mem(entries.iter().map(|e| e.len() as u64 + 16).sum())?;
                let mut items = Vec::with_capacity(entries.len());
                for entry in entries {
                    let bytes = entry.into_iter().map(Value::Byte).collect();
                    let inner = self.mint_list(bytes, span)?;
                    items.push(Value::List(inner));
                }
                let list = self.mint_list(items, span)?;
                Ok(Flow::Val(Value::List(list)))
            }
            "env_vars" => {
                // Host vars under the overlay, non-UTF-8 entries
                // skipped (their values are unreachable through this
                // str tier), rendered `K=V` and SORTED — determinism
                // over environ order.
                let mut map: std::collections::BTreeMap<String, String> = std::env::vars_os()
                    .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
                    .collect();
                for (k, v) in &self.env_overlay {
                    match v {
                        Some(v) => map.insert(k.clone(), v.clone()),
                        None => map.remove(k),
                    };
                }
                let items: Vec<Value> = map
                    .into_iter()
                    .map(|(k, v)| Value::owned_text(format!("{k}={v}")))
                    .collect();
                let bytes: u64 = items
                    .iter()
                    .map(|v| match v {
                        Value::Str(s) => s.len() as u64,
                        _ => 0,
                    })
                    .sum();
                self.charge_mem(bytes)?;
                let id = self.mint_list(items, span)?;
                Ok(Flow::Val(Value::List(id)))
            }
            // s137 (#233, `[os.cpus]`): the schedulable core count.
            // The checked machine reads the SAME source the runtime
            // does (`available_parallelism`: a cgroup quota and an
            // affinity mask on linux, `sysctl hw.ncpu` on macOS,
            // `GetSystemInfo` on windows), so the two lanes answer the
            // same number on one host — which is the point of a value
            // that decides how many workers a program starts. It is
            // machine state, so a witness pins the RELATION (`>= 1`)
            // and never the number.
            "os_cpus" => match std::thread::available_parallelism() {
                Err(_) => Ok(tag("io")),
                Ok(n) => Ok(Flow::Val(Value::Int(n.get() as i64))),
            },
            // s215: once the program has moved its working directory,
            // the answer is the machine-local one (`[os.fs.chdir]`).
            // s254 (wolf-lang#834): the name is a materialization in the
            // ambient region (`[mem.region.escape]`), charged to its
            // ledger as the native tiers charge it — `net_read`'s rule
            // (s228), so a `cap:` breach on it traps here too.
            "os_cwd" if self.cwd.is_some() => {
                let s = self
                    .cwd
                    .as_ref()
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_default();
                self.charge_mem(s.len() as u64)?;
                let rid = self.ambient.last().copied().unwrap_or(0);
                self.charge_region_bytes(rid, s.len() as u64, span)?;
                Ok(Flow::Val(Value::owned_text(s)))
            }
            "os_cwd" => match std::env::current_dir() {
                Err(_) => Ok(tag("io")),
                Ok(p) => match p.to_str() {
                    // A non-UTF-8 cwd is unreachable through the str
                    // tier: `io`, same coarsening rule as fs.
                    None => Ok(tag("io")),
                    Some(s) => {
                        self.charge_mem(s.len() as u64)?;
                        let rid = self.ambient.last().copied().unwrap_or(0);
                        self.charge_region_bytes(rid, s.len() as u64, span)?;
                        Ok(Flow::Val(Value::owned_text(s)))
                    }
                },
            },
            // s90/#69: the running executable's path — `os_cwd`'s
            // shape, and the reason std.process's rig can spawn
            // ITSELF instead of hunting for a host-universal binary.
            // In the CHECKED lane the running executable is the test
            // host, not the wolf program; that is the same asymmetry
            // `env_args` already carries and it is what makes the
            // answer spawnable on both lanes.
            // s250 (wolf-lang#810, `[os.proc.exe]`): under `wolf test`
            // the answer above would be the `wolf` binary, and a test
            // re-spawning the program under test would start the
            // compiler with its arguments. Refused by name instead; the
            // driver runs a refused `main` test natively, where
            // `os_exe()` is the test's own binary.
            "os_exe" if self.under_test => self.refuse(OS_EXE_UNDER_TEST, span),
            "os_exe" => match std::env::current_exe() {
                Err(_) => Ok(tag("io")),
                Ok(p) => match p.to_str() {
                    None => Ok(tag("io")),
                    Some(s) => {
                        self.charge_mem(s.len() as u64)?;
                        Ok(Flow::Val(Value::owned_text(s)))
                    }
                },
            },
            "os_exit" => {
                let Some(code) = int_arg(0) else {
                    return self.refuse("this os call shape", span);
                };
                Err(Stop::Exit(code.rem_euclid(256) as u8))
            }
            "os_spawn" => {
                let Some(Value::List(id)) = argv.first() else {
                    return self.refuse("this os call shape", span);
                };
                let mut words = Vec::new();
                for v in self.lists.get(*id).into_iter().flatten() {
                    match v {
                        Value::Str(s) => words.push(s.to_string()),
                        _ => return self.refuse("a non-str argv element", span),
                    }
                }
                // An empty argv names no program: `not_found`.
                let Some((prog, rest)) = words.split_first() else {
                    return Ok(tag("not_found"));
                };
                let mut cmd = std::process::Command::new(prog);
                cmd.args(rest)
                    .stdin(std::process::Stdio::null())
                    // Write-through (#129): the child shares the
                    // HOST process's stdout/stderr — this machine's
                    // buffered print stream cannot capture fd-level
                    // writes, a documented asymmetry (capture is the
                    // named upstream ask).
                    .stdout(std::process::Stdio::inherit())
                    .stderr(std::process::Stdio::inherit())
                    // s215: a child starts in the machine-local working
                    // directory once the program has moved it.
                    .current_dir(
                        self.cwd
                            .clone()
                            .unwrap_or_else(|| std::path::PathBuf::from(".")),
                    );
                // s225: and with the program's environment.
                overlay_child_env(&mut cmd, &self.env_overlay);
                // s232: and an ignored BROKEN_PIPE still ignored.
                let pipe_ignored = self.program_pipe_ignored();
                checked_sig::keep_pipe_ignore(&mut cmd, pipe_ignored);
                // s260 (#682): that hook makes the spawn `execvp`'s, whose
                // `ENOEXEC` fallback is `/bin/sh` (and off glibc so is a
                // hookless spawn's); the exec is made here.
                #[cfg(unix)]
                if (pipe_ignored || EXEC_ALWAYS_OURS)
                    && let Some(plan) =
                        ExecPlan::new(prog, rest, &self.env_overlay, &ChildEnv::default())
                {
                    exec_last(&mut cmd, plan);
                }
                let spawned = cmd.spawn();
                match spawned {
                    Err(e) => Ok(tag(spawn_refusal(&e))),
                    Ok(child) => {
                        let h = self.children.len() as i64;
                        self.children.push(Some(child));
                        Ok(Flow::Val(Value::Int(h)))
                    }
                }
            }
            // s137 (#235, `[os.proc.inherit]`): with an EMPTY inherit
            // set this is `os_spawn` with the program named apart from
            // its arguments; a non-empty set is refused BY NAME — the
            // checked machine is the `wolf` binary interpreting the
            // program, and a descriptor handed to "its child" would be
            // handed to the compiler's child (the s134 records rule:
            // the record names the construct, never a bare
            // `unsupported`).
            "os_spawn_with" => {
                let (Some(exe), Some(Value::List(args_id)), Some(Value::List(inherit_id))) =
                    (str_arg(0), argv.get(1), argv.get(2))
                else {
                    return self.refuse("this os call shape", span);
                };
                let inherited = self.lists.get(*inherit_id).is_some_and(|l| !l.is_empty());
                if inherited {
                    return self.refuse(
                        "fd inheritance across os_spawn_with in checked execution",
                        span,
                    );
                }
                if exe.is_empty() {
                    return Ok(tag("not_found"));
                }
                let mut words = Vec::new();
                for v in self.lists.get(*args_id).into_iter().flatten() {
                    match v {
                        Value::Str(s) => words.push(s.to_string()),
                        _ => return self.refuse("a non-str argv element", span),
                    }
                }
                let mut cmd = std::process::Command::new(&exe);
                cmd.args(&words)
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::inherit())
                    .stderr(std::process::Stdio::inherit())
                    // s215: a child starts in the machine-local working
                    // directory once the program has moved it.
                    .current_dir(
                        self.cwd
                            .clone()
                            .unwrap_or_else(|| std::path::PathBuf::from(".")),
                    );
                // s225: and with the program's environment.
                overlay_child_env(&mut cmd, &self.env_overlay);
                // s232: and an ignored BROKEN_PIPE still ignored.
                let pipe_ignored = self.program_pipe_ignored();
                checked_sig::keep_pipe_ignore(&mut cmd, pipe_ignored);
                // s260 (#682): that hook makes the spawn `execvp`'s, whose
                // `ENOEXEC` fallback is `/bin/sh` (and off glibc so is a
                // hookless spawn's); the exec is made here.
                #[cfg(unix)]
                if (pipe_ignored || EXEC_ALWAYS_OURS)
                    && let Some(plan) =
                        ExecPlan::new(&exe, &words, &self.env_overlay, &ChildEnv::default())
                {
                    exec_last(&mut cmd, plan);
                }
                let spawned = cmd.spawn();
                match spawned {
                    Err(e) => Ok(tag(spawn_refusal(&e))),
                    Ok(child) => {
                        let h = self.children.len() as i64;
                        self.children.push(Some(child));
                        Ok(Flow::Val(Value::Int(h)))
                    }
                }
            }
            // s215 (`[os.proc.fds]`, pelt's H2): the spawn with a
            // descriptor map, SERVED here — unlike `os_spawn_with`'s net
            // set. Every source is a handle of the machine's own fs table
            // (a pipe end, a file the program opened) or one of 0..2, so
            // what the child receives is exactly what the program made;
            // nothing of the compiler's is handed over that the program
            // did not name. The map's rules and their order are
            // `wolf_rt::os`'s, entry for entry: shape (`invalid`), host
            // (`unsupported` on windows), sources (`io`), program.
            // Stated asymmetry, `[os.proc.spawn]`'s: 0..2 as SOURCES are
            // the `wolf` process's own streams, and this machine's
            // `print` stream is a buffer no child can enter.
            "os_spawn_fds" => {
                let (Some(exe), Some(Value::List(args_id)), Some(Value::List(map_id))) =
                    (str_arg(0), argv.get(1), argv.get(2))
                else {
                    return self.refuse("this os call shape", span);
                };
                let mut flat = Vec::new();
                for v in self.lists.get(*map_id).into_iter().flatten() {
                    match v {
                        Value::Int(n) => flat.push(*n),
                        _ => return self.refuse("a non-int descriptor map element", span),
                    }
                }
                let Some(entries) = fd_map_of(&flat) else {
                    return Ok(tag("invalid"));
                };
                if cfg!(not(unix)) && !entries.is_empty() {
                    return Ok(tag("unsupported"));
                }
                let mut placed = Vec::with_capacity(entries.len());
                for &(t, s) in &entries {
                    match s {
                        None => placed.push((t, None)),
                        Some(h) => match self.map_source(h) {
                            None => return Ok(tag("io")),
                            Some(f) => placed.push((t, Some(f))),
                        },
                    }
                }
                if exe.is_empty() {
                    return Ok(tag("not_found"));
                }
                let mut words = Vec::new();
                for v in self.lists.get(*args_id).into_iter().flatten() {
                    match v {
                        Value::Str(s) => words.push(s.to_string()),
                        _ => return self.refuse("a non-str argv element", span),
                    }
                }
                match spawn_mapped(
                    &exe,
                    &words,
                    &placed,
                    self.cwd.as_deref(),
                    None,
                    &self.env_overlay,
                    self.program_pipe_ignored(),
                ) {
                    Err(e) => Ok(tag(spawn_refusal(&e))),
                    Ok(child) => {
                        let h = self.children.len() as i64;
                        self.children.push(Some(child));
                        Ok(Flow::Val(Value::Int(h)))
                    }
                }
            }
            // s215 (`[os.proc.pipe]`): a real host pipe, both ends in the
            // machine's fs table (close-on-exec, as std makes them), so
            // the fs calls serve them and a map can hand either end to a
            // child. The pair is a tuple: the positional Struct a tuple
            // expression builds.
            "os_pipe" => match std::io::pipe() {
                Err(_) => Ok(tag("io")),
                Ok((r, w)) => {
                    #[cfg(unix)]
                    let (rf, wf) = (
                        std::fs::File::from(std::os::fd::OwnedFd::from(r)),
                        std::fs::File::from(std::os::fd::OwnedFd::from(w)),
                    );
                    #[cfg(windows)]
                    let (rf, wf) = (
                        std::fs::File::from(std::os::windows::io::OwnedHandle::from(r)),
                        std::fs::File::from(std::os::windows::io::OwnedHandle::from(w)),
                    );
                    if self.files.len() < FS_FIRST_HANDLE {
                        self.files.resize_with(FS_FIRST_HANDLE, || None);
                    }
                    let rh = self.files.len() as i64;
                    self.files.push(Some(rf));
                    self.files.push(Some(wf));
                    Ok(Flow::Val(Value::Struct {
                        fields: vec![
                            ("0".to_string(), Value::Int(rh)),
                            ("1".to_string(), Value::Int(rh + 1)),
                        ]
                        .into(),
                    }))
                }
            },
            // s215 (`[os.fs.chdir]`): the machine-local working directory
            // moves (see the `cwd` field for why it is not the host's).
            // The host's answers are asked of the host: the target is
            // resolved against the current one and canonicalized (the
            // path `getcwd` would then report), must be a directory
            // (`io` otherwise, as ENOTDIR is), and on unix must be
            // searchable (`access(X_OK)`, chdir's own permission).
            // s230 (wolf-lang#704, `[os.fs.umask]`): the PROCESS's mask,
            // really set — unlike the working directory and the
            // environment, which this machine keeps to itself. A
            // machine-local mask could only be honoured by a second
            // host call after each creation (the file would exist at
            // the host's mask first), which is the window the mask
            // exists to close; so this machine's creations, and its
            // children, read the one the host keeps. A host embedding
            // several checked runs in one process runs those that call
            // this one at a time.
            "os_umask" => {
                let Some(mask) = int_arg(0) else {
                    return self.refuse("this os call shape", span);
                };
                if !(0..=0o777).contains(&mask) {
                    return Ok(tag("invalid"));
                }
                #[cfg(unix)]
                {
                    // SAFETY: `umask` cannot fail and takes no pointer.
                    let old = unsafe { libc::umask(mask as libc::mode_t) };
                    Ok(Flow::Val(Value::Int(i64::from(old))))
                }
                #[cfg(not(unix))]
                {
                    Ok(tag("unsupported"))
                }
            }
            "os_chdir" => {
                let Some(path) = str_arg(0) else {
                    return self.refuse("this os call shape", span);
                };
                let joined = resolve_in(&self.cwd, path);
                let canon = match std::fs::canonicalize(&joined) {
                    Err(e) => {
                        return Ok(tag(match e.kind() {
                            std::io::ErrorKind::NotFound => "not_found",
                            std::io::ErrorKind::PermissionDenied => "denied",
                            _ => "io",
                        }));
                    }
                    Ok(c) => c,
                };
                if !canon.is_dir() {
                    return Ok(tag("io"));
                }
                if !dir_searchable(&canon) {
                    return Ok(tag("denied"));
                }
                self.cwd = Some(plain_path(canon));
                Ok(Flow::Val(Value::Unit))
            }
            // s215 (`[os.fs.isatty]`): asked of the host descriptor the
            // handle names — for 0..2 the `wolf` process's own streams.
            "os_isatty" => {
                let Some(fd) = int_arg(0) else {
                    return self.refuse("this os call shape", span);
                };
                use std::io::IsTerminal as _;
                match self.fs_handle(fd) {
                    None => Ok(tag("io")),
                    Some(f) => Ok(Flow::Val(Value::Bool(f.is_terminal()))),
                }
            }
            // s219 (`[os.proc.job]`): `os_spawn_fds` with the job trio
            // done in the child's hook — the group, the terminal's
            // foreground, the meanings set back to default — and the
            // parent's half of the double `setpgid`/`tcsetpgrp`. Read in
            // `wolf_rt`'s order: shape, host, tty, sources, program.
            "os_spawn_job" => {
                let (Some(exe), Some(Value::List(args_id)), Some(Value::List(map_id))) =
                    (str_arg(0), argv.get(1), argv.get(2))
                else {
                    return self.refuse("this os call shape", span);
                };
                let (Some(group), Some(tty), Some(defaults)) = (int_arg(3), int_arg(4), int_arg(5))
                else {
                    return self.refuse("this os call shape", span);
                };
                let mut flat = Vec::new();
                for v in self.lists.get(*map_id).into_iter().flatten() {
                    match v {
                        Value::Int(n) => flat.push(*n),
                        _ => return self.refuse("a non-int descriptor map element", span),
                    }
                }
                let Some(entries) = fd_map_of(&flat) else {
                    return Ok(tag("invalid"));
                };
                if group < -1 || tty < -1 || defaults < 0 || defaults & !SIG_ALL != 0 {
                    return Ok(tag("invalid"));
                }
                let plain = group == -1 && tty == -1 && defaults == 0;
                if cfg!(not(unix)) && !(plain && entries.is_empty()) {
                    return Ok(tag("unsupported"));
                }
                let mut tty_file = None;
                if tty >= 0 {
                    use std::io::IsTerminal as _;
                    match self.fs_handle(tty).and_then(|f| f.try_clone().ok()) {
                        Some(f) if f.is_terminal() => tty_file = Some(f),
                        _ => return Ok(tag("io")),
                    }
                }
                let mut placed = Vec::with_capacity(entries.len());
                for &(t, s) in &entries {
                    match s {
                        None => placed.push((t, None)),
                        Some(h) => match self.map_source(h) {
                            None => return Ok(tag("io")),
                            Some(f) => placed.push((t, Some(f))),
                        },
                    }
                }
                if exe.is_empty() {
                    return Ok(tag("not_found"));
                }
                let mut words = Vec::new();
                for v in self.lists.get(*args_id).into_iter().flatten() {
                    match v {
                        Value::Str(s) => words.push(s.to_string()),
                        _ => return self.refuse("a non-str argv element", span),
                    }
                }
                let job = (!plain).then(|| CheckedJob {
                    session: false,
                    group,
                    tty: tty_file,
                    defaults,
                    dir: None,
                    env: ChildEnv::default(),
                });
                match spawn_mapped(
                    &exe,
                    &words,
                    &placed,
                    self.cwd.as_deref(),
                    job.as_ref(),
                    &self.env_overlay,
                    self.program_pipe_ignored(),
                ) {
                    Err(e) => Ok(tag(spawn_refusal(&e))),
                    Ok(child) => {
                        let h = self.children.len() as i64;
                        self.children.push(Some(child));
                        Ok(Flow::Val(Value::Int(h)))
                    }
                }
            }
            // `[os.proc.env]`: `os_spawn_job`'s path with an environment
            // and a directory for this child. Read in `wolf_rt`'s order:
            // shape, host, terminal, directory, sources, program.
            "os_spawn_env" => {
                let (
                    Some(exe),
                    Some(Value::List(args_id)),
                    Some(Value::List(env_id)),
                    Some(Value::List(map_id)),
                ) = (str_arg(0), argv.get(1), argv.get(2), argv.get(5))
                else {
                    return self.refuse("this os call shape", span);
                };
                let (Some(how), Some(dir), Some(group), Some(tty), Some(defaults)) =
                    (int_arg(3), int_arg(4), int_arg(6), int_arg(7), int_arg(8))
                else {
                    return self.refuse("this os call shape", span);
                };
                let heads: Vec<Value> = clone_payload_vec!(self.lists[*env_id]);
                let mut changes = Vec::with_capacity(heads.len());
                for h in &heads {
                    let Some(Ok(entry)) = self.bytes_of(Some(h)) else {
                        return self.refuse("this os call shape", span);
                    };
                    match env_change(&entry) {
                        Some(c) => changes.push(c),
                        None => return Ok(tag("invalid")),
                    }
                }
                let mut flat = Vec::new();
                for v in self.lists.get(*map_id).into_iter().flatten() {
                    match v {
                        Value::Int(n) => flat.push(*n),
                        _ => return self.refuse("a non-int descriptor map element", span),
                    }
                }
                let Some(entries) = fd_map_of(&flat) else {
                    return Ok(tag("invalid"));
                };
                let session = how & 2 != 0;
                if !(0..=3).contains(&how)
                    || (session && (group != -1 || tty != -1))
                    || dir < -1
                    || group < -1
                    || tty < -1
                    || defaults < 0
                    || defaults & !SIG_ALL != 0
                {
                    return Ok(tag("invalid"));
                }
                let plain = !session && dir == -1 && group == -1 && tty == -1 && defaults == 0;
                let text = changes.iter().all(|(k, v)| {
                    std::str::from_utf8(k).is_ok()
                        && v.as_ref().is_none_or(|v| std::str::from_utf8(v).is_ok())
                });
                if cfg!(not(unix)) && !(plain && entries.is_empty() && text) {
                    return Ok(tag("unsupported"));
                }
                let mut tty_file = None;
                if tty >= 0 {
                    use std::io::IsTerminal as _;
                    match self.fs_handle(tty).and_then(|f| f.try_clone().ok()) {
                        Some(f) if f.is_terminal() => tty_file = Some(f),
                        _ => return Ok(tag("io")),
                    }
                }
                let mut dir_file = None;
                if dir >= 0 {
                    let Some(f) = self.fs_handle(dir).and_then(|f| f.try_clone().ok()) else {
                        return Ok(tag("io"));
                    };
                    match f.metadata() {
                        Err(e) => {
                            fs_host_error(&e);
                            return Ok(tag("io"));
                        }
                        Ok(m) if !m.is_dir() => {
                            #[cfg(unix)]
                            fs_host_error(&std::io::Error::from_raw_os_error(libc::ENOTDIR));
                            return Ok(tag("invalid"));
                        }
                        Ok(_) => dir_file = Some(f),
                    }
                }
                let mut placed = Vec::with_capacity(entries.len());
                for &(t, s) in &entries {
                    match s {
                        None => placed.push((t, None)),
                        Some(h) => match self.map_source(h) {
                            None => return Ok(tag("io")),
                            Some(f) => placed.push((t, Some(f))),
                        },
                    }
                }
                if exe.is_empty() {
                    return Ok(tag("not_found"));
                }
                let mut words = Vec::new();
                for v in self.lists.get(*args_id).into_iter().flatten() {
                    match v {
                        Value::Str(s) => words.push(s.to_string()),
                        _ => return self.refuse("a non-str argv element", span),
                    }
                }
                let job = CheckedJob {
                    session,
                    group,
                    tty: tty_file,
                    defaults,
                    dir: dir_file,
                    env: ChildEnv {
                        empty: how & 1 != 0,
                        changes,
                    },
                };
                match spawn_mapped(
                    &exe,
                    &words,
                    &placed,
                    self.cwd.as_deref(),
                    Some(&job),
                    &self.env_overlay,
                    self.program_pipe_ignored(),
                ) {
                    Err(e) => Ok(tag(spawn_refusal(&e))),
                    Ok(child) => {
                        let h = self.children.len() as i64;
                        self.children.push(Some(child));
                        Ok(Flow::Val(Value::Int(h)))
                    }
                }
            }
            // s290 (`[os.proc.session]`): `os_spawn_job`'s path with the
            // child leading a new session first. Read in `wolf_rt`'s
            // order: shape, host, sources, program.
            "os_spawn_session" => {
                let (Some(exe), Some(Value::List(args_id)), Some(Value::List(map_id))) =
                    (str_arg(0), argv.get(1), argv.get(2))
                else {
                    return self.refuse("this os call shape", span);
                };
                let Some(defaults) = int_arg(3) else {
                    return self.refuse("this os call shape", span);
                };
                let mut flat = Vec::new();
                for v in self.lists.get(*map_id).into_iter().flatten() {
                    match v {
                        Value::Int(n) => flat.push(*n),
                        _ => return self.refuse("a non-int descriptor map element", span),
                    }
                }
                let Some(entries) = fd_map_of(&flat) else {
                    return Ok(tag("invalid"));
                };
                if defaults < 0 || defaults & !SIG_ALL != 0 {
                    return Ok(tag("invalid"));
                }
                if cfg!(not(unix)) {
                    return Ok(tag("unsupported"));
                }
                let mut placed = Vec::with_capacity(entries.len());
                for &(t, s) in &entries {
                    match s {
                        None => placed.push((t, None)),
                        Some(h) => match self.map_source(h) {
                            None => return Ok(tag("io")),
                            Some(f) => placed.push((t, Some(f))),
                        },
                    }
                }
                if exe.is_empty() {
                    return Ok(tag("not_found"));
                }
                let mut words = Vec::new();
                for v in self.lists.get(*args_id).into_iter().flatten() {
                    match v {
                        Value::Str(s) => words.push(s.to_string()),
                        _ => return self.refuse("a non-str argv element", span),
                    }
                }
                let job = CheckedJob {
                    session: true,
                    group: -1,
                    tty: None,
                    defaults,
                    dir: None,
                    env: ChildEnv::default(),
                };
                match spawn_mapped(
                    &exe,
                    &words,
                    &placed,
                    self.cwd.as_deref(),
                    Some(&job),
                    &self.env_overlay,
                    self.program_pipe_ignored(),
                ) {
                    Err(e) => Ok(tag(spawn_refusal(&e))),
                    Ok(child) => {
                        let h = self.children.len() as i64;
                        self.children.push(Some(child));
                        Ok(Flow::Val(Value::Int(h)))
                    }
                }
            }
            // s232 (#141, `[os.proc.self]`): the `wolf` process's id
            // — the checked program runs as it, as `os_exec` replaces it
            // — and its parent's.
            "os_pid" => Ok(Flow::Val(Value::Int(i64::from(std::process::id())))),
            "os_ppid" => {
                #[cfg(unix)]
                {
                    Ok(Flow::Val(Value::Int(i64::from(
                        std::os::unix::process::parent_id(),
                    ))))
                }
                #[cfg(not(unix))]
                {
                    Ok(tag("unsupported"))
                }
            }
            // s236 (#633, `[os.proc.ids]`): who the `wolf` process runs
            // as — the checked program runs as it — in the host's own
            // words.
            "os_uid" | "os_euid" | "os_gid" | "os_egid" => match checked_ids::id(name) {
                Some(v) => Ok(Flow::Val(Value::Int(v))),
                None => Ok(tag("unsupported")),
            },
            "os_groups" => match checked_ids::groups() {
                Err(t) => Ok(tag(t)),
                Ok(gs) => {
                    let items: Vec<Value> = gs.iter().map(|&g| Value::Int(i64::from(g))).collect();
                    self.charge_mem(8 * items.len() as u64)?;
                    let id = self.mint_list(items, span)?;
                    Ok(Flow::Val(Value::List(id)))
                }
            },
            // s236 (#742, `[os.proc.ids.set]`): the PROCESS's ids,
            // really set — as `os_umask` sets the real mask and
            // `os_exec` replaces the real process: there is no
            // machine-local identity a host would check. The shape,
            // then the host, then `wolf_rt::ids`'s drop step for step:
            // an error only with the process exactly as it was, and
            // otherwise the same abort.
            "os_set_ids" => {
                let (Some(uid), Some(gid), Some(Value::List(list))) =
                    (int_arg(0), int_arg(1), argv.get(2))
                else {
                    return self.refuse("this os call shape", span);
                };
                let mut flat = Vec::new();
                for v in self.lists.get(*list).into_iter().flatten() {
                    match v {
                        Value::Int(n) => flat.push(*n),
                        _ => return self.refuse("a non-int group id", span),
                    }
                }
                let Some((u, g, set)) = checked_ids::ids_shape(uid, gid, &flat) else {
                    return Ok(tag("invalid"));
                };
                match checked_ids::drop_to(u, g, &set) {
                    Ok(()) => Ok(Flow::Val(Value::Unit)),
                    Err(t) => Ok(tag(t)),
                }
            }
            // s219: the child's OS pid, and its status — an exit code,
            // or -N for a death by signal N (reaps, as `os_wait`).
            "os_proc_pid" => {
                let Some(h) = int_arg(0) else {
                    return self.refuse("this os call shape", span);
                };
                match usize::try_from(h).ok().and_then(|i| self.children.get(i)) {
                    Some(Some(c)) => Ok(Flow::Val(Value::Int(i64::from(c.id())))),
                    _ => Ok(tag("io")),
                }
            }
            // s242 (wolf-lang#680, `[os.proc.poll]`): never blocks — the
            // first child of the machine's table that ended or stopped
            // since it was last looked at, `(h, status)` (256 + N a stop
            // by host signal N), or `(-1, n)`, n the children still live.
            // One `waitpid` per live child, never `waitpid(-1)`: the
            // `wolf` process may host other runs' children.
            // s246 (ruling #88 R3 D): `os_wait_poll_core` is the same poll
            // with a core answered as `-(256 + N)`.
            // s247 (ruling #90, `[os.proc.fork]`; ruling #95 R4 C): the machine
            // is the `wolf` process interpreting the program, so a fork would
            // fork the compiler with its machine, its buffered print stream
            // and, under `conform-run`, its observation record. It answers
            // `unsupported` on every host instead — the row a program meets on
            // windows — so a program with an in-process path (pelt's
            // subshells) takes it and runs to its end here.
            "os_fork" => Ok(tag("unsupported")),
            // wolf-lang#1153 (`[os.proc.subreaper]`, `[os.proc.poll.adopted]`):
            // the `wolf` process's own attribute, and the poll of its children
            // that the checked machine's table does not hold.
            "os_subreaper_set" => {
                let Some(Value::Bool(on)) = argv.first() else {
                    return self.refuse("this os call shape", span);
                };
                match checked_subreaper_set(*on) {
                    Ok(prev) => Ok(Flow::Val(Value::Bool(prev))),
                    Err(t) => Ok(tag(t)),
                }
            }
            "os_subreaper" => match checked_subreaper() {
                Ok(on) => Ok(Flow::Val(Value::Bool(on))),
                Err(t) => Ok(tag(t)),
            },
            "os_wait_adopted_poll" => match checked_poll_adopted(&self.children) {
                Ok((pid, st)) => Ok(Flow::Val(Value::Struct {
                    fields: vec![
                        ("0".to_string(), Value::Int(pid)),
                        ("1".to_string(), Value::Int(st)),
                    ]
                    .into(),
                })),
                Err(t) => Ok(tag(t)),
            },
            "os_wait_poll" | "os_wait_poll_core" => {
                match checked_poll(&mut self.children, name == "os_wait_poll_core") {
                    Ok((h, st)) => Ok(Flow::Val(Value::Struct {
                        fields: vec![
                            ("0".to_string(), Value::Int(h)),
                            ("1".to_string(), Value::Int(st)),
                        ]
                        .into(),
                    })),
                    Err(t) => Ok(tag(t)),
                }
            }
            "os_wait_status" | "os_wait_status_core" => {
                let core_asked = name == "os_wait_status_core";
                let Some(h) = int_arg(0) else {
                    return self.refuse("this os call shape", span);
                };
                let Some(slot) = usize::try_from(h)
                    .ok()
                    .and_then(|i| self.children.get_mut(i))
                else {
                    return Ok(tag("io"));
                };
                let Some(child) = slot.as_mut() else {
                    return Ok(tag("io"));
                };
                match child.wait() {
                    Err(_) => Ok(tag("io")),
                    Ok(status) => {
                        *slot = None;
                        if let Some(c) = status.code() {
                            return Ok(Flow::Val(Value::Int(i64::from(c))));
                        }
                        #[cfg(unix)]
                        {
                            use std::os::unix::process::ExitStatusExt as _;
                            if let Some(sig) = status.signal() {
                                // s246 (#785, ruling #88 R3 D): a core is
                                // `-(256 + N)` only for the `_core` sibling.
                                let n = i64::from(sig);
                                let v = if core_asked && status.core_dumped() {
                                    -(256 + n)
                                } else {
                                    -n
                                };
                                return Ok(Flow::Val(Value::Int(v)));
                            }
                        }
                        Ok(tag("io"))
                    }
                }
            }
            // s219 (`[os.term]`): the host's own terminal, through the
            // descriptor the handle names (0..2 the `wolf` process's).
            "os_pgid" => match checked_term::pgid() {
                Ok(p) => Ok(Flow::Val(Value::Int(p))),
                Err(t) => Ok(tag(t)),
            },
            // s290 (`[os.term.session]`): the `wolf` process's session id.
            "os_sid" => match checked_term::sid() {
                Ok(p) => Ok(Flow::Val(Value::Int(p))),
                Err(t) => Ok(tag(t)),
            },
            // wolf-lang#1677 (`[os.term.session.of]`): another process's, the
            // host's number beside a refusal (`[os.fs.error]`).
            "os_sid_of" => {
                let Some(pid) = int_arg(0) else {
                    return self.refuse("this os call shape", span);
                };
                match checked_term::sid_of(pid) {
                    Ok(s) => Ok(Flow::Val(Value::Int(s))),
                    Err((t, n)) => {
                        FS_HOST_ERROR.with(|c| c.set(n));
                        Ok(tag(t))
                    }
                }
            }
            "os_term_foreground" | "os_term_mode" => {
                let Some(fd) = int_arg(0) else {
                    return self.refuse("this os call shape", span);
                };
                let Some(f) = self.fs_handle(fd) else {
                    return Ok(tag(if cfg!(unix) { "io" } else { "unsupported" }));
                };
                let r = if name == "os_term_mode" {
                    checked_term::mode_of(&f)
                } else {
                    checked_term::foreground(&f)
                };
                match r {
                    Ok(v) => Ok(Flow::Val(Value::Int(v))),
                    Err(t) => Ok(tag(t)),
                }
            }
            // s234 (#719, `[os.term.size]`, `[os.term.chars]`): the
            // host's own terminal, as for the mode.
            "os_term_size" | "os_term_chars" => {
                let Some(fd) = int_arg(0) else {
                    return self.refuse("this os call shape", span);
                };
                let Some(f) = self.fs_handle(fd) else {
                    return Ok(tag(if cfg!(unix) { "io" } else { "unsupported" }));
                };
                if name == "os_term_size" {
                    return match checked_term::size(&f) {
                        Ok((rows, cols)) => Ok(Flow::Val(Value::Struct {
                            fields: vec![
                                ("0".to_string(), Value::Int(rows)),
                                ("1".to_string(), Value::Int(cols)),
                            ]
                            .into(),
                        })),
                        Err(t) => Ok(tag(t)),
                    };
                }
                match checked_term::chars(&f) {
                    Ok(cs) => {
                        let items: Vec<Value> = cs.iter().map(|&c| Value::Int(c)).collect();
                        drop(f);
                        self.charge_mem(8 * items.len() as u64)?;
                        let id = self.mint_list(items, span)?;
                        Ok(Flow::Val(Value::List(id)))
                    }
                    Err(t) => Ok(tag(t)),
                }
            }
            // s248 (wolf-lang#794, `[os.term.restore]`): the registration —
            // the runtime's order of refusal (the mode's shape `invalid`,
            // windows `unsupported`, a closed, forged or non-terminal
            // handle `io`); a duplicate of the terminal's descriptor kept,
            // the last registration winning. The machine restores at its
            // own end, on the host's terminal.
            "os_term_restore_at_exit" => {
                let (Some(fd), Some(v)) = (int_arg(0), int_arg(1)) else {
                    return self.refuse("this os call shape", span);
                };
                let bytes = match self.bytes_of(argv.get(2)) {
                    None => return self.refuse("this os call shape", span),
                    Some(Err(())) => return Ok(tag("invalid")),
                    Some(Ok(b)) => b,
                };
                if v < 0 || v & !TERM_MODE_VALID != 0 {
                    return Ok(tag("invalid"));
                }
                if !cfg!(unix) {
                    return Ok(tag("unsupported"));
                }
                let Some(f) = self.fs_handle(fd).and_then(|h| h.try_clone().ok()) else {
                    return Ok(tag("io"));
                };
                if checked_term::mode_of(&f).is_err() {
                    return Ok(tag("io"));
                }
                self.term_restore = Some((f, v, bytes));
                Ok(Flow::Val(Value::Unit))
            }
            "os_term_set_foreground" | "os_term_set_mode" => {
                let (Some(fd), Some(v)) = (int_arg(0), int_arg(1)) else {
                    return self.refuse("this os call shape", span);
                };
                if name == "os_term_set_mode" && (v < 0 || v & !TERM_MODE_VALID != 0) {
                    return Ok(tag("invalid"));
                }
                let Some(f) = self.fs_handle(fd) else {
                    return Ok(tag(if cfg!(unix) { "io" } else { "unsupported" }));
                };
                let r = if name == "os_term_set_mode" {
                    checked_term::set_mode(&f, v)
                } else {
                    checked_term::set_foreground(&f, v)
                };
                match r {
                    Ok(()) => Ok(Flow::Val(Value::Unit)),
                    Err(t) => Ok(tag(t)),
                }
            }
            // s292 (`[os.term.pty]`): the pair, opened in the `wolf` process
            // and held in the machine's own table, `os_pipe`'s way.
            "os_term_open_pty" => {
                #[cfg(unix)]
                {
                    match checked_term::open_pty() {
                        Ok((m, s)) => {
                            if self.files.len() < FS_FIRST_HANDLE {
                                self.files.resize_with(FS_FIRST_HANDLE, || None);
                            }
                            let mh = self.files.len() as i64;
                            self.files.push(Some(m));
                            self.files.push(Some(s));
                            Ok(Flow::Val(Value::Struct {
                                fields: vec![
                                    ("0".to_string(), Value::Int(mh)),
                                    ("1".to_string(), Value::Int(mh + 1)),
                                ]
                                .into(),
                            }))
                        }
                        Err((t, n)) => {
                            FS_HOST_ERROR.with(|c| c.set(n));
                            Ok(tag(t))
                        }
                    }
                }
                #[cfg(not(unix))]
                {
                    Ok(tag("unsupported"))
                }
            }
            "os_term_pty_name" => {
                let Some(fd) = int_arg(0) else {
                    return self.refuse("this os call shape", span);
                };
                if !cfg!(unix) {
                    return Ok(tag("unsupported"));
                }
                let Some(f) = self.fs_handle(fd) else {
                    return Ok(tag("io"));
                };
                #[cfg(unix)]
                {
                    match checked_term::pty_name(&f) {
                        Ok(name) => {
                            drop(f);
                            Ok(Flow::Val(self.mint_str(name, span)?))
                        }
                        Err(t) => Ok(tag(t)),
                    }
                }
                #[cfg(not(unix))]
                {
                    drop(f);
                    Ok(tag("unsupported"))
                }
            }
            // s292 (`[os.term.size.set]`): the shape (each field 0..65535)
            // before the host and the handle.
            "os_term_set_size" => {
                let (Some(fd), Some(r), Some(c), Some(x), Some(y)) =
                    (int_arg(0), int_arg(1), int_arg(2), int_arg(3), int_arg(4))
                else {
                    return self.refuse("this os call shape", span);
                };
                let w = [r, c, x, y];
                if !w.iter().all(|v| (0..=65535).contains(v)) {
                    return Ok(tag("invalid"));
                }
                if !cfg!(unix) {
                    return Ok(tag("unsupported"));
                }
                let Some(f) = self.fs_handle(fd) else {
                    return Ok(tag("io"));
                };
                #[cfg(unix)]
                {
                    match checked_term::set_size(&f, w) {
                        Ok(()) => Ok(Flow::Val(Value::Unit)),
                        Err(t) => Ok(tag(t)),
                    }
                }
                #[cfg(not(unix))]
                {
                    drop((f, w));
                    Ok(tag("unsupported"))
                }
            }
            // s292 (`[os.term.attr]`): the runtime's order of refusal — the
            // shape (`invalid`), the host (`unsupported`: windows, an op it
            // lacks, a speed outside the table), the handle (`io`), then the
            // host's answer and the read-back.
            "os_term_attr" | "os_term_set_attr" => {
                let (Some(fd), Some(op)) = (int_arg(0), int_arg(1)) else {
                    return self.refuse("this os call shape", span);
                };
                let set = name == "os_term_set_attr";
                let v = if set {
                    let Some(v) = int_arg(2) else {
                        return self.refuse("this os call shape", span);
                    };
                    v
                } else {
                    0
                };
                let Some(kind) = checked_term::attr_kind(op) else {
                    return Ok(tag("invalid"));
                };
                if set && !checked_term::attr_fits(kind, v) {
                    return Ok(tag("invalid"));
                }
                #[cfg(not(unix))]
                {
                    let _ = fd;
                    Ok(tag("unsupported"))
                }
                #[cfg(unix)]
                {
                    let Some(place) = checked_term::field(op) else {
                        return Ok(tag("unsupported"));
                    };
                    if set && kind == 3 && !checked_term::speed_known(v) {
                        return Ok(tag("unsupported"));
                    }
                    let Some(f) = self.fs_handle(fd) else {
                        return Ok(tag("io"));
                    };
                    if set {
                        match checked_term::set_attr(&f, place, v) {
                            Ok(()) => Ok(Flow::Val(Value::Unit)),
                            Err(t) => Ok(tag(t)),
                        }
                    } else {
                        match checked_term::attr(&f, place) {
                            Ok(x) => Ok(Flow::Val(Value::Int(x))),
                            Err(t) => Ok(tag(t)),
                        }
                    }
                }
            }
            // s225 (`[os.proc.exec]`, wolf-lang#534): replace the running
            // program — and here the running program is the `wolf`
            // process interpreting it, so a successful exec REPLACES
            // `wolf`, as a native exec replaces the binary: the pid stays,
            // the image goes. `wolf_rt::exec`'s rules and their order,
            // entry for entry: shape (`invalid`), host (`unsupported` on
            // windows), sources (`io`, the machine's own table or 0..2),
            // program (`not_found`/`denied`/`io`, searched along the
            // HANDED environment's PATH). Then three things only this
            // machine has to do, each undone if the exec fails: its
            // buffered print stream is written to descriptor 1 (the bytes
            // a native program printed are already there), the process
            // enters the machine-local working directory, and `SIGPIPE`
            // goes back to the default (the `wolf` binary ignores it, as
            // Rust programs do; the program it runs never asked to).
            // Under `conform-run` no record follows a successful exec: the
            // observation ended with the program.
            "os_exec" => {
                let (
                    Some(exe),
                    Some(Value::List(argv_id)),
                    Some(Value::List(env_id)),
                    Some(Value::List(map_id)),
                ) = (str_arg(0), argv.get(1), argv.get(2), argv.get(3))
                else {
                    return self.refuse("this os call shape", span);
                };
                let mut words = Vec::new();
                for v in self.lists.get(*argv_id).into_iter().flatten() {
                    match v {
                        Value::Str(s) => words.push(s.to_string()),
                        _ => return self.refuse("a non-str argv element", span),
                    }
                }
                let mut entries = Vec::new();
                for v in self.lists.get(*env_id).into_iter().flatten() {
                    match v {
                        Value::Str(s) => entries.push(s.to_string()),
                        _ => return self.refuse("a non-str environment entry", span),
                    }
                }
                let mut flat = Vec::new();
                for v in self.lists.get(*map_id).into_iter().flatten() {
                    match v {
                        Value::Int(n) => flat.push(*n),
                        _ => return self.refuse("a non-int descriptor map element", span),
                    }
                }
                let entry_ok = |e: &String| match e.split_once('=') {
                    None => false,
                    Some((name, _)) => !name.is_empty() && !e.contains('\0'),
                };
                if words.is_empty()
                    || exe.contains('\0')
                    || words.iter().any(|w| w.contains('\0'))
                    || !entries.iter().all(entry_ok)
                {
                    return Ok(tag("invalid"));
                }
                let Some(map) = fd_map_of(&flat) else {
                    return Ok(tag("invalid"));
                };
                if cfg!(not(unix)) {
                    return Ok(tag("unsupported"));
                }
                let mut placed = Vec::with_capacity(map.len());
                for &(t, s) in &map {
                    match s {
                        None => placed.push((t, None)),
                        Some(h) => match self.map_source(h) {
                            None => return Ok(tag("io")),
                            Some(f) => placed.push((t, Some(f))),
                        },
                    }
                }
                let search = entries
                    .iter()
                    .find_map(|e| e.strip_prefix("PATH="))
                    .unwrap_or(EXEC_DEFAULT_PATH)
                    .to_string();
                let program = match exec_resolve(&exe, &search, &self.cwd) {
                    Ok(p) => p,
                    Err(t) => return Ok(tag(t)),
                };
                // Descriptors 1 and 2 get what the program printed so far;
                // the buffers are emptied so a failed exec's record does
                // not carry them twice (the bytes are on the streams,
                // ahead of the record — `[os.proc.spawn]`'s asymmetry).
                {
                    use std::io::Write as _;
                    let mut out = std::io::stdout().lock();
                    let _ = out.write_all(&self.stdout);
                    let _ = out.flush();
                    let mut err = std::io::stderr().lock();
                    let _ = err.write_all(&self.stderr);
                    let _ = err.flush();
                }
                self.stdout.clear();
                self.stderr.clear();
                let pipe_ignored = self.program_pipe_ignored();
                match exec_replace(
                    &program,
                    &words,
                    &entries,
                    &placed,
                    self.cwd.as_deref(),
                    pipe_ignored,
                ) {
                    Err(t) => Ok(tag(t)),
                    Ok(never) => match never {},
                }
            }
            "os_wait" => {
                let Some(h) = int_arg(0) else {
                    return self.refuse("this os call shape", span);
                };
                let Some(slot) = usize::try_from(h)
                    .ok()
                    .and_then(|i| self.children.get_mut(i))
                else {
                    return Ok(tag("io"));
                };
                let Some(child) = slot.as_mut() else {
                    return Ok(tag("io")); // double wait
                };
                match child.wait() {
                    Err(_) => Ok(tag("io")),
                    Ok(status) => {
                        *slot = None; // reaped
                        match status.code() {
                            Some(c) => Ok(Flow::Val(Value::Int(i64::from(c)))),
                            // Died without a code (a signal, unix):
                            // its own outcome, never a fake code.
                            None => Ok(tag("signal")),
                        }
                    }
                }
            }
            "os_kill" => {
                let Some(h) = int_arg(0) else {
                    return self.refuse("this os call shape", span);
                };
                let Some(Some(child)) = usize::try_from(h)
                    .ok()
                    .and_then(|i| self.children.get_mut(i))
                else {
                    return Ok(tag("io"));
                };
                match child.kill() {
                    // Already exited is `io` (the child is not yours
                    // to kill anymore); the handle stays live for the
                    // wait that reaps it.
                    Err(_) => Ok(tag("io")),
                    Ok(()) => Ok(Flow::Val(Value::Unit)),
                }
            }
            // Signal RECEPTION (s114, #126) — the sequential loopback is
            // a PURE IN-MACHINE queue (raise enqueues, the machine does
            // not model its own death). s219 (#622): a listen ALSO arms
            // the host for real — an async-signal-safe handler that sets
            // a bit in `CHECKED_PENDING`, nothing else — and unblocks the
            // signal on this, the machine's only thread, so a real Ctrl-C
            // to a checked program that listens is a delivery `wait` and
            // `poll` see, never its death. ignore/default are the host's
            // own `sigaction`. The meaning bitmask is `wolf_rt::signal::
            // meaning`'s: reload=1 terminate=2 quit=4 upgrade=8
            // interrupt=16 suspend=32 bg_read=64 bg_write=128 child=256.
            "os_signal_listen" => {
                let Some(mask) = int_arg(0) else {
                    return self.refuse("this os call shape", span);
                };
                // s232 (#679): a bit that is not a listenable meaning is
                // `io` and arms nothing (it was masked off and ok before).
                if !sig_set_ok(mask) {
                    return Ok(tag("io"));
                }
                let armed = mask;
                if checked_sig::arm(armed).is_err() {
                    return Ok(tag("io"));
                }
                self.signal_listening |= armed;
                self.signal_touched |= armed;
                Ok(Flow::Val(Value::Unit))
            }
            "os_signal_raise" => {
                let Some(m) = int_arg(0) else {
                    return self.refuse("this os call shape", span);
                };
                // A single mapped meaning; an unmapped one is `io`
                // (never a wild signal). A listened meaning becomes a
                // queued event; an unlistened raise is delivered to the
                // default disposition on a real host — the checked
                // machine does not model process death, so it drops it
                // (documented asymmetry, like `env_set`'s overlay).
                if m <= 0 || m & SIG_ALL != m || m.count_ones() != 1 {
                    return Ok(tag("io"));
                }
                if self.signal_listening & m != 0 {
                    self.signal_queue.push_back(m);
                }
                Ok(Flow::Val(Value::Unit))
            }
            "os_signal_wait" | "os_signal_poll" => {
                let Some(mask) = int_arg(0) else {
                    return self.refuse("this os call shape", span);
                };
                // s232: listen's shape rule (nothing could ever arrive
                // for a bit outside it).
                if !sig_set_ok(mask) {
                    return Ok(tag("io"));
                }
                let want = mask;
                // s232 (#691): a pending signal is delivered first.
                checked_sig::settle(self.signal_listening);
                if let Some(pos) = self.signal_queue.iter().position(|&m| m & want != 0) {
                    let m = self.signal_queue.remove(pos).expect("just found it");
                    return Ok(Flow::Val(Value::Int(m)));
                }
                if let Some(m) = checked_sig::take(want & self.signal_listening) {
                    return Ok(Flow::Val(Value::Int(m)));
                }
                if name == "os_signal_poll" {
                    return Ok(Flow::Val(Value::Int(0)));
                }
                // s226: beside other tasks the waiter lets them run
                // — one of them may raise — and looks again.
                let wait = self.host_wait();
                while self.yield_now(&wait, span)? {
                    if let Some(pos) = self.signal_queue.iter().position(|&m| m & want != 0) {
                        let m = self.signal_queue.remove(pos).expect("just found it");
                        return Ok(Flow::Val(Value::Int(m)));
                    }
                    if let Some(m) = checked_sig::take(want & self.signal_listening) {
                        return Ok(Flow::Val(Value::Int(m)));
                    }
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                // s242 (wolf-lang#680): no other task is left, but the
                // HOST can still deliver — a listen armed it for real
                // (s219) — so wait in the host's `poll(2)` on the wake
                // pipe the handler writes, with no timer: a job's stop
                // or end (`CHILD`) or a trapped signal ends the wait,
                // and an idle wait wakes for nothing.
                let armed = want & self.signal_listening;
                if cfg!(unix) && armed != 0 {
                    loop {
                        checked_sig::settle(self.signal_listening);
                        if let Some(m) = checked_sig::take(armed) {
                            return Ok(Flow::Val(Value::Int(m)));
                        }
                        if let Err(t) = checked_sig::wait_signal(armed) {
                            return Ok(tag(t));
                        }
                    }
                }
                // A blocking wait with no pending delivery and no other
                // task to make one, for a set nothing armed on the host
                // (windows: the in-machine model only): nothing could
                // deliver later. Refused by name (the honest ledger
                // entry).
                self.refuse(
                    "a blocking signal wait with no pending delivery in checked execution",
                    span,
                )
            }
            // s234 (#719, `[os.signal.wait.fd]`): park until a meaning in
            // the set is delivered (answered, as `os_signal_wait`) or the
            // descriptor has something to read (0). The in-machine queue
            // first, then the host's pending set; then the host's own
            // `poll(2)` on the descriptor and the machine's wake pipe,
            // which the handler writes. Beside other tasks the wait lets
            // them run between short polls (a sibling may raise).
            "os_signal_wait_fd" => {
                let (Some(fd), Some(mask)) = (int_arg(0), int_arg(1)) else {
                    return self.refuse("this os call shape", span);
                };
                if !sig_set_ok(mask) {
                    return Ok(tag("io"));
                }
                if !cfg!(unix) {
                    return Ok(tag("unsupported"));
                }
                // An owned duplicate: the machine's table must stay free
                // for the tasks the wait lets run.
                let Some(f) = self.fs_handle(fd).and_then(|h| h.try_clone().ok()) else {
                    return Ok(tag("io"));
                };
                let want = mask;
                let wait = self.host_wait();
                loop {
                    checked_sig::settle(self.signal_listening);
                    if let Some(pos) = self.signal_queue.iter().position(|&m| m & want != 0) {
                        let m = self.signal_queue.remove(pos).expect("just found it");
                        return Ok(Flow::Val(Value::Int(m)));
                    }
                    if let Some(m) = checked_sig::take(want & self.signal_listening) {
                        return Ok(Flow::Val(Value::Int(m)));
                    }
                    let others = self.yield_now(&wait, span)?;
                    match checked_sig::wait_readable(
                        &f,
                        want & self.signal_listening,
                        if others { 1 } else { -1 },
                    ) {
                        Err(t) => return Ok(tag(t)),
                        Ok(checked_sig::Woke::Signal | checked_sig::Woke::Timeout) => continue,
                        Ok(checked_sig::Woke::Ready) => {
                            checked_sig::settle(self.signal_listening);
                            if let Some(m) = checked_sig::take(want & self.signal_listening) {
                                return Ok(Flow::Val(Value::Int(m)));
                            }
                            return Ok(Flow::Val(Value::Int(0)));
                        }
                    }
                }
            }
            // s290 (`[os.ready.wait]`): the one wait over both tables — the
            // runtime's order of refusal (a non-empty set's shape `io`, a
            // deadline below -1 `invalid`, a host other than linux and macOS
            // `unsupported`, a wait nothing could end and a forged or closed
            // handle `io`), every ready element answered with its facts
            // beside one meaning, over the host's `poll(2)` on a duplicate
            // of each element's descriptor and the machine's wake pipe.
            "os_wait_ready" => {
                let (Some(Value::List(id)), Some(mask), Some(deadline)) =
                    (argv.first(), int_arg(1), int_arg(2))
                else {
                    return self.refuse("this os call shape", span);
                };
                let id = *id;
                if mask != 0 && !sig_set_ok(mask) {
                    return Ok(tag("io"));
                }
                if deadline < -1 {
                    return Ok(tag("invalid"));
                }
                if !cfg!(any(target_os = "linux", target_os = "macos")) {
                    return Ok(tag("unsupported"));
                }
                let mut elems = Vec::new();
                for v in self.lists.get(id).into_iter().flatten() {
                    match v {
                        Value::Int(h) => elems.push(*h),
                        _ => return self.refuse("a non-int element", span),
                    }
                }
                if elems.is_empty() && mask == 0 && deadline == -1 {
                    return Ok(tag("io"));
                }
                #[cfg(unix)]
                {
                    let mut files = Vec::with_capacity(elems.len());
                    for (i, &e) in elems.iter().enumerate() {
                        if e < 0 {
                            return Ok(tag("io"));
                        }
                        let net = e & READY_NET != 0;
                        let write = e & READY_WRITE != 0;
                        let Some(f) = self.ready_dup(net, e & !(READY_NET | READY_WRITE)) else {
                            return Ok(tag("io"));
                        };
                        files.push((f, if write { 2 } else { 1 }, i as i64));
                    }
                    match self.ready_wait(files, mask, deadline, span)? {
                        Err(t) => Ok(tag(t)),
                        Ok((pairs, m)) => self.ready_answer(pairs, m, span),
                    }
                }
                #[cfg(not(unix))]
                {
                    Ok(tag("unsupported"))
                }
            }
            // s290 (`[os.ready.set]`): the set, held by the machine as a
            // list of its own (no kernel set: each wait polls every entry).
            "os_ready_open" => {
                if !cfg!(any(target_os = "linux", target_os = "macos")) {
                    return Ok(tag("unsupported"));
                }
                let h = self.ready_next;
                self.ready_next += 1;
                self.ready_sets.push((h, Vec::new()));
                Ok(Flow::Val(Value::Int(h)))
            }
            "os_ready_set" => {
                let (Some(r), Some(handle), Some(interest), Some(key)) =
                    (int_arg(0), int_arg(1), int_arg(2), int_arg(3))
                else {
                    return self.refuse("this os call shape", span);
                };
                if !(0..=3).contains(&interest) || key < 0 {
                    return Ok(tag("invalid"));
                }
                if !cfg!(any(target_os = "linux", target_os = "macos")) {
                    return Ok(tag("unsupported"));
                }
                let Some(si) = self.ready_sets.iter().position(|(h, _)| *h == r) else {
                    return Ok(tag("io"));
                };
                if handle < 0 || handle & READY_WRITE != 0 {
                    return Ok(tag("io"));
                }
                let net = handle & READY_NET != 0;
                let h = handle & !READY_NET;
                let pos = self.ready_sets[si]
                    .1
                    .iter()
                    .position(|e| e.net == net && e.handle == h);
                if interest == 0 {
                    return match pos {
                        Some(p) => {
                            self.ready_sets[si].1.remove(p);
                            Ok(Flow::Val(Value::Unit))
                        }
                        None => Ok(tag("io")),
                    };
                }
                if !self.ready_live(net, h) {
                    return Ok(tag("io"));
                }
                match pos {
                    Some(p) => {
                        let e = &mut self.ready_sets[si].1[p];
                        e.interest = interest;
                        e.key = key;
                    }
                    None => self.ready_sets[si].1.push(ReadyEntry {
                        net,
                        handle: h,
                        interest,
                        key,
                    }),
                }
                Ok(Flow::Val(Value::Unit))
            }
            "os_ready_wait" => {
                let (Some(r), Some(mask), Some(deadline)) = (int_arg(0), int_arg(1), int_arg(2))
                else {
                    return self.refuse("this os call shape", span);
                };
                if mask != 0 && !sig_set_ok(mask) {
                    return Ok(tag("io"));
                }
                if deadline < -1 {
                    return Ok(tag("invalid"));
                }
                if !cfg!(any(target_os = "linux", target_os = "macos")) {
                    return Ok(tag("unsupported"));
                }
                let Some(entries) = self
                    .ready_sets
                    .iter()
                    .find(|(h, _)| *h == r)
                    .map(|(_, es)| es.clone())
                else {
                    return Ok(tag("io"));
                };
                if entries.is_empty() && mask == 0 && deadline == -1 {
                    return Ok(tag("io"));
                }
                #[cfg(unix)]
                {
                    let mut files = Vec::with_capacity(entries.len());
                    for e in entries {
                        let Some(f) = self.ready_dup(e.net, e.handle) else {
                            return Ok(tag("io"));
                        };
                        files.push((f, e.interest, e.key));
                    }
                    match self.ready_wait(files, mask, deadline, span)? {
                        Err(t) => Ok(tag(t)),
                        Ok((pairs, m)) => self.ready_answer(pairs, m, span),
                    }
                }
                #[cfg(not(unix))]
                {
                    Ok(tag("unsupported"))
                }
            }
            "os_ready_close" => {
                let Some(r) = int_arg(0) else {
                    return self.refuse("this os call shape", span);
                };
                match self.ready_sets.iter().position(|(h, _)| *h == r) {
                    Some(i) => {
                        self.ready_sets.remove(i);
                        Ok(Flow::Val(Value::Unit))
                    }
                    None => Ok(tag("io")),
                }
            }
            // s248 (wolf-lang#795, `[os.signal.wait.fds]`): the wait over
            // several descriptors, a set and a deadline — the runtime's
            // answers and order of refusal (the set's shape `io`, a deadline
            // below -1 `invalid`, windows `unsupported`, a closed or forged
            // handle `io`), the wait `os_signal_wait_fd`'s over the host's
            // `poll(2)` on every descriptor and the machine's wake pipe.
            "os_signal_wait_fds" => {
                let (Some(Value::List(id)), Some(mask), Some(deadline)) =
                    (argv.first(), int_arg(1), int_arg(2))
                else {
                    return self.refuse("this os call shape", span);
                };
                let id = *id;
                if !sig_set_ok(mask) {
                    return Ok(tag("io"));
                }
                if deadline < -1 {
                    return Ok(tag("invalid"));
                }
                if !cfg!(unix) {
                    return Ok(tag("unsupported"));
                }
                let mut handles = Vec::new();
                for v in self.lists.get(id).into_iter().flatten() {
                    match v {
                        Value::Int(h) => handles.push(*h),
                        _ => return self.refuse("a non-int descriptor element", span),
                    }
                }
                // Owned duplicates: the machine's table must stay free for
                // the tasks the wait lets run. s254 (#818,
                // `[os.signal.wait.write]`): bit 62 asks for write
                // readiness of the handle in the other bits.
                let mut files = Vec::with_capacity(handles.len());
                let mut write = Vec::with_capacity(handles.len());
                for h in handles {
                    let (base, w) = if h >= 0 && h & (1 << 62) != 0 {
                        (h & !(1 << 62), true)
                    } else {
                        (h, false)
                    };
                    let Some(f) = self.fs_handle(base).and_then(|f| f.try_clone().ok()) else {
                        return Ok(tag("io"));
                    };
                    files.push(f);
                    write.push(w);
                }
                let pair = |i: i64, m: i64| {
                    Flow::Val(Value::Struct {
                        fields: vec![
                            ("0".to_string(), Value::Int(i)),
                            ("1".to_string(), Value::Int(m)),
                        ]
                        .into(),
                    })
                };
                let end = u64::try_from(deadline)
                    .ok()
                    .map(|ms| std::time::Instant::now() + std::time::Duration::from_millis(ms));
                let want = mask;
                let wait = self.host_wait();
                loop {
                    checked_sig::settle(self.signal_listening);
                    if let Some(pos) = self.signal_queue.iter().position(|&m| m & want != 0) {
                        let m = self.signal_queue.remove(pos).expect("just found it");
                        return Ok(pair(-1, m));
                    }
                    if let Some(m) = checked_sig::take(want & self.signal_listening) {
                        return Ok(pair(-1, m));
                    }
                    let left = end.map(|e| e.saturating_duration_since(std::time::Instant::now()));
                    let left_ms = left
                        .map(|d| i32::try_from(d.as_micros().div_ceil(1000)).unwrap_or(i32::MAX));
                    let others = if left_ms == Some(0) {
                        false
                    } else {
                        self.yield_now(&wait, span)?
                    };
                    let timeout = match (left_ms, others) {
                        (Some(0), _) => 0,
                        (Some(ms), true) => ms.min(1),
                        (Some(ms), false) => ms,
                        (None, true) => 1,
                        (None, false) => -1,
                    };
                    match checked_sig::wait_readable_many(
                        &files,
                        &write,
                        want & self.signal_listening,
                        timeout,
                    ) {
                        Err(t) => return Ok(tag(t)),
                        Ok(Some(i)) => {
                            checked_sig::settle(self.signal_listening);
                            if let Some(m) = checked_sig::take(want & self.signal_listening) {
                                return Ok(pair(-1, m));
                            }
                            return Ok(pair(i as i64, 0));
                        }
                        Ok(None) => {
                            if left_ms == Some(0) {
                                return Ok(pair(-1, 0));
                            }
                        }
                    }
                }
            }
            // s219 (`[os.signal.disp]`): the host's own disposition.
            "os_signal_ignore" | "os_signal_default" => {
                let Some(mask) = int_arg(0) else {
                    return self.refuse("this os call shape", span);
                };
                if !sig_set_ok(mask) {
                    return Ok(tag("io"));
                }
                match checked_sig::set_disp(mask, name == "os_signal_ignore") {
                    Err(t) => Ok(tag(t)),
                    Ok(()) => {
                        self.signal_listening &= !mask;
                        self.signal_touched |= mask;
                        Ok(Flow::Val(Value::Unit))
                    }
                }
            }
            // s246 (#783, `[os.signal.disp.one]`): one meaning in the sending
            // shape, the runtime's order — the shape (`invalid`: 0, `KILL`,
            // `STOP`, anything the sends refuse), the host (windows
            // `unsupported`), then the host's own `sigaction`. A listenable
            // meaning's signal, by bit or by number, is the set call's (it
            // ends a listen). `SEGMENT_FAULT` and `BUS_ERROR` are refused by
            // name: they are the `wolf` process's own stack guard's, and
            // the machine does not model the runtime's sent-fault rule.
            "os_signal_ignore_one" | "os_signal_default_one" => {
                let Some(m) = int_arg(0) else {
                    return self.refuse("this os call shape", span);
                };
                let ignore = name == "os_signal_ignore_one";
                if m == 0 || m == 1 << 20 || m == 1 << 21 {
                    return Ok(tag("invalid"));
                }
                let sig = match checked_sig::host_signal(m, false) {
                    Ok(sig) => sig,
                    Err(t) => return Ok(tag(t)),
                };
                // s253 (#812, `[os.signal.host.reserved]`): the C library's
                // own numbers, refused by name before the host is asked.
                if checked_sig::reserved(sig) {
                    return Ok(tag("invalid"));
                }
                match checked_sig::disp_one(sig, ignore) {
                    Ok(checked_sig::DispOne::Meaning(bit)) => {
                        self.signal_listening &= !bit;
                        self.signal_touched |= bit;
                        Ok(Flow::Val(Value::Unit))
                    }
                    Ok(checked_sig::DispOne::Signal) => Ok(Flow::Val(Value::Unit)),
                    Ok(checked_sig::DispOne::Fault) => self.refuse(
                        "`os_signal_ignore_one`/`os_signal_default_one` of a fault meaning \
                         (SEGMENT_FAULT, BUS_ERROR: the `wolf` process's own stack guard \
                         holds them; [os.signal.disp.one])",
                        span,
                    ),
                    Err(t) => Ok(tag(t)),
                }
            }
            // s246 (#784, `[os.signal.exit]`): the shape (`invalid`), the
            // host (windows `unsupported`), then a refusal by name — the
            // machine runs inside the `wolf` process and does not end it by
            // a signal (the record has no verdict for an end by a signal).
            "os_exit_signal" => {
                let Some(m) = int_arg(0) else {
                    return self.refuse("this os call shape", span);
                };
                if m == 0 {
                    return Ok(tag("invalid"));
                }
                match checked_sig::host_signal(m, false) {
                    Err(t) => Ok(tag(t)),
                    // s253 (#812): the C library's numbers are the shape's.
                    Ok(sig) if checked_sig::reserved(sig) => Ok(tag("invalid")),
                    Ok(_) if cfg!(not(unix)) => Ok(tag("unsupported")),
                    Ok(_) => self.refuse(
                        "`os_exit_signal` (the checked machine does not end the process it runs \
                         in by a signal; [os.signal.exit])",
                        span,
                    ),
                }
            }
            // s232 (#681, `[os.signal.ignored]`): the host's disposition,
            // BROKEN_PIPE from the `wolf` process's inherited one until
            // the program sets it.
            "os_signal_ignored" => match checked_sig::ignored(self.signal_touched & 2048 == 0) {
                Ok(v) => Ok(Flow::Val(Value::Int(v))),
                Err(t) => Ok(tag(t)),
            },
            // s232 (#141, `[os.signal.send]`): the host's own `kill`, in
            // the runtime's order — the shape (`invalid`), the host, then
            // the target.
            //
            // s241 (#740, `[os.signal.host]`): the meaning may be `-N`, the
            // host's signal N (1 <= N <= `os_signal_last()`).
            "os_signal_send" => {
                let (Some(pid), Some(m)) = (int_arg(0), int_arg(1)) else {
                    return self.refuse("this os call shape", span);
                };
                if pid <= 0 || pid > i64::from(i32::MAX) {
                    return Ok(tag("invalid"));
                }
                let sig = match checked_sig::host_signal(m, true) {
                    Ok(sig) => sig,
                    Err(t) => return Ok(tag(t)),
                };
                match checked_sig::kill(pid, sig) {
                    Ok(()) => Ok(Flow::Val(Value::Unit)),
                    Err(t) => Ok(tag(t)),
                }
            }
            // s241 (#739, `[os.signal.send.group]`, `[os.signal.send.all]`):
            // the host's own `kill(-pgid)` and `kill(-1)`, in the runtime's
            // order. Group 1 and below are `invalid` before the host
            // (`kill`'s -1 is every process, not group 1). A `send_all` from
            // the checked machine reaches what the `wolf` process may
            // signal: it is the process the program runs as.
            "os_signal_send_group" | "os_signal_send_all" => {
                let all = name == "os_signal_send_all";
                let (target, m) = if all {
                    let Some(m) = int_arg(0) else {
                        return self.refuse("this os call shape", span);
                    };
                    (-1, m)
                } else {
                    let (Some(g), Some(m)) = (int_arg(0), int_arg(1)) else {
                        return self.refuse("this os call shape", span);
                    };
                    if g <= 1 || g > i64::from(i32::MAX) {
                        return Ok(tag("invalid"));
                    }
                    (-g, m)
                };
                let sig = match checked_sig::host_signal(m, true) {
                    Ok(sig) => sig,
                    Err(t) => return Ok(tag(t)),
                };
                match checked_sig::kill(target, sig) {
                    Ok(()) => Ok(Flow::Val(Value::Unit)),
                    Err(t) => Ok(tag(t)),
                }
            }
            // s241 (#762, `[os.term.group]`): the `wolf` process into a
            // group — it is the process the program runs as (`os_pid`).
            "os_set_pgid" => {
                let Some(g) = int_arg(0) else {
                    return self.refuse("this os call shape", span);
                };
                match checked_term::set_pgid(g) {
                    Ok(()) => Ok(Flow::Val(Value::Unit)),
                    Err(t) => Ok(tag(t)),
                }
            }
            // s290 (`[os.term.session]`): the `wolf` process into a session
            // of its own — it is the process the program runs as — the
            // host's number beside a refusal (`[os.fs.error]`).
            "os_setsid" => match checked_term::setsid() {
                Ok(()) => Ok(Flow::Val(Value::Unit)),
                Err((t, n)) => {
                    FS_HOST_ERROR.with(|c| c.set(n));
                    Ok(tag(t))
                }
            },
            // s241 (#740, `[os.signal.host]`): the host's table.
            "os_signal_last" => match checked_sig::last() {
                Some(n) => Ok(Flow::Val(Value::Int(n))),
                None => Ok(tag("unsupported")),
            },
            "os_signal_realtime" => match checked_sig::realtime() {
                Some((lo, hi)) => Ok(Flow::Val(Value::Struct {
                    fields: vec![
                        ("0".to_string(), Value::Int(lo)),
                        ("1".to_string(), Value::Int(hi)),
                    ]
                    .into(),
                })),
                None => Ok(tag("unsupported")),
            },
            // s253 (wolf-lang#819, `[os.uname]`): the host's words — the
            // kernel's, through the `wolf` process's own `uname`, as the
            // runtime reads them.
            "os_name" | "os_arch" => {
                let (os, arch) = checked_host::words();
                let w = if name == "os_name" { os } else { arch };
                Ok(Flow::Val(self.root_text(w)?))
            }
            // wolf-lang#858 (`[os.hostname]`): the `wolf` process's own node
            // name, read on every call as the runtime reads it, and minted in
            // the ambient region as the native tiers place it.
            "os_hostname" => match checked_host::node_name() {
                Ok(bytes) => match String::from_utf8(bytes) {
                    Ok(s) => Ok(Flow::Val(self.mint_str(s, span)?)),
                    Err(_) => Ok(tag("utf8")),
                },
                Err(row) => Ok(tag(row)),
            },
            // s253 (wolf-lang#811, `[os.proc.core]`): the `wolf` process's own
            // core limit — it is the process the program runs as — read and
            // set as the runtime does (the shape first), and its end made
            // core-free, as the dispositions are set on it.
            // `[os.clock.cpu]`: the `wolf` process's own figures, and those of
            // the host thread this task of the program runs on.
            "os_cpu_self" | "os_cpu_children" | "os_cpu_thread" => {
                match checked_surface::cpu_time(name) {
                    Ok((user, system)) => Ok(Flow::Val(Value::Struct {
                        fields: vec![
                            ("0".to_string(), Value::Int(user)),
                            ("1".to_string(), Value::Int(system)),
                        ]
                        .into(),
                    })),
                    Err(errno) => {
                        FS_HOST_ERROR.with(|c| c.set(errno));
                        Ok(tag("unsupported"))
                    }
                }
            }
            "os_core_limit" => match checked_host::core_limit() {
                Some((soft, hard)) => Ok(Flow::Val(Value::Struct {
                    fields: vec![
                        ("0".to_string(), Value::Int(soft)),
                        ("1".to_string(), Value::Int(hard)),
                    ]
                    .into(),
                })),
                None => Ok(tag("unsupported")),
            },
            "os_set_core_limit" => {
                let (Some(soft), Some(hard)) = (int_arg(0), int_arg(1)) else {
                    return self.refuse("this os call shape", span);
                };
                match checked_host::set_core_limit(soft, hard) {
                    Ok(()) => Ok(Flow::Val(Value::Unit)),
                    Err(t) => Ok(tag(t)),
                }
            }
            "os_core_off" => match checked_host::core_off() {
                Ok(()) => Ok(Flow::Val(Value::Unit)),
                Err(t) => Ok(tag(t)),
            },
            // s272 (#921, `[os.proc.chroot]`; R-s272-11): the `wolf` process's
            // own root, the path resolved against the machine's working
            // directory. The runtime's working directory is the process's
            // own and is left where it is; the machine's is its own record,
            // so before the change the process is moved to it, and after it
            // a relative path goes to the process's directory as natively
            // (it may lie outside the new root).
            "os_chroot" => {
                let Some(path) = str_arg(0) else {
                    return self.refuse("this os call shape", span);
                };
                let target = resolve_in(&self.cwd, path);
                match checked_surface::chroot(&target, self.cwd.as_deref()) {
                    Ok(()) => {
                        self.cwd = None;
                        Ok(Flow::Val(Value::Unit))
                    }
                    Err(t) => Ok(tag(t)),
                }
            }
            // s272 (#922, `[os.proc.priority]`): the `wolf` process's own nice
            // value (on linux the machine's thread's, as for every machine).
            "os_getpriority" => match checked_surface::priority() {
                Some(p) => Ok(Flow::Val(Value::Int(p))),
                None => Ok(tag("unsupported")),
            },
            "os_setpriority" => {
                let Some(delta) = int_arg(0) else {
                    return self.refuse("this os call shape", span);
                };
                match checked_surface::set_priority(delta) {
                    Ok(()) => Ok(Flow::Val(Value::Unit)),
                    Err(t) => Ok(tag(t)),
                }
            }
            "os_setpriority_pid" => {
                let (Some(pid), Some(nice)) = (int_arg(0), int_arg(1)) else {
                    return self.refuse("this os call shape", span);
                };
                match checked_surface::set_priority_pid(pid, nice) {
                    Ok(()) => Ok(Flow::Val(Value::Unit)),
                    Err(t) => Ok(tag(t)),
                }
            }
            // s272 (#975, `[os.signal.action.one]`; R-s272-11): the runtime's
            // order — the sending shape (`invalid`), the host (windows
            // `unsupported`), then the `wolf` process's own GET. The fault
            // meanings are refused by name (the process's own stack guard, as
            // `os_signal_ignore_one` refuses them), and BROKEN_PIPE is read
            // from the inherited record until the program sets it.
            "os_signal_action_one" => {
                let Some(m) = int_arg(0) else {
                    return self.refuse("this os call shape", span);
                };
                let sig = match checked_sig::host_signal(m, false) {
                    Ok(sig) => sig,
                    Err(t) => return Ok(tag(t)),
                };
                if checked_sig::is_fault(sig) {
                    return self.refuse(
                        "`os_signal_action_one` of a fault meaning (SEGMENT_FAULT, BUS_ERROR: \
                         the `wolf` process's own stack guard holds them; \
                         [os.signal.action.one])",
                        span,
                    );
                }
                match checked_sig::action_one(sig, self.signal_touched & 2048 == 0) {
                    Ok(a) => Ok(Flow::Val(Value::Int(a))),
                    Err(t) => Ok(tag(t)),
                }
            }
            // s241 (#741, `[os.signal.text]`): the C library's words.
            "os_signal_text" => {
                let Some(m) = int_arg(0) else {
                    return self.refuse("this os call shape", span);
                };
                match checked_sig::text(m) {
                    Ok(t) => Ok(Flow::Val(self.root_text(t)?)),
                    Err(t) => Ok(tag(t)),
                }
            }
            // s232 (`[os.signal.number]`): the host's number.
            "os_signal_number" => {
                let Some(m) = int_arg(0) else {
                    return self.refuse("this os call shape", span);
                };
                if !sig_one_sendable(m) {
                    return Ok(tag("invalid"));
                }
                match checked_sig::number(m) {
                    Ok(n) => Ok(Flow::Val(Value::Int(n))),
                    Err(t) => Ok(tag(t)),
                }
            }
            // The OS random source (s118, #143). The checked machine
            // is a host process, so REAL OS entropy is available on
            // every tier-1 host — no in-machine model (the signal
            // asymmetry does not arise) and no refusal: the crypto
            // lanes (wolf-wws, std) run HERE, and a checked lane
            // without entropy would push them back into the dark.
            // Failure is the deterministic trap `assert` ruled by
            // [os.random.trap] — never a row, never a PRNG fallback;
            // `n < 0` is the [mem.str.repeat] caller-contract trap.
            "os_random" => {
                let Some(n) = int_arg(0) else {
                    return self.refuse("this os call shape", span);
                };
                let Ok(len) = usize::try_from(n) else {
                    return self.trap("assert", "os.random.fill", span);
                };
                self.charge_mem(len as u64)?;
                let mut buf = vec![0u8; len];
                if !os_entropy_fill(&mut buf) {
                    return self.trap("assert", "os.random.trap", span);
                }
                // `[os.random]` says `List[int]` — not a byte surface.
                Ok(Flow::Val(self.int_list_value(&buf, span)?))
            }
            _ => self.refuse("this os builtin", span),
        }
    }

    /// The region accounting queries (s131, #187), checked: the
    /// machine's own ledger answers. `region_bytes` reads a region
    /// value's cumulative charge; `live_region_bytes` sums the charge
    /// of every LIVE region except the run's root — the native
    /// counter's scope (the process-root arena is never counted there
    /// either). Units are per-tier by design (`[mem.region.account]`):
    /// this machine charges its shadow-memory sizes, the native tier
    /// its alignment-rounded arena charges; what agrees everywhere is
    /// the pinned relations — zero at creation, monotone growth,
    /// stability between allocations, wholesale disappearance of a
    /// freed region's live contribution.
    fn region_query_builtin(&mut self, name: &str, argv: Vec<Value>, span: Span) -> E<Flow> {
        match name {
            "region_bytes" => {
                let Some(Value::Region(rid)) = argv.first() else {
                    return self.refuse("region_bytes over a non-region value", span);
                };
                let Some(r) = self.regions.get(*rid) else {
                    return self.refuse("region_bytes over an unknown region", span);
                };
                Ok(Flow::Val(Value::Int(r.charged.min(i64::MAX as u64) as i64)))
            }
            _ => {
                let total: u64 = self
                    .regions
                    .iter()
                    .skip(1)
                    .filter(|r| r.live)
                    .map(|r| r.charged)
                    .sum();
                Ok(Flow::Val(Value::Int(total.min(i64::MAX as u64) as i64)))
            }
        }
    }

    /// The s40 time builtin tier (checked lane): ms integers, X12
    /// posture — `time_now_ms` counts from the machine's own anchor
    /// (monotonic, arbitrary epoch), `time_unix_ms` is the wall clock,
    /// `time_sleep_ms` really blocks (the checked machine is a host
    /// process; virtualization under `--schedules`/`--replay` rides
    /// the s36 seam as it widens to clock reads — the tracked
    /// campaign-closeout item).
    fn time_builtin(&mut self, name: &str, argv: Vec<Value>, span: Span) -> E<Flow> {
        match name {
            "time_now_ms" => {
                let ms = self.t0.elapsed().as_millis().min(i64::MAX as u128) as i64;
                Ok(Flow::Val(Value::Int(ms)))
            }
            // s248 (wolf-lang#798, `[os.clock.ns]`): the same clock from the
            // same anchor, in nanoseconds — the runtime's shape.
            "os_clock_ns" => {
                let ns = self.t0.elapsed().as_nanos().min(i64::MAX as u128) as i64;
                Ok(Flow::Val(Value::Int(ns)))
            }
            "time_unix_ms" => {
                let ms = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis().min(i64::MAX as u128) as i64)
                    .unwrap_or(0);
                Ok(Flow::Val(Value::Int(ms)))
            }
            "time_sleep_ms" => {
                let Some(Value::Int(ms)) = argv.first() else {
                    return self.refuse("this time call shape", span);
                };
                if *ms > 0 {
                    // s226: beside other tasks the sleeper parks, so
                    // its siblings run for the duration.
                    self.sleep_park(*ms as u64, span)?;
                }
                Ok(Flow::Val(Value::Unit))
            }
            _ => self.refuse("this time builtin", span),
        }
    }

    /// The s40 json builtin tier (checked lane): PURE — the reference
    /// implementation lives in [`crate::json`] (RFC 8259; the module
    /// doc pins rendering and error semantics), this dispatcher only
    /// maps its three error kinds onto the declared D30 rows.
    fn json_builtin(&mut self, name: &str, argv: Vec<Value>, span: Span) -> E<Flow> {
        use crate::json as jr;
        fn tag(e: jr::JsonErr) -> Flow {
            raise(Value::ErrTag {
                tag: match e {
                    jr::JsonErr::Parse => "parse",
                    jr::JsonErr::Missing => "missing",
                    jr::JsonErr::Kind => "kind",
                }
                .to_string(),
                payload: Vec::new(),
            })
        }
        let str_arg = |i: usize| -> Option<String> {
            match argv.get(i) {
                Some(Value::Str(s)) => Some(s.to_string()),
                _ => None,
            }
        };
        match name {
            "json_valid" => {
                let Some(s) = str_arg(0) else {
                    return self.refuse("this json call shape", span);
                };
                Ok(Flow::Val(Value::Bool(jr::valid(&s))))
            }
            "json_get" => {
                let (Some(s), Some(path)) = (str_arg(0), str_arg(1)) else {
                    return self.refuse("this json call shape", span);
                };
                match jr::get(&s, &path) {
                    Err(e) => Ok(tag(e)),
                    Ok(out) => {
                        self.charge_mem(out.len() as u64)?;
                        Ok(Flow::Val(Value::owned_text(out)))
                    }
                }
            }
            "json_type" => {
                let (Some(s), Some(path)) = (str_arg(0), str_arg(1)) else {
                    return self.refuse("this json call shape", span);
                };
                match jr::type_of(&s, &path) {
                    Err(e) => Ok(tag(e)),
                    Ok(k) => Ok(Flow::Val(Value::owned_text(k.to_string()))),
                }
            }
            "json_len" => {
                let (Some(s), Some(path)) = (str_arg(0), str_arg(1)) else {
                    return self.refuse("this json call shape", span);
                };
                match jr::len_of(&s, &path) {
                    Err(e) => Ok(tag(e)),
                    Ok(n) => Ok(Flow::Val(Value::Int(n))),
                }
            }
            _ => self.refuse("this json builtin", span),
        }
    }

    /// `str_from_utf8(b: List[byte]) -> str ! {utf8}` (s81, wolf-lang#58;
    /// `List[byte]` since s136, #231) — the checked lane's half of the
    /// border post, and the ONLY way a wolf program can build a `str`
    /// out of bytes on any lane.
    ///
    /// It VALIDATES, which is the whole point: s77 refused an unchecked
    /// bytes-to-str path because that is the forging hole, and the
    /// language's "every `str` is valid UTF-8" invariant has to survive
    /// construction, not just narrowing. The octets go through
    /// `std::str::from_utf8`, so the refused set is exactly UTF-8's —
    /// lone continuations, truncations, overlong forms, surrogates,
    /// scalars past U+10FFFF. An interior NUL is valid text and is
    /// accepted (a wolf `str` carries its length; nothing terminates).
    ///
    /// The refusal is the `utf8` ROW, never a trap: bytes from a file or
    /// a socket are data, and mis-encoded data is an outcome a caller
    /// handles. `wolf_rt::str::__wolf_rt_str_from_utf8` is the same
    /// algorithm for the native lane, byte for byte.
    fn str_from_utf8(&mut self, argv: Vec<Value>, span: Span) -> E<Flow> {
        let utf8 = || {
            Ok(raise(Value::ErrTag {
                tag: "utf8".to_string(),
                payload: Vec::new(),
            }))
        };
        let Some(Value::List(id)) = argv.first() else {
            return self.refuse("this `str_from_utf8` call shape", span);
        };
        let elems = clone_payload_vec!(self.lists[*id]);
        let mut bytes: Vec<u8> = Vec::with_capacity(elems.len());
        for v in elems {
            match v {
                Value::Byte(b) => bytes.push(b),
                // The pre-s136 carrier: unreachable through sema, kept
                // as the same `utf8` answer the native shim gives a
                // wrong-width list.
                Value::Int(n) => match u8::try_from(n) {
                    Ok(b) => bytes.push(b),
                    Err(_) => return utf8(),
                },
                _ => return self.refuse("a `str_from_utf8` list of non-bytes", span),
            }
        }
        match String::from_utf8(bytes) {
            Ok(s) => {
                // s171 (#391): the free producer is a site too — it
                // builds fresh bytes in the ambient region, so it
                // charges that region's ledger, not the byte budget
                // alone.
                Ok(Flow::Val(self.mint_str(s, span)?))
            }
            Err(_) => utf8(),
        }
    }

    /// Is this expression an injected raise of a declared row tag?
    /// True when the checker recorded the `!T` union as the node's
    /// type and the node's own text names one of the row's tags —
    /// exactly the shape `inject_tag` leaves behind.
    fn raised_tag(&self, e: &'t GreenNode) -> Option<String> {
        let Some(TyKind::ErrUnion(_, row)) = self.expr_ty(e.span) else {
            return None;
        };
        let name = self.text(e.span);
        let TyKind::Row { tags, .. } = self.ctx().tb.table.kind(*row) else {
            return None;
        };
        tags.iter().any(|(n, _)| n == &name).then_some(name)
    }

    /// The call-shaped raise: the whole call's recorded type is the
    /// `!T` union and the callee text names a declared tag.
    fn raised_tag_call(&self, e: &'t GreenNode, callee: &'t GreenNode) -> Option<String> {
        let Some(TyKind::ErrUnion(_, row)) = self.expr_ty(e.span) else {
            return None;
        };
        let name = self.text(callee.span);
        let TyKind::Row { tags, .. } = self.ctx().tb.table.kind(*row) else {
            return None;
        };
        tags.iter().any(|(n, _)| n == &name).then_some(name)
    }

    /// A path that is not a local: a module global (item initializer)
    /// or an unmodelled reference.
    fn item_value(&mut self, e: &'t GreenNode) -> E<Flow> {
        // A QUALIFIED module-item fn in VALUE position (#116a):
        // `let f = strx.is_pos` — the s95 bare-name read's
        // cross-module twin, which the compiled tiers already run.
        // Only when the checker typed the whole member expression as
        // a fn, and only when the base names an imported module (a
        // local of the same name shadows it, exactly as resolution
        // ruled).
        if e.kind == SyntaxKind::MemberExpr
            && matches!(self.expr_ty(e.span), Some(TyKind::Fn(_, _)))
        {
            let m = MemberExpr::cast(e).expect("kind");
            if let (Some(base), Some(member)) = (m.base(), m.member())
                && base.kind == SyntaxKind::PathExpr
            {
                let bname = self.text(base.span);
                if !bname.contains('.') && self.lookup(&bname).is_none() {
                    let cur = &self.tc.bodies[self.frames.last().expect("frame").body].body;
                    let (cur_module, cur_file) = (cur.module, cur.file);
                    let md = &self.pkg.modules[cur_module];
                    let target = md
                        .files
                        .iter()
                        .position(|&f| f == cur_file)
                        .and_then(|slot| md.bindings[slot].iter().find(|b| b.name == bname))
                        .and_then(|b| match b.target {
                            wolf_sema::BindTarget::PkgModule(m) => Some(m),
                            _ => None,
                        });
                    if let Some(target) = target {
                        let mname = self.text(member.span);
                        if let Some(&b) = self.fns.get(&(target, mname)) {
                            return Ok(Flow::Val(Value::Fn(b)));
                        }
                    }
                }
            }
        }
        // A payload-free variant as a bare value (`Ordering.Less`,
        // #23's member form; s155 needs it for every `Ord.cmp` body):
        // the checker typed the expression as the enum, and the
        // member names one of its variants with no payload — the
        // value is that tag. The call form (`Color.Rgb(1, 2, 3)`)
        // is `eval_call`'s.
        if e.kind == SyntaxKind::MemberExpr
            && let Some(TyKind::Nominal { module, name, .. }) = self.expr_ty(e.span)
            && let Some(ItemSig::Enum { variants, .. }) = self.tc.sigs.get(*module as usize, name)
        {
            let m = MemberExpr::cast(e).expect("kind");
            if let (Some(base), Some(member)) = (m.base(), m.member())
                && self.expr_ty(base.span).is_none()
                && ((base.kind == SyntaxKind::PathExpr
                    && self.lookup(&self.text(base.span)).is_none())
                    || MemberExpr::cast(base).is_some_and(|ty| {
                        // `module.Type` names the enum itself, not a runtime value.
                        ty.base().and_then(|b| self.bound_module(b)) == Some(*module as usize)
                            && ty.member().is_some_and(|t| self.text(t.span) == *name)
                    }))
            {
                let vname = self.text(member.span);
                if let Some(v) = variants.iter().find(|v| v.name == vname)
                    && v.payload.is_empty()
                {
                    return Ok(Flow::Val(Value::Enum {
                        variant: vname,
                        payload: Vec::new(),
                    }));
                }
            }
        }
        // Member of a temporary: evaluate the base and project.
        if e.kind == SyntaxKind::MemberExpr {
            let m = MemberExpr::cast(e).expect("kind");
            if let (Some(base), Some(member)) = (m.base(), m.member()) {
                let field = self.text(member.span);
                // s209: `p[i].f` through a raw pointer to a `#[repr(c)]`
                // struct reads the field's bytes at the clause's layout
                // (s213: `(*p).f` and nested paths too).
                if self.raw_field_path(e).is_some() {
                    return Ok(self.raw_field_read(e)?.expect("a raw field path"));
                }
                // `s.bytes().len` reads the view (#232; s153, #308):
                // the receiver's byte count, nothing minted.
                let bv = match found!(self.eval_bytes_view(base)) {
                    Some(octets) if field == "len" => {
                        return Ok(Flow::Val(Value::Int(octets.len() as i64)));
                    }
                    Some(_) => {
                        return self.refuse("field access outside the modelled surface", e.span);
                    }
                    None => val!(self.eval(base)),
                };
                return match bv {
                    Value::Struct { fields } => match fields.into_iter().find(|(n, _)| n == &field)
                    {
                        Some((_, v)) => Ok(Flow::Val(v)),
                        None => self.refuse("field access outside the modelled surface", e.span),
                    },
                    Value::List(id) if field == "len" => {
                        Ok(Flow::Val(Value::Int(self.lists[id].len() as i64)))
                    }
                    Value::Map(id) if field == "len" => {
                        Ok(Flow::Val(Value::Int(self.maps[id].len() as i64)))
                    }
                    // s37: `s.len` — bytes, O(1) (D24/D25).
                    Value::Str(s) if field == "len" => Ok(Flow::Val(Value::Int(s.len() as i64))),
                    Value::Shared(c) => {
                        let payload = self.cells[c].value.clone();
                        match payload {
                            Value::Struct { fields } => {
                                match fields.into_iter().find(|(n, _)| n == &field) {
                                    Some((_, v)) => Ok(Flow::Val(v)),
                                    None => self.refuse(
                                        "field access outside the modelled surface",
                                        e.span,
                                    ),
                                }
                            }
                            _ => self.refuse("cell payload projection", e.span),
                        }
                    }
                    _ => self.refuse("member access outside the modelled surface", e.span),
                };
            }
        }
        // A bare top-level fn name in VALUE position (s95/s97's fn
        // values, the checked twin) — only when the checker typed the
        // expression as a fn, so a module const stays an honest
        // refusal (#12).
        if e.kind == SyntaxKind::PathExpr && matches!(self.expr_ty(e.span), Some(TyKind::Fn(_, _)))
        {
            let name = self.text(e.span);
            if !name.contains('.') && !name.contains("::") {
                let module = self.tc.bodies[self.frames.last().expect("frame").body]
                    .body
                    .module;
                // F-0048's resolution order, minus the decl locus a
                // value read does not carry.
                if let Some(&b) = self.fns.get(&(module, name.clone())).or_else(|| {
                    self.fns
                        .iter()
                        .filter(|((_, n), _)| *n == name)
                        .map(|(_, b)| b)
                        .min()
                }) {
                    return Ok(Flow::Val(Value::Fn(b)));
                }
            }
        }
        self.refuse("module items in checked execution", e.span)
    }

    // ---------------------------------------------------- str tier --

    /// `s[a..b]` — the D25 checked slice: byte offsets, `^n` from the
    /// end, open ends default to the string's edges. OOB and
    /// split-code-point offsets are *defined checks*: a deterministic
    /// `bounds` trap, never UB and never a garbled slice. The
    /// recoverable twin is `s.get(a..b) -> str ! {none}` (a method,
    /// below).
    /// Resolve a subscript-position range against `len`: open sides
    /// default to the edges, `^n` counts from the end, the D61 origin
    /// shift applies to spelled plain endpoints, and `lo <= hi <= len`
    /// traps `bounds` otherwise. The in-domain answer rides back as
    /// `Value::Range { lo, hi }`.
    fn slice_bounds(&mut self, rn: &'t GreenNode, len: &mut SliceLen, at: Span) -> E<Flow> {
        let bounds = self.range_endpoints(rn, len, self.origin_at(at))?;
        let Flow::Val(Value::Range {
            start: lo, end: hi, ..
        }) = bounds
        else {
            return Ok(bounds);
        };
        // Nothing has run since the length the endpoints were resolved by.
        if lo < 0 || hi < lo || hi > self.slice_len(len)? {
            return self.trap("bounds", "mem.ub.defined", at);
        }
        // A SUBSCRIPT range is never a `range[char]` (s158): `^n` and
        // the open sides resolve against a length, and only `int`
        // indexes a collection.
        Ok(Flow::Val(Value::Range {
            start: lo,
            end: hi,
            chars: false,
        }))
    }

    /// Resolve a place once, after both endpoints. The bounds check and
    /// copy use the very same list, even for a nested path (#1529).
    fn slice_len(&mut self, len: &mut SliceLen) -> E<i64> {
        let id = match len {
            SliceLen::Known(n) => return Ok(*n),
            SliceLen::OfList(id) => *id,
            SliceLen::Place(path, span) => {
                let Value::List(id) = self.read_place(path, *span)? else {
                    return self.refuse("List slicing of a non-List", *span);
                };
                *len = SliceLen::OfList(id);
                id
            }
        };
        Ok(self.lists[id].len() as i64)
    }

    /// A range node's endpoints resolved against `len`, with NO
    /// domain question asked: open sides default to the edges, `^n`
    /// counts from the end, `..=` bumps the upper bound, and the
    /// origin shift applies to a spelled plain start. The trapping
    /// slice ([`Self::slice_bounds`]) and the recoverable `get`
    /// ([mem.str.get], #164) share this resolution exactly — which is
    /// what the clause means by "resolve exactly as in `s[a..b]`
    /// before the domain question is asked". Mirrors the native
    /// tier's `range_endpoints`.
    ///
    /// `len` is read once the endpoints have run (`[mem.list.slice]`,
    /// wolf-lang#1528), because one of them may have changed the list.
    fn range_endpoints(&mut self, rn: &'t GreenNode, len: &mut SliceLen, origin: u8) -> E<Flow> {
        let d = RangeExpr::cast(rn).expect("kind");
        // Which side of the dots each endpoint sits on decides which
        // bound it names — open sides default to the edges.
        let dots = rn
            .tokens()
            .find(|t| matches!(t.kind, SyntaxKind::DotDot | SyntaxKind::DotDotEq))
            .map(|t| t.span.lo)
            .unwrap_or(rn.span.hi);
        // The origin shift (D61 `[gram.expr.index.origin]`): under
        // origin 1 a spelled plain START endpoint shifts down by one
        // (checked), a spelled plain END endpoint is inclusive — the
        // 0-based exclusive bound numerically, so `..=` adds nothing —
        // and `^n` endpoints, open sides, and their `..=` interaction
        // resolve exactly as in origin 0.
        let mut lo = SliceEnd::At(0);
        let mut hi = SliceEnd::Back(0);
        let mut plain_hi_spelled = false;
        for ep in d.endpoints() {
            let plain = ep.kind != SyntaxKind::FromEndExpr;
            let resolved = if ep.kind == SyntaxKind::FromEndExpr {
                let inner = wolf_ast::FromEndExpr::cast(ep).and_then(|f| f.expr());
                let Some(inner) = inner else {
                    return self.refuse("a bare `^` endpoint", ep.span);
                };
                let Value::Int(n) = val!(self.eval(inner)) else {
                    return self.refuse("a non-integer `^n` endpoint", ep.span);
                };
                SliceEnd::Back(n)
            } else {
                let Value::Int(n) = val!(self.eval(ep)) else {
                    return self.refuse("a non-integer slice endpoint", ep.span);
                };
                if origin == 1 && ep.span.lo < dots {
                    SliceEnd::At(self.shift_origin(n, ep.span)?)
                } else {
                    SliceEnd::At(n)
                }
            };
            if ep.span.lo < dots {
                lo = resolved;
            } else {
                hi = resolved;
                plain_hi_spelled = plain;
            }
        }
        let len = self.slice_len(len)?;
        let (lo, mut hi) = (lo.within(len), hi.within(len));
        if d.is_inclusive() && !(origin == 1 && plain_hi_spelled) {
            hi += 1;
        }
        Ok(Flow::Val(Value::Range {
            start: lo,
            end: hi,
            chars: false,
        }))
    }

    /// `cs[a..b]` (s128, #171): the List slice — the same endpoint
    /// surface as str slices, the same `bounds` trap, and a FRESH
    /// List as the value (copy semantics — lupin's, measured).
    fn eval_list_slice(&mut self, e: &'t GreenNode) -> E<Flow> {
        let b = BracketApply::cast(e).expect("kind");
        let Some(recv) = b.callee() else {
            return self.refuse("a slice without a receiver", e.span);
        };
        let mut source = if let Some(place) = found!(self.place_of(recv)) {
            SliceLen::Place(place, recv.span)
        } else {
            let Value::List(id) = val!(self.eval(recv)) else {
                return self.refuse("List slicing of a non-List", e.span);
            };
            SliceLen::OfList(id)
        };
        let rn = b
            .args()
            .into_iter()
            .flat_map(|l| l.args())
            .filter_map(Arg::value)
            .find(|v| v.kind == SyntaxKind::RangeExpr);
        let Some(rn) = rn else {
            return self.refuse("this List index shape in checked execution", e.span);
        };
        let bounds = self.slice_bounds(rn, &mut source, e.span)?;
        let Flow::Val(Value::Range { start, end, .. }) = bounds else {
            return Ok(bounds);
        };
        let SliceLen::OfList(id) = source else {
            unreachable!("slice_bounds resolved the list")
        };
        #[cfg(feature = "payload-observe")]
        let items =
            crate::payload_observer::clone_slice(&self.lists[id][start as usize..end as usize]);
        #[cfg(not(feature = "payload-observe"))]
        let items: Vec<Value> = self.lists[id][start as usize..end as usize].to_vec();
        let items = self.slice_items(items, e.span)?;
        self.charge_mem(16 * items.len() as u64 + 16)?;
        let nid = self.mint_list(items, e.span)?;
        Ok(Flow::Val(Value::List(nid)))
    }

    /// wolf-lang#1191 (`[mem.list.slice]`, `[mem.model.value]`): a slice's
    /// elements, each a value of its own, copied whole as native's
    /// `deep_copy_elems_in` copies them. `deep_copy` hands back a scalar or a
    /// `str` as it is, so a flat slice is the element copy it always was.
    fn slice_items(&mut self, items: Vec<Value>, span: Span) -> E<Vec<Value>> {
        #[cfg(feature = "payload-observe")]
        crate::payload_observer::copying(items.len());
        let mut out = payload_capacity!(items.len());
        for v in items {
            out.push(self.deep_copy(v, span)?);
        }
        Ok(out)
    }

    fn eval_str_slice(&mut self, e: &'t GreenNode) -> E<Flow> {
        #[cfg(feature = "payload-observe")]
        crate::payload_observer::enter_execution("str-slice", false);
        let b = BracketApply::cast(e).expect("kind");
        let Some(recv) = b.callee() else {
            return self.refuse("a slice without a receiver", e.span);
        };
        let sv = if let Some(place) = found!(self.place_of(recv)) {
            self.read_place(&place, recv.span)?
        } else {
            val!(self.eval(recv))
        };
        let Value::Str(s) = sv else {
            return self.refuse("str slicing of a non-str", e.span);
        };
        let mut range_node = None;
        for a in b.args().into_iter().flat_map(|l| l.args()) {
            if let Some(v) = Arg::value(a)
                && v.kind == SyntaxKind::RangeExpr
            {
                range_node = Some(v);
            }
        }
        let Some(rn) = range_node else {
            return self.refuse("this str index shape in checked execution", e.span);
        };
        let bounds = self.slice_bounds(rn, &mut SliceLen::Known(s.len() as i64), e.span)?;
        let Flow::Val(Value::Range { start, end, .. }) = bounds else {
            return Ok(bounds);
        };
        let (a, z) = (start as usize, end as usize);
        if !s.is_char_boundary(a) || !s.is_char_boundary(z) {
            return self.trap("bounds", "mem.ub.defined", e.span);
        }
        Ok(Flow::Val(Value::Str(s.view(a..z))))
    }

    // ---------------------------------------------------- raw tier --

    /// Pointee byte width of a raw access at `span` (the element
    /// expression's own type).
    fn pointee_size(&self, span: Span) -> u64 {
        match self.expr_ty(span) {
            Some(TyKind::Prim(p)) => prim_size(*p),
            _ => 1,
        }
    }

    /// The element width of `p[i]`: the size of `p`'s own pointee type
    /// (`*T` → `T`), read off the receiver. The element expression's
    /// recorded type is not enough: a write's place carries none, so a
    /// `*i64` store wrote one byte at offset `i` and the read of the
    /// same element took eight at `8 * i` (kw01 — the checked machine
    /// printed `0` for `w[1] = 9; w[1]`). Falls back to the element
    /// expression's type where the receiver records none.
    fn raw_elem_size(&self, e: &'t GreenNode) -> u64 {
        match BracketApply::cast(e).and_then(|b| b.callee()) {
            Some(r) => self.raw_ptr_size(r, e.span),
            None => self.pointee_size(e.span),
        }
    }

    /// The pointee width through the pointer EXPRESSION `ptr` (`*T` →
    /// `T`), falling back to the access's own type at `access`.
    fn raw_ptr_size(&self, ptr: &GreenNode, access: Span) -> u64 {
        match self.raw_ptr_prim(ptr) {
            Some(p) => prim_size(p),
            None => self.pointee_size(access),
        }
    }

    fn raw_ptr_prim(&self, ptr: &GreenNode) -> Option<Prim> {
        match self.expr_ty(ptr.span) {
            Some(TyKind::Ptr(t)) => match self.ctx().tb.table.kind(*t) {
                TyKind::Prim(p) => Some(*p),
                _ => None,
            },
            _ => None,
        }
    }

    /// Does a read through `ptr` sign-extend? A signed integer pointee
    /// narrower than the word does (wolf-lang#561: before kw06
    /// every raw read zero-extended, so `*i32` holding -6 read back
    /// 4294967290 here while native, release and lupin read -6).
    fn raw_ptr_signed(&self, ptr: &GreenNode) -> bool {
        matches!(
            self.raw_ptr_prim(ptr),
            Some(Prim::I8 | Prim::I16 | Prim::I32 | Prim::I64 | Prim::Int)
        )
    }

    /// Little-endian bytes as the pointee's value.
    fn raw_decode(bytes: &[u8], signed: bool) -> i64 {
        let mut n: i64 = 0;
        for (i, b) in bytes.iter().enumerate() {
            n |= (*b as i64) << (8 * i);
        }
        let bits = 8 * bytes.len() as u32;
        if signed && bits < 64 {
            let shift = 64 - bits;
            n = (n << shift) >> shift;
        }
        n
    }

    fn raw_index_parts(&mut self, e: &'t GreenNode) -> E<(PtrVal, i64)> {
        let b = BracketApply::cast(e).expect("kind");
        let recv = b.callee().expect("raw index receiver");
        let pv = match self.place_of(recv)? {
            Found::At(place) => self.read_place(&place, recv.span)?,
            Found::Not => match self.eval(recv)? {
                Flow::Val(v) => v,
                _ => return self.refuse("control flow in a raw index", e.span),
            },
            Found::Flow(_) => return self.refuse("control flow in a raw index", e.span),
        };
        let Value::Ptr(p) = pv else {
            return self.refuse("raw index through a non-pointer", e.span);
        };
        let mut idx = 0i64;
        for a in b.args().into_iter().flat_map(|l| l.args()) {
            if let Some(v) = Arg::value(a)
                && wolf_ast::is_expr_kind(v.kind)
            {
                match self.eval(v)? {
                    Flow::Val(Value::Int(i)) => idx = i,
                    Flow::Val(_) => {}
                    _ => return self.refuse("control flow in a raw index", e.span),
                }
            }
        }
        Ok((p, idx))
    }

    fn raw_index_read(&mut self, e: &'t GreenNode) -> E<Flow> {
        let (p, idx) = self.raw_index_parts(e)?;
        let size = self.raw_elem_size(e);
        let signed = BracketApply::cast(e)
            .and_then(|b| b.callee())
            .is_some_and(|r| self.raw_ptr_signed(r));
        let at = PtrVal {
            offset: p.offset + idx * size as i64,
            addr: p.addr.wrapping_add((idx * size as i64) as u64),
            ..p
        };
        self.raw_read_at(at, size, signed, e.span)
    }

    /// s209 (`[mem.unsafe.raw.4]`, ruling #36 = A): an ordinary raw
    /// access whose pointee is `align`-aligned must sit at a multiple
    /// of `align`, or it is row L4. Asked before the row-ordered check
    /// and only of a pointer with an allocation, as L3 is
    /// (allocations are placed at `ALLOC_ALIGN` multiples, so the
    /// address alone decides it); a dangling pointer stays L2.
    fn raw_align_check(&mut self, at: PtrVal, align: u64, write: bool, span: Span) -> E<()> {
        if align > 1 && at.alloc.is_some() && !at.addr.is_multiple_of(align) {
            let opdesc = if write {
                "a raw pointer write"
            } else {
                "a raw pointer read"
            };
            let tag_span = at.alloc.map(|a| self.allocs[a].span).unwrap_or(span);
            return self.ub(
                UbRow::L4,
                format!(
                    "{opdesc} of a {align}-aligned pointee at address {:#x}, which is not a \
                     multiple of {align}",
                    at.addr
                ),
                span,
                tag_span,
            );
        }
        Ok(())
    }

    /// One raw read of `size` bytes at `at`, as the value the access
    /// at `span` is typed. A scalar pointee's alignment is its size
    /// (`[abi.layout.query]`), so `size` is also the alignment the
    /// access needs (row L4).
    fn raw_read_at(&mut self, at: PtrVal, size: u64, signed: bool, span: Span) -> E<Flow> {
        self.raw_align_check(at, size, false, span)?;
        self.raw_read_value(at, size, signed, span)
    }

    /// The read itself, once the address is known to be one the access
    /// may use: a scalar of `size` bytes at `at`, typed as `span` is.
    fn raw_read_value(&mut self, at: PtrVal, size: u64, signed: bool, span: Span) -> E<Flow> {
        let bytes = self.raw_read_bytes(at, size, span, "a raw pointer read")?;
        let n = Self::raw_decode(&bytes, signed);
        // T1 — a restricted type produced from raw bytes must be a
        // valid value of that type.
        if matches!(self.expr_ty(span), Some(TyKind::Prim(Prim::Bool))) {
            if n > 1 {
                let tag_span = at.alloc.map(|a| self.allocs[a].span).unwrap_or(span);
                return self.ub(
                    UbRow::T1,
                    format!("this read produces `{n}` as a `bool` — not a valid value of the type"),
                    span,
                    tag_span,
                );
            }
            return Ok(Flow::Val(Value::Bool(n == 1)));
        }
        Ok(Flow::Val(Value::Int(n)))
    }

    /// s209: the clause layout (`[abi.layout.c]`, `.packed`, `.align`)
    /// of the struct a raw element names — `p[i]`, or (s213) `*p` —
    /// when `p` is a `*S` whose `S` has one.
    fn raw_struct_pointee(&self, elem: &'t GreenNode) -> Option<wolf_sema::layout::CLayout> {
        let ptr = match elem.kind {
            SyntaxKind::BracketApply => BracketApply::cast(elem)?.callee()?,
            SyntaxKind::PrefixExpr => {
                let pre = PrefixExpr::cast(elem)?;
                if !pre.op().is_some_and(|t| t.kind == SyntaxKind::Star) {
                    return None;
                }
                pre.operand()?
            }
            _ => return None,
        };
        let Some(TyKind::Ptr(t)) = self.expr_ty(ptr.span) else {
            return None;
        };
        let TyKind::Nominal { module, name, .. } = self.ctx().tb.table.kind(*t) else {
            return None;
        };
        let lay = wolf_sema::layout::struct_c_layout(&self.tc.sigs, *module as usize, name).ok()?;
        (!lay.fields.is_empty()).then_some(lay)
    }

    /// The scalar a raw field path ends at, read from the struct
    /// signatures (an assignment's place carries no recorded type of
    /// its own): `None` when the leaf is not a primitive.
    fn raw_field_prim(&self, elem: &'t GreenNode, path: &[String]) -> Option<Prim> {
        let ptr = match elem.kind {
            SyntaxKind::BracketApply => BracketApply::cast(elem)?.callee()?,
            _ => PrefixExpr::cast(elem)?.operand()?,
        };
        let Some(TyKind::Ptr(t)) = self.expr_ty(ptr.span) else {
            return None;
        };
        let (mut module, mut name) = match self.ctx().tb.table.kind(*t) {
            TyKind::Nominal { module, name, .. } => (*module as usize, name.clone()),
            _ => return None,
        };
        let table = &self.tc.sigs.table;
        for (i, f) in path.iter().enumerate() {
            let Some(ItemSig::Struct(ss)) = self.tc.sigs.get(module, &name) else {
                return None;
            };
            let fty = ss.fields.iter().find(|x| &x.name == f)?.ty;
            match table.kind(fty) {
                TyKind::Prim(p) if i + 1 == path.len() => return Some(*p),
                TyKind::Nominal {
                    module: m, name: n, ..
                } if i + 1 < path.len() => {
                    (module, name) = (*m as usize, n.clone());
                }
                _ => return None,
            }
        }
        None
    }

    /// s213 (wolf-lang#577): a field path rooted at a raw element —
    /// `p[i].f`, `(*p).f`, `p[i].a.b` — as (the element expression,
    /// the field names root-outward, the element struct's layout).
    #[allow(clippy::type_complexity)]
    fn raw_field_path(
        &self,
        e: &'t GreenNode,
    ) -> Option<(&'t GreenNode, Vec<String>, wolf_sema::layout::CLayout)> {
        let mut path = Vec::new();
        let mut cur = e;
        loop {
            match cur.kind {
                SyntaxKind::MemberExpr => {
                    let m = MemberExpr::cast(cur)?;
                    path.push(self.text(m.member()?.span));
                    cur = m.base()?;
                }
                SyntaxKind::ParenExpr => cur = ParenExpr::cast(cur)?.expr()?,
                _ => break,
            }
        }
        if path.is_empty() {
            return None;
        }
        let lay = self.raw_struct_pointee(cur)?;
        path.reverse();
        Some((cur, path, lay))
    }

    /// The element a raw field path is rooted at: the pointer and the
    /// index run (in that order, before any right-hand side —
    /// wolf-lang#452), and the element's address is `p + i * size_of(S)`.
    fn raw_field_elem(
        &mut self,
        elem: &'t GreenNode,
        lay: &wolf_sema::layout::CLayout,
    ) -> E<PtrVal> {
        let (p, idx) = if elem.kind == SyntaxKind::BracketApply {
            self.raw_index_parts(elem)?
        } else {
            (self.raw_deref_ptr(elem)?, 0)
        };
        let step = idx.wrapping_mul(lay.size as i64);
        Ok(PtrVal {
            offset: p.offset + step,
            addr: p.addr.wrapping_add(step as u64),
            ..p
        })
    }

    /// s209 (`[mem.unsafe.raw.4]`, `[abi.layout.packed]`), s213: the
    /// access to a field path at the element `base`. It is the STRUCT
    /// that must be aligned (row L4): `align_of(S)`, which is 1 for a
    /// packed struct, so a packed `u64` at offset 2 is an ordinary
    /// defined access, as the compiled tiers' `align 1` load or store
    /// is. The field then sits at the offset the layout gives it, which
    /// the struct's alignment already makes aligned for a plain
    /// `#[repr(c)]` struct. Only an integer-shaped field is modelled;
    /// anything else is refused by name. Returns the field's address
    /// and size.
    fn raw_field_at(
        &mut self,
        base: PtrVal,
        lay: &wolf_sema::layout::CLayout,
        path: &[String],
        prim: Option<Prim>,
        write: bool,
        span: Span,
    ) -> E<(PtrVal, u64)> {
        let mut off = 0u64;
        let mut cur = lay;
        for name in path {
            let Some(f) = cur.field(name) else {
                return self.refuse("field access outside the modelled surface", span);
            };
            off += f.offset;
            cur = &f.layout;
        }
        let scalar = matches!(
            prim,
            Some(
                Prim::Bool
                    | Prim::Byte
                    | Prim::U8
                    | Prim::U16
                    | Prim::U32
                    | Prim::U64
                    | Prim::Uint
                    | Prim::I8
                    | Prim::I16
                    | Prim::I32
                    | Prim::I64
                    | Prim::Int
            )
        );
        if !scalar || !cur.fields.is_empty() {
            return self.refuse(
                if write {
                    "a raw write of a field that is not an integer"
                } else {
                    "a raw read of a field that is not an integer"
                },
                span,
            );
        }
        self.raw_align_check(base, lay.align, write, span)?;
        Ok((
            PtrVal {
                offset: base.offset + off as i64,
                addr: base.addr.wrapping_add(off),
                ..base
            },
            cur.size,
        ))
    }

    /// Whether a raw field path's scalar is a signed integer.
    fn raw_field_signed(prim: Option<Prim>) -> bool {
        matches!(
            prim,
            Some(Prim::I8 | Prim::I16 | Prim::I32 | Prim::I64 | Prim::Int)
        )
    }

    /// s209: `p[i].f`, a scalar field read through a raw element of a
    /// `#[repr(c)]` struct; s213: `(*p).f` and nested paths too.
    fn raw_field_read(&mut self, e: &'t GreenNode) -> E<Option<Flow>> {
        let Some((elem, path, lay)) = self.raw_field_path(e) else {
            return Ok(None);
        };
        let prim = self.raw_field_prim(elem, &path);
        let base = self.raw_field_elem(elem, &lay)?;
        let (at, size) = self.raw_field_at(base, &lay, &path, prim, false, e.span)?;
        self.raw_read_value(at, size, Self::raw_field_signed(prim), e.span)
            .map(Some)
    }

    /// kw06: the pointer a prefix `*p` reads or writes through — `p`
    /// evaluated as a read, never a move (a pointer is a copy).
    fn raw_deref_ptr(&mut self, e: &'t GreenNode) -> E<PtrVal> {
        let Some(operand) = PrefixExpr::cast(e).and_then(|d| d.operand()) else {
            return self.refuse("a dereference without an operand", e.span);
        };
        let pv = match self.place_of(operand)? {
            Found::At(place) => self.read_place(&place, operand.span)?,
            Found::Not => match self.eval(operand)? {
                Flow::Val(v) => v,
                _ => return self.refuse("control flow in a dereference", e.span),
            },
            Found::Flow(_) => return self.refuse("control flow in a dereference", e.span),
        };
        let Value::Ptr(p) = pv else {
            return self.refuse("a dereference of a non-pointer", e.span);
        };
        Ok(p)
    }

    /// kw06: `*p` — `p[0]` spelled as a dereference.
    fn raw_deref_read(&mut self, e: &'t GreenNode) -> E<Flow> {
        let p = self.raw_deref_ptr(e)?;
        let operand = PrefixExpr::cast(e)
            .and_then(|d| d.operand())
            .expect("checked");
        let size = self.raw_ptr_size(operand, e.span);
        let signed = self.raw_ptr_signed(operand);
        self.raw_read_at(p, size, signed, e.span)
    }

    /// `parts` is the place's pointer and index, evaluated by the
    /// caller BEFORE the right-hand side (wolf-lang#452).
    /// `op` is the compound operator (`+=`, `*=`, …) or `None` for a
    /// plain `=`; `ty_span` is the right-hand side's span, whose
    /// recorded type carries the checked range (as the non-raw
    /// compound path does).
    fn raw_index_write(
        &mut self,
        place_expr: &'t GreenNode,
        parts: (PtrVal, i64),
        v: Value,
        op: Option<SyntaxKind>,
        ty_span: Span,
        span: Span,
    ) -> E<Flow> {
        let (p, idx) = parts;
        let size = self.raw_elem_size(place_expr);
        let signed = BracketApply::cast(place_expr)
            .and_then(|b| b.callee())
            .is_some_and(|r| self.raw_ptr_signed(r));
        let at = PtrVal {
            offset: p.offset + idx * size as i64,
            addr: p.addr.wrapping_add((idx * size as i64) as u64),
            ..p
        };
        self.raw_write_at(at, size, signed, v, op, ty_span, span)
    }

    /// One raw write of `size` bytes at `at`; `op` is a compound
    /// operator, which reads the pointee first (as the pointee's type).
    #[allow(clippy::too_many_arguments)]
    fn raw_write_at(
        &mut self,
        at: PtrVal,
        size: u64,
        signed: bool,
        v: Value,
        op: Option<SyntaxKind>,
        ty_span: Span,
        span: Span,
    ) -> E<Flow> {
        // s209: a scalar pointee's alignment is its size (row L4); a
        // compound assignment is one access, asked once, as a write.
        self.raw_align_check(at, size, true, span)?;
        self.raw_write_unchecked(at, size, signed, v, op, ty_span, span)
    }

    /// [`Machine::raw_write_at`] once row L4 has been asked by the
    /// caller — s213's field store asks it on the STRUCT's alignment at
    /// the element, not on the field's size at the field.
    #[allow(clippy::too_many_arguments)]
    fn raw_write_unchecked(
        &mut self,
        at: PtrVal,
        size: u64,
        signed: bool,
        v: Value,
        op: Option<SyntaxKind>,
        ty_span: Span,
        span: Span,
    ) -> E<Flow> {
        let mut n = match v {
            Value::Int(n) => n,
            Value::Bool(b) => i64::from(b),
            _ => return self.refuse("raw write of a non-scalar", span),
        };
        // wolf-lang#542's checked half: the operator is the statement's
        // (it was always `+`, so `p[0] *= 31` added), with the same
        // checked arithmetic as every other compound assignment.
        if let Some(op) = op {
            let bytes = self.raw_read_bytes(at, size, span, "a raw pointer read")?;
            let cur = Self::raw_decode(&bytes, signed);
            n = match self.arith_binop(op, Value::Int(cur), Value::Int(n), span, ty_span)? {
                Value::Int(r) => r,
                _ => return self.refuse("raw write of a non-scalar", span),
            };
        }
        let data: Vec<u8> = (0..size).map(|i| ((n >> (8 * i)) & 0xff) as u8).collect();
        self.raw_write_bytes(at, &data, span, "a raw pointer write")?;
        Ok(Flow::Val(Value::Unit))
    }

    fn eval_cast(&mut self, e: &'t GreenNode) -> E<Flow> {
        let d = CastExpr::cast(e).expect("kind");
        let Some(inner) = d.expr() else {
            return Ok(Flow::Val(Value::Unit));
        };
        let kind = self.ctx().casts.get(&e.span).map(|(_, _, k)| *k);
        match kind {
            Some(CastKind::Raw) => {
                // Bridges are reads, never moves (deriving is not a
                // use).
                let v = if let Some(place) = found!(self.place_of(inner)) {
                    self.read_place(&place, inner.span)?
                } else {
                    val!(self.eval(inner))
                };
                let (src_t, tgt_t) = {
                    let ctx = self.ctx();
                    let (s, t, _) = ctx.casts[&e.span];
                    (ctx.tb.table.kind(s).clone(), ctx.tb.table.kind(t).clone())
                };
                match (src_t, tgt_t, v) {
                    // ptr -> ptr: free retyping, same tag.
                    (TyKind::Ptr(_), TyKind::Ptr(_), Value::Ptr(p)) => Ok(Flow::Val(Value::Ptr(p))),
                    // ptr -> int: exposes the tag. kw06 (the compiled
                    // tiers' rule, `[mem.prov.expose]`): a 64-bit target
                    // is the address's bits; a narrower one is the
                    // address as `uint` under `[type.numlit.cast.narrow]`.
                    (TyKind::Ptr(_), tgt, Value::Ptr(p)) => {
                        if let Some(a) = p.alloc {
                            self.allocs[a].tags[p.tag as usize].exposed = true;
                        }
                        if let TyKind::Prim(pr) = tgt
                            && prim_bits(pr).is_some_and(|b| b < 64)
                            && let Some((_, hi)) = prim_range(pr)
                            && p.addr > hi as u64
                        {
                            return self.trap("overflow", "type.numlit.cast.narrow", e.span);
                        }
                        Ok(Flow::Val(Value::Int(p.addr as i64)))
                    }
                    // region -> ptr: the backing base.
                    (TyKind::RegionTy, _, Value::Region(rid)) => {
                        let p = self.region_backing(rid, e.span)?;
                        Ok(Flow::Val(Value::Ptr(p)))
                    }
                    // int -> ptr: angelic resolution among exposed
                    // tags ([mem.prov.expose]).
                    (_, TyKind::Ptr(_), Value::Int(n)) => {
                        let p = self.resolve_exposed(n as u64, e.span)?;
                        Ok(Flow::Val(Value::Ptr(p)))
                    }
                    _ => self.refuse("this raw bridge shape", e.span),
                }
            }
            // s121 (D58): `char as int` — total; the scalar value.
            Some(CastKind::CharToInt) => {
                let v = val!(self.eval(inner));
                match v {
                    Value::Char(c) => Ok(Flow::Val(Value::Int(i64::from(u32::from(c))))),
                    _ => self.refuse("a char cast of a non-char value", e.span),
                }
            }
            // s121 (D58): `int as char` — D56's trapping family. A
            // value outside `0..=0x10FFFF` or inside the surrogate
            // gap `0xD800..=0xDFFF` is the overflow trap, by name:
            // `char::from_u32`'s domain IS the ruled domain, so the
            // host check and the compiled lanes' two rails agree.
            Some(CastKind::IntToChar) => {
                let v = val!(self.eval(inner));
                match v {
                    Value::Int(n) => match u32::try_from(n).ok().and_then(char::from_u32) {
                        Some(c) => Ok(Flow::Val(Value::Char(c))),
                        None => self.trap("overflow", "type.char.cast", e.span),
                    },
                    _ => self.refuse("an int-to-char cast of a non-int value", e.span),
                }
            }
            // s135 (D72): `byte as int` — total; the octet's value.
            Some(CastKind::ByteToInt) => {
                let v = val!(self.eval(inner));
                match v {
                    Value::Byte(b) => Ok(Flow::Val(Value::Int(i64::from(b)))),
                    _ => self.refuse("a byte cast of a non-byte value", e.span),
                }
            }
            // s135 (D72): `int as byte` — the low eight bits, never a
            // trap ([type.byte.cast]): `256 as byte` is 0, `-1 as byte`
            // is 255. `as u8` on the host is exactly that truncation.
            Some(CastKind::IntToByte) => {
                let v = val!(self.eval(inner));
                match v {
                    Value::Int(n) => Ok(Flow::Val(Value::Byte(n as u8))),
                    _ => self.refuse("an int-to-byte cast of a non-int value", e.span),
                }
            }
            Some(CastKind::Unsize) => {
                // D47 (s98's checked twin): `place as dyn Trait`. The
                // cast READS the place (a lend, never a move — the
                // static loan already guards every write under a live
                // pair), and the value carries the concrete type's
                // name — this machine's vtable half.
                let v = if let Some(place) = found!(self.place_of(inner)) {
                    self.read_place(&place, inner.span)?
                } else {
                    val!(self.eval(inner))
                };
                let concrete = match self.expr_ty(inner.span) {
                    Some(TyKind::Nominal { name, .. }) => name.clone(),
                    _ => return self.refuse("an unsize of a non-nominal receiver", e.span),
                };
                Ok(Flow::Val(Value::Dyn {
                    concrete,
                    inner: payload_box!(v),
                }))
            }
            _ => {
                let v = val!(self.eval(inner));
                // A numeric cast CONVERTS (D54.4, `[type.numlit.cast]`).
                // This arm used to be "value-preserving" in the Rust
                // sense — it handed the operand's `Value` straight
                // back — so `n as f64` stayed a `Value::Int` and
                // `4 as f64 == 4.0` compared an `Int` against an `F64`
                // through `values_equal`'s variant pairs and answered
                // FALSE, while `a == a` answered true: the UB-detecting
                // machine gave a verdict, and the wrong one, where the
                // native rung and lupin both said true (wolf-lang#337).
                // The float→int direction was the same hole from the
                // other side: `3.7 as int` came back `F64(3.7)` and
                // printed `3.7`, and `1e300 as int` and `nan as int`
                // ran to exit 0 where `[type.numlit.cast.trunc]` traps.
                // The target type decides, exactly as the literal path
                // has decided since s38.
                match (self.expr_ty(e.span), &v) {
                    (Some(TyKind::Prim(Prim::F64)), Value::Int(n)) => {
                        // s220: a `u64` cell is its bit pattern.
                        let x = if self.wide_unsigned_at(inner.span) {
                            *n as u64 as f64
                        } else {
                            *n as f64
                        };
                        return Ok(Flow::Val(Value::F64(x)));
                    }
                    (Some(TyKind::Prim(Prim::F64)), Value::F64(_)) => {
                        return Ok(Flow::Val(v));
                    }
                    (Some(TyKind::Prim(Prim::F32)), Value::Int(_) | Value::F64(_)) => {
                        return self.refuse(
                            "`f32` in checked execution (f64 is the supported float)",
                            e.span,
                        );
                    }
                    (Some(TyKind::Prim(p)), Value::F64(x)) => {
                        if let Some((lo, hi)) = int_cast_bounds(*p) {
                            // Truncate TOWARD ZERO, and trap on a value
                            // no integer of the target represents — NaN
                            // and both infinities included
                            // (`int_cast_bounds`' edges, upper exclusive).
                            let t = x.trunc();
                            if !t.is_finite() || t < lo || t >= hi {
                                return self.trap("overflow", "mem.ub.defined", e.span);
                            }
                            // s220: a `u64`/`uint` target holds up to
                            // `2^64 - 1` (`int_cast_bounds`), kept as
                            // its bit pattern.
                            if matches!(p, Prim::U64 | Prim::Uint) {
                                return Ok(Flow::Val(Value::Int(t as u64 as i64)));
                            }
                            return Ok(Flow::Val(Value::Int(t as i64)));
                        }
                    }
                    _ => {}
                }
                // Adapter/identity casts are value-preserving here;
                // out-of-range narrowing traps (X3 posture).
                if let Value::Int(n) = v {
                    // The source's VALUE first, as `i128` so the whole
                    // of `u64` fits (s220, wolf-lang#551): a 64-bit
                    // unsigned source is held as its bit pattern, every
                    // other integer as its value — a signed narrow
                    // wrapping value sign-extended (wolf-lang#553). Until
                    // kw03 a signed wrapping value's stored mask was
                    // range-checked as if it were the value, and until
                    // s220 a `wrapping[u64]` above `i64::MAX` cast into
                    // `u64`/`uint` was refused by name.
                    let src: i128 = if self.wide_unsigned_at(inner.span) {
                        i128::from(n as u64)
                    } else {
                        i128::from(n)
                    };
                    // A WRAPPING-typed cast target wraps at its width
                    // (#131's checked twin): the low bits, the native
                    // rung's `itrunc` — never a trap — held as the
                    // target's value (`wrap_held`).
                    if let Some((mask, bits, unsigned)) = self.wrapping_width(e.span) {
                        let low = wrap_held(src as i64, mask, bits, unsigned);
                        return Ok(Flow::Val(Value::Int(low)));
                    }
                    // `[type.numlit.cast.narrow]` (K12, wolf-lang#533):
                    // an integer cast keeps the value or traps
                    // (overflow) when the target cannot hold it. D56's
                    // `wrapping[T] as int` is this rule's case.
                    if let Some((lo, hi)) = self.int_target_range(e.span)
                        && (src < lo || src > hi)
                    {
                        return self.trap("overflow", "type.numlit.cast.narrow", e.span);
                    }
                    // In range: the value, or a `u64`'s bit pattern.
                    return Ok(Flow::Val(Value::Int(src as i64)));
                }
                Ok(Flow::Val(v))
            }
        }
    }

    fn eval_assume(&mut self, stmt: &'t GreenNode) -> E<Flow> {
        let d = wolf_ast::AssumeStmt::cast(stmt).expect("kind");
        let mut ptrs: Vec<(PtrVal, Span)> = Vec::new();
        for op in d.exprs() {
            let v = if let Some(place) = found!(self.place_of(op)) {
                self.read_place(&place, op.span)?
            } else {
                val!(self.eval(op))
            };
            if let Value::Ptr(p) = v {
                ptrs.push((p, op.span));
            }
        }
        // P5 is checked where the assertion is written (the is04
        // reading): the reachable ranges [addr, allocation end) must
        // not overlap.
        for i in 0..ptrs.len() {
            for j in i + 1..ptrs.len() {
                let (a, _) = ptrs[i];
                let (b, _) = ptrs[j];
                let (Some(aa), Some(bb)) = (a.alloc, b.alloc) else {
                    continue;
                };
                if aa != bb {
                    continue;
                }
                let size = self.allocs[aa].size as i64;
                let (alo, ahi) = (a.offset, size);
                let (blo, bhi) = (b.offset, size);
                if alo < bhi && blo < ahi {
                    let origin = self.allocs[aa].span;
                    return self.ub(
                        UbRow::P5,
                        "this `assume noalias` is false: the asserted ranges overlap \
                         inside one allocation"
                            .to_string(),
                        stmt.span,
                        origin,
                    );
                }
            }
        }
        Ok(Flow::Val(Value::Unit))
    }

    /// Re-entry door 1 (`borrow r from p`): the P6 obligation checked
    /// at the door — p addresses a live allocation wholly inside r's
    /// footprint, which holds no block C allocated. A true claim yields
    /// the loaded value; a false one is UB at the door, never later.
    fn eval_door(&mut self, e: &'t GreenNode) -> E<Flow> {
        #[cfg(feature = "payload-observe")]
        crate::payload_observer::enter_execution("raw-C", false);
        let d = BorrowExpr::cast(e).expect("kind");
        let rid = match d.borrowed() {
            Some(r) => match val!(self.eval_region_ref(r)) {
                Value::Region(rid) => Some(rid),
                _ => None,
            },
            None => None,
        };
        let ptr = match d.source() {
            Some(p) => {
                let v = if let Some(place) = found!(self.place_of(p)) {
                    self.read_place(&place, p.span)?
                } else {
                    val!(self.eval(p))
                };
                match v {
                    Value::Ptr(p) => Some(p),
                    _ => None,
                }
            }
            None => None,
        };
        let (Some(rid), Some(p)) = (rid, ptr) else {
            return self.refuse("door operands outside the modelled surface", e.span);
        };
        let size = self.pointee_size(e.span).max(1);
        let claim_holds = match p.alloc {
            Some(aid) => {
                let a = &self.allocs[aid];
                a.live
                    && a.owner() == Some(rid)
                    && self.regions[rid].live
                    && p.offset >= 0
                    && (p.offset as u64).saturating_add(size) <= a.size
            }
            None => false,
        };
        if !claim_holds {
            let rspan = self.regions[rid].span;
            return self.ub(
                UbRow::P6,
                "false discharge of the `borrow … from …` door: the pointer does not \
                 address a live allocation inside the region's footprint"
                    .to_string(),
                e.span,
                rspan,
            );
        }
        // The door's read is a child read through the pointer's tag.
        let bytes = self.raw_read_bytes(p, size, e.span, "the door's borrow")?;
        let mut n: i64 = 0;
        for (i, b) in bytes.iter().enumerate() {
            n |= (*b as i64) << (8 * i);
        }
        Ok(Flow::Val(Value::Int(n)))
    }

    // -------------------------------------------------------- calls --

    /// A call, then the end of the region temporaries it lent
    /// (wolf-lang#1092) — also when a later argument left instead.
    fn eval_call(&mut self, e: &'t GreenNode) -> E<Flow> {
        let mark = self.frame().lent_temporaries.len();
        let flow = self.eval_call_in(e)?;
        for lent in self.frame().lent_temporaries.split_off(mark) {
            self.end_unowned_region(&lent);
        }
        Ok(flow)
    }

    /// One argument of a call to a wolf function: [`Self::eval_arg`], which
    /// a builtin's arguments go through directly (a builtin may keep the
    /// value: `ch.send(make())`).
    fn eval_call_arg(&mut self, v: &'t GreenNode, mode: Option<wolf_ast::ParamMode>) -> E<Flow> {
        let flow = self.eval_arg(v, mode)?;
        if mode.is_none()
            && let Flow::Val(lent @ Value::Region(_)) = &flow
            && !names_a_place(v)
        {
            self.frame().lent_temporaries.push(lent.clone());
        }
        Ok(flow)
    }

    fn eval_call_in(&mut self, e: &'t GreenNode) -> E<Flow> {
        let d = CallExpr::cast(e).expect("kind");
        // A folded comptime call site (s71) IS its value: the machine
        // never steps into the comptime callee, and never evaluates
        // the arguments (a type argument has no runtime value at all).
        if let Some(f) = self.ctx().folds.get(&e.span) {
            let v = match f {
                Fold::Unit => Value::Unit,
                Fold::Bool(b) => Value::Bool(*b),
                Fold::Int(n) => Value::Int(*n as i64),
                Fold::Float(v) => Value::F64(*v),
                Fold::Str(s) => {
                    #[cfg(feature = "payload-observe")]
                    crate::payload_observer::enter_execution("folded-string", false);
                    Value::owned_text(s.clone())
                }
            };
            return Ok(Flow::Val(v));
        }
        let cs: Option<&CallSig> = self.ctx().calls.get(&e.span).copied();
        if let Some(cs) = cs.filter(|c| c.variadic) {
            let direction = if cs.c_call {
                "into C"
            } else {
                "to a wolf definition"
            };
            let construct = Box::leak(format!(
                "a C variadic call {direction} `{}` (the checked machine has no variadic membrane)",
                cs.callee,
            ).into_boxed_str());
            return self.refuse(construct, e.span);
        }
        if let Some(cs) = cs.filter(|c| c.is_va_builtin()) {
            let construct = match cs.callee.as_str() {
                "va_start" => "the va_start C variadic cursor builtin on the checked machine",
                "va_arg" => "the va_arg C variadic cursor builtin on the checked machine",
                "va_copy" => "the va_copy C variadic cursor builtin on the checked machine",
                "va_end" => "the va_end C variadic cursor builtin on the checked machine",
                _ => unreachable!("closed builtin set"),
            };
            return self.refuse(construct, e.span);
        }
        // C intrinsics (the is04 modelled set).
        if cs.map(|c| c.c_call).unwrap_or(false) {
            let name = cs.expect("c_call has sig").callee.clone();
            return self.eval_c_call(&name, e);
        }
        // Container constructors (`List[int]()`, `Pool[Node]()`).
        match self.expr_ty(e.span) {
            Some(TyKind::List(_)) if is_container_ctor(d.callee()) => {
                let id = self.mint_list(Vec::new(), e.span)?;
                return Ok(Flow::Val(Value::List(id)));
            }
            Some(TyKind::Pool(_)) if is_container_ctor(d.callee()) => {
                let id = self.pools.len();
                self.pools.push(Vec::new());
                return Ok(Flow::Val(Value::Pool(id)));
            }
            // s226 — `Mutex(v)` (`[conc.mm.hb.mutex]`): a sync object,
            // numbered in creation order (`[conc.when.order]`).
            Some(TyKind::Mutex(_))
                if d.callee().is_some_and(|c| {
                    c.kind == SyntaxKind::PathExpr && self.text(c.span) == "Mutex"
                }) =>
            {
                let payload = match d
                    .args()
                    .into_iter()
                    .flat_map(|l| l.args())
                    .find_map(Arg::value)
                {
                    Some(v) => val!(self.eval(v)),
                    None => Value::Unit,
                };
                self.charge_mem(16 + slot_bytes(&payload))?;
                return Ok(Flow::Val(self.new_mutex(payload)));
            }
            Some(TyKind::Map(..)) if is_container_ctor(d.callee()) => {
                let id = self.mint_map(e.span)?;
                return Ok(Flow::Val(Value::Map(id)));
            }
            // `channel[T](n)` / `channel[T]()` (#342): no capacity is
            // rendezvous (`[conc.chan.default]`).
            Some(TyKind::Chan(_)) if is_container_ctor(d.callee()) => {
                #[cfg(feature = "payload-observe")]
                crate::payload_observer::enter_execution("channel", false);
                let cap = match d
                    .args()
                    .into_iter()
                    .flat_map(|l| l.args())
                    .find_map(Arg::value)
                {
                    Some(v) => match val!(self.eval(v)) {
                        Value::Int(n) => match usize::try_from(n) {
                            Ok(n) => n,
                            Err(_) => return self.refuse("a negative channel capacity", v.span),
                        },
                        _ => return self.refuse("a channel capacity that is not an int", v.span),
                    },
                    None => 0,
                };
                self.charge_mem(16)?;
                let id = self.sched.new_chan(cap);
                return Ok(Flow::Val(Value::Chan(id)));
            }
            _ => {}
        }
        // Method calls (has_self): builtins on container/cell/pointer
        // receivers, else inherent user methods.
        if let Some(sig) = cs
            && sig.has_self
            && let Some(callee) = d.callee()
            && callee.kind == SyntaxKind::MemberExpr
            && let Some(m) = MemberExpr::cast(callee)
            && let Some(base) = m.base()
        {
            let recv_expr = match ParenExpr::cast(base) {
                Some(p) if p.mode().is_some() => p.expr().unwrap_or(base),
                _ => base,
            };
            return self.eval_method(sig, recv_expr, e, d.args());
        }
        // Enum-variant construction.
        if cs.map(|c| c.ctor).unwrap_or(false) {
            #[cfg(feature = "payload-observe")]
            crate::payload_observer::enter_execution("enum-construction", false);
            let mut payload = Vec::new();
            for a in d.args().into_iter().flat_map(|l| l.args()) {
                if let Some(v) = Arg::value(a) {
                    payload.push(val!(self.eval_bound_value(v)));
                }
            }
            let variant = cs.map(|c| c.callee.clone()).unwrap_or_default();
            return Ok(Flow::Val(Value::Enum { variant, payload }));
        }
        // Builtins without a signature (`print`, `print_raw`,
        // `assert`).
        //
        // s157 (#44): a DECLARED item wins the bare name, so this
        // table is read only where sema recorded no call surface —
        // exactly where the name really is ambient
        // (`[conf.resolve.ambient]`). The native tier reads it the
        // same way.
        let callee_name = if cs.is_some() {
            String::new()
        } else {
            d.callee().map(|c| self.text(c.span)).unwrap_or_default()
        };
        #[cfg(feature = "payload-observe")]
        crate::payload_observer::enter_builtin(&callee_name);
        match callee_name.as_str() {
            // kw11 (`[conc.mm.fence]`): one task at a time, every
            // operation whole — every fence is already in force here;
            // the operand is a mark, never evaluated.
            "fence" => return Ok(Flow::Val(Value::Unit)),
            // `[type.min]` (s289, wolf-lang#708): two operands of one
            // integer type, each evaluated once, left to right; the smaller
            // is the answer, compared as `<=` compares them (a 64-bit
            // unsigned operand by its bit pattern, the compiled tiers'
            // `icmp ule`).
            "min" => {
                let ops: Vec<&GreenNode> = d
                    .args()
                    .into_iter()
                    .flat_map(|l| l.args())
                    .filter_map(Arg::value)
                    .collect();
                let &[a_node, b_node] = &ops[..] else {
                    return self.refuse("`min` without exactly two operands", e.span);
                };
                let a = val!(self.eval(a_node));
                let b = val!(self.eval(b_node));
                let wide = self.wide_unsigned_at(a_node.span) || self.wide_unsigned_at(e.span);
                return match (a, b) {
                    (Value::Int(x), Value::Int(y)) => {
                        let first = if wide { (x as u64) <= (y as u64) } else { x <= y };
                        Ok(Flow::Val(Value::Int(if first { x } else { y })))
                    }
                    _ => self.refuse("`min` outside one integer type", e.span),
                };
            }
            // `[type.float.bits]` (wolf-std#103): the same 64 bits as the
            // other type. A `u64` is held as its bit pattern here.
            "f64_bits" | "f64_from_bits" => {
                let ops: Vec<&GreenNode> = d
                    .args()
                    .into_iter()
                    .flat_map(|l| l.args())
                    .filter_map(Arg::value)
                    .collect();
                let &[node] = &ops[..] else {
                    return self.refuse("a float bits call without exactly one operand", e.span);
                };
                let x = if let Some(place) = found!(self.place_of(node)) {
                    self.read_place(&place, node.span)?
                } else {
                    val!(self.eval(node))
                };
                return match (callee_name.as_str(), x) {
                    ("f64_bits", Value::F64(x)) => Ok(Flow::Val(Value::Int(x.to_bits() as i64))),
                    ("f64_from_bits", Value::Int(b)) => {
                        Ok(Flow::Val(Value::F64(f64::from_bits(b as u64))))
                    }
                    _ => self.refuse("a float bits call on another type", e.span),
                };
            }
            // `[type.wrap.wide]` (wolf-lang#1666): the exact product of two
            // `u64` bit patterns, as the pair (low, high).
            "u64_mul_wide" => {
                let ops: Vec<&GreenNode> = d
                    .args()
                    .into_iter()
                    .flat_map(|l| l.args())
                    .filter_map(Arg::value)
                    .collect();
                let &[a_node, b_node] = &ops[..] else {
                    return self.refuse("`u64_mul_wide` without exactly two operands", e.span);
                };
                let a = val!(self.eval(a_node));
                let b = val!(self.eval(b_node));
                let (Value::Int(a), Value::Int(b)) = (a, b) else {
                    return self.refuse("`u64_mul_wide` on another type", e.span);
                };
                let product = u128::from(a as u64) * u128::from(b as u64);
                let mut fields = payload_capacity!(2);
                for (name, half) in [("0", product as i64), ("1", (product >> 64) as i64)] {
                    push_payload!(fields, (name.to_string(), Value::Int(half)));
                }
                return Ok(Flow::Val(Value::Struct {
                    fields: fields.into(),
                }));
            }
            "print" | "print_raw" | "eprint" | "eprint_raw" => {
                let mut out = String::new();
                for a in d.args().into_iter().flat_map(|l| l.args()) {
                    if let Some(v) = Arg::value(a) {
                        let x = if let Some(place) = found!(self.place_of(v)) {
                            self.read_place(&place, v.span)?
                        } else {
                            val!(self.eval(v))
                        };
                        let ty = self.ctx().expr_tys.get(&v.span).copied();
                        out.push_str(&self.render(&x, ty));
                    }
                }
                if callee_name.ends_with("print") {
                    out.push('\n');
                }
                self.emit(callee_name.starts_with('e'), out.as_bytes());
                return Ok(Flow::Val(Value::Unit));
            }
            // The s38 io/fs builtin tier. Errors are D30 payload rows,
            // never traps: the machine performs the REAL host
            // operation (checked execution is a host process; the
            // comptime sandbox is the one place these are refused) and
            // maps `io::ErrorKind` onto each builtin's declared tags.
            "read_line" | "fs_read_text" | "fs_write_text" | "fs_open" | "fs_create"
            | "fs_read" | "fs_write" | "fs_close" | "fs_remove" | "fs_exists"
            // The s90 additions (#51/#52): bytes, directories,
            // metadata, rename, and the moded open.
            | "fs_open_mode" | "fs_read_bytes" | "fs_write_bytes" | "fs_read_chunk"
            | "fs_write_chunk" | "fs_read_dir" | "fs_create_dir" | "fs_create_dir_all"
            | "fs_remove_dir" | "fs_remove_dir_all" | "fs_rename" | "fs_is_file"
            | "fs_is_dir" | "fs_size" | "fs_modified_ms"
            // s142 (#261): the stat on an open handle.
            | "fs_fstat"
            // s218 (#625, #626): the full record by path, the link's
            // target, the typed listing.
            | "fs_stat" | "fs_lstat" | "fs_read_link" | "fs_read_dir_entries"
            // s272 (#686): the file system's record.
            | "fs_statfs"
            // s199 (#426): the handle's offset.
            | "fs_seek" | "fs_tell" | "fs_read_at"
            // s200 (#417): the fused chunk copy.
            | "fs_copy_chunk"
            // s230 (#346, #698, #699, #700, #702): a mode, a mode at
            // creation, the links, the times, the length.
            | "fs_set_mode" | "fs_open_perm" | "fs_create_dir_mode" | "fs_symlink"
            | "fs_link" | "fs_set_times" | "fs_truncate"
            // s236 (#701): a file's owner, by path and on a handle.
            | "fs_set_owner" | "fs_set_owner_fd"
            // s248 (#796, #797): the syncs and the canonical path.
            | "fs_sync" | "fs_sync_dir" | "fs_realpath"
            // s254 (#820, #818): access, the lock, the handle's record, the
            // fifo, the descriptor's flag and the one write.
            | "fs_access" | "fs_lock" | "fs_unlock" | "fs_fstat_record" | "fs_mkfifo"
            | "fs_set_nonblock" | "fs_write_some"
            // s253 (#815): an inherited descriptor made a handle.
            | "fs_adopt"
            // s277 (#707, #1029, #1030, #1031, #1033): the calls relative to
            // a held directory and the mode set on a handle.
            | "fs_open_at" | "fs_stat_at" | "fs_lstat_at" | "fs_remove_at"
            | "fs_remove_dir_at" | "fs_create_dir_at" | "fs_symlink_at" | "fs_link_at"
            | "fs_read_dir_entries_at" | "fs_set_mode_fd"
            | "fs_dir_stream_open"
            | "fs_dir_stream_next"
            | "fs_dir_stream_close"
            | "fs_set_times_fd"
            | "fs_open_regular"
            | "fs_rename_noreplace"
            // wolf-std#156: the cursor and the component calls.
            | "fs_dir_cursor_open" | "fs_dir_cursor_next" | "fs_dir_cursor_close"
            | "fs_lstat_component" | "fs_open_component" | "fs_read_link_component" => {
                let mut argv = Vec::new();
                for a in d.args().into_iter().flat_map(|l| l.args()) {
                    if let Some(v) = Arg::value(a) {
                        let x = if let Some(place) = found!(self.place_of(v)) {
                            self.read_place(&place, v.span)?
                        } else {
                            val!(self.eval(v))
                        };
                        argv.push(x);
                    }
                }
                return self.io_fs_builtin(&callee_name, argv, e.span);
            }
            // The s39 net builtin tier: same posture as fs — real host
            // operations, D30 rows, comptime is the one refusal site.
            "net_listen" | "net_listen_unix" | "net_connect_unix" | "net_listen_with"
            | "net_adopt_listener" | "net_wait" | "net_port" | "net_accept" | "net_connect"
            // wolf-lang#1146: the dial with a budget.
            | "net_connect_within"
            // `[os.net.resolve]`, `[os.net.connect.addrs]`,
            // `[os.net.io.until]`.
            | "net_resolve" | "net_resolve_until" | "net_connect_addrs_within"
            | "net_connect_addrs_until" | "net_read_bytes_until" | "net_write_bytes_until"
            // `[os.net.connect.start]`: the connect that does not wait.
            | "net_connect_start" | "net_connect_finish"
            // s290: the send that counts and the peer's credentials.
            | "net_write_some" | "net_peer_cred"
            // `[os.net.pair]`, `[os.proc.adopt.stream]`: two connected
            // streams, and an inherited one.
            | "net_pair" | "net_adopt_stream"
            | "net_read" | "net_write" | "net_read_bytes" | "net_write_bytes" | "net_close"
            | "net_deadline" | "net_writev" | "net_writev_head" | "net_nodelay" => {
                let mut argv = Vec::new();
                for a in d.args().into_iter().flat_map(|l| l.args()) {
                    if let Some(v) = Arg::value(a) {
                        let x = if let Some(place) = found!(self.place_of(v)) {
                            self.read_place(&place, v.span)?
                        } else {
                            val!(self.eval(v))
                        };
                        argv.push(x);
                    }
                }
                // s239 (#751): the net family keeps the task's host
                // number as the fs family does — cleared on entry, a
                // refusal's left behind.
                FS_HOST_ERROR.with(|c| c.set(0));
                let r = self.net_builtin(&callee_name, argv, e.span);
                self.last_os_error = FS_HOST_ERROR.with(std::cell::Cell::get);
                return r;
            }
            // The s40 os/env, time, and json builtin tiers: fs/net
            // posture again — the checked machine performs the real
            // host operation (json is pure computation), errors are
            // the declared D30 rows, and the comptime sandbox is the
            // one refusal site.
            "env_arg0" | "env_args_bytes" | "env_vars_bytes" | "env_args" | "env_get" | "env_set" | "env_vars" | "os_cwd" | "os_exe" | "os_cpus"
            | "os_exit"
            | "os_spawn" | "os_spawn_with" | "os_wait" | "os_kill" | "os_signal_listen"
            | "os_spawn_fds" | "os_pipe" | "os_chdir" | "os_isatty"
            // s219 (#622): dispositions, the poll, the job spawn, the
            // child's pid and status, the group and the terminal.
            | "os_signal_ignore" | "os_signal_default" | "os_signal_poll" | "os_spawn_job"
            // s290: the spawn in a new session, this process into one, its id.
            | "os_spawn_session" | "os_setsid" | "os_sid"
            // `[os.term.session.of]`: another process's.
            | "os_sid_of"
            // `[os.proc.env]`.
            | "os_spawn_env"
            // s292: the pty pair, its name, the size set, a setting by
            // RFC 4254 opcode.
            | "os_term_open_pty" | "os_term_pty_name" | "os_term_set_size" | "os_term_attr"
            | "os_term_set_attr"
            | "os_proc_pid" | "os_wait_status" | "os_pgid" | "os_term_foreground"
            | "os_term_set_foreground" | "os_term_mode" | "os_term_set_mode"
            // s248 (#794): the terminal restored at the machine's end.
            | "os_term_restore_at_exit"
            // s225 (#534): the removal and the exec.
            | "env_unset" | "os_exec"
            // s230 (#704): the file mode creation mask.
            | "os_umask"
            // s232 (#679, #681, #141): the disposition read, the send,
            // a meaning's number, this process's id and its parent's.
            | "os_signal_ignored" | "os_signal_send" | "os_signal_number" | "os_pid" | "os_ppid"
            // s234 (#719): the window's size, the special characters, the
            // wait on a descriptor and a signal set.
            | "os_term_size" | "os_term_chars" | "os_signal_wait_fd"
            // s248 (#795): the wait over several descriptors.
            | "os_signal_wait_fds"
            // s290: the one wait over both tables, and the set.
            | "os_wait_ready" | "os_ready_open" | "os_ready_set" | "os_ready_wait"
            | "os_ready_close"
            // s236 (#633, #742): who the process runs as, and the drop.
            | "os_uid" | "os_euid" | "os_gid" | "os_egid" | "os_groups" | "os_set_ids"
            // s241 (#739, #740, #741, #762): the group and all sends, the
            // move into a group, the host's last number, its real-time
            // range and a signal's words.
            | "os_signal_send_group" | "os_signal_send_all" | "os_set_pgid" | "os_signal_last"
            | "os_signal_realtime" | "os_signal_text"
            // s242 (#680): the poll of the children.
            | "os_wait_poll"
            // wolf-lang#1153: the subreaper attribute and the adopted poll.
            | "os_subreaper_set" | "os_subreaper" | "os_wait_adopted_poll"
            // s246 (#785, ruling #88 R3 D): the statuses that carry a core.
            | "os_wait_status_core" | "os_wait_poll_core"
            // s247 (ruling #90): the fork, refused by name.
            | "os_fork"
            // s246 (#783, #784): one meaning's disposition, the end by a
            // signal.
            | "os_signal_ignore_one" | "os_signal_default_one" | "os_exit_signal"
            | "os_signal_wait" | "os_signal_raise" | "os_random" | "time_now_ms" | "time_unix_ms"
            // s248 (#798): the clock at nanoseconds.
            | "os_clock_ns"
            // `[os.clock.cpu]` (wolf-std#207): processor time.
            | "os_cpu_self" | "os_cpu_children" | "os_cpu_thread"
            // s253 (#811, #819): the core limit, its set, the end with no
            // core; the OS and the architecture.
            | "os_core_limit" | "os_set_core_limit" | "os_core_off" | "os_name" | "os_arch"
            // wolf-lang#858: the machine's name.
            | "os_hostname"
            // s272 (#921, #922, #975): the root, the nice value and its set,
            // one meaning's action.
            | "os_chroot" | "os_getpriority" | "os_setpriority" | "os_setpriority_pid" | "os_signal_action_one"
            | "time_sleep_ms" | "json_valid" | "json_get" | "json_type" | "json_len"
            | "str_from_utf8"
            // s200 (#411, #407): the byte scan, and the task's host code.
            | "bytes_find" | "bytes_count" | "os_error" | "os_error_text" => {
                let mut argv = Vec::new();
                for a in d.args().into_iter().flat_map(|l| l.args()) {
                    if let Some(v) = Arg::value(a) {
                        let x = if let Some(place) = found!(self.place_of(v)) {
                            self.read_place(&place, v.span)?
                        } else {
                            val!(self.eval(v))
                        };
                        argv.push(x);
                    }
                }
                return match callee_name.as_str() {
                    "str_from_utf8" => self.str_from_utf8(argv, e.span),
                    "bytes_find" | "bytes_count" => self.byte_scan(&callee_name, argv, e.span),
                    "os_error" => Ok(Flow::Val(Value::Int(self.last_os_error))),
                    "os_error_text" => {
                        let Some(Value::Int(code)) = argv.first() else {
                            return self.refuse("this `os_error_text` call shape", e.span);
                        };
                        let text = host_error_text(*code);
                        Ok(Flow::Val(self.root_text(text)?))
                    }
                    n if n.starts_with("json_") => self.json_builtin(n, argv, e.span),
                    n if n.starts_with("time_") || n == "os_clock_ns" => {
                        self.time_builtin(n, argv, e.span)
                    }
                    // s260 (#682): the spawn family and the exec keep the
                    // program step's host number, as the fs family does.
                    //
                    // s272 (#921, #922, #975): so do the change of root, the
                    // nice value's set and the action query (`[os.fs.error]`).
                    n @ ("os_spawn" | "os_spawn_with" | "os_spawn_fds" | "os_spawn_job"
                    | "os_exec" | "os_chroot" | "os_setpriority" | "os_setpriority_pid" | "os_signal_action_one"
                    // s290: the spawn in a new session and the move into one.
                    | "os_spawn_session" | "os_setsid"
                    // `[os.term.session.of]`: the read of another's.
                    | "os_sid_of"
                    | "os_spawn_env"
                    // s292: the pty open.
                    | "os_term_open_pty"
                    // wolf-lang#858: the node name's read.
                    | "os_hostname"
                    // `[os.clock.cpu]`: the readings of processor time.
                    | "os_cpu_self" | "os_cpu_children" | "os_cpu_thread") => {
                        FS_HOST_ERROR.with(|c| c.set(0));
                        let r = self.os_builtin(n, argv, e.span);
                        self.last_os_error = FS_HOST_ERROR.with(std::cell::Cell::get);
                        r
                    }
                    n => self.os_builtin(n, argv, e.span),
                };
            }
            // The region accounting queries (s131, #187): reads of
            // this machine's own region ledger — no host operation,
            // no row, the native tier's `wolf_rt` shims mirrored.
            "region_bytes" | "live_region_bytes" => {
                let mut argv = Vec::new();
                for a in d.args().into_iter().flat_map(|l| l.args()) {
                    if let Some(v) = Arg::value(a) {
                        let x = if let Some(place) = found!(self.place_of(v)) {
                            self.read_place(&place, v.span)?
                        } else {
                            val!(self.eval(v))
                        };
                        argv.push(x);
                    }
                }
                return self.region_query_builtin(&callee_name, argv, e.span);
            }
            "assert" => {
                // Only the FIRST argument is the condition; the
                // optional second is the message, evaluated ONLY on
                // the failing path ([conf.trap.assert]). Treating the
                // message as a condition made every holding two-arg
                // assert trap (#19).
                let mut rest = d.args().into_iter().flat_map(|l| l.args());
                if let Some(first) = rest.next()
                    && let Some(v) = Arg::value(first)
                {
                    let mut compared = None;
                    let mut condition = v;
                    while condition.kind == SyntaxKind::ParenExpr && let Some(inner) = condition.nodes().next() { condition = inner; }
                    let x = if condition.kind == SyntaxKind::BinExpr {
                        val!(self.eval_bin_capture(condition, Some(&mut compared)))
                    } else { val!(self.eval(v)) };
                    if !matches!(x, Value::Bool(true)) {
                        // s169: the message was ALREADY evaluated here
                        // and then discarded. Keeping it is the whole
                        // of `trap_message` ([proto.record.trap]) —
                        // the evaluation order is untouched, so a
                        // message with an effect still has it exactly
                        // once and only on the failing path.
                        let mut message = None;
                        for a in rest {
                            if let Some(m) = Arg::value(a) {
                                let v = val!(self.eval(m));
                                if message.is_none()
                                    && let Value::Str(s) = v
                                {
                                    message = Some(s.to_string());
                                }
                            }
                        }
                        let compared = compared.map(|[(left, lt), (right, rt)]| (self.render(&left, lt), self.render(&right, rt)));
                        return Err(Stop::Trap(TrapInfo { kind: "assert", clause: "mem.ub.defined", span: e.span, message, compared }));
                    }
                }
                return Ok(Flow::Val(Value::Unit));
            }
            _ => {}
        }
        // A payload-carrying raise (`return tag(x)`, s15/s37): no
        // CallSig — the checker injected the tag; the recorded type
        // is the `!T` union and the callee names a declared tag.
        if cs.is_none()
            && let Some(callee) = d.callee()
            && callee.kind == SyntaxKind::PathExpr
            && let Some(tag) = self.raised_tag_call(e, callee)
        {
            #[cfg(feature = "payload-observe")]
            crate::payload_observer::enter_execution("error-construction", false);
            let mut payload = Vec::new();
            for a in d.args().into_iter().flat_map(|l| l.args()) {
                if let Some(v) = Arg::value(a) {
                    payload.push(val!(self.eval(v)));
                }
            }
            return Ok(raise(Value::ErrTag { tag, payload }));
        }
        // A plain user fn call.
        let Some(sig) = cs else {
            return self.refuse("calls outside the modelled surface", e.span);
        };
        // A QUALIFIED dispatch (`Trait.method(recv, …)` or a
        // qualified inherent) carries an s17 record at the call span:
        // the first argument is the receiver, and the record — not
        // the callee name — names the body (#12, the s18 rule).
        if let Some(rec) = self.ctx().dispatch.get(&e.span) {
            enum Q {
                I(String),
                T(usize, String, bool),
            }
            // `sig.callee` is the dotted spelling (`Draw.draw`);
            // the record's own `method` field is the bare name the
            // indexes key on.
            let (q, mname) = match rec {
                Dispatch::Inherent { ty, method } => (Q::I(ty.clone()), method.clone()),
                Dispatch::Trait {
                    module,
                    name,
                    method,
                    dyn_call,
                } => (Q::T(*module, name.clone(), *dyn_call), method.clone()),
                Dispatch::Home { .. } => {
                    return self.refuse("home-module method calls in checked execution", e.span);
                }
            };
            let mut arg_exprs = d.args().into_iter().flat_map(|l| l.args());
            let Some(recv_expr) = arg_exprs.next().and_then(Arg::value) else {
                return self.refuse("a qualified dispatch without a receiver", e.span);
            };
            let self_mode = sig.params.first().and_then(|p| p.mode);
            let mut self_val = val!(self.eval_call_arg(recv_expr, self_mode));
            let (body, subject) = match q {
                Q::I(ty_name) => {
                    let Some(&body) = self.methods.get(&(ty_name.clone(), mname.clone())) else {
                        return self.refuse("methods without resolvable bodies", e.span);
                    };
                    (body, ty_name)
                }
                Q::T(module, name, dyn_call) => {
                    let concrete =
                        self.trait_concrete(recv_expr.span, dyn_call, &self_val, e.span)?;
                    if let Value::Dyn { inner, .. } = self_val {
                        self_val = *inner;
                    }
                    let body = self.resolve_trait_body(&concrete, module, &name, &mname, e.span)?;
                    (body, concrete)
                }
            };
            let mut call_args = vec![self_val];
            for (i, a) in arg_exprs.enumerate() {
                let Some(v) = Arg::value(a) else { continue };
                let mode = sig.params.get(i + 1).and_then(|p| p.mode);
                call_args.push(val!(self.eval_call_arg(v, mode)));
            }
            self.pending_self_ty = Some(subject);
            let out = self.call_body(body, call_args)?;
            if let Value::ErrTag { .. } = out {
                return Ok(raise(out));
            }
            return Ok(Flow::Val(out));
        }
        let module = self.tc.bodies[self.frames.last().expect("frame").body]
            .body
            .module;
        // Resolution order (F-0048, corrected by #400): the checker's
        // declaration locus names the body exactly (cross-module calls
        // included) and is authoritative wherever it exists.
        //
        // Where the checker recorded NO locus, the callee is not a
        // declared item at all — `CallSig::decl_span` is `None`
        // exactly for fn-typed VALUES — so the call goes through a
        // place holding `Value::Fn` (a param, a binding, a field).
        // That place is the INNERMOST binding of the name, and it wins
        // over any top-level fn that happens to share it (#400): a
        // library picks its own parameter names, so a caller cannot
        // defend against the collision. Consulting the value BEFORE
        // the name-only nets is what makes `fn apply(le: fn(int, int)
        // -> bool, …) { le(x, y) }` call its parameter rather than a
        // top-level `fn le`, which is what native and lupin do.
        //
        // Only when neither answers do the name-only nets run: the
        // caller's own module answers same-module calls, and the
        // last net picks the SMALLEST body index — a stable,
        // deterministic choice, never a hash order's.
        let by_decl = sig
            .decl_span
            .and_then(|ds| self.fns_by_decl.get(&ds))
            .copied();
        let through_value = match by_decl {
            Some(_) => None,
            None => match d.callee() {
                Some(callee) => {
                    let callee_value = match found!(self.place_of(callee)) {
                        Some(place) => Some(self.read_place(&place, callee.span)?),
                        // wolf-lang#828: a callee that is neither a name
                        // nor a place (`offset()(10)`, `compose(f, g)(4)`)
                        // is a value expression: it is evaluated, and the
                        // fn or closure it yields is applied, as native
                        // and lupin do.
                        None if callee.kind != SyntaxKind::PathExpr => {
                            Some(val!(self.eval(callee)))
                        }
                        None => None,
                    };
                    match callee_value {
                        Some(Value::Fn(b)) => Some(b),
                        // s226: a closure value — its own frame, its
                        // captures bound in it.
                        Some(Value::Closure(cid)) => {
                            let mut args = Vec::new();
                            for (i, a) in d.args().into_iter().flat_map(|l| l.args()).enumerate() {
                                let Some(v) = Arg::value(a) else { continue };
                                let mode = sig.params.get(i).and_then(|p| p.mode);
                                args.push(val!(self.eval_call_arg(v, mode)));
                            }
                            let out = self.call_closure(cid, args, false)?;
                            if let Value::ErrTag { .. } = out {
                                return Ok(raise(out));
                            }
                            return Ok(Flow::Val(out));
                        }
                        _ => None,
                    }
                }
                None => None,
            },
        };
        let by_name = by_decl.or(through_value).or_else(|| {
            self.fns
                .get(&(module, sig.callee.clone()))
                .or_else(|| {
                    self.fns
                        .iter()
                        .filter(|((_, n), _)| *n == sig.callee)
                        .map(|(_, b)| b)
                        .min()
                })
                .copied()
        });
        let body = match by_name {
            Some(b) => b,
            None => return self.refuse("calls into unresolvable bodies", e.span),
        };
        let args: Vec<Option<&'t GreenNode>> = d
            .args()
            .into_iter()
            .flat_map(|l| l.args())
            .map(Arg::value)
            .collect();
        self.call_free(sig, body, &args)
    }

    /// The free call of a declared function: `args` are the call's
    /// argument expressions in parameter order (`None` where an
    /// argument carries no value expression). A plain call hands its
    /// argument list; a home-module method call
    /// (`[type.method.resolve]` step 2) hands the receiver first, so
    /// the two spellings bind generics, evaluate modes and run the
    /// body through this one path.
    fn call_free(
        &mut self,
        sig: &'t CallSig,
        body: usize,
        args: &[Option<&'t GreenNode>],
    ) -> E<Flow> {
        // Generic bindings for the callee (#12): a declared param type
        // that NAMES one of the callee's own generic params binds it
        // to the caller-side concrete type of the matching argument —
        // read through this frame's own bindings, so nesting
        // propagates. Spelled from the callee's source, not the
        // caller's (cross-file calls).
        let mut rigids: Option<HashMap<String, String>> = None;
        {
            let callee_node = self.ctxs[body]
                .as_ref()
                .expect("callable body has ctx")
                .node;
            let callee_file = self.tc.bodies[body].body.file;
            let csrc = &self.pkg.files[callee_file].raw.src;
            let slice = |sp: Span| {
                String::from_utf8_lossy(&csrc[sp.lo as usize..sp.hi as usize]).into_owned()
            };
            if let Some(fd) = wolf_ast::FnDecl::cast(callee_node)
                && let Some(gl) = fd.generics()
            {
                let gnames: Vec<String> = gl
                    .params()
                    .filter_map(|gp| gp.name().map(|t| slice(t.span)))
                    .collect();
                if !gnames.is_empty() {
                    let mut map: HashMap<String, String> = HashMap::new();
                    let callee_tb: &'t TypedBody =
                        self.ctxs[body].as_ref().expect("callable body has ctx").tb;
                    let mut arg_iter = args.iter().copied();
                    for pdecl in fd.params().into_iter().flat_map(|ps| ps.params()) {
                        let a = arg_iter.next();
                        let (Some(tynode), Some(Some(v))) = (pdecl.ty(), a) else {
                            continue;
                        };
                        // The parameter's declared type as the callee's
                        // body typed it (its binding is the first local of
                        // that name), matched against the argument's type
                        // (wolf-lang#402: `T` nested in `List[T]` binds).
                        let declared = pdecl.name().map(|t| slice(t.span)).and_then(|pname| {
                            callee_tb
                                .locals
                                .iter()
                                .find(|(n, _, _)| *n == pname)
                                .map(|&(_, _, ty)| ty)
                        });
                        let argty = self.ctx().expr_tys.get(&v.span).copied();
                        if let (Some(decl), Some(at)) = (declared, argty) {
                            self.bind_rigids_in(&callee_tb.table, decl, at, &gnames, &mut map);
                            continue;
                        }
                        let tytext = slice(tynode.span);
                        if gnames.contains(&tytext)
                            && let Some(c) = self.ty_concrete_name(v.span)
                        {
                            map.entry(tytext).or_insert(c);
                        }
                    }
                    if !map.is_empty() {
                        rigids = Some(map);
                    }
                }
            }
        }
        let mut vals = Vec::new();
        for (i, a) in args.iter().enumerate() {
            let Some(v) = *a else { continue };
            let mode = sig.params.get(i).and_then(|p| p.mode);
            vals.push(val!(self.eval_call_arg(v, mode)));
        }
        // wolf-lang#981: the bindings are handed to this callee's frame
        // only now, after the arguments ran. Set before them, a call in
        // an argument (`run(mut ed, seven())`) took them into its own
        // frame and left this callee's `T` unbound.
        self.pending_rigids = rigids;
        let out = self.call_body(body, vals)?;
        // A raised row tag crosses the call as the error flow — the
        // caller's `?`/`else`/`match` observes it (D30).
        if let Value::ErrTag { .. } = out {
            return Ok(raise(out));
        }
        Ok(Flow::Val(out))
    }

    /// Evaluate one argument under its declared mode: `mut` lends the
    /// place (call-by-reference-result), `take` moves, `read` copies
    /// scalars and shares containers.
    fn eval_arg(&mut self, v: &'t GreenNode, mode: Option<wolf_ast::ParamMode>) -> E<Flow> {
        // The call-site mode spelling wraps the value expression.
        let inner = match v.kind {
            SyntaxKind::PrefixExpr => {
                let p = PrefixExpr::cast(v).expect("kind");
                match p.op().map(|t| t.kind) {
                    Some(SyntaxKind::MutKw | SyntaxKind::TakeKw) => p.operand().unwrap_or(v),
                    _ => v,
                }
            }
            _ => v,
        };
        match mode {
            Some(wolf_ast::ParamMode::Mut) => {
                let Some(place) = found!(self.place_of(inner)) else {
                    return self.refuse("`mut` of a non-place in checked execution", v.span);
                };
                // kw02: a raw pointer lent by `mut` is the caller's
                // pointer VARIABLE (call-by-reference-result, what the
                // compiled tiers lower); the mode says nothing about
                // the pointee ([mem.unsafe.raw.1]). Before `[mem.unsafe.sig]`
                // no `*T` parameter type-checked and this machine
                // passed a retagged copy, so a callee's `p = q` never
                // reached the caller.
                Ok(Flow::Val(Value::Ref(place)))
            }
            Some(wolf_ast::ParamMode::Take) => {
                if let Some(place) = found!(self.place_of(inner)) {
                    self.take_value(&place, inner.span).map(Flow::Val)
                } else {
                    self.eval_bound_value(inner)
                }
            }
            _ => {
                if let Some(place) = found!(self.place_of(inner)) {
                    // kw02: a raw pointer passed by value is a copy of
                    // the pointer and nothing more — raw pointers carry
                    // no aliasing assumptions ([mem.unsafe.raw.1]) and
                    // the compiled tiers give a `*T` parameter no
                    // `readonly`/`noalias`. Before `[mem.unsafe.sig]`
                    // this path froze the pointee, so a module-private
                    // `fn poke(p: *u8)` writing through `p` was P2 here
                    // and ran natively.
                    return Ok(Flow::Val(self.read_place(&place, inner.span)?));
                }
                self.eval_bound_value(inner)
            }
        }
    }

    /// A non-place argument (#201) or an aggregate member (#1419).
    /// A raw row binds to the slot exactly as it binds at `let`/`var` and at
    /// assignment (#122, D52's declared-row-first reading): the
    /// caller or aggregate keeps the tag. A `?` that fired, a `return`,
    /// `break` or `continue` still skips every remaining initializer.
    fn eval_bound_value(&mut self, inner: &'t GreenNode) -> E<Flow> {
        Ok(match self.eval(inner)? {
            Flow::Err(v, false) => Flow::Val(v),
            other => other,
        })
    }

    /// `send`, `recv` and `close` (#342, `[conc.chan]`). This machine
    /// runs one task: `spawn`, `scope`, `select` and `when` are refused
    /// by name before they run, so the root task is the only live task
    /// there is. A send on a full channel (or any rendezvous send) and a
    /// receive on an empty open one therefore block a task that nothing
    /// can ever wake — every live task blocked, `[conc.deadlock.def]`
    /// exactly — and the answer is `[conc.deadlock.trap]`'s
    /// `trap(deadlock)`, the verdict this deterministic machine is
    /// REQUIRED to detect. Nothing here is a guess about a schedule:
    /// with one task there is one.
    fn eval_chan_method(
        &mut self,
        method: &str,
        recv: &'t GreenNode,
        e: &'t GreenNode,
        args: Option<wolf_ast::ArgList<'t>>,
    ) -> E<Flow> {
        #[cfg(feature = "payload-observe")]
        crate::payload_observer::enter_execution("channel", false);
        let ch = match found!(self.place_of(recv)) {
            Some(place) => self.read_place(&place, recv.span)?,
            None => val!(self.eval(recv)),
        };
        let Value::Chan(id) = ch else {
            return self.refuse("a channel method on a non-channel", e.span);
        };
        match method {
            "send" => {
                let Some(v) = args.into_iter().flat_map(|l| l.args()).find_map(Arg::value) else {
                    return self.refuse("a send without a value", e.span);
                };
                let x = val!(self.eval_arg(v, None));
                // The channel owns the copy in flight
                // (`[conc.chan.payload]`), charged when it is made.
                self.charge_mem(slot_bytes(&x))?;
                // s226: a send that cannot complete parks its task
                // (`tasks.rs`); with every task parked it is the
                // `trap(deadlock)` #342 answered for the one task.
                self.chan_send(id, x, e.span)
            }
            "recv" => self.chan_recv(id, e.span),
            "close" => {
                self.chan_close(id);
                Ok(Flow::Val(Value::Unit))
            }
            _ => self.refuse("this channel method", e.span),
        }
    }

    fn eval_method(
        &mut self,
        sig: &'t CallSig,
        recv: &'t GreenNode,
        e: &'t GreenNode,
        args: Option<wolf_ast::ArgList<'t>>,
    ) -> E<Flow> {
        let method = sig.callee.as_str();
        // s166, s237 (wolf-lang#745) — a home-module method
        // (`[type.method.resolve]` step 2) IS the free call with the
        // receiver first: the home module's function is found by the
        // record's own module and name, and the receiver takes the
        // first parameter's place in the one path a free call runs.
        if let Some(Dispatch::Home { module, name }) = self.ctx().dispatch.get(&e.span).cloned() {
            let Some(body) = self
                .fns
                .get(&(*module, name.clone()))
                .copied()
                .filter(|b| self.ctxs[*b].is_some())
            else {
                return self.refuse("a home-module method without a resolvable body", e.span);
            };
            let mut exprs: Vec<Option<&'t GreenNode>> = vec![Some(recv)];
            exprs.extend(args.into_iter().flat_map(|l| l.args()).map(Arg::value));
            return self.call_free(sig, body, &exprs);
        }
        let recv_ty = self.expr_ty(recv.span).cloned();
        // Raw-pointer provenance ops.
        if matches!(recv_ty, Some(TyKind::Ptr(_))) {
            #[cfg(feature = "payload-observe")]
            crate::payload_observer::enter_execution("raw-C", false);
            let pv = if let Some(place) = found!(self.place_of(recv)) {
                self.read_place(&place, recv.span)?
            } else {
                val!(self.eval(recv))
            };
            let Value::Ptr(p) = pv else {
                return self.refuse("pointer op on a non-pointer", e.span);
            };
            // kw11: an atomic operation's order operands are marks
            // (`[conc.mm.atomic.order]`), never evaluated; this
            // machine runs every order as seq_cst
            // (`[conc.mm.atomic.raw.5]`), so it does not read them.
            let atomic = wolf_ast::atomic::AtomicOp::from_method(method);
            let mut arg_vals = Vec::new();
            for (i, a) in args.into_iter().flat_map(|l| l.args()).enumerate() {
                if atomic.is_some_and(|op| op.order_slots().contains(&i)) {
                    continue;
                }
                if let Some(v) = Arg::value(a) {
                    arg_vals.push(val!(self.eval(v)));
                }
            }
            return match method {
                "is_null" => Ok(Flow::Val(Value::Bool(p.addr == 0))),
                "addr" => Ok(Flow::Val(Value::Int(p.addr as i64))),
                "expose" => {
                    if let Some(a) = p.alloc {
                        self.allocs[a].tags[p.tag as usize].exposed = true;
                    }
                    Ok(Flow::Val(Value::Int(p.addr as i64)))
                }
                "with_addr" => {
                    let Some(Value::Int(n)) = arg_vals.first() else {
                        return self.refuse("with_addr without an address", e.span);
                    };
                    match p.alloc {
                        Some(aid) => {
                            let base = self.allocs[aid].base;
                            Ok(Flow::Val(Value::Ptr(PtrVal {
                                offset: n.wrapping_sub(base as i64),
                                addr: *n as u64,
                                ..p
                            })))
                        }
                        None => Ok(Flow::Val(Value::Ptr(PtrVal {
                            alloc: None,
                            tag: 0,
                            offset: 0,
                            addr: *n as u64,
                        }))),
                    }
                }
                "with_exposed" => {
                    let Some(Value::Int(n)) = arg_vals.first() else {
                        return self.refuse("with_exposed without an address", e.span);
                    };
                    let out = self.resolve_exposed(*n as u64, e.span)?;
                    Ok(Flow::Val(Value::Ptr(out)))
                }
                "read_volatile" | "write_volatile" => {
                    let Some(TyKind::Ptr(t)) = &recv_ty else {
                        unreachable!("matched above")
                    };
                    let pointee = match self.ctx().tb.table.kind(*t) {
                        TyKind::Prim(p) => *p,
                        _ => return self.refuse("a volatile access of a non-scalar", e.span),
                    };
                    self.volatile_access(p, pointee, arg_vals.first().cloned(), e.span)
                }
                _ if atomic.is_some() => {
                    let Some(TyKind::Ptr(t)) = &recv_ty else {
                        unreachable!("matched above")
                    };
                    let pointee = match self.ctx().tb.table.kind(*t) {
                        TyKind::Prim(p) => *p,
                        _ => return self.refuse("an atomic operation on a non-scalar", e.span),
                    };
                    let op = atomic.expect("guarded");
                    self.atomic_access(op, p, pointee, &arg_vals, e.span)
                }
                _ => self.refuse("this pointer method", e.span),
            };
        }
        // Channel methods (#342; blocking since s226).
        if matches!(recv_ty, Some(TyKind::Chan(_))) {
            return self.eval_chan_method(method, recv, e, args);
        }
        // s226: the task and proc surface.
        match recv_ty {
            Some(TyKind::TaskScope) if method == "spawn" => {
                return self.eval_spawn_task(recv, e, args);
            }
            Some(TyKind::Proc(_)) => return self.eval_proc_method(method, recv, e, args),
            Some(TyKind::ExitReason) => {
                let reason = match found!(self.place_of(recv)) {
                    Some(place) => self.read_place(&place, recv.span)?,
                    None => val!(self.eval(recv)),
                };
                return match self.exit_reason_is(&reason, method) {
                    Some(b) => Ok(Flow::Val(Value::Bool(b))),
                    None => self.refuse("this exit-reason method", e.span),
                };
            }
            _ => {}
        }
        // Container/cell builtins by receiver type.
        match recv_ty {
            Some(TyKind::List(_)) => {
                #[cfg(feature = "payload-observe")]
                crate::payload_observer::enter_container_method("list-method", method);
                // s89 (#85): the receiver may be a PLACE or a
                // TEMPORARY. A place reads without moving (`read_place`
                // — `xs.len` must not consume `xs`); a temporary is
                // evaluated on the spot, which is what makes the four
                // query positions of s77's byte view — `count`,
                // `is_empty`, `get`, `first`/`last` on `s.bytes()` —
                // reachable here at all. The refusal that used to
                // stand in this spot said "List method on a temporary",
                // a place-model sentence that never mentioned views;
                // what is left of it below names the real rule.
                let recv_place = found!(self.place_of(recv));
                let recv_val = match &recv_place {
                    Some(place) => self.read_place(place, recv.span)?,
                    // `s.bytes().len` and the query family read the
                    // view (#232): uncharged — and since s153 (#308)
                    // unretained: the four queries answer off the
                    // receiver's octets and no list is minted. The
                    // mutators refuse by the same sentence a
                    // materialized temporary gets (below).
                    None => match found!(self.eval_bytes_view(recv)) {
                        Some(octets) => {
                            let none = || {
                                Ok(raise(Value::ErrTag {
                                    tag: "none".to_string(),
                                    payload: Vec::new(),
                                }))
                            };
                            return match method {
                                "len" | "count" => Ok(Flow::Val(Value::Int(octets.len() as i64))),
                                "is_empty" => Ok(Flow::Val(Value::Bool(octets.is_empty()))),
                                "get" => {
                                    let idx = args
                                        .into_iter()
                                        .flat_map(|l| l.args())
                                        .find_map(Arg::value);
                                    let Some(v) = idx else {
                                        return self.refuse("List.get without an index", e.span);
                                    };
                                    let Value::Int(i) = val!(self.eval(v)) else {
                                        return self
                                            .refuse("List.get with a non-int index", e.span);
                                    };
                                    match usize::try_from(i)
                                        .ok()
                                        .and_then(|i| octets.as_bytes().get(i))
                                    {
                                        Some(b) => Ok(Flow::Val(Value::Byte(*b))),
                                        None => none(),
                                    }
                                }
                                "first" | "last" => {
                                    let b = if method == "first" {
                                        octets.as_bytes().first()
                                    } else {
                                        octets.as_bytes().last()
                                    };
                                    match b {
                                        Some(b) => Ok(Flow::Val(Value::Byte(*b))),
                                        None => none(),
                                    }
                                }
                                "push" | "pop" | "clear" | wolf_sema::prelude::LIST_COPY_WITHIN => {
                                    self.refuse(
                                        "mutating a temporary List (a `bytes()` view is read-only)",
                                        e.span,
                                    )
                                }
                                _ => self.refuse("this List method", e.span),
                            };
                        }
                        None => val!(self.eval(recv)),
                    },
                };
                let Value::List(id) = recv_val else {
                    return self.refuse("List method on a non-list", e.span);
                };
                // The mutators need a place, and this is the rule
                // rather than a modelling gap: a temporary list is
                // observable only through the expression that made it,
                // so `push`/`pop`/`clear` on one would write storage no
                // later read can reach. On the byte view specifically
                // there is no write path at all (s77: a str's bytes are
                // immutable, a literal's live in rodata), which is why
                // `wolf_wir` refuses the same three spellings.
                if matches!(
                    method,
                    "push"
                        | "pop"
                        | "clear"
                        | "reset"
                        | "reserve"
                        | wolf_sema::prelude::LIST_COPY_WITHIN
                ) && recv_place.is_none()
                {
                    return self.refuse(
                        "mutating a temporary List (a `bytes()` view is read-only)",
                        e.span,
                    );
                }
                match method {
                    // s226 — `xs.par(f)` (`[conc.task.par]`).
                    "par" => {
                        let Some(v) = args.into_iter().flat_map(|l| l.args()).find_map(Arg::value)
                        else {
                            return self.refuse("a `par` without its fn", e.span);
                        };
                        let f = val!(self.eval(v));
                        self.eval_par(id, f, e.span)
                    }
                    "push" => {
                        for a in args.into_iter().flat_map(|l| l.args()) {
                            if let Some(v) = Arg::value(a) {
                                // wolf-lang#385, ruled option 3: a
                                // plain element is COPIED into the
                                // list, so the caller keeps an
                                // independent value; `push(take x)`
                                // moves it. `deep_copy` hands scalars,
                                // `str` and every other non-heap value
                                // straight back, so `Copy` elements
                                // stay free ([mem.tier0.move.3]).
                                // `eval_arg` answers a Flow since s161,
                                // so each arm unwraps through `val!`.
                                let x = if a.mode() == Some(wolf_ast::ParamMode::Take) {
                                    val!(self.eval_arg(v, Some(wolf_ast::ParamMode::Take)))
                                } else if self.is_copy_prefix(v)
                                    && recv_place.as_ref().is_some_and(|p| self.place_is_outer(p))
                                {
                                    // s255 (`[mem.region.outer-write]`):
                                    // `push(copy e)` into an outer list —
                                    // the copy is materialized once, in
                                    // the list's birth region, by the
                                    // `copy` arm; no second copy here.
                                    self.copy_target =
                                        Some(self.list_region.get(id).copied().unwrap_or(0));
                                    let x = self.eval_arg(v, None);
                                    self.copy_target = None;
                                    val!(x)
                                } else if crate::forcopy::fresh_operand(
                                    v,
                                    &|sp| {
                                        self.ctx()
                                            .calls
                                            .get(&sp)
                                            .is_some_and(|c| crate::forcopy::declared_call(c))
                                    },
                                    &|sp| self.expr_ty(sp).cloned(),
                                ) {
                                    // wolf-lang#1177: a FRESH operand (a
                                    // literal, a `copy`, a declared
                                    // function's answer to primitive
                                    // arguments: the predicate `wolf_wir`
                                    // lowers by too) is held by nothing
                                    // else, so it is stored as it is, as
                                    // `take` would store it.
                                    val!(self.eval_arg(v, None))
                                } else {
                                    let x = val!(self.eval_arg(v, None));
                                    self.deep_copy(x, v.span)?
                                };
                                // s273 (wolf-lang#943): a slot is charged
                                // once, the first time the list holds an
                                // element there; a push into storage a
                                // `reset`, `clear` or `pop` left the list
                                // reuses it (`[type.list.reset]`: "the
                                // next pushes reuse it") and charges
                                // nothing, as the native buffer's does.
                                let len = self.lists[id].len();
                                if len >= self.list_charged[id] {
                                    let slot = slot_bytes(&x);
                                    self.charge_mem(slot)?;
                                    // The ledger charges the BIRTH region
                                    // (s131, #187): growth stays where the
                                    // list lives, not where the push runs.
                                    let rid = self.list_region.get(id).copied().unwrap_or(0);
                                    self.charge_region_bytes(rid, slot, e.span)?;
                                    self.list_charged[id] = len + 1;
                                }
                                push_payload!(self.lists[id], x);
                            }
                        }
                        Ok(Flow::Val(Value::Unit))
                    }
                    // s255 (wolf-lang#821, `[type.list.reset]`): the
                    // emptying that keeps the buffer — the length to 0,
                    // the capacity kept (`Vec::clear`), no charge; the
                    // refill reuses the charged slots (s273, #943).
                    "reset" => {
                        self.lists[id].clear();
                        Ok(Flow::Val(Value::Unit))
                    }
                    // s255 (wolf-lang#844, `[type.list.reserve]`): the
                    // capacity hint — the buffer grown in place, the
                    // length and elements untouched; this machine's
                    // ledger charges what is STORED (a push charges its
                    // slot), so a reservation charges nothing here and
                    // the native arena's buffer charge is that tier's
                    // ([mem.region.account.1]: the units are the
                    // tier's). A negative count is a no-op, as a count
                    // under the length is.
                    "reserve" => {
                        let Some(nx) = args.into_iter().flat_map(|l| l.args()).find_map(Arg::value)
                        else {
                            return self.refuse("List.reserve without a count", e.span);
                        };
                        let Value::Int(n) = val!(self.eval(nx)) else {
                            return self.refuse("List.reserve with a non-int count", e.span);
                        };
                        let have = self.lists[id].len();
                        if n > have as i64 {
                            #[cfg(feature = "payload-observe")]
                            crate::payload_observer::allocating(|| {
                                self.lists[id].reserve((n as usize) - have)
                            });
                            #[cfg(not(feature = "payload-observe"))]
                            self.lists[id].reserve((n as usize) - have);
                        }
                        Ok(Flow::Val(Value::Unit))
                    }
                    // wolf-lang#1377 (`[mem.list.copy-within]`): the range
                    // copy inside one list, by its definition. The domain
                    // `0 <= a <= b <= len`, `0 <= to <= len - n` is
                    // checked once, after both arguments, and a call
                    // outside it traps `bounds` before any element
                    // changes. Then each element is copied in the order
                    // that reads it before it is overwritten (ascending
                    // when the block moves left, descending when it moves
                    // right): a copy through a temporary list. The
                    // element class is static (E1017), so each clone is
                    // the whole value. No slot is added, so nothing is
                    // charged. The compiler refuses a list holding a
                    // moved element (E1001, a whole read); a moved
                    // element met here traps as any whole read does.
                    wolf_sema::prelude::LIST_COPY_WITHIN => {
                        let mut it = args
                            .into_iter()
                            .flat_map(|l| l.args())
                            .filter_map(Arg::value);
                        let (Some(sx), Some(tx)) = (it.next(), it.next()) else {
                            return self.refuse(
                                "List.copy_within without its range and destination",
                                e.span,
                            );
                        };
                        let Value::Range {
                            start: a, end: b, ..
                        } = val!(self.eval(sx))
                        else {
                            return self.refuse("List.copy_within with a non-range source", e.span);
                        };
                        let Value::Int(to) = val!(self.eval(tx)) else {
                            return self
                                .refuse("List.copy_within with a non-int destination", e.span);
                        };
                        let len = self.lists[id].len() as i64;
                        if a < 0 || b < a || b > len || to < 0 || to > len - (b - a) {
                            return self.trap("bounds", "mem.ub.defined", e.span);
                        }
                        if self.lists[id].iter().any(|v| matches!(v, Value::Moved)) {
                            return self.trap("use-after-move", "mem.tier0.move.2", e.span);
                        }
                        let (a, n, to) = (a as usize, (b - a) as usize, to as usize);
                        if to < a {
                            for k in 0..n {
                                let v = self.lists[id][a + k].clone();
                                self.lists[id][to + k] = v;
                            }
                        } else if to > a {
                            for k in (0..n).rev() {
                                let v = self.lists[id][a + k].clone();
                                self.lists[id][to + k] = v;
                            }
                        }
                        Ok(Flow::Val(Value::Unit))
                    }
                    "len" | "count" => Ok(Flow::Val(Value::Int(self.lists[id].len() as i64))),
                    "is_empty" => Ok(Flow::Val(Value::Bool(self.lists[id].is_empty()))),
                    // The recoverable reads (s37): misses are `{none}`
                    // rows — absence is a row, not a trap.
                    "pop" => match self.lists[id].pop() {
                        Some(v) => Ok(Flow::Val(v)),
                        None => Ok(raise(Value::ErrTag {
                            tag: "none".to_string(),
                            payload: Vec::new(),
                        })),
                    },
                    "get" => {
                        let idx = args.into_iter().flat_map(|l| l.args()).find_map(Arg::value);
                        let Some(v) = idx else {
                            return self.refuse("List.get without an index", e.span);
                        };
                        let Value::Int(i) = val!(self.eval(v)) else {
                            return self.refuse("List.get with a non-int index", e.span);
                        };
                        if i < 0 || i as usize >= self.lists[id].len() {
                            return Ok(raise(Value::ErrTag {
                                tag: "none".to_string(),
                                payload: Vec::new(),
                            }));
                        }
                        let v = self.lists[id][i as usize].clone();
                        self.list_read_answer(v, e.span)
                    }
                    "first" | "last" => {
                        let v = if method == "first" {
                            self.lists[id].first().cloned()
                        } else {
                            self.lists[id].last().cloned()
                        };
                        match v {
                            Some(v) => self.list_read_answer(v, e.span),
                            None => Ok(raise(Value::ErrTag {
                                tag: "none".to_string(),
                                payload: Vec::new(),
                            })),
                        }
                    }
                    "clear" => {
                        self.lists[id].clear();
                        Ok(Flow::Val(Value::Unit))
                    }
                    _ => self.refuse("this List method", e.span),
                }
            }
            // s152 — the `Map` surface ([type.map]): the count, the
            // emptiness probe, the drain, and `pairs()` as a fresh
            // `List[(K, V)]` in insertion order (the tuple is the
            // positional struct the TupleExpr evaluator builds).
            Some(TyKind::Map(..)) => {
                #[cfg(feature = "payload-observe")]
                crate::payload_observer::enter_container_method("map-method", method);
                let recv_place = found!(self.place_of(recv));
                let recv_val = match &recv_place {
                    Some(place) => self.read_place(place, recv.span)?,
                    None => val!(self.eval(recv)),
                };
                let Value::Map(id) = recv_val else {
                    return self.refuse("Map method on a non-map", e.span);
                };
                if matches!(method, "clear" | "remove") && recv_place.is_none() {
                    return self.refuse("mutating a temporary Map", e.span);
                }
                match method {
                    "len" | "count" => Ok(Flow::Val(Value::Int(self.maps[id].len() as i64))),
                    "is_empty" => Ok(Flow::Val(Value::Bool(self.maps[id].is_empty()))),
                    "pairs" => {
                        let mut items = self.map_pair_items(id);
                        let bytes: u64 = items.iter().map(slot_bytes).sum();
                        self.charge_mem(bytes)?;
                        // wolf-lang#1204 (`[type.map]`, `[mem.model.value]`):
                        // each pair is a whole value. `map_pair_items` built
                        // the pairs fresh, so only each pair's map value is
                        // copied, as native's `deep_copy_pair_values_in`
                        // copies it; `deep_copy` hands a scalar or a `str`
                        // back as it is. The walk `for pair in m.pairs()`
                        // reads `map_pair_items` itself and never comes here.
                        for item in &mut items {
                            let Value::Struct { fields } = item else {
                                continue;
                            };
                            let Some((_, v)) = fields.get_mut(1) else {
                                continue;
                            };
                            let held = std::mem::replace(v, Value::Unit);
                            *v = self.deep_copy(held, e.span)?;
                        }
                        let nid = self.mint_list(items, e.span)?;
                        Ok(Flow::Val(Value::List(nid)))
                    }
                    "clear" => {
                        self.maps[id].clear();
                        Ok(Flow::Val(Value::Unit))
                    }
                    // s165 (#344): the key erase — the erased value, or
                    // the `none` row with the map unchanged; the
                    // survivors keep their insertion order.
                    "remove" => {
                        let kx = args.into_iter().flat_map(|l| l.args()).find_map(Arg::value);
                        let Some(kx) = kx else {
                            return self.refuse("Map.remove without a key", e.span);
                        };
                        let kv = val!(self.eval(kx));
                        let Some(key) = MapKey::of(&kv) else {
                            return self.refuse("Map.remove with a key outside the four", kx.span);
                        };
                        match self.maps[id].iter().position(|(k, _)| *k == key) {
                            Some(pos) => {
                                let (_, v) = self.maps[id].remove(pos);
                                Ok(Flow::Val(v))
                            }
                            None => Ok(raise(Value::ErrTag {
                                tag: "none".to_string(),
                                payload: Vec::new(),
                            })),
                        }
                    }
                    _ => self.refuse("this Map method", e.span),
                }
            }
            Some(TyKind::Pool(_)) => {
                #[cfg(feature = "payload-observe")]
                crate::payload_observer::enter_container_method("pool-method", method);
                let Some(place) = found!(self.place_of(recv)) else {
                    return self.refuse("Pool method on a temporary", e.span);
                };
                let Value::Pool(id) = self.read_place(&place, recv.span)? else {
                    return self.refuse("Pool method on a non-pool", e.span);
                };
                match method {
                    "reserve" => {
                        self.charge_mem(32)?;
                        let index = self.pools[id].len();
                        push_payload!(
                            self.pools[id],
                            PoolSlot {
                                generation: 0,
                                live: true,
                                value: Value::Uninit,
                            }
                        );
                        Ok(Flow::Val(Value::Handle {
                            index,
                            generation: 0,
                        }))
                    }
                    "init" => {
                        let mut it = args.into_iter().flat_map(|l| l.args());
                        let h = match it.next().and_then(Arg::value) {
                            Some(v) => val!(self.eval(v)),
                            None => return self.refuse("pool.init without a handle", e.span),
                        };
                        // wolf-lang#1183 (`[mem.region.edge.elem]`, ruled with
                        // `push` in wolf-lang#385): a value handed plainly is
                        // lent for the call and COPIED into the pool, as
                        // `push`'s element is; `init(h, take v)` moves it.
                        let payload = match it.next() {
                            Some(a) => match a.value() {
                                Some(v) if a.mode() == Some(wolf_ast::ParamMode::Take) => {
                                    val!(self.eval_arg(v, Some(wolf_ast::ParamMode::Take)))
                                }
                                Some(v) => {
                                    let x = val!(self.eval_arg(v, None));
                                    self.deep_copy(x, v.span)?
                                }
                                None => return self.refuse("pool.init without a value", e.span),
                            },
                            None => return self.refuse("pool.init without a value", e.span),
                        };
                        let Value::Handle { index, generation } = h else {
                            return self.refuse("pool.init with a non-handle", e.span);
                        };
                        let stale = index >= self.pools[id].len()
                            || self.pools[id][index].generation != generation
                            || !self.pools[id][index].live;
                        if stale {
                            return self.trap("stale-handle", "mem.shared.handle.2", e.span);
                        }
                        self.pools[id][index].value = payload;
                        Ok(Flow::Val(Value::Unit))
                    }
                    "remove" => {
                        let mut it = args.into_iter().flat_map(|l| l.args());
                        let h = match it.next().and_then(Arg::value) {
                            Some(v) => val!(self.eval(v)),
                            None => return self.refuse("pool.remove without a handle", e.span),
                        };
                        let Value::Handle { index, generation } = h else {
                            return self.refuse("pool.remove with a non-handle", e.span);
                        };
                        let stale = index >= self.pools[id].len()
                            || self.pools[id][index].generation != generation
                            || !self.pools[id][index].live;
                        if stale {
                            return self.trap("stale-handle", "mem.shared.handle.2", e.span);
                        }
                        // The slot's generation bumps: every extant
                        // handle goes stale (X5).
                        self.pools[id][index].live = false;
                        self.pools[id][index].generation += 1;
                        self.pools[id][index].value = Value::Uninit;
                        Ok(Flow::Val(Value::Unit))
                    }
                    // s37 — Pool observability (wolf-lang#11's gap):
                    // live-slot count and the non-trapping probe.
                    "len" | "is_empty" => {
                        let live = self.pools[id].iter().filter(|s| s.live).count() as i64;
                        if method == "len" {
                            Ok(Flow::Val(Value::Int(live)))
                        } else {
                            Ok(Flow::Val(Value::Bool(live == 0)))
                        }
                    }
                    // s173 (D50): `has` is `alive` under the name the
                    // other containers use for the same question.
                    "alive" | "has" => {
                        let h = args.into_iter().flat_map(|l| l.args()).find_map(Arg::value);
                        let Some(v) = h else {
                            return self.refuse("pool.alive without a handle", e.span);
                        };
                        let Value::Handle { index, generation } = val!(self.eval(v)) else {
                            return self.refuse("pool.alive with a non-handle", e.span);
                        };
                        let live = index < self.pools[id].len()
                            && self.pools[id][index].generation == generation
                            && self.pools[id][index].live;
                        Ok(Flow::Val(Value::Bool(live)))
                    }
                    // s173 (D50): every live slot removed, every
                    // generation bumped — so every handle the pool
                    // ever issued is stale afterwards, by exactly the
                    // rule `remove` uses one slot at a time (X5).
                    "clear" => {
                        for slot in &mut self.pools[id] {
                            if !slot.live {
                                continue;
                            }
                            slot.live = false;
                            slot.generation += 1;
                            slot.value = Value::Uninit;
                        }
                        Ok(Flow::Val(Value::Unit))
                    }
                    _ => self.refuse("this Pool method", e.span),
                }
            }
            Some(TyKind::Shared(_)) => {
                #[cfg(feature = "payload-observe")]
                crate::payload_observer::enter_container_method("shared-method", method);
                let Some(place) = found!(self.place_of(recv)) else {
                    return self.refuse("cell method on a temporary", e.span);
                };
                let Value::Shared(cell) = self.read_place(&place, recv.span)? else {
                    return self.refuse("cell method on a non-cell", e.span);
                };
                match method {
                    "clone" => {
                        self.cells[cell].strong += 1;
                        Ok(Flow::Val(Value::Shared(cell)))
                    }
                    "downgrade" => {
                        self.cells[cell].weak += 1;
                        Ok(Flow::Val(Value::Weak(cell)))
                    }
                    _ => self.refuse("this cell method", e.span),
                }
            }
            Some(TyKind::Weak(_)) => {
                #[cfg(feature = "payload-observe")]
                crate::payload_observer::enter_container_method("weak-method", method);
                let Some(place) = found!(self.place_of(recv)) else {
                    return self.refuse("cell method on a temporary", e.span);
                };
                let Value::Weak(cell) = self.read_place(&place, recv.span)? else {
                    return self.refuse("weak method on a non-weak", e.span);
                };
                match method {
                    "upgrade" => {
                        if self.cells[cell].strong > 0 {
                            self.cells[cell].strong += 1;
                            Ok(Flow::Val(Value::Shared(cell)))
                        } else {
                            Ok(raise(Value::ErrTag {
                                tag: "gone".to_string(),
                                payload: Vec::new(),
                            }))
                        }
                    }
                    _ => self.refuse("this weak method", e.span),
                }
            }
            // s37 — the builtin `str` surface (D24/D25): pure reads
            // over the two-word slice; byte offsets out; misses are
            // `{none}` rows, never traps. Views materialize `List`s
            // at v0 (the zero-copy protocol is D28's).
            Some(TyKind::Prim(Prim::Str)) => {
                #[cfg(feature = "payload-observe")]
                crate::payload_observer::enter_string_method(method);
                let sv = if let Some(place) = found!(self.place_of(recv)) {
                    self.read_place(&place, recv.span)?
                } else {
                    val!(self.eval(recv))
                };
                let Value::Str(s) = sv else {
                    return self.refuse("str method on a non-str", e.span);
                };
                // `get`'s range is a SLICE-position range: its
                // endpoints resolve by the subscript rule — open ends
                // and `^n` included — before the domain question is
                // asked ([mem.str.get], #164). The generic argument
                // evaluation below cannot do that: it has no length
                // to count `^n` from. Method position is origin-free
                // (D61), so the origin is 0 whatever scope the call
                // sits in, exactly as the native tier passes it.
                let mut argv = Vec::new();
                if method == "get" {
                    let rn = args
                        .into_iter()
                        .flat_map(|l| l.args())
                        .find_map(Arg::value)
                        .filter(|v| v.kind == SyntaxKind::RangeExpr);
                    if let Some(rn) = rn {
                        let len = s.len() as i64;
                        argv.push(val!(self.range_endpoints(rn, &mut SliceLen::Known(len), 0)));
                    }
                }
                if argv.is_empty() {
                    for a in args.into_iter().flat_map(|l| l.args()) {
                        if let Some(v) = Arg::value(a) {
                            argv.push(val!(self.eval(v)));
                        }
                    }
                }
                let none_miss = || {
                    Ok(raise(Value::ErrTag {
                        tag: "none".to_string(),
                        payload: Vec::new(),
                    }))
                };
                let needle = |i: usize| -> Option<String> {
                    match argv.get(i) {
                        Some(Value::Str(n)) => Some(n.to_string()),
                        _ => None,
                    }
                };
                let make_list = |m: &mut Self, items: Vec<Value>| -> E<Flow> {
                    m.charge_mem(16 * items.len() as u64 + 16)?;
                    let id = m.mint_list(items, e.span)?;
                    Ok(Flow::Val(Value::List(id)))
                };
                match method {
                    "is_empty" => Ok(Flow::Val(Value::Bool(s.is_empty()))),
                    // The boundary primitive (wolf-lang#17): the
                    // recoverable slice — OOB *and* split-code-point
                    // offsets are the same honest miss.
                    "get" => {
                        let Some(Value::Range { start, end, .. }) = argv.first() else {
                            return self.refuse("str.get without a range", e.span);
                        };
                        let (a, z) = (*start, *end);
                        if a < 0 || z < a || z > s.len() as i64 {
                            return none_miss();
                        }
                        let (a, z) = (a as usize, z as usize);
                        if !s.is_char_boundary(a) || !s.is_char_boundary(z) {
                            return none_miss();
                        }
                        Ok(Flow::Val(Value::Str(s.view(a..z))))
                    }
                    // `bytes()` is `List[byte]` (s136, wolf-lang#231):
                    // one `Value::Byte` per octet, charged one byte per
                    // byte. This is the MATERIALIZING position — a
                    // binding, an argument, a return; the consumed
                    // positions (`for b in s.bytes()`, `s.bytes()[i]`,
                    // the `len` family) read the receiver's own bytes
                    // and mint nothing (s77's view; #232 on this tier).
                    "bytes" => {
                        let items: Vec<Value> = s.bytes().map(Value::Byte).collect();
                        self.charge_mem(items.len() as u64 + 16)?;
                        let id = self.mint_list(items, e.span)?;
                        Ok(Flow::Val(Value::List(id)))
                    }
                    // s120 (#17, [mem.str.chars]): code-point
                    // iteration — the Unicode scalar values in string
                    // order; a scalar's UTF-8 byte extent is a
                    // function of its value, so a scan advances by
                    // real width without a `char` type.
                    "chars" => {
                        let items: Vec<Value> = s.chars().map(Value::Char).collect();
                        make_list(self, items)
                    }
                    "starts_with" => match needle(0) {
                        Some(n) => Ok(Flow::Val(Value::Bool(s.starts_with(&n)))),
                        None => self.refuse("starts_with without a str needle", e.span),
                    },
                    "ends_with" => match needle(0) {
                        Some(n) => Ok(Flow::Val(Value::Bool(s.ends_with(&n)))),
                        None => self.refuse("ends_with without a str needle", e.span),
                    },
                    "contains" => match needle(0) {
                        Some(n) => Ok(Flow::Val(Value::Bool(s.contains(&n)))),
                        None => self.refuse("contains without a str needle", e.span),
                    },
                    "find" | "rfind" => {
                        let Some(n) = needle(0) else {
                            return self.refuse("find without a str needle", e.span);
                        };
                        let hit = if method == "find" {
                            s.find(&n)
                        } else {
                            s.rfind(&n)
                        };
                        match hit {
                            Some(off) => Ok(Flow::Val(Value::Int(off as i64))),
                            None => none_miss(),
                        }
                    }
                    "count" => match needle(0) {
                        // `[mem.str.empty]` (#56): an empty needle
                        // matches nothing — the count is 0.
                        Some(n) if n.is_empty() => Ok(Flow::Val(Value::Int(0))),
                        Some(n) => Ok(Flow::Val(Value::Int(s.matches(&n).count() as i64))),
                        None => self.refuse("count without a str needle", e.span),
                    },
                    "split" => match needle(0) {
                        // `[mem.str.empty]` (#56): an empty separator
                        // splits nowhere — the whole string, one piece.
                        Some(n) if n.is_empty() => make_list(self, vec![Value::Str(s.clone())]),
                        Some(n) => {
                            let items: Vec<Value> = s
                                .split(n.as_str())
                                .map(|p| Value::Str(s.subview(p)))
                                .collect();
                            make_list(self, items)
                        }
                        None => self.refuse("split without a str separator", e.span),
                    },
                    // Unicode `White_Space`, matching the builtin set
                    // wolf-std pinned code point by code point (#18).
                    "words" => {
                        let items: Vec<Value> = s
                            .split_whitespace()
                            .map(|p| Value::Str(s.subview(p)))
                            .collect();
                        make_list(self, items)
                    }
                    "lines" => {
                        let items: Vec<Value> =
                            s.lines().map(|p| Value::Str(s.subview(p))).collect();
                        make_list(self, items)
                    }
                    "trim" => Ok(Flow::Val(Value::Str(s.subview(s.trim())))),
                    "trim_start" => Ok(Flow::Val(Value::Str(s.subview(s.trim_start())))),
                    "trim_end" => Ok(Flow::Val(Value::Str(s.subview(s.trim_end())))),
                    // s171 (#391): `lower`/`upper` build FRESH bytes,
                    // so each is a site exactly as `+` is
                    // (`[mem.region.escape]`) and charges the ambient
                    // region's ledger (`[mem.region.account.1]`).
                    // Until this pin they charged neither the byte
                    // budget nor the region, so `region_bytes` read 0
                    // and a `cap: 0` region ran them where native and
                    // lupin trapped `alloc-contract`.
                    "lower" => Ok(Flow::Val(self.mint_str(s.to_lowercase(), e.span)?)),
                    "upper" => Ok(Flow::Val(self.mint_str(s.to_uppercase(), e.span)?)),
                    // s142 (wolf-lang#263): `to_int() -> int !
                    // {parse}`, ruled by `[mem.str.to_int]` (s143,
                    // #265; the mark was `NotAnInt` until then). Surrounding `[mem.str.ws]` is ignored
                    // (`trim`'s set, which is `char::is_whitespace`'s
                    // twenty-five); then an optionally signed run of
                    // ASCII digits that fits `i64`, or the row. Out of
                    // range is the row too — there is no `int` the
                    // text names, and X3 forbids a quiet wrap. Never a
                    // trap.
                    "to_int" => match s.trim().parse::<i64>() {
                        Ok(v) => Ok(Flow::Val(Value::Int(v))),
                        Err(_) => Ok(raise(Value::ErrTag {
                            tag: "parse".to_string(),
                            payload: Vec::new(),
                        })),
                    },
                    "strip_prefix" | "strip_suffix" => {
                        let Some(n) = needle(0) else {
                            return self.refuse("strip without a str needle", e.span);
                        };
                        let hit = if method == "strip_prefix" {
                            s.strip_prefix(&n)
                        } else {
                            s.strip_suffix(&n)
                        };
                        match hit {
                            Some(rest) => Ok(Flow::Val(Value::Str(s.subview(rest)))),
                            None => none_miss(),
                        }
                    }
                    "repeat" => {
                        let Some(Value::Int(n)) = argv.first() else {
                            return self.refuse("repeat without a count", e.span);
                        };
                        if *n < 0 {
                            // A negative count is a caller contract
                            // violation, ruled `assert` — not an
                            // out-of-range access ([mem.str.repeat],
                            // #57).
                            return self.trap("assert", "mem.str.repeat", e.span);
                        }
                        // s171 (#391): the ambient region's ledger too,
                        // not the byte budget alone — charged BEFORE the
                        // bytes exist, as `+` does, so a build the cap
                        // will not admit is refused before the host
                        // allocates it.
                        let overflow =
                            || Self::shadow_stop(shadow_backing::Error::Overflow, e.span);
                        let n = usize::try_from(*n).map_err(|_| overflow())?;
                        let len = s.len().checked_mul(n).ok_or_else(overflow)?;
                        let modeled = Self::text_len_add(len, 16, e.span)?;
                        self.charge_str(modeled as u64, e.span)?;
                        self.owned_backing
                            .check_text(len)
                            .map_err(|err| Self::shadow_stop(err, e.span))?;
                        Ok(Flow::Val(Value::owned_text(s.repeat(n))))
                    }
                    "replace" => {
                        let (Some(from), Some(to)) = (needle(0), needle(1)) else {
                            return self.refuse("replace without str arguments", e.span);
                        };
                        if from.is_empty() {
                            // `[mem.str.empty]` (#56): an empty needle
                            // matches nothing — replace is identity.
                            return Ok(Flow::Val(Value::Str(s.clone())));
                        }
                        // s171 (#391): the ambient region's ledger too.
                        self.charge_str(s.len() as u64 + 16, e.span)?;
                        let count = s.matches(from.as_str()).count();
                        let retained = s.len() - count * from.len();
                        let added = count.checked_mul(to.len()).ok_or_else(|| {
                            Self::shadow_stop(shadow_backing::Error::Overflow, e.span)
                        })?;
                        let len = Self::text_len_add(retained, added, e.span)?;
                        Ok(Flow::Val(self.build_text(len, e.span, |out| {
                            let mut pieces = s.split(from.as_str());
                            out.push_str(pieces.next().expect("split has a first piece"));
                            for piece in pieces {
                                out.push_str(&to);
                                out.push_str(piece);
                            }
                        })?))
                    }
                    _ => self.refuse("this `str` method in checked execution", e.span),
                }
            }
            _ => {
                // A user method — inherent or trait — through the s17
                // dispatch record (the s18 rule: READ the record,
                // never re-derive; #12).
                enum Target {
                    Inherent(String),
                    Trait {
                        module: usize,
                        name: String,
                        dyn_call: bool,
                    },
                }
                let target = match self.ctx().dispatch.get(&e.span) {
                    Some(Dispatch::Inherent { ty, .. }) => Target::Inherent(ty.clone()),
                    Some(Dispatch::Trait {
                        module,
                        name,
                        dyn_call,
                        ..
                    }) => Target::Trait {
                        module: *module,
                        name: name.clone(),
                        dyn_call: *dyn_call,
                    },
                    Some(Dispatch::Home { .. }) => {
                        return self
                            .refuse("home-module method calls in checked execution", e.span);
                    }
                    None => return self.refuse("this method call shape", e.span),
                };
                let self_mode = sig.params.first().and_then(|p| p.mode);
                let mut self_val = val!(self.eval_arg(recv, self_mode));
                let (body, subject) = match target {
                    Target::Inherent(ty_name) => {
                        let Some(&body) = self.methods.get(&(ty_name.clone(), sig.callee.clone()))
                        else {
                            return self.refuse("methods without resolvable bodies", e.span);
                        };
                        (body, ty_name)
                    }
                    Target::Trait {
                        module,
                        name,
                        dyn_call,
                    } => {
                        let concrete =
                            self.trait_concrete(recv.span, dyn_call, &self_val, e.span)?;
                        if let Value::Dyn { inner, .. } = self_val {
                            // The erased receiver enters the body as
                            // the concrete value (the data half).
                            self_val = *inner;
                        }
                        let body =
                            self.resolve_trait_body(&concrete, module, &name, &sig.callee, e.span)?;
                        (body, concrete)
                    }
                };
                self.pending_self_ty = Some(subject);
                let mut call_args = vec![self_val];
                for (i, a) in args.into_iter().flat_map(|l| l.args()).enumerate() {
                    let Some(v) = Arg::value(a) else { continue };
                    let mode = sig.params.get(i + 1).and_then(|p| p.mode);
                    call_args.push(val!(self.eval_call_arg(v, mode)));
                }
                let out = self.call_body(body, call_args)?;
                if let Value::ErrTag { .. } = out {
                    return Ok(raise(out));
                }
                Ok(Flow::Val(out))
            }
        }
    }

    fn eval_c_call(&mut self, name: &str, e: &'t GreenNode) -> E<Flow> {
        #[cfg(feature = "payload-observe")]
        crate::payload_observer::enter_execution("raw-C", false);
        // kw02 (`[abi.c.import]`): a bodyless `extern "c" fn` is C the
        // program links; this machine has no C membrane, so the call is
        // refused by name — never modelled from its declared signature.
        if !name.starts_with("c.") {
            // kw05 (`[abi.asm.machines]`): a routine the manifest's
            // `asm` sources define is assembly, named as such.
            let routine = name.rsplit('.').next().unwrap_or(name);
            if on_asm_roster(routine) {
                let construct: &'static str = Box::leak(
                    format!(
                        "a call into assembly `{routine}` (a routine wolf.pkg's `asm` sources \
                         define; the checked machine has no assembly membrane)"
                    )
                    .into_boxed_str(),
                );
                return self.refuse(construct, e.span);
            }
            return self.refuse(
                "a call into C through a hand-declared `extern \"c\" fn` (the checked \
                 machine has no C membrane)",
                e.span,
            );
        }
        let d = CallExpr::cast(e).expect("kind");
        let mut args = Vec::new();
        for a in d.args().into_iter().flat_map(|l| l.args()) {
            if let Some(v) = Arg::value(a) {
                let x = if let Some(place) = found!(self.place_of(v)) {
                    self.read_place(&place, v.span)?
                } else {
                    val!(self.eval(v))
                };
                args.push(x);
            }
        }
        // Passing a pointer to C exposes it ([mem.prov.expose]).
        for a in &args {
            if let Value::Ptr(p) = a
                && let Some(aid) = p.alloc
            {
                self.allocs[aid].tags[p.tag as usize].exposed = true;
            }
        }
        match name {
            "c.malloc" | "c.calloc" => {
                let n = match args.first() {
                    Some(Value::Int(n)) if *n >= 0 => *n as u64,
                    _ => return self.refuse("allocation size outside the model", e.span),
                };
                let size = if name == "c.calloc" {
                    let m = match args.get(1) {
                        Some(Value::Int(m)) if *m >= 0 => *m as u64,
                        _ => 1,
                    };
                    n.saturating_mul(m)
                } else {
                    n
                };
                let zeroed = name == "c.calloc";
                let region = *self.ambient.last().expect("ambient");
                // The wildcard-shaped C result: root tag exposed at
                // creation.
                let aid = self.new_alloc(size, region, true, zeroed, true, e.span)?;
                Ok(Flow::Val(Value::Ptr(PtrVal {
                    alloc: Some(aid),
                    tag: 0,
                    offset: 0,
                    addr: self.allocs[aid].base,
                })))
            }
            "c.free" => {
                let Some(Value::Ptr(p)) = args.first() else {
                    return self.refuse("free of a non-pointer", e.span);
                };
                // `free` dereferences the block it releases: a double
                // free, an interior free, or a foreign pointer is L2.
                let valid = match p.alloc {
                    Some(aid) => {
                        let a = &self.allocs[aid];
                        a.live && a.from_malloc && p.offset == 0
                    }
                    None => false,
                };
                if !valid {
                    return self.ub(
                        UbRow::L2,
                        "`c.free` of a pointer that does not address a live C allocation's \
                         base"
                            .to_string(),
                        e.span,
                        p.alloc.map(|a| self.allocs[a].span).unwrap_or(e.span),
                    );
                }
                let aid = p.alloc.expect("checked");
                self.shadow
                    .release(self.allocs[aid].retire(DeadReason::CFree));
                Ok(Flow::Val(Value::Unit))
            }
            "c.memset" => {
                let (Some(Value::Ptr(p)), Some(Value::Int(v)), Some(Value::Int(n))) =
                    (args.first(), args.get(1), args.get(2))
                else {
                    return self.refuse("memset outside the model", e.span);
                };
                let data = vec![(*v & 0xff) as u8; (*n).max(0) as usize];
                self.raw_write_bytes(*p, &data, e.span, "`c.memset`")?;
                Ok(Flow::Val(Value::Ptr(*p)))
            }
            "c.memcpy" => {
                let (Some(Value::Ptr(dst)), Some(Value::Ptr(src)), Some(Value::Int(n))) =
                    (args.first(), args.get(1), args.get(2))
                else {
                    return self.refuse("memcpy outside the model", e.span);
                };
                let len = (*n).max(0) as u64;
                let data = self.raw_read_bytes(*src, len, e.span, "`c.memcpy` (source)")?;
                self.raw_write_bytes(*dst, &data, e.span, "`c.memcpy` (destination)")?;
                Ok(Flow::Val(Value::Ptr(*dst)))
            }
            _ => self.refuse("imported C beyond the modelled intrinsic set", e.span),
        }
    }
}

// ------------------------------------------------------------- helpers --

/// Is this call's callee the container-constructor head
/// (`List[int]()` / `Pool[Node]()`)? A plain fn returning a container
/// has a PathExpr callee naming the fn — never a ctor.
fn is_container_ctor(callee: Option<&GreenNode>) -> bool {
    let Some(c) = callee else { return false };
    match c.kind {
        SyntaxKind::BracketApply => wolf_ast::BracketApply::cast(c)
            .and_then(|b| b.callee())
            .is_some_and(|h| h.kind == SyntaxKind::PathExpr),
        _ => false,
    }
}

fn values_equal(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Int(x), Value::Int(y)) => x == y,
        // IEEE equality: `nan != nan`, `-0.0 == 0.0`.
        (Value::F64(x), Value::F64(y)) => x == y,
        (Value::Bool(x), Value::Bool(y)) => x == y,
        (Value::Str(x), Value::Str(y)) => x == y,
        // `char` equality is scalar-value equality (D58), total.
        (Value::Char(x), Value::Char(y)) => x == y,
        // `byte` equality is octet equality (D72), total.
        (Value::Byte(x), Value::Byte(y)) => x == y,
        (Value::Unit, Value::Unit) => true,
        (
            Value::Handle {
                index: xi,
                generation: xg,
            },
            Value::Handle {
                index: yi,
                generation: yg,
            },
        ) => xi == yi && xg == yg,
        (Value::Ptr(x), Value::Ptr(y)) => x.addr == y.addr,
        (
            Value::Enum {
                variant: xv,
                payload: xp,
            },
            Value::Enum {
                variant: yv,
                payload: yp,
            },
        ) => xv == yv && xp.len() == yp.len() && xp.iter().zip(yp).all(|(m, n)| values_equal(m, n)),
        (
            Value::ErrTag {
                tag: xt,
                payload: xp,
            },
            Value::ErrTag {
                tag: yt,
                payload: yp,
            },
        ) => xt == yt && xp.len() == yp.len() && xp.iter().zip(yp).all(|(m, n)| values_equal(m, n)),
        _ => false,
    }
}

/// Does a value's tag spell the same case as a pattern's name? Native
/// lowering compares tag IDS, so spelling never matters there; the
/// checked twin compares by full name or last dotted segment — a value
/// constructed as `Pairs.Pair` matches the arm `Pair` and vice versa
/// (s130).
fn tag_name_matches(value_tag: &str, pat_name: &str) -> bool {
    if value_tag == pat_name {
        return true;
    }
    let vlast = value_tag.rsplit('.').next().unwrap_or(value_tag);
    let plast = pat_name.rsplit('.').next().unwrap_or(pat_name);
    vlast == plast
}

/// Dedent a `"""` string's inner bytes by the closing delimiter's
/// column (D26): content starts on the line after the opening
/// delimiter; the whitespace run after the last newline — the closing
/// quotes' own indentation — strips from every line and is dropped
/// itself.
fn dedent_multiline(inner: &[u8]) -> Vec<u8> {
    let mut inner = inner;
    if inner.starts_with(b"\r\n") {
        inner = &inner[2..];
    } else if inner.first() == Some(&b'\n') {
        inner = &inner[1..];
    }
    let last_nl = inner.iter().rposition(|&b| b == b'\n');
    let (body, indent) = match last_nl {
        Some(i) => inner.split_at(i + 1),
        None => return inner.to_vec(),
    };
    if !indent.iter().all(|&b| b == b' ' || b == b'\t') {
        // The closing quotes share the last content line: no dedent.
        return inner.to_vec();
    }
    let mut out = Vec::with_capacity(body.len());
    let mut start = 0;
    while start < body.len() {
        let end = body[start..]
            .iter()
            .position(|&b| b == b'\n')
            .map(|p| start + p + 1)
            .unwrap_or(body.len());
        let line = &body[start..end];
        let stripped = if line.starts_with(indent) {
            &line[indent.len()..]
        } else {
            line
        };
        out.extend_from_slice(stripped);
        start = end;
    }
    out
}

/// The escape decoder over a hole-free byte run — the same set the
/// segmented rebuild uses, factored for the multiline path.
/// Cook a str-literal PATTERN's source text into its runtime bytes:
/// quote strip, the shared escape set, `"""` dedent — the same steps
/// native lowering's `cooked_str_lit` takes (#54 lane parity).
fn cooked_str_pattern(text: &str) -> Vec<u8> {
    let bytes = text.as_bytes();
    if bytes.starts_with(b"\"\"\"") {
        let inner = &bytes[3..bytes.len().saturating_sub(3).max(3)];
        return decode_escapes(&dedent_multiline(inner));
    }
    // Raw literal (#76): the full delimiter strips, the inner bytes
    // are the value ([gram.lex.str.raw]).
    if let Some(inner) = raw_str_inner(bytes) {
        return inner.to_vec();
    }
    let inner = if bytes.len() >= 2 {
        &bytes[1..bytes.len() - 1]
    } else {
        bytes
    };
    decode_escapes(inner)
}

/// The inner bytes of a raw string literal's source text, or `None`
/// when the text is not raw-delimited. `r"…"`, `r#"…"#`, `r##"…"##` —
/// the whole opening delimiter (`r`, the `#` fence, the quote) and its
/// balancing close strip; what remains IS the value
/// ([gram.lex.str.raw]: no escapes, no interpolation). Byte-identical
/// with native lowering's implementation (wolf_wir::lower) — #76
/// retired the naive first/last-byte quote strip that left the
/// opening `"` of `r"` in the value.
fn raw_str_inner(bytes: &[u8]) -> Option<&[u8]> {
    if bytes.first() != Some(&b'r') {
        return None;
    }
    let hashes = bytes[1..].iter().take_while(|&&b| b == b'#').count();
    let open = 1 + hashes; // index of the opening `"`
    if bytes.get(open) != Some(&b'"') {
        return None;
    }
    let start = open + 1;
    let end = bytes.len().saturating_sub(1 + hashes).max(start);
    Some(&bytes[start..end])
}

fn decode_escapes(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        let c = bytes[i];
        if c == b'\\' && i + 1 < bytes.len() {
            if let Some((ch, consumed)) = decode_codepoint_escape(&bytes[i..]) {
                let mut buf = [0u8; 4];
                out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                i += consumed;
                continue;
            }
            out.push(match bytes[i + 1] {
                b'n' => b'\n',
                b't' => b'\t',
                b'r' => b'\r',
                b'\\' => b'\\',
                b'"' => b'"',
                b'{' => b'{',
                b'}' => b'}',
                b'0' => b'\0',
                other => other,
            });
            i += 2;
            continue;
        }
        // `{{` / `}}` are literal braces ([gram.lex.str]).
        if (c == b'{' || c == b'}') && bytes.get(i + 1) == Some(&c) {
            out.push(c);
            i += 2;
            continue;
        }
        out.push(c);
        i += 1;
    }
    out
}

/// Decode a `\xNN` or `\u{…}` escape at the start of `bytes` (which
/// begins at the backslash). Returns the code point and the total
/// bytes consumed, or `None` when the shape is not one of the two —
/// the caller falls back to the single-byte escape set.
fn decode_codepoint_escape(bytes: &[u8]) -> Option<(char, usize)> {
    match bytes.get(1)? {
        b'x' => {
            let hex = bytes.get(2..4)?;
            let s = std::str::from_utf8(hex).ok()?;
            let n = u32::from_str_radix(s, 16).ok()?;
            Some((char::from_u32(n)?, 4))
        }
        b'u' => {
            if bytes.get(2) != Some(&b'{') {
                return None;
            }
            let close = bytes[3..].iter().position(|&b| b == b'}')?;
            let s = std::str::from_utf8(&bytes[3..3 + close]).ok()?;
            if s.is_empty() || s.len() > 6 {
                return None;
            }
            let n = u32::from_str_radix(s, 16).ok()?;
            Some((char::from_u32(n)?, 3 + close + 1))
        }
        _ => None,
    }
}

impl<'t> Machine<'t> {
    /// Render a hole or print value (s143, wolf-lang#268 —
    /// `[type.interp.value]`): the reference interpreter's `Display`,
    /// byte for byte. Type-directed where the value alone cannot tell:
    /// a positional `Struct` is a tuple or a named struct by its type,
    /// a nested field's type comes from the signature table, and a
    /// `!T` hole's ok half renders as its payload.
    fn render(&self, v: &Value, ty: Option<TyId>) -> String {
        let table = &self.ctx().tb.table;
        self.render_in(v, table, ty)
    }

    fn render_in(&self, v: &Value, table: &TypeTable, ty: Option<TyId>) -> String {
        let mut ty = ty;
        for _ in 0..32 {
            match ty.map(|t| table.kind(t)) {
                Some(TyKind::Wrapping(i) | TyKind::Distinct(i)) => ty = Some(*i),
                _ => break,
            }
        }
        // A `!T` hole: the ok payload as `T`, the row as itself.
        if let Some(TyKind::ErrUnion(ok, row)) = ty.map(|t| table.kind(t)) {
            return match v {
                Value::ErrTag { .. } => self.render_in(v, table, Some(*row)),
                _ => self.render_in(v, table, Some(*ok)),
            };
        }
        let kind = ty.map(|t| table.kind(t));
        match v {
            // s220 (wolf-lang#551, #538, `[type.interp.value]`): the value
            // the type holds — a `u64`/`uint` cell is its bit pattern.
            Value::Int(n) if matches!(kind, Some(TyKind::Prim(Prim::U64 | Prim::Uint))) => {
                (*n as u64).to_string()
            }
            Value::Int(n) => n.to_string(),
            Value::Bool(b) => b.to_string(),
            // The shortest round-trip decimal, `std.fmt.decimal.to_str`'s
            // layout — the s38 reference rendering (spec §7.4 candidate).
            Value::F64(x) => wolf_sema::fmtspec::f64_shortest(*x),
            Value::Str(s) => s.to_string(),
            // `{c}` prints the CHARACTER (D58), never the code point.
            Value::Char(c) => c.to_string(),
            // `{b}` prints the NUMBER (D72), never a character.
            Value::Byte(b) => b.to_string(),
            Value::Unit => "()".to_string(),
            Value::Range { start, end, .. } => format!("{start}..{end}"),
            Value::Struct { fields } => match kind {
                Some(TyKind::Nominal { module, name, .. }) => {
                    let sig_table = &self.tc.sigs.table;
                    let ftys: Vec<Option<TyId>> = match self.tc.sigs.get(*module as usize, name) {
                        Some(ItemSig::Struct(ss)) => fields
                            .iter()
                            .map(|(n, _)| ss.fields.iter().find(|f| &f.name == n).map(|f| f.ty))
                            .collect(),
                        _ => vec![None; fields.len()],
                    };
                    let mut out = format!("{name} {{");
                    for (i, ((fname, fv), fty)) in fields.iter().zip(ftys).enumerate() {
                        if i > 0 {
                            out.push(',');
                        }
                        out.push(' ');
                        out.push_str(fname);
                        out.push_str(": ");
                        out.push_str(&self.render_in(fv, sig_table, fty));
                    }
                    out.push_str(" }");
                    out
                }
                other => {
                    // A tuple (positional fields), typed or not.
                    let tys: Vec<Option<TyId>> = match other {
                        Some(TyKind::Tuple(ts)) if ts.len() == fields.len() => {
                            ts.iter().map(|t| Some(*t)).collect()
                        }
                        _ => vec![None; fields.len()],
                    };
                    let items: Vec<String> = fields
                        .iter()
                        .zip(tys)
                        .map(|((_, fv), t)| self.render_in(fv, table, t))
                        .collect();
                    format!("({})", items.join(", "))
                }
            },
            Value::List(id) => {
                let et = match kind {
                    Some(TyKind::List(e)) => Some(*e),
                    _ => None,
                };
                let items: Vec<String> = self.lists[*id]
                    .iter()
                    .map(|item| self.render_in(item, table, et))
                    .collect();
                format!("[{}]", items.join(", "))
            }
            // A caught row value: the tag's name, then `(p1, p2)` when
            // the tag carries a payload — `[type.interp.row]`.
            Value::ErrTag { tag, payload } => {
                let ptys: Vec<Option<TyId>> = match kind {
                    Some(TyKind::Row { tags, .. }) => tags
                        .iter()
                        .find(|(n, _)| n == tag)
                        .map(|(_, p)| p.iter().map(|t| Some(*t)).collect())
                        .unwrap_or_else(|| vec![None; payload.len()]),
                    _ => vec![None; payload.len()],
                };
                let mut out = tag.clone();
                if !payload.is_empty() {
                    let items: Vec<String> = payload
                        .iter()
                        .zip(ptys)
                        .map(|(pv, t)| self.render_in(pv, table, t))
                        .collect();
                    out.push('(');
                    out.push_str(&items.join(", "));
                    out.push(')');
                }
                out
            }
            // An enum variant: `Enum.Variant`, as the interpreter
            // spells it (the machine records the qualified callee for
            // the call form; the bare member form is qualified here
            // from the type), then its payload.
            Value::Enum { variant, payload } => {
                let vname = variant.rsplit('.').next().unwrap_or(variant);
                let sig_table = &self.tc.sigs.table;
                let qualified = match kind {
                    _ if variant.contains('.') => variant.clone(),
                    Some(TyKind::Nominal { name, .. }) => format!("{name}.{vname}"),
                    _ => variant.clone(),
                };
                let ptys: Vec<Option<TyId>> = match kind {
                    Some(TyKind::Nominal { module, name, .. }) => {
                        match self.tc.sigs.get(*module as usize, name) {
                            Some(ItemSig::Enum { variants, .. }) => variants
                                .iter()
                                .find(|vs| vs.name == vname)
                                .map(|vs| vs.payload.iter().map(|t| Some(*t)).collect())
                                .unwrap_or_else(|| vec![None; payload.len()]),
                            _ => vec![None; payload.len()],
                        }
                    }
                    _ => vec![None; payload.len()],
                };
                let mut out = qualified;
                if !payload.is_empty() {
                    let items: Vec<String> = payload
                        .iter()
                        .zip(ptys)
                        .map(|(pv, t)| self.render_in(pv, sig_table, t))
                        .collect();
                    out.push('(');
                    out.push_str(&items.join(", "));
                    out.push(')');
                }
                out
            }
            Value::Dyn { inner, .. } => self.render_in(inner, table, None),
            _ => "<value>".to_string(),
        }
    }
}

fn parse_int_literal(text: &str) -> Option<i64> {
    let t: String = text.chars().filter(|&c| c != '_').collect();
    if let Some(hex) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        return i64::from_str_radix(hex, 16).ok();
    }
    if let Some(bin) = t.strip_prefix("0b").or_else(|| t.strip_prefix("0B")) {
        return i64::from_str_radix(bin, 2).ok();
    }
    if let Some(oct) = t.strip_prefix("0o").or_else(|| t.strip_prefix("0O")) {
        return i64::from_str_radix(oct, 8).ok();
    }
    t.parse().ok()
}

/// An integer literal PATTERN's value as the bits its scrutinee holds
/// (wolf-lang#1058, `[gram.pat.lit]`). The checker's E0415 refuses a
/// pattern its scrutinee's type cannot hold, so one above `i64::MAX`
/// stands only over a 64-bit unsigned scrutinee (`u64`, `uint`,
/// `wrapping[u64]`), whose value this machine keeps as its u64 bit
/// pattern. Reading the text as an `i64` alone missed every such arm
/// (`18446744073709551615 =>` never matched). Every radix the lexer
/// admits (`[gram.lex]`'s `INT`).
fn pattern_int_bits(text: &str) -> Option<u64> {
    let t: String = text.chars().filter(|&c| c != '_').collect();
    let (digits, radix) = if let Some(h) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        (h, 16)
    } else if let Some(o) = t.strip_prefix("0o").or_else(|| t.strip_prefix("0O")) {
        (o, 8)
    } else if let Some(b) = t.strip_prefix("0b").or_else(|| t.strip_prefix("0B")) {
        (b, 2)
    } else {
        (t.as_str(), 10)
    };
    u64::from_str_radix(digits, radix).ok()
}

/// Unsigned literal as a bit pattern: full u64 range, decimal or
/// `0x…` hex — the native rung's `parse_uint_literal`, mirrored
/// (#130). Other spellings fall back to [`parse_int_literal`].
fn parse_uint_literal(text: &str) -> Option<u64> {
    let t: String = text.chars().filter(|&c| c != '_').collect();
    if let Some(hex) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        return u64::from_str_radix(hex, 16).ok();
    }
    t.parse::<u64>().ok()
}

fn prim_bits(p: Prim) -> Option<u32> {
    Some(match p {
        // `char` is 4 bytes (D58) but NOT an integer: no width for
        // the shift/arith rails — the casts are its only bridges.
        Prim::Char => return None,
        Prim::I8 | Prim::U8 | Prim::Byte => 8,
        Prim::I16 | Prim::U16 => 16,
        Prim::I32 | Prim::U32 | Prim::F32 => 32,
        Prim::I64 | Prim::U64 | Prim::Int | Prim::Uint | Prim::F64 => 64,
        Prim::Bool | Prim::Str => return None,
    })
}

/// The ledger bytes one list slot charges on this machine (s131's
/// 16-byte value slot), and the one exception s135 rules: a `byte`
/// element charges ONE byte, so `List[byte]` charges 1x its payload
/// here as it does natively ([type.byte], [mem.region.account.1] —
/// wolf-lang#203's ask, measured by `memory/byte_list_ledger.lu`).
fn slot_bytes(v: &Value) -> u64 {
    match v {
        Value::Byte(_) => 1,
        _ => 16,
    }
}

fn prim_size(p: Prim) -> u64 {
    // `char` has no arithmetic width (`prim_bits` is the shift rail)
    // but a fixed 4-byte layout (D58).
    if p == Prim::Char {
        return 4;
    }
    match prim_bits(p) {
        Some(b) => (b / 8) as u64,
        None => 1,
    }
}

/// The integer domain a FLOAT may be truncated into, as `[lo, hi)`
/// float edges: the truncated value must satisfy `lo <= t < hi`.
/// [`prim_range`] declines the 64-bit prims (they ride their own
/// checked arithmetic and have no narrowing question), but the
/// float→int trap of `[type.numlit.cast.trunc]` needs their edges by
/// name — `1e300 as int` has to find one. The upper edge is exclusive
/// because `i64::MAX as f64` rounds UP to 2^63, and `t == 2^63` is the
/// first value that does not fit; a `u64`/`uint` reaches 2^64 (s220,
/// wolf-lang#551). `byte` and `char` are not float targets and keep
/// their own cast arms.
fn int_cast_bounds(p: Prim) -> Option<(f64, f64)> {
    match p {
        Prim::I64 | Prim::Int => Some((i64::MIN as f64, 9_223_372_036_854_775_808.0)),
        Prim::U64 | Prim::Uint => Some((0.0, 18_446_744_073_709_551_616.0)),
        Prim::Byte | Prim::Char | Prim::Bool | Prim::Str | Prim::F32 | Prim::F64 => None,
        _ => prim_range(p).map(|(lo, hi)| (lo as f64, hi as f64 + 1.0)),
    }
}

/// s220 (wolf-lang#551, #538): a 64-bit unsigned integer type — `u64` or
/// `uint`, through `wrapping` and `distinct`. The checked machine holds
/// such a value as its bit pattern in an `i64` cell.
fn wide_unsigned(table: &TypeTable, mut id: TyId) -> bool {
    for _ in 0..32 {
        match table.kind(id) {
            TyKind::Wrapping(i) | TyKind::Distinct(i) => id = *i,
            _ => break,
        }
    }
    matches!(table.kind(id), TyKind::Prim(Prim::U64 | Prim::Uint))
}

/// s220 (wolf-lang#553, #602): a wrapping result as this machine holds
/// it — the low `bits` bits, read by the inner type's signedness. An
/// unsigned narrow value is the mask (non-negative); a signed narrow one
/// is sign-extended from its width, so `200 as wrapping[i8]` is held as
/// -56, prints -56 and orders below 0; a 64-bit value is its bits.
fn wrap_held(out: i64, mask: i64, bits: u32, unsigned: bool) -> i64 {
    if unsigned || bits >= 64 {
        out & mask
    } else {
        let sh = 64 - bits;
        (out << sh) >> sh
    }
}

fn prim_range(p: Prim) -> Option<(i64, i64)> {
    Some(match p {
        Prim::I8 => (i64::from(i8::MIN), i64::from(i8::MAX)),
        Prim::I16 => (i64::from(i16::MIN), i64::from(i16::MAX)),
        Prim::I32 => (i64::from(i32::MIN), i64::from(i32::MAX)),
        Prim::U8 | Prim::Byte => (0, 0xff),
        Prim::U16 => (0, 0xffff),
        Prim::U32 => (0, 0xffff_ffff),
        // 64-bit prims ride their own checked arithmetic: `i64`'s, and
        // `u64`'s over the bit pattern a `u64`/`uint` is held as (s220,
        // wolf-lang#551; `wide_unsigned`).
        Prim::I64 | Prim::Int | Prim::U64 | Prim::Uint => return None,
        // `char`'s domain is not an interval (the surrogate gap):
        // the IntToChar cast arm owns its check, never this table.
        Prim::Bool | Prim::Str | Prim::F32 | Prim::F64 | Prim::Char => return None,
    })
}

fn collect_binding_spans(pat: &GreenNode, out: &mut Vec<Span>) {
    if matches!(pat.kind, SyntaxKind::IdentPat | SyntaxKind::BindingPat)
        && let Some(t) = pat.tokens().find(|t| t.kind == SyntaxKind::Ident)
    {
        out.push(t.span);
    }
    for child in pat.nodes().filter(|n| is_pattern_kind(n.kind)) {
        collect_binding_spans(child, out);
    }
}

/// s199 (#424, `[os.fs.std]`): the first number an open answers; 0, 1
/// and 2 are the standard streams. `wolf_rt::fs::FIRST_HANDLE`'s twin.
const FS_FIRST_HANDLE: usize = 3;

/// s215 (`[os.fs.chdir]`): `p` as the checked machine's host call must
/// see it — joined to the machine-local working directory when the
/// program has moved it and `p` is relative, verbatim otherwise
/// (`[os.fs.path]`: no other rewriting; an empty path stays empty, so it
/// is `not_found` as the host says). A non-UTF-8 join is
/// unreachable: the base came from a `str` the host canonicalized.
fn resolve_in(base: &Option<std::path::PathBuf>, p: String) -> String {
    match base {
        Some(b) if !p.is_empty() && std::path::Path::new(&p).is_relative() => {
            b.join(&p).to_string_lossy().into_owned()
        }
        _ => p,
    }
}

/// s215 (`[os.proc.fds]`): `wolf_rt::os::map_of`'s twin — the flat
/// `[target, source, …]` list as pairs, `None` for a list that is not a
/// map (the `invalid` row): odd, a target outside `0..=255`, a repeated
/// target, a source below -1, more than 64 pairs. A source of -1 is
/// "closed in the child".
fn fd_map_of(flat: &[i64]) -> Option<Vec<(i64, Option<i64>)>> {
    if !flat.len().is_multiple_of(2) || flat.len() / 2 > 64 {
        return None;
    }
    let mut out: Vec<(i64, Option<i64>)> = Vec::with_capacity(flat.len() / 2);
    for pair in flat.chunks_exact(2) {
        let (t, s) = (pair[0], pair[1]);
        if !(0..=255).contains(&t) || s < -1 || out.iter().any(|&(u, _)| u == t) {
            return None;
        }
        out.push((t, (s >= 0).then_some(s)));
    }
    Some(out)
}

/// s215: `canonicalize`'s answer as the host's `getcwd` spells it. On
/// windows the call answers a verbatim path (`\\?\C:\…`, `\\?\UNC\…`)
/// that `GetCurrentDirectory` never reports, so `os_cwd` after a change
/// back to the first directory compared unequal (run 37555223637, windows
/// job 112579792864: `back=false`); the prefix is dropped. Elsewhere the
/// path is already the host's.
fn plain_path(p: std::path::PathBuf) -> std::path::PathBuf {
    if cfg!(windows) {
        let s = p.to_string_lossy();
        if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
            return std::path::PathBuf::from(format!(r"\\{rest}"));
        }
        if let Some(rest) = s.strip_prefix(r"\\?\")
            && rest.as_bytes().get(1) == Some(&b':')
        {
            return std::path::PathBuf::from(rest);
        }
    }
    p
}

/// s215: may this process enter `dir`? chdir needs search permission;
/// unix asks `access(X_OK)`, elsewhere a directory is enterable.
#[cfg(unix)]
fn dir_searchable(dir: &std::path::Path) -> bool {
    use std::os::unix::ffi::OsStrExt as _;
    let Ok(c) = std::ffi::CString::new(dir.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: a NUL-terminated path the call only reads.
    unsafe { libc::access(c.as_ptr(), libc::X_OK) == 0 }
}

#[cfg(not(unix))]
fn dir_searchable(_dir: &std::path::Path) -> bool {
    true
}

/// s225 (`[os.proc.exec]`): the search path a bare program name falls
/// back to when the handed environment names no `PATH` —
/// `wolf_rt::exec::DEFAULT_PATH`'s twin.
const EXEC_DEFAULT_PATH: &str = "/usr/bin:/bin";

/// s225 (`[os.proc.exec]`): the program `exe` names —
/// `wolf_rt::exec::resolve_program`'s twin, with every relative
/// candidate checked against the machine-local working directory (the
/// exec runs from it). A bare name is searched along `path`, an empty
/// component the working directory, and the first regular file with an
/// execute bit wins; none is `not_found`, or `denied` when a candidate
/// was a file without one. A name with `/` is used as written, and —
/// unlike the runtime, which lets the kernel answer — asked here first,
/// with the answers the kernel gives (missing `not_found`, a directory
/// or a file without an execute bit `denied`): this machine writes its
/// print buffers out before the exec, so a refusal it can see coming
/// must come before that, or the bytes would leave the record.
///
/// s266 (#936, `[os.fs.error]`): every refusal here keeps the number the
/// exec would have met in `os_error()` — the look's own error, `EACCES`
/// for a directory or a file without an execute bit (the kernel's answer
/// for both), and for a bare name what `execvp(3)` reports (`ENOENT`, or
/// `EACCES` when a candidate lacked the bit), as native's search does.
fn exec_resolve(
    exe: &str,
    path: &str,
    cwd: &Option<std::path::PathBuf>,
) -> Result<String, &'static str> {
    let r = exec_resolve_program(exe, path, cwd);
    if let Err(tag) = r
        && FS_HOST_ERROR.with(std::cell::Cell::get) == 0
    {
        FS_HOST_ERROR.with(|c| c.set(program_refusal_number(tag)));
    }
    r
}

/// The number a program-step refusal decided without the kernel carries:
/// `EACCES` for `denied`, `ENOENT` otherwise (s266, #936).
fn program_refusal_number(tag: &str) -> i64 {
    #[cfg(unix)]
    {
        i64::from(if tag == "denied" {
            libc::EACCES
        } else {
            libc::ENOENT
        })
    }
    #[cfg(not(unix))]
    {
        let _ = tag;
        0
    }
}

fn exec_resolve_program(
    exe: &str,
    path: &str,
    cwd: &Option<std::path::PathBuf>,
) -> Result<String, &'static str> {
    if exe.is_empty() {
        return Err("not_found");
    }
    if exe.contains('/') {
        return match std::fs::metadata(resolve_in(cwd, exe.to_string())) {
            Err(e) => {
                fs_host_error(&e);
                Err(match e.kind() {
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory => "not_found",
                    std::io::ErrorKind::PermissionDenied => "denied",
                    _ => "io",
                })
            }
            Ok(md) if !md.is_file() || !exec_bit(&md) => Err("denied"),
            Ok(_) => Ok(exe.to_string()),
        };
    }
    let mut saw_unexecutable = false;
    for dir in path.split(':') {
        let cand = if dir.is_empty() {
            format!("./{exe}")
        } else {
            format!("{}/{exe}", dir.trim_end_matches('/'))
        };
        let Ok(md) = std::fs::metadata(resolve_in(cwd, cand.clone())) else {
            continue;
        };
        if !md.is_file() {
            continue;
        }
        if exec_bit(&md) {
            return Ok(cand);
        }
        saw_unexecutable = true;
    }
    Err(if saw_unexecutable {
        "denied"
    } else {
        "not_found"
    })
}

#[cfg(unix)]
fn exec_bit(md: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    md.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn exec_bit(_md: &std::fs::Metadata) -> bool {
    false
}

/// s225 (`[os.proc.exec]`): `wolf_rt::exec`'s steps 5 and 6 for the
/// checked machine — every target saved, the map placed, the machine's
/// working directory entered and `SIGPIPE` defaulted (s232: or ignored,
/// when the program ignores `BROKEN_PIPE`), `execve`; on
/// failure every one of those undone and the row answered. `Ok` cannot
/// be built.
#[cfg(unix)]
fn exec_replace(
    program: &str,
    argv: &[String],
    env: &[String],
    map: &[(i64, Option<std::fs::File>)],
    cwd: Option<&std::path::Path>,
    pipe_ignored: bool,
) -> Result<std::convert::Infallible, &'static str> {
    use std::ffi::CString;
    use std::os::fd::AsRawFd as _;
    let cstr = |s: &str| CString::new(s).map_err(|_| "invalid");
    let path = cstr(program)?;
    let args: Vec<CString> = argv.iter().map(|a| cstr(a)).collect::<Result<_, _>>()?;
    let envs: Vec<CString> = env.iter().map(|e| cstr(e)).collect::<Result<_, _>>()?;
    let mut arg_ptrs: Vec<*const libc::c_char> = args.iter().map(|c| c.as_ptr()).collect();
    arg_ptrs.push(std::ptr::null());
    let mut env_ptrs: Vec<*const libc::c_char> = envs.iter().map(|c| c.as_ptr()).collect();
    env_ptrs.push(std::ptr::null());
    // A save or a stage is at a number the map does not name; above the
    // highest one there may be none (wolf-lang#1566).
    let named: Vec<libc::c_int> = map.iter().map(|(t, _)| *t as libc::c_int).collect();
    let old_cwd = match cwd {
        Some(_) => Some(std::env::current_dir().map_err(|_| "io")?),
        None => None,
    };
    // (target, saved copy or -1, its flags)
    let mut saved: Vec<(libc::c_int, libc::c_int, libc::c_int)> = Vec::with_capacity(map.len());
    let mut staged: Vec<libc::c_int> = Vec::with_capacity(map.len());
    // SAFETY: descriptor calls on numbers this function makes (saves,
    // stages) or the map names, and one `signal` call; every failure
    // below restores what was moved before answering.
    unsafe {
        let undo = |saved: &[(libc::c_int, libc::c_int, libc::c_int)], staged: &[libc::c_int]| {
            for &(t, c, flags) in saved {
                if c >= 0 {
                    libc::dup2(c, t);
                    libc::fcntl(t, libc::F_SETFD, flags);
                    libc::close(c);
                } else {
                    libc::close(t);
                }
            }
            for &st in staged {
                if st >= 0 {
                    libc::close(st);
                }
            }
        };
        for (t, _) in map {
            let t = *t as libc::c_int;
            let flags = libc::fcntl(t, libc::F_GETFD);
            let copy = if flags < 0 {
                -1
            } else {
                let c = dup_clear_of(t, &named);
                if c < 0 {
                    undo(&saved, &staged);
                    return Err("io");
                }
                c
            };
            saved.push((t, copy, flags));
        }
        for (_, s) in map {
            let st = match s {
                None => -1,
                Some(f) => {
                    let c = dup_clear_of(f.as_raw_fd(), &named);
                    if c < 0 {
                        undo(&saved, &staged);
                        return Err("io");
                    }
                    c
                }
            };
            staged.push(st);
        }
        for (i, (t, _)) in map.iter().enumerate() {
            let t = *t as libc::c_int;
            if staged[i] >= 0 {
                if libc::dup2(staged[i], t) < 0 {
                    undo(&saved, &staged);
                    return Err("io");
                }
            } else {
                libc::close(t);
            }
        }
        if let Some(d) = cwd
            && std::env::set_current_dir(d).is_err()
        {
            undo(&saved, &staged);
            return Err("io");
        }
        // s232: the program's own disposition — the default unless it
        // ignores BROKEN_PIPE (set it, or was started with it ignored).
        let old_pipe = libc::signal(
            libc::SIGPIPE,
            if pipe_ignored {
                libc::SIG_IGN
            } else {
                libc::SIG_DFL
            },
        );
        libc::execve(path.as_ptr(), arg_ptrs.as_ptr(), env_ptrs.as_ptr());
        let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
        libc::signal(libc::SIGPIPE, old_pipe);
        if let Some(d) = old_cwd {
            let _ = std::env::set_current_dir(d);
        }
        undo(&saved, &staged);
        // s260 (#682): the failed `execve`'s number, for `os_error()`.
        FS_HOST_ERROR.with(|c| c.set(i64::from(errno)));
        Err(match errno {
            libc::ENOENT | libc::ENOTDIR => "not_found",
            libc::EACCES | libc::EPERM => "denied",
            _ => "io",
        })
    }
}

/// s225: windows answered `unsupported` before anything reached here.
#[cfg(not(unix))]
fn exec_replace(
    _program: &str,
    _argv: &[String],
    _env: &[String],
    _map: &[(i64, Option<std::fs::File>)],
    _cwd: Option<&std::path::Path>,
    _pipe_ignored: bool,
) -> Result<std::convert::Infallible, &'static str> {
    Err("unsupported")
}

// The runtime and the checked machine cannot depend on each other.
// The byte-vector tests hold both readers to the same execve input.
/// `[os.env.bytes]`: read the live entries, not the startup envp or a
/// name/value iterator. An entry may have no separator or no name.
#[cfg(unix)]
fn environment_entries() -> Option<Vec<Vec<u8>>> {
    use std::ffi::{CStr, c_char};

    #[cfg(target_vendor = "apple")]
    unsafe extern "C" {
        fn _NSGetEnviron() -> *mut *mut *mut c_char;
    }
    #[cfg(not(target_vendor = "apple"))]
    unsafe extern "C" {
        static mut environ: *mut *mut c_char;
    }
    // SAFETY: the C runtime exposes a null-terminated array of pointers
    // to NUL-terminated strings. No pointer escapes this read. As with
    // getenv, the caller must not race a process environment mutation.
    unsafe {
        #[cfg(target_vendor = "apple")]
        let mut entry = *_NSGetEnviron();
        #[cfg(not(target_vendor = "apple"))]
        let mut entry = environ;
        let mut rows = Vec::new();
        while !entry.is_null() && !(*entry).is_null() {
            rows.push(CStr::from_ptr(*entry).to_bytes().to_vec());
            entry = entry.add(1);
        }
        Some(rows)
    }
}

#[cfg(windows)]
fn environment_entries() -> Option<Vec<Vec<u8>>> {
    use std::os::windows::ffi::OsStringExt;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetEnvironmentStringsW() -> *mut u16;
        fn FreeEnvironmentStringsW(block: *mut u16) -> i32;
    }
    // SAFETY: this snapshot belongs to the caller until freed below.
    // Entries are NUL-terminated, followed by one final zero. Keep drive
    // entries and unpaired surrogates; neither is a Unicode key/value.
    unsafe {
        let block = GetEnvironmentStringsW();
        if block.is_null() {
            return None;
        }
        let mut rows = Vec::new();
        let mut start = block;
        while *start != 0 {
            let mut n = 0;
            while *start.add(n) != 0 {
                n += 1;
            }
            let wide = std::slice::from_raw_parts(start, n);
            rows.push(std::ffi::OsString::from_wide(wide).into_encoded_bytes());
            start = start.add(n + 1);
        }
        FreeEnvironmentStringsW(block);
        Some(rows)
    }
}

#[cfg(not(any(unix, windows)))]
fn environment_entries() -> Option<Vec<Vec<u8>>> {
    Some(
        std::env::vars_os()
            .map(|(key, value)| {
                let mut bytes = key.into_encoded_bytes();
                bytes.push(b'=');
                bytes.extend(value.as_encoded_bytes());
                bytes
            })
            .collect(),
    )
}

#[cfg(not(windows))]
fn env_key_cmp(key: &[u8], name: &str) -> std::cmp::Ordering {
    key.cmp(name.as_bytes())
}

#[cfg(windows)]
fn env_key_cmp(key: &[u8], name: &str) -> std::cmp::Ordering {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CompareStringOrdinal(
            a: *const u16,
            n: i32,
            b: *const u16,
            m: i32,
            ignore_case: i32,
        ) -> i32;
    }
    // SAFETY: the key is UTF-8 from a checked edit or a prefix of an
    // encoded OS string split at ASCII `=`. The latter is an encoding
    // boundary even when the key contains an unpaired surrogate.
    let key = unsafe { std::ffi::OsStr::from_encoded_bytes_unchecked(key) };
    let a: Vec<_> = key.encode_wide().collect();
    let b: Vec<_> = name.encode_utf16().collect();
    // SAFETY: both input slices live for the call. CSTR_EQUAL is 2.
    unsafe { CompareStringOrdinal(a.as_ptr(), a.len() as i32, b.as_ptr(), b.len() as i32, 1) }
        .cmp(&2)
}

/// s225 (`[os.env.unset]`): a child is handed the program's environment
/// — the host's, with the machine's overlay applied: a set variable set,
/// a removed one removed — as a native child is handed its parent's.
fn overlay_child_env(cmd: &mut std::process::Command, overlay: &HashMap<String, Option<String>>) {
    for (k, v) in overlay {
        match v {
            Some(v) => {
                cmd.env(k, v);
            }
            None => {
                cmd.env_remove(k);
            }
        }
    }
}

/// s260 (#682): a spawn the host refused, as its row, the host's number
/// kept for `os_error()` — `wolf_rt::os::spawn_refusal`'s twin.
fn spawn_refusal(e: &std::io::Error) -> &'static str {
    fs_host_error(e);
    match e.kind() {
        std::io::ErrorKind::NotFound => "not_found",
        std::io::ErrorKind::PermissionDenied => "denied",
        _ => "io",
    }
}

/// s260 (wolf-lang#682, `[os.proc.exec]`): the HAND MIRROR of
/// `wolf_rt::os::ExecPlan` — wolf_mem and wolf_rt may not see each other
/// (D15). A spawn with a `pre_exec` hook is forked by the standard
/// library and exec'd with the C library's `execvp`, which runs a file
/// the kernel refuses with `ENOEXEC` under `/bin/sh`; so a hooked spawn's
/// LAST step is the exec, made here with `execve` alone over the
/// candidates (the name as written when it holds `/`, else each `PATH`
/// directory), `argv` and the child's whole environment (the host's,
/// this machine's overlay applied), all built before the fork.
/// `ENOENT`/`ENOTDIR` try the next candidate, `EACCES` is remembered,
/// anything else is the spawn's error. A name holding `/` is no search:
/// its one `execve` error is the spawn's as it stands (wolf-lang#1283).
#[cfg(unix)]
struct ExecPlan {
    paths: Vec<std::ffi::CString>,
    /// The name held `/`: `paths` is that one file, not a `PATH` search.
    literal: bool,
    _argv: Vec<std::ffi::CString>,
    argp: Vec<*const libc::c_char>,
    _envs: Vec<std::ffi::CString>,
    envp: Vec<*const libc::c_char>,
}

// SAFETY: the pointers address the plan's own `CString`s, which never
// move and live as long as the plan; the child reads them after `fork`.
#[cfg(unix)]
unsafe impl Send for ExecPlan {}
#[cfg(unix)]
unsafe impl Sync for ExecPlan {}

#[cfg(unix)]
impl ExecPlan {
    /// The environment is the host's with `overlay` applied, or nothing
    /// when `child` starts empty, and then `child`'s changes in order.
    fn new(
        exe: &str,
        args: &[String],
        overlay: &HashMap<String, Option<String>>,
        child: &ChildEnv,
    ) -> Option<Self> {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt as _;
        let mut env: Vec<(Vec<u8>, Vec<u8>)> = std::env::vars_os()
            .map(|(k, v)| (k.as_bytes().to_vec(), v.as_bytes().to_vec()))
            .collect();
        for (k, v) in overlay {
            env.retain(|(ek, _)| ek.as_slice() != k.as_bytes());
            if let Some(v) = v {
                env.push((k.as_bytes().to_vec(), v.as_bytes().to_vec()));
            }
        }
        if child.empty {
            env.clear();
        }
        for (k, v) in &child.changes {
            env.retain(|(ek, _)| ek != k);
            if let Some(v) = v {
                env.push((k.clone(), v.clone()));
            }
        }
        let search = env
            .iter()
            .find(|(k, _)| k.as_slice() == b"PATH")
            .map(|(_, v)| v.clone())
            .unwrap_or_else(|| EXEC_DEFAULT_PATH.as_bytes().to_vec());
        let literal = exe.contains('/');
        let mut paths = Vec::new();
        if literal {
            paths.push(CString::new(exe).ok()?);
        } else {
            for dir in search.split(|&b| b == b':') {
                let mut p = if dir.is_empty() {
                    b"./".to_vec()
                } else {
                    let mut d = dir.to_vec();
                    while d.len() > 1 && d.last() == Some(&b'/') {
                        d.pop();
                    }
                    d.push(b'/');
                    d
                };
                p.extend_from_slice(exe.as_bytes());
                paths.push(CString::new(p).ok()?);
            }
        }
        let argv: Vec<CString> = std::iter::once(exe)
            .chain(args.iter().map(String::as_str))
            .map(|a| CString::new(a).ok())
            .collect::<Option<_>>()?;
        let envs: Vec<CString> = env
            .into_iter()
            .map(|(mut k, v)| {
                k.push(b'=');
                k.extend_from_slice(&v);
                CString::new(k).ok()
            })
            .collect::<Option<_>>()?;
        let mut argp: Vec<*const libc::c_char> = argv.iter().map(|c| c.as_ptr()).collect();
        argp.push(std::ptr::null());
        let mut envp: Vec<*const libc::c_char> = envs.iter().map(|c| c.as_ptr()).collect();
        envp.push(std::ptr::null());
        Some(ExecPlan {
            paths,
            literal,
            _argv: argv,
            argp,
            _envs: envs,
            envp,
        })
    }

    /// In the child, after `fork`: `execve` each candidate; only
    /// async-signal-safe calls over arrays built before the fork.
    fn exec(&self) -> std::io::Error {
        let mut denied = false;
        for p in &self.paths {
            // SAFETY: the plan's own NUL-terminated strings and
            // NULL-terminated pointer arrays.
            unsafe { libc::execve(p.as_ptr(), self.argp.as_ptr(), self.envp.as_ptr()) };
            let e = std::io::Error::last_os_error();
            // wolf-lang#1283: a literal path's error stands; only a search skips.
            if self.literal {
                return e;
            }
            match e.raw_os_error() {
                Some(libc::ENOENT | libc::ENOTDIR) => {}
                Some(libc::EACCES) => denied = true,
                _ => return e,
            }
        }
        std::io::Error::from_raw_os_error(if denied { libc::EACCES } else { libc::ENOENT })
    }
}

/// `wolf_rt::os::EXEC_ALWAYS_OURS`, mirrored: off glibc a hookless
/// spawn's `posix_spawn` runs a `#!`-less file under `/bin/sh` (macOS,
/// CI run 39906953002) or was never measured, so every spawn there ends
/// with [`exec_last`].
#[cfg(unix)]
const EXEC_ALWAYS_OURS: bool = !cfg!(all(target_os = "linux", target_env = "gnu"));

/// Make `plan`'s exec `cmd`'s last hook (registered after every other).
#[cfg(unix)]
fn exec_last(cmd: &mut std::process::Command, plan: ExecPlan) {
    use std::os::unix::process::CommandExt as _;
    // SAFETY: `execve` and an `errno` read over prepared arrays — the
    // async-signal-safe `pre_exec` contract.
    unsafe {
        cmd.pre_exec(move || Err(plan.exec()));
    }
}

/// `exec_last` for a spawn that has placed descriptors: a failure goes to
/// `report`, an [`ExecStatus`]'s, and the child ends there.
#[cfg(unix)]
fn exec_last_telling(cmd: &mut std::process::Command, plan: ExecPlan, report: libc::c_int) {
    use std::os::unix::process::CommandExt as _;
    // SAFETY: as `exec_last`'s, with a `write` and an `_exit`.
    unsafe {
        cmd.pre_exec(move || {
            ExecStatus::fail_with(report, &plan.exec());
        });
    }
}

/// `wolf_rt::os::ExecStatus`, mirrored: how a child whose descriptors are
/// being placed says that it could not start its program (wolf-lang#1566).
/// The standard library has a pipe for this, but at a number it does not
/// tell, which the map may name. This one is at a number the map does not
/// name, and closes by itself when the exec succeeds.
#[cfg(unix)]
struct ExecStatus {
    from_child: std::io::PipeReader,
    to_parent: std::os::fd::OwnedFd,
}

#[cfg(unix)]
impl ExecStatus {
    /// A pipe whose writing end is at none of the numbers in `named`.
    fn clear_of(named: &[libc::c_int]) -> std::io::Result<ExecStatus> {
        use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
        let (from_child, low) = std::io::pipe()?;
        // SAFETY: a copy of a descriptor this function holds, owned below.
        let fd = unsafe { dup_clear_of(low.as_raw_fd(), named) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: the copy just made, held by nothing else.
        let to_parent = unsafe { OwnedFd::from_raw_fd(fd) };
        Ok(ExecStatus {
            from_child,
            to_parent,
        })
    }

    fn write_end(&self) -> libc::c_int {
        use std::os::fd::AsRawFd as _;
        self.to_parent.as_raw_fd()
    }

    /// In the child: report `errno` and end.
    fn fail(report: libc::c_int) -> ! {
        Self::fail_with(report, &std::io::Error::last_os_error())
    }

    /// In the child: report `e` and end, with no handler and no buffer of
    /// the parent's run. Four bytes into an empty pipe are written whole.
    fn fail_with(report: libc::c_int, e: &std::io::Error) -> ! {
        let word = e.raw_os_error().unwrap_or(libc::EINVAL).to_ne_bytes();
        // SAFETY: async-signal-safe calls over a word on this stack.
        unsafe {
            while libc::write(report, word.as_ptr().cast(), word.len()) < 0
                && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR)
            {}
            libc::_exit(1)
        }
    }

    /// In the parent, once the library has its child: that child, or, when
    /// it said why it could not start the program, the reason, and the
    /// child is reaped.
    fn read(self, mut child: std::process::Child) -> std::io::Result<std::process::Child> {
        use std::io::Read as _;
        let ExecStatus {
            mut from_child,
            to_parent,
        } = self;
        drop(to_parent);
        let mut word = [0u8; 4];
        match from_child.read_exact(&mut word) {
            Err(_) => Ok(child),
            Ok(()) => {
                let _ = child.wait();
                Err(std::io::Error::from_raw_os_error(i32::from_ne_bytes(word)))
            }
        }
    }
}

/// A copy of `fd`, close-on-exec, at the lowest free number from 3 up that
/// `named` does not hold, or -1 with `errno` when there is none. Not simply
/// above the highest one named: a process whose descriptor limit is that
/// number has nothing there. `fcntl` and `close` alone, so the forked child
/// calls it too.
///
/// # Safety
///
/// Plain descriptor calls; the copy is the caller's to close.
#[cfg(unix)]
unsafe fn dup_clear_of(fd: libc::c_int, named: &[libc::c_int]) -> libc::c_int {
    let mut from = 3;
    loop {
        // SAFETY: the caller's contract.
        let at = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, from) };
        if at < 0 || !named.contains(&at) {
            return at;
        }
        // SAFETY: the copy just made.
        unsafe { libc::close(at) };
        from = at + 1;
    }
}

/// s215 (`[os.proc.fds]`): spawn `exe` with `args` in `cwd` (the
/// process's own when `None`) and the child's descriptors placed as
/// `map` says — `wolf_rt::os::ChildTable::spawn_fds`'s mechanics,
/// mirrored: stdio inherited at the `Command` level so 0..2 are still
/// this process's inside the hook; every source staged at a number no
/// target has, `dup2`'d onto its target, the stage closed; `None`
/// targets closed; the null device onto 0 when the map leaves 0 out.
/// The hook is async-signal-safe (fixed arrays, no allocation).
#[cfg(unix)]
fn spawn_mapped(
    exe: &str,
    args: &[String],
    map: &[(i64, Option<std::fs::File>)],
    cwd: Option<&std::path::Path>,
    job: Option<&CheckedJob>,
    env: &HashMap<String, Option<String>>,
    pipe_ignored: bool,
) -> std::io::Result<std::process::Child> {
    use std::os::fd::AsRawFd as _;
    use std::os::unix::process::CommandExt as _;
    let mut cmd = std::process::Command::new(exe);
    cmd.args(args)
        .stdin(std::process::Stdio::inherit())
        .stdout(std::process::Stdio::inherit())
        .stderr(std::process::Stdio::inherit());
    overlay_child_env(&mut cmd, env);
    checked_sig::keep_pipe_ignore(&mut cmd, pipe_ignored);
    if let Some(d) = cwd {
        cmd.current_dir(d);
    }
    if map.is_empty() && job.is_none() {
        cmd.stdin(std::process::Stdio::null());
        // s260 (#682): a hook makes the standard library exec with
        // `execvp`, whose `ENOEXEC` fallback is `/bin/sh`; off glibc a
        // hookless spawn's `posix_spawn` falls back too.
        if (pipe_ignored || EXEC_ALWAYS_OURS)
            && let Some(plan) = ExecPlan::new(exe, args, env, &ChildEnv::default())
        {
            exec_last(&mut cmd, plan);
        }
        return cmd.spawn();
    }
    // s219 (`[os.proc.job]`): the group, the terminal and the defaults,
    // done first in the hook (the tty is still this process's).
    let group = job.map_or(-1, |j| j.group as libc::pid_t);
    let session = job.is_some_and(|j| j.session);
    let tty = job
        .and_then(|j| j.tty.as_ref())
        .map_or(-1, |f| f.as_raw_fd());
    let sigs = job.map_or([0; 20], |j| checked_sig::signals_of(j.defaults));
    let dir = job
        .and_then(|j| j.dir.as_ref())
        .map_or(-1, |f| f.as_raw_fd());
    const MAX: usize = 64;
    let n = map.len();
    let mut targets = [-1 as libc::c_int; MAX];
    let mut sources = [-1 as libc::c_int; MAX];
    let mut names_zero = false;
    for (i, (t, s)) in map.iter().enumerate() {
        let t = *t as libc::c_int;
        targets[i] = t;
        sources[i] = s.as_ref().map_or(-1, |f| f.as_raw_fd());
        names_zero |= t == 0;
    }
    let told = ExecStatus::clear_of(&targets[..n])?;
    let report = told.write_end();
    // SAFETY: only async-signal-safe calls (`fcntl`, `dup2`, `close`,
    // `open` on a static path, `write`, `_exit`) over fixed arrays — the
    // `pre_exec` contract in a process that holds other threads.
    unsafe {
        cmd.pre_exec(move || {
            // s290 (`[os.proc.session]`): a new session first, in place of
            // the group (a new session is a new group).
            if session && libc::setsid() < 0 {
                ExecStatus::fail(report);
            }
            if group >= 0 && libc::setpgid(0, group) < 0 {
                ExecStatus::fail(report);
            }
            if tty >= 0 && checked_term::ttou_blocked(|| libc::tcsetpgrp(tty, libc::getpgrp())) < 0
            {
                ExecStatus::fail(report);
            }
            for &sig in &sigs {
                if sig > 0 {
                    let mut sa: libc::sigaction = std::mem::zeroed();
                    sa.sa_sigaction = libc::SIG_DFL;
                    libc::sigemptyset(&mut sa.sa_mask);
                    libc::sigaction(sig, &sa, std::ptr::null_mut());
                }
            }
            // `[os.proc.env]`: before the map, whose targets may be the
            // number this descriptor holds.
            if dir >= 0 && libc::fchdir(dir) < 0 {
                ExecStatus::fail(report);
            }
            let mut staged = [-1 as libc::c_int; MAX];
            for i in 0..n {
                if sources[i] >= 0 {
                    let s = dup_clear_of(sources[i], &targets[..n]);
                    if s < 0 {
                        ExecStatus::fail(report);
                    }
                    staged[i] = s;
                }
            }
            for i in 0..n {
                if staged[i] >= 0 {
                    if libc::dup2(staged[i], targets[i]) < 0 {
                        ExecStatus::fail(report);
                    }
                    libc::close(staged[i]);
                } else {
                    libc::close(targets[i]);
                }
            }
            if !names_zero {
                let null = libc::open(c"/dev/null".as_ptr(), libc::O_RDWR);
                if null < 0 {
                    ExecStatus::fail(report);
                }
                if null != 0 {
                    if libc::dup2(null, 0) < 0 {
                        ExecStatus::fail(report);
                    }
                    libc::close(null);
                }
            }
            Ok(())
        });
    }
    // s260 (#682): last, the exec itself — never `execvp`'s shell.
    let inherited = ChildEnv::default();
    let child_env = job.map_or(&inherited, |j| &j.env);
    if let Some(plan) = ExecPlan::new(exe, args, env, child_env) {
        exec_last_telling(&mut cmd, plan, report);
    }
    let child = told.read(cmd.spawn()?)?;
    // The parent's half of the double call; a failure is ignored (the
    // child may already have exec'd or ended).
    if group >= 0 {
        let pid = child.id() as libc::pid_t;
        let pg = if group == 0 { pid } else { group };
        // SAFETY: plain syscalls on our own child.
        unsafe {
            libc::setpgid(pid, pg);
            if tty >= 0 {
                checked_term::ttou_blocked(|| libc::tcsetpgrp(tty, pg));
            }
        }
    }
    Ok(child)
}

/// s219: windows places no map (the caller answered `unsupported` for a
/// non-empty one), so only the plain spawn arrives here, and
/// `os_spawn_env`'s changes, which the caller has checked are UTF-8.
#[cfg(not(unix))]
fn spawn_mapped(
    exe: &str,
    args: &[String],
    _map: &[(i64, Option<std::fs::File>)],
    cwd: Option<&std::path::Path>,
    job: Option<&CheckedJob>,
    env: &HashMap<String, Option<String>>,
    _pipe_ignored: bool,
) -> std::io::Result<std::process::Child> {
    let mut cmd = std::process::Command::new(exe);
    cmd.args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::inherit())
        .stderr(std::process::Stdio::inherit());
    overlay_child_env(&mut cmd, env);
    if let Some(j) = job {
        if j.env.empty {
            cmd.env_clear();
        }
        for (k, v) in &j.env.changes {
            let text = |b: &Vec<u8>| {
                String::from_utf8(b.clone())
                    .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidData))
            };
            match v {
                None => cmd.env_remove(text(k)?),
                Some(v) => cmd.env(text(k)?, text(v)?),
            };
        }
    }
    if let Some(d) = cwd {
        cmd.current_dir(d);
    }
    cmd.spawn()
}

/// s219: what `os_spawn_job` asks of the child beyond its map.
struct CheckedJob {
    /// s290 (`[os.proc.session]`): `os_spawn_session`'s — the child leads
    /// a new session first; `group` is -1 and `tty` none beside it.
    session: bool,
    group: i64,
    tty: Option<std::fs::File>,
    defaults: i64,
    /// `[os.proc.env]`: `os_spawn_env`'s — the directory the child starts
    /// in (`None`: the program's own), and its environment.
    dir: Option<std::fs::File>,
    env: ChildEnv,
}

/// `[os.proc.env]`: a child's environment, `wolf_rt::os::ChildEnv`'s twin —
/// the program's own, or nothing when `empty`, then `changes` in order (a
/// value sets, `None` removes).
#[derive(Default)]
struct ChildEnv {
    empty: bool,
    changes: Vec<(Vec<u8>, Option<Vec<u8>>)>,
}

/// `wolf_rt::os::env_change`'s twin: `NAME=VALUE` sets and `NAME` removes;
/// `None` for an entry with no name or with a NUL (`invalid`).
fn env_change(entry: &[u8]) -> Option<(Vec<u8>, Option<Vec<u8>>)> {
    if entry.contains(&0) {
        return None;
    }
    let (name, value) = match entry.iter().position(|&b| b == b'=') {
        Some(i) => (&entry[..i], Some(entry[i + 1..].to_vec())),
        None => (entry, None),
    };
    (!name.is_empty()).then(|| (name.to_vec(), value))
}

/// s219: every listenable signal meaning
/// (`wolf_rt::signal::meaning::LISTENABLE`; s232: twenty, bits 0..19).
const SIG_ALL: i64 = (1 << 20) - 1;

/// s232: every meaning a program may send or ask the number of
/// (`wolf_rt::signal::meaning::SENDABLE`: the twenty, `KILL`, `STOP` and
/// the six fault signals, bits 0..27).
const SIG_SENDABLE: i64 = (1 << 28) - 1;

/// s290 (`[os.ready.wait]`): bit 61 of an element, a net handle; bit 62,
/// write interest (`wolf_rt::ready`'s, mirrored: the runtime is not a
/// dependency of this crate, D15).
const READY_NET: i64 = 1 << 61;
const READY_WRITE: i64 = 1 << 62;

/// s290: the `poll(2)` events an entry with `interest` asks — the
/// runtime's `ready::poll_events`, mirrored.
#[cfg(unix)]
fn checked_ready_events(interest: i64) -> libc::c_short {
    let mut ev = 0;
    if interest & 1 != 0 {
        ev |= libc::POLLIN;
        #[cfg(target_os = "linux")]
        {
            ev |= libc::POLLRDHUP;
        }
    }
    if interest & 2 != 0 {
        ev |= libc::POLLOUT;
    }
    ev
}

/// s290 (`[os.ready.facts]`): the facts `poll(2)`'s revents give an entry
/// with `interest` — the runtime's `ready::facts_of`, mirrored: a hangup
/// or an error always comes with an interest asked.
#[cfg(unix)]
fn checked_ready_facts(re: libc::c_short, interest: i64) -> i64 {
    let mut f = 0;
    if interest & 1 != 0 && re & libc::POLLIN != 0 {
        f |= 1;
    }
    if interest & 2 != 0 && re & libc::POLLOUT != 0 {
        f |= 2;
    }
    #[cfg(target_os = "linux")]
    if re & libc::POLLRDHUP != 0 {
        f |= 4 | (interest & 1);
    }
    if re & libc::POLLHUP != 0 {
        f |= 4 | interest;
    }
    if re & libc::POLLERR != 0 {
        f |= 8 | interest;
    }
    f
}

/// s290 (`[os.net.write.some]`): one send that never parks — the runtime's
/// `Sock::send_now`, mirrored on the machine's socket.
fn checked_send_now(sock: &mut NetSock, bytes: &[u8]) -> std::io::Result<usize> {
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd as _;
        let raw = match sock {
            NetSock::Stream(s) => s.as_raw_fd(),
            NetSock::UnixStream(s) => s.as_raw_fd(),
            _ => return Err(std::io::Error::from(std::io::ErrorKind::Other)),
        };
        #[cfg(any(target_os = "linux", target_os = "android", target_os = "freebsd"))]
        let flags = libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL;
        #[cfg(not(any(target_os = "linux", target_os = "android", target_os = "freebsd")))]
        let flags = libc::MSG_DONTWAIT;
        // The machine's sockets are blocking, and macOS's send on a
        // Unix-domain stream parks whatever MSG_DONTWAIT says (measured:
        // `notes/s290-one-wait-evidence/probe/dontwait.c`), so the
        // descriptor itself is non-blocking for the one send.
        // SAFETY: the machine's own live socket; only its status flag
        // changes, and it is put back.
        let was = unsafe { libc::fcntl(raw, libc::F_GETFL) };
        if was >= 0 && was & libc::O_NONBLOCK == 0 {
            unsafe { libc::fcntl(raw, libc::F_SETFL, was | libc::O_NONBLOCK) };
        }
        let r = loop {
            // SAFETY: a live socket and `bytes.len()` readable bytes.
            let n = unsafe { libc::send(raw, bytes.as_ptr().cast(), bytes.len(), flags) };
            if n >= 0 {
                break Ok(n as usize);
            }
            let e = std::io::Error::last_os_error();
            if e.kind() != std::io::ErrorKind::Interrupted {
                break Err(e);
            }
        };
        if was >= 0 && was & libc::O_NONBLOCK == 0 {
            // SAFETY: as above.
            unsafe { libc::fcntl(raw, libc::F_SETFL, was) };
        }
        r
    }
    #[cfg(not(unix))]
    {
        use std::io::Write as _;
        let NetSock::Stream(s) = sock else {
            return Err(std::io::Error::from(std::io::ErrorKind::Other));
        };
        s.set_nonblocking(true)?;
        let r = s.write(bytes);
        let _ = s.set_nonblocking(false);
        r
    }
}

/// `[os.proc.adopt.stream]`: `wolf_rt::net::adopt_stream`'s questions and
/// takes, mirrored by hand (the runtime is no dependency of this crate).
/// `Err(None)` is an `io` the machine decided, `Err(Some)` one the host did.
/// Two postures differ and no row does: this machine's sockets block, so a
/// mode the parent left non-blocking is cleared, and the `wolf` process
/// ignores `SIGPIPE`, so nothing has to keep a send from raising it.
#[cfg(unix)]
fn checked_adopt_stream(
    raw: std::os::fd::RawFd,
    read_line_ran: bool,
) -> Result<NetSock, Option<std::io::Error>> {
    use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
    let host = || Some(std::io::Error::last_os_error());
    // SAFETY: F_GETFD reads the descriptor's flags.
    let flags = unsafe { libc::fcntl(raw, libc::F_GETFD) };
    if flags < 0 {
        return Err(host());
    }
    if flags & libc::FD_CLOEXEC != 0 {
        return Err(None);
    }
    let mut ty: libc::c_int = 0;
    let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
    // SAFETY: a live c_int and its length.
    let rc = unsafe {
        libc::getsockopt(
            raw,
            libc::SOL_SOCKET,
            libc::SO_TYPE,
            (&raw mut ty).cast(),
            &mut len,
        )
    };
    if rc != 0 {
        return Err(host());
    }
    if ty != libc::SOCK_STREAM {
        return Err(None);
    }
    // SAFETY: a zeroed sockaddr_storage is a valid receive buffer.
    let mut at: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::sockaddr_storage>() as libc::socklen_t;
    // SAFETY: a valid buffer and its length.
    if unsafe { libc::getpeername(raw, (&raw mut at).cast(), &mut len) } != 0 {
        // A peer that has closed is forgotten on macOS and PAX: a look
        // that takes nothing says whether there was one.
        let no_peer = host();
        let mut byte = 0u8;
        // SAFETY: one writable byte; the look never waits.
        let n = unsafe {
            libc::recv(
                raw,
                (&raw mut byte).cast(),
                1,
                libc::MSG_PEEK | libc::MSG_DONTWAIT,
            )
        };
        let reset = std::io::Error::last_os_error().raw_os_error() == Some(libc::ECONNRESET);
        if n < 0 && !reset {
            return Err(no_peer);
        }
    }
    let mut len = std::mem::size_of::<libc::sockaddr_storage>() as libc::socklen_t;
    // SAFETY: as above.
    if unsafe { libc::getsockname(raw, (&raw mut at).cast(), &mut len) } != 0 {
        return Err(host());
    }
    let family = libc::c_int::from(at.ss_family);
    if !matches!(family, libc::AF_INET | libc::AF_INET6 | libc::AF_UNIX) {
        return Err(None);
    }
    if raw == 0 && read_line_ran {
        return Err(None);
    }
    // SAFETY: a status-flag read and write on an open descriptor.
    unsafe {
        let mode = libc::fcntl(raw, libc::F_GETFL);
        if mode < 0 || libc::fcntl(raw, libc::F_SETFL, mode & !libc::O_NONBLOCK) < 0 {
            return Err(host());
        }
    }
    let owned = if raw == 0 {
        // The connection moves to a number of this process's own, and the
        // null device takes 0.
        let null = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/null")
            .map_err(Some)?;
        // SAFETY: a duplicate of an open descriptor.
        let moved = unsafe { libc::fcntl(0, libc::F_DUPFD_CLOEXEC, 3) };
        if moved < 0 {
            return Err(host());
        }
        // SAFETY: a fresh descriptor this call owns.
        let moved = unsafe { OwnedFd::from_raw_fd(moved) };
        // SAFETY: two open descriptors.
        if unsafe { libc::dup2(null.as_raw_fd(), 0) } < 0 {
            return Err(host());
        }
        moved
    } else {
        // SAFETY: F_SETFD on an open descriptor.
        if unsafe { libc::fcntl(raw, libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0 {
            return Err(host());
        }
        // SAFETY: an open descriptor nothing in this process held (it was
        // not close-on-exec until the line above).
        unsafe { OwnedFd::from_raw_fd(raw) }
    };
    Ok(if family == libc::AF_UNIX {
        NetSock::UnixStream(std::os::unix::net::UnixStream::from(owned))
    } else {
        let s = std::net::TcpStream::from(owned);
        // The family's default; a connection already over refuses it, and
        // has no write left to hold back.
        let _ = s.set_nodelay(true);
        NetSock::Stream(s)
    })
}

/// s290 (`[os.net.peer.cred]`): the peer's credentials of the `AF_UNIX`
/// stream `raw` — the runtime's `net::peer_cred_of`, mirrored.
#[cfg(unix)]
fn checked_peer_cred(raw: libc::c_int) -> std::io::Result<(i64, i64, i64)> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        // SAFETY: a zeroed ucred the host fills, its length beside it.
        unsafe {
            let mut c: libc::ucred = std::mem::zeroed();
            let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
            if libc::getsockopt(
                raw,
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&raw mut c).cast(),
                &mut len,
            ) < 0
            {
                return Err(std::io::Error::last_os_error());
            }
            Ok((i64::from(c.pid), i64::from(c.uid), i64::from(c.gid)))
        }
    }
    #[cfg(target_os = "macos")]
    {
        #[repr(C)]
        struct XUcred {
            cr_version: u32,
            cr_uid: u32,
            cr_ngroups: i16,
            cr_groups: [u32; 16],
        }
        const SOL_LOCAL: libc::c_int = 0;
        const LOCAL_PEERCRED: libc::c_int = 1;
        const LOCAL_PEERPID: libc::c_int = 2;
        // SAFETY: zeroed records the host fills, their lengths beside them.
        unsafe {
            let mut x: XUcred = std::mem::zeroed();
            let mut len = std::mem::size_of::<XUcred>() as libc::socklen_t;
            if libc::getsockopt(
                raw,
                SOL_LOCAL,
                LOCAL_PEERCRED,
                (&raw mut x).cast(),
                &mut len,
            ) < 0
            {
                return Err(std::io::Error::last_os_error());
            }
            let mut pid: libc::pid_t = -1;
            let mut plen = std::mem::size_of::<libc::pid_t>() as libc::socklen_t;
            if libc::getsockopt(
                raw,
                SOL_LOCAL,
                LOCAL_PEERPID,
                (&raw mut pid).cast(),
                &mut plen,
            ) < 0
            {
                pid = -1;
            }
            let gid = if x.cr_ngroups > 0 {
                i64::from(x.cr_groups[0])
            } else {
                -1
            };
            Ok((i64::from(pid), i64::from(x.cr_uid), gid))
        }
    }
    #[cfg(target_os = "freebsd")]
    {
        let mut uid: libc::uid_t = 0;
        let mut gid: libc::gid_t = 0;
        // SAFETY: two ids the host fills.
        if unsafe { libc::getpeereid(raw, &mut uid, &mut gid) } < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok((-1, i64::from(uid), i64::from(gid)))
    }
    #[cfg(not(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "freebsd"
    )))]
    {
        let _ = raw;
        Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
    }
}

/// s232 (`[os.signal.set]`'s one shape rule): a non-empty set of
/// listenable meanings.
fn sig_set_ok(set: i64) -> bool {
    set != 0 && set & !SIG_ALL == 0
}

/// s232: one meaning of the whole table.
fn sig_one_sendable(m: i64) -> bool {
    m > 0 && m & (m - 1) == 0 && m & !SIG_SENDABLE == 0
}

/// s232 (#691, `[os.signal.checked]`): block the twenty catchable
/// signals on the calling thread — `wolf conform-run --checked` calls
/// this before it makes any other thread, so every thread it makes
/// inherits the block — and remember the mask it had. The machine's own
/// thread puts that mask back (`run_checked_seeded`), so it is the one
/// thread a signal sent to the process can be handed to: the thread that
/// polls. Called once; a second call changes nothing.
pub fn route_signals_to_the_machine() {
    checked_sig::route_to_machine();
}

/// s232 (#681): what the `wolf` process's SIGPIPE disposition was when
/// it started, before Rust's runtime set it to ignored — recorded by the
/// `wolf` binary's start-up constructor. The checked machine answers a
/// program's `os_signal_ignored` for `BROKEN_PIPE` from it.
pub fn record_inherited_sigpipe(ignored: bool) {
    checked_sig::INHERITED_PIPE.store(
        if ignored { 1 } else { 0 },
        std::sync::atomic::Ordering::SeqCst,
    );
}

/// s219: every bit a terminal mode may carry (`wolf_rt::term::mode`):
/// canonical=1 echo=2 signals=4, vmin in bits 8..15, vtime in 16..23.
/// s234 (#719): flow=8 (`IXON`) and extended=16 (`IEXTEN`) join them.
// s248 (#802): bits 5..7 — RAW_CR, RAW_OUTPUT, STRIP8 — are fields.
// s272 (#976): bit 24 — RAW_LF, `ONLCR` cleared — is one too.
const TERM_MODE_VALID: i64 = 255 | 0xFF00 | 0xFF_0000 | 1 << 24;

/// s219 (#622): the checked machine's REAL signal arming. A listened
/// meaning's handler sets its bit in `PENDING` (an atomic `fetch_or`,
/// async-signal-safe) and does nothing else; `take` hands the lowest
/// pending bit of a set to `wait`/`poll`. Dispositions are the host's
/// `sigaction`.
/// wolf-lang#1153 (`[os.proc.subreaper]`): the HAND MIRROR of
/// `wolf_rt::os`'s attribute calls (wolf_mem and wolf_rt may not see each
/// other; D15), for the `wolf` process the checked machine runs in: a
/// kernel without the attribute answers `EINVAL`, which is `unsupported`;
/// `EPERM` on the set is `denied`. Off linux `unsupported`.
#[cfg(target_os = "linux")]
fn checked_subreaper() -> Result<bool, &'static str> {
    let mut v: libc::c_int = 0;
    // SAFETY: PR_GET_CHILD_SUBREAPER writes one int through the pointer.
    let r = unsafe {
        libc::prctl(
            libc::PR_GET_CHILD_SUBREAPER,
            &mut v as *mut libc::c_int as libc::c_ulong,
            0,
            0,
            0,
        )
    };
    if r < 0 {
        let e = std::io::Error::last_os_error();
        return Err(if e.raw_os_error() == Some(libc::EINVAL) {
            "unsupported"
        } else {
            "io"
        });
    }
    Ok(v != 0)
}

#[cfg(not(target_os = "linux"))]
fn checked_subreaper() -> Result<bool, &'static str> {
    Err("unsupported")
}

#[cfg(target_os = "linux")]
fn checked_subreaper_set(on: bool) -> Result<bool, &'static str> {
    let prev = checked_subreaper()?;
    // SAFETY: PR_SET_CHILD_SUBREAPER takes the flag by value.
    let r = unsafe {
        libc::prctl(
            libc::PR_SET_CHILD_SUBREAPER,
            libc::c_ulong::from(on),
            0,
            0,
            0,
        )
    };
    if r < 0 {
        let e = std::io::Error::last_os_error();
        return Err(match e.raw_os_error() {
            Some(libc::EINVAL) => "unsupported",
            Some(libc::EPERM) => "denied",
            _ => "io",
        });
    }
    Ok(prev)
}

#[cfg(not(target_os = "linux"))]
fn checked_subreaper_set(_on: bool) -> Result<bool, &'static str> {
    Err("unsupported")
}

/// wolf-lang#1153 (`[os.proc.poll.adopted]`): the HAND MIRROR of
/// `wolf_rt::os::ChildTable::poll_adopted` over the checked machine's
/// table: the `wolf` process's children from `/proc/self/task/*/children`,
/// each one the table does not hold asked by pid (`waitpid(pid,
/// WNOHANG)`), the first ended one reaped and answered as `(pid, status)`
/// (an exit code, or `-N` for host signal N); `(0, 0)` when none has
/// ended. Off linux `unsupported`.
#[cfg(target_os = "linux")]
fn checked_poll_adopted(
    children: &[Option<std::process::Child>],
) -> Result<(i64, i64), &'static str> {
    let held: Vec<libc::pid_t> = children
        .iter()
        .flatten()
        .map(|c| c.id() as libc::pid_t)
        .collect();
    let tasks = std::fs::read_dir("/proc/self/task").map_err(|_| "io")?;
    let mut pids: Vec<libc::pid_t> = Vec::new();
    let mut read = 0;
    for t in tasks.flatten() {
        match std::fs::read_to_string(t.path().join("children")) {
            Ok(text) => {
                read += 1;
                for w in text.split_ascii_whitespace() {
                    if let Ok(pid) = w.parse::<libc::pid_t>()
                        && !pids.contains(&pid)
                    {
                        pids.push(pid);
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err("io"),
        }
    }
    if read == 0 {
        return Err("io");
    }
    for pid in pids {
        if held.contains(&pid) {
            continue;
        }
        let mut st: libc::c_int = 0;
        let r = loop {
            // SAFETY: a plain waitpid on one child of this process, never
            // blocking (WNOHANG).
            let r = unsafe { libc::waitpid(pid, &mut st, libc::WNOHANG) };
            if r < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            break r;
        };
        if r < 0 {
            if std::io::Error::last_os_error().raw_os_error() == Some(libc::ECHILD) {
                continue;
            }
            return Err("io");
        }
        if r == 0 {
            continue;
        }
        if libc::WIFEXITED(st) {
            return Ok((i64::from(pid), i64::from(libc::WEXITSTATUS(st))));
        }
        if libc::WIFSIGNALED(st) {
            return Ok((i64::from(pid), -i64::from(libc::WTERMSIG(st))));
        }
    }
    Ok((0, 0))
}

#[cfg(not(target_os = "linux"))]
fn checked_poll_adopted(
    _children: &[Option<std::process::Child>],
) -> Result<(i64, i64), &'static str> {
    Err("unsupported")
}

/// `os_wait_poll` on the checked machine's table (s242, wolf-lang#680,
/// `[os.proc.poll]`) — `wolf_rt::os::ChildTable::poll`'s rule, entry for
/// entry: in handle order, one `waitpid(pid, WNOHANG | WUNTRACED)` per
/// live child; an end reaps and closes the handle, a stop is `256 + N`
/// and the child stays; nothing to say is `(-1, n)`. windows: ends only.
fn checked_poll(
    children: &mut [Option<std::process::Child>],
    core: bool,
) -> Result<(i64, i64), &'static str> {
    #[cfg(not(unix))]
    let _ = core;
    let mut live = 0i64;
    for (i, slot) in children.iter_mut().enumerate() {
        let Some(child) = slot.as_mut() else {
            continue;
        };
        live += 1;
        #[cfg(unix)]
        {
            let pid = child.id() as libc::pid_t;
            let mut st: libc::c_int = 0;
            let r = loop {
                // SAFETY: a plain waitpid on a child this machine owns,
                // never blocking (WNOHANG).
                let r = unsafe { libc::waitpid(pid, &mut st, libc::WNOHANG | libc::WUNTRACED) };
                if r < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                break r;
            };
            if r < 0 {
                *slot = None;
                return Err("io");
            }
            if r > 0 {
                if libc::WIFSTOPPED(st) {
                    return Ok((i as i64, 256 + i64::from(libc::WSTOPSIG(st))));
                }
                if libc::WIFEXITED(st) {
                    *slot = None;
                    return Ok((i as i64, i64::from(libc::WEXITSTATUS(st))));
                }
                if libc::WIFSIGNALED(st) {
                    *slot = None;
                    // s246 (#785, ruling #88 R3 D): `WCOREDUMP` rides the
                    // status of the `_core` sibling only.
                    let n = i64::from(libc::WTERMSIG(st));
                    let v = if core && libc::WCOREDUMP(st) {
                        -(256 + n)
                    } else {
                        -n
                    };
                    return Ok((i as i64, v));
                }
            }
        }
        #[cfg(not(unix))]
        {
            match child.try_wait() {
                Err(_) => return Err("io"),
                Ok(None) => {}
                Ok(Some(status)) => {
                    *slot = None;
                    return match status.code() {
                        Some(c) => Ok((i as i64, i64::from(c))),
                        None => Err("io"),
                    };
                }
            }
        }
    }
    Ok((-1, live))
}

/// s253 (wolf-lang#811, #819): the host's words and the `wolf` process's
/// core limit, as `wolf_rt::host` and `wolf_rt::coredump` read and set
/// them (the runtime's shape, written apart: the locked graph keeps the
/// runtime out of this crate's reach).
mod checked_host {
    /// `[os.uname]`'s words: `uname(2)`'s sysname lowercased (Darwin is
    /// `macos`) and its machine lowercased (`arm64` is `aarch64`, `amd64`
    /// `x86_64`); windows `windows` and the build's architecture.
    pub(super) fn words() -> (String, String) {
        let os = |s: &str| match s.to_ascii_lowercase().as_str() {
            "darwin" => "macos".to_string(),
            other => other.to_string(),
        };
        let arch = |m: &str| match m.to_ascii_lowercase().as_str() {
            "arm64" => "aarch64".to_string(),
            "amd64" => "x86_64".to_string(),
            other => other.to_string(),
        };
        #[cfg(unix)]
        {
            // SAFETY: `uname` fills a zeroed struct; each field is a
            // NUL-terminated array the read stops inside.
            let u = unsafe {
                let mut u: libc::utsname = std::mem::zeroed();
                (libc::uname(&mut u) == 0).then_some(u)
            };
            if let Some(u) = u {
                let field = |f: &[libc::c_char]| -> String {
                    let b: Vec<u8> = f
                        .iter()
                        .take_while(|&&c| c != 0)
                        .map(|&c| c as u8)
                        .collect();
                    String::from_utf8_lossy(&b).into_owned()
                };
                let (sn, m) = (field(&u.sysname), field(&u.machine));
                if !sn.is_empty() && !m.is_empty() {
                    return (os(&sn), arch(&m));
                }
            }
        }
        (os(std::env::consts::OS), arch(std::env::consts::ARCH))
    }

    /// `[os.hostname]`'s bytes: `uname(2)`'s `nodename` before its first
    /// NUL, read now; `io` when the kernel refuses (its number set for
    /// `os_error()`), `unsupported` on windows.
    pub(super) fn node_name() -> Result<Vec<u8>, &'static str> {
        #[cfg(unix)]
        {
            // SAFETY: `uname` fills a zeroed struct; the read stops inside
            // the field.
            let mut u: libc::utsname = unsafe { std::mem::zeroed() };
            if unsafe { libc::uname(&mut u) } != 0 {
                let n = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
                super::FS_HOST_ERROR.with(|c| c.set(i64::from(n)));
                return Err("io");
            }
            Ok(u.nodename
                .iter()
                .take_while(|&&c| c != 0)
                .map(|&c| c as u8)
                .collect())
        }
        #[cfg(not(unix))]
        {
            Err("unsupported")
        }
    }

    #[cfg(unix)]
    fn word(v: libc::rlim_t) -> i64 {
        if v == libc::RLIM_INFINITY {
            -1
        } else {
            i64::try_from(v).unwrap_or(i64::MAX)
        }
    }

    #[cfg(unix)]
    fn rlim(v: i64) -> libc::rlim_t {
        if v < 0 {
            libc::RLIM_INFINITY
        } else {
            v as libc::rlim_t
        }
    }

    #[cfg(unix)]
    fn get() -> Option<libc::rlimit> {
        let mut r = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: getrlimit fills the struct it is handed.
        (unsafe { libc::getrlimit(libc::RLIMIT_CORE, &mut r) } == 0).then_some(r)
    }

    /// The core limit, soft and hard, -1 unlimited; `None` on windows.
    pub(super) fn core_limit() -> Option<(i64, i64)> {
        #[cfg(unix)]
        {
            get().map(|r| (word(r.rlim_cur), word(r.rlim_max)))
        }
        #[cfg(not(unix))]
        {
            None
        }
    }

    /// The shape (each -1 or 0 and up, the soft at most the hard), then
    /// windows, then the host's answer (`denied` for a refused raise).
    pub(super) fn set_core_limit(soft: i64, hard: i64) -> Result<(), &'static str> {
        let shaped = soft >= -1 && hard >= -1 && (hard == -1 || (soft != -1 && soft <= hard));
        if !shaped {
            return Err("invalid");
        }
        #[cfg(unix)]
        {
            let r = libc::rlimit {
                rlim_cur: rlim(soft),
                rlim_max: rlim(hard),
            };
            // SAFETY: setrlimit reads the struct it is handed.
            if unsafe { libc::setrlimit(libc::RLIMIT_CORE, &r) } == 0 {
                return Ok(());
            }
            match std::io::Error::last_os_error().raw_os_error() {
                Some(libc::EINVAL) => Err("invalid"),
                _ => Err("denied"),
            }
        }
        #[cfg(not(unix))]
        {
            Err("unsupported")
        }
    }

    /// The end with no core: linux's dumpable attribute 0, elsewhere the
    /// soft limit 0; windows `unsupported`.
    pub(super) fn core_off() -> Result<(), &'static str> {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            // SAFETY: PR_SET_DUMPABLE 0 changes one attribute of this process.
            if unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) } == 0 {
                Ok(())
            } else {
                Err("unsupported")
            }
        }
        #[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
        {
            let Some(mut r) = get() else {
                return Err("unsupported");
            };
            r.rlim_cur = 0;
            // SAFETY: setrlimit reads the struct it is handed.
            if unsafe { libc::setrlimit(libc::RLIMIT_CORE, &r) } == 0 {
                Ok(())
            } else {
                Err("unsupported")
            }
        }
        #[cfg(not(unix))]
        {
            Err("unsupported")
        }
    }
}

/// s272 (wolf-lang#686, #921, #922): the checked machine's file-system
/// record, change of root and nice value — HAND MIRRORS of
/// `wolf_rt::statfs` and `wolf_rt::procattr` (D15 keeps the runtime out of
/// this crate's reach), each the host's own call for the `wolf` process the
/// program runs as.
mod checked_surface {
    /// `wolf_rt::statfs::record`, word for word (`[os.fs.statfs]`): twelve
    /// words, the `have` word first.
    pub(super) fn statfs_record(path: &str) -> Result<[i64; 12], std::io::Error> {
        let mut w = [0i64; 12];
        w[0] = 1;
        let set = |w: &mut [i64; 12], i: usize, v: i64| {
            w[i] = v;
            w[0] |= 1 << i;
        };
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            let c = std::ffi::CString::new(path)
                .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
            // SAFETY: a zeroed statfs the call fills; a NUL-terminated path.
            let s = unsafe {
                let mut s: libc::statfs = std::mem::zeroed();
                if libc::statfs(c.as_ptr(), &mut s) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                s
            };
            set(&mut w, 1, s.f_bsize as i64);
            let frag = if s.f_frsize == 0 {
                s.f_bsize
            } else {
                s.f_frsize
            };
            set(&mut w, 2, frag as i64);
            set(&mut w, 3, s.f_blocks as u64 as i64);
            set(&mut w, 4, s.f_bfree as u64 as i64);
            set(&mut w, 5, s.f_bavail as u64 as i64);
            set(&mut w, 6, s.f_files as u64 as i64);
            set(&mut w, 7, s.f_ffree as u64 as i64);
            set(&mut w, 8, s.f_namelen as i64);
            // statfs(2)'s `f_flags` follows `f_frsize`; the binding keeps it
            // private, so it is read at that offset (`wolf_rt::statfs`'s
            // `flags_word`, by copy).
            let at =
                std::mem::offset_of!(libc::statfs, f_frsize) + std::mem::size_of_val(&s.f_frsize);
            let width = std::mem::size_of_val(&s.f_frsize);
            let flags: u64 = if at + width > std::mem::size_of::<libc::statfs>() {
                0
            } else {
                // SAFETY: inside the struct the call filled; plain bytes.
                unsafe {
                    let p = (&raw const s).cast::<u8>().add(at);
                    if width == 8 {
                        std::ptr::read_unaligned(p.cast::<u64>())
                    } else {
                        u64::from(std::ptr::read_unaligned(p.cast::<u32>()))
                    }
                }
            };
            if flags & 0x20 != 0 {
                let mut f = 0;
                if flags & libc::ST_RDONLY != 0 {
                    f |= 1;
                }
                if flags & libc::ST_NOSUID != 0 {
                    f |= 2;
                }
                set(&mut w, 9, f);
            }
            set(&mut w, 10, s.f_type as u64 as i64);
            // SAFETY: fsid_t is two C ints, read as such.
            let h: [i32; 2] = unsafe { std::ptr::read((&raw const s.f_fsid).cast()) };
            set(
                &mut w,
                11,
                ((u64::from(h[0] as u32) << 32) | u64::from(h[1] as u32)) as i64,
            );
        }
        #[cfg(target_vendor = "apple")]
        {
            let c = std::ffi::CString::new(path)
                .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
            // SAFETY: a zeroed statfs the call fills; a NUL-terminated path.
            let s = unsafe {
                let mut s: libc::statfs = std::mem::zeroed();
                if libc::statfs(c.as_ptr(), &mut s) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                s
            };
            set(&mut w, 1, i64::from(s.f_iosize));
            set(&mut w, 2, i64::from(s.f_bsize));
            set(&mut w, 3, s.f_blocks as i64);
            set(&mut w, 4, s.f_bfree as i64);
            set(&mut w, 5, s.f_bavail as i64);
            set(&mut w, 6, s.f_files as i64);
            set(&mut w, 7, s.f_ffree as i64);
            // SAFETY: a NUL-terminated path; a plain query.
            let n = unsafe { libc::pathconf(c.as_ptr(), libc::_PC_NAME_MAX) };
            if n > 0 {
                set(&mut w, 8, n as i64);
            }
            let mut f = 0;
            if u64::from(s.f_flags) & libc::MNT_RDONLY as u64 != 0 {
                f |= 1;
            }
            if u64::from(s.f_flags) & libc::MNT_NOSUID as u64 != 0 {
                f |= 2;
            }
            set(&mut w, 9, f);
            set(&mut w, 10, i64::from(s.f_type));
            // SAFETY: fsid_t is two 32-bit ints, read as such.
            let h: [i32; 2] = unsafe { std::ptr::read((&raw const s.f_fsid).cast()) };
            set(
                &mut w,
                11,
                ((u64::from(h[0] as u32) << 32) | u64::from(h[1] as u32)) as i64,
            );
        }
        #[cfg(all(
            unix,
            not(any(target_os = "linux", target_os = "android", target_vendor = "apple"))
        ))]
        {
            let c = std::ffi::CString::new(path)
                .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
            // SAFETY: a zeroed statvfs the call fills; a NUL-terminated path.
            let s = unsafe {
                let mut s: libc::statvfs = std::mem::zeroed();
                if libc::statvfs(c.as_ptr(), &mut s) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                s
            };
            set(&mut w, 1, s.f_bsize as i64);
            set(&mut w, 2, s.f_frsize as i64);
            set(&mut w, 3, s.f_blocks as u64 as i64);
            set(&mut w, 4, s.f_bfree as u64 as i64);
            set(&mut w, 5, s.f_bavail as u64 as i64);
            set(&mut w, 6, s.f_files as u64 as i64);
            set(&mut w, 7, s.f_ffree as u64 as i64);
            set(&mut w, 8, s.f_namemax as i64);
            let mut f = 0;
            if s.f_flag as u64 & libc::ST_RDONLY as u64 != 0 {
                f |= 1;
            }
            if s.f_flag as u64 & libc::ST_NOSUID as u64 != 0 {
                f |= 2;
            }
            set(&mut w, 9, f);
            set(&mut w, 11, s.f_fsid as u64 as i64);
        }
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStrExt as _;
            #[link(name = "kernel32")]
            unsafe extern "system" {
                fn GetDiskFreeSpaceExW(
                    dir: *const u16,
                    avail_to_caller: *mut u64,
                    total: *mut u64,
                    total_free: *mut u64,
                ) -> i32;
            }
            let p = std::path::Path::new(path);
            let md = std::fs::metadata(p)?;
            let dir = if md.is_dir() {
                p.to_path_buf()
            } else {
                match p.parent() {
                    Some(d) if !d.as_os_str().is_empty() => d.to_path_buf(),
                    _ => std::path::PathBuf::from("."),
                }
            };
            let wide: Vec<u16> = dir.as_os_str().encode_wide().chain([0]).collect();
            let (mut avail, mut total, mut free) = (0u64, 0u64, 0u64);
            // SAFETY: a NUL-terminated wide path and three out words we own.
            if unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut avail, &mut total, &mut free) } == 0
            {
                return Err(std::io::Error::last_os_error());
            }
            set(&mut w, 2, 1);
            set(&mut w, 3, total as i64);
            set(&mut w, 4, free as i64);
            set(&mut w, 5, avail as i64);
        }
        Ok(w)
    }

    /// `wolf_rt::procattr`'s map of a refusal: `denied`, `not_found`,
    /// else `io`, the number noted.
    #[cfg(unix)]
    fn refusal(e: &std::io::Error) -> &'static str {
        super::fs_host_error(e);
        match e.kind() {
            std::io::ErrorKind::NotFound => "not_found",
            std::io::ErrorKind::PermissionDenied => "denied",
            _ => "io",
        }
    }

    /// `chroot(2)` for the `wolf` process, after moving it to the machine's
    /// working directory `cwd` (when the program changed it), so a
    /// relative path after the change goes where it goes natively.
    pub(super) fn chroot(target: &str, cwd: Option<&std::path::Path>) -> Result<(), &'static str> {
        #[cfg(unix)]
        {
            let Ok(c) = std::ffi::CString::new(target) else {
                return Err("io");
            };
            if let Some(d) = cwd {
                std::env::set_current_dir(d).map_err(|e| refusal(&e))?;
            }
            // SAFETY: a NUL-terminated path this call owns.
            if unsafe { libc::chroot(c.as_ptr()) } == 0 {
                return Ok(());
            }
            Err(refusal(&std::io::Error::last_os_error()))
        }
        #[cfg(not(unix))]
        {
            let _ = (target, cwd);
            Err("unsupported")
        }
    }

    /// `wolf_rt::cputime`: (user, system) in microseconds for the name, or
    /// the host's number (0 on windows, which refuses by name).
    pub(super) fn cpu_time(name: &str) -> Result<(i64, i64), i64> {
        #[cfg(unix)]
        {
            let r = match name {
                "os_cpu_self" => usage(libc::RUSAGE_SELF),
                "os_cpu_children" => usage(libc::RUSAGE_CHILDREN),
                _ => thread_usage(),
            };
            r.map_err(|e| i64::from(e.raw_os_error().unwrap_or(0)))
        }
        #[cfg(not(unix))]
        {
            let _ = name;
            Err(0)
        }
    }

    #[cfg(unix)]
    fn usage(who: libc::c_int) -> std::io::Result<(i64, i64)> {
        // A field is 32 bits wide on one host and 64 on another.
        #[allow(clippy::unnecessary_cast)]
        fn micros(t: libc::timeval) -> i64 {
            (t.tv_sec as i64) * 1_000_000 + t.tv_usec as i64
        }
        let mut r = std::mem::MaybeUninit::<libc::rusage>::zeroed();
        // SAFETY: a record of the width the call writes; zeroed is a value.
        let r = unsafe {
            if libc::getrusage(who, r.as_mut_ptr()) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            r.assume_init()
        };
        Ok((micros(r.ru_utime), micros(r.ru_stime)))
    }

    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    fn thread_usage() -> std::io::Result<(i64, i64)> {
        usage(libc::RUSAGE_THREAD)
    }

    #[cfg(target_os = "macos")]
    fn thread_usage() -> std::io::Result<(i64, i64)> {
        fn micros(t: libc::time_value_t) -> i64 {
            i64::from(t.seconds) * 1_000_000 + i64::from(t.microseconds)
        }
        let mut r = std::mem::MaybeUninit::<libc::thread_basic_info>::zeroed();
        let mut count = libc::THREAD_BASIC_INFO_COUNT;
        // SAFETY: a record of `count` words; the port is the calling
        // thread's and no reference to it is taken.
        let r = unsafe {
            let port = libc::pthread_mach_thread_np(libc::pthread_self());
            let rc = libc::thread_info(
                port,
                libc::THREAD_BASIC_INFO as libc::thread_flavor_t,
                r.as_mut_ptr().cast(),
                &raw mut count,
            );
            if rc != libc::KERN_SUCCESS {
                return Err(std::io::Error::from_raw_os_error(libc::ENOTSUP));
            }
            r.assume_init()
        };
        Ok((micros(r.user_time), micros(r.system_time)))
    }

    #[cfg(all(
        unix,
        not(any(target_os = "linux", target_os = "freebsd", target_os = "macos"))
    ))]
    fn thread_usage() -> std::io::Result<(i64, i64)> {
        Err(std::io::Error::from_raw_os_error(libc::ENOTSUP))
    }

    /// The nice value (`getpriority(PRIO_PROCESS, 0)`, errno read: -1 is a
    /// value); `None` on windows.
    pub(super) fn priority() -> Option<i64> {
        #[cfg(unix)]
        {
            // errno cleared, the call made, errno read: a -1 with errno 0 is
            // the value -1.
            // SAFETY: the call takes constants; errno is this thread's.
            unsafe {
                *errno_slot() = 0;
                let p = libc::getpriority(libc::PRIO_PROCESS, 0);
                if p == -1 && *errno_slot() != 0 {
                    return None;
                }
                Some(i64::from(p))
            }
        }
        #[cfg(not(unix))]
        {
            None
        }
    }

    /// `wolf_rt::procattr::set_priority`: the value read, the delta added
    /// (saturating), clamped to `[PRIO_MIN, PRIO_MAX]`, set.
    pub(super) fn set_priority(delta: i64) -> Result<(), &'static str> {
        #[cfg(unix)]
        {
            let now = priority().ok_or("io")?;
            let want = now
                .saturating_add(delta)
                .clamp(i64::from(libc::PRIO_MIN), i64::from(libc::PRIO_MAX))
                as libc::c_int;
            // SAFETY: setpriority with constants and an int in range.
            if unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, want) } == 0 {
                return Ok(());
            }
            Err(refusal(&std::io::Error::last_os_error()))
        }
        #[cfg(not(unix))]
        {
            let _ = delta;
            Err("unsupported")
        }
    }

    /// The checked counterpart of `wolf_rt::procattr::set_priority_pid`.
    pub(super) fn set_priority_pid(pid: i64, nice: i64) -> Result<(), &'static str> {
        if pid <= 0 || !(-20..=19).contains(&nice) {
            return Err("invalid");
        }
        #[cfg(unix)]
        {
            let pid = libc::pid_t::try_from(pid).map_err(|_| "invalid")?;
            // SAFETY: the ID is positive and representable; the value fits c_int.
            if unsafe { libc::setpriority(libc::PRIO_PROCESS, pid as _, nice as libc::c_int) } == 0
            {
                return Ok(());
            }
            let err = std::io::Error::last_os_error();
            super::fs_host_error(&err);
            Err(match err.raw_os_error() {
                Some(libc::ESRCH) => "not_found",
                Some(libc::EPERM | libc::EACCES) => "denied",
                _ => "io",
            })
        }
        #[cfg(not(unix))]
        {
            if pid > i64::from(i32::MAX) {
                return Err("invalid");
            }
            Err("unsupported")
        }
    }

    #[cfg(all(unix, target_os = "linux"))]
    unsafe fn errno_slot() -> *mut libc::c_int {
        unsafe { libc::__errno_location() }
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    unsafe fn errno_slot() -> *mut libc::c_int {
        unsafe { libc::__error() }
    }
}

mod checked_sig {
    use std::sync::atomic::{AtomicI8, AtomicI64, Ordering};

    static PENDING: AtomicI64 = AtomicI64::new(0);

    /// s232: the `wolf` process's inherited SIGPIPE disposition — -1
    /// unknown (no constructor ran: a test binary), 0 not ignored, 1
    /// ignored.
    pub(super) static INHERITED_PIPE: AtomicI8 = AtomicI8::new(-1);

    /// A meaning's signal — the whole table (s232: 28 bits; the eight
    /// past bit 19 are send-only).
    #[cfg(unix)]
    pub(super) fn sig_of(bit: i64) -> Option<libc::c_int> {
        Some(match bit {
            1 => libc::SIGHUP,
            2 => libc::SIGTERM,
            4 => libc::SIGQUIT,
            8 => libc::SIGUSR2,
            16 => libc::SIGINT,
            32 => libc::SIGTSTP,
            64 => libc::SIGTTIN,
            128 => libc::SIGTTOU,
            256 => libc::SIGCHLD,
            512 => libc::SIGUSR1,
            1024 => libc::SIGALRM,
            2048 => libc::SIGPIPE,
            4096 => libc::SIGABRT,
            8192 => libc::SIGCONT,
            16384 => libc::SIGWINCH,
            32768 => libc::SIGURG,
            65536 => libc::SIGVTALRM,
            131_072 => libc::SIGPROF,
            262_144 => libc::SIGXCPU,
            524_288 => libc::SIGXFSZ,
            1_048_576 => libc::SIGKILL,
            2_097_152 => libc::SIGSTOP,
            4_194_304 => libc::SIGSEGV,
            8_388_608 => libc::SIGBUS,
            16_777_216 => libc::SIGFPE,
            33_554_432 => libc::SIGILL,
            67_108_864 => libc::SIGTRAP,
            134_217_728 => libc::SIGSYS,
            _ => return None,
        })
    }

    #[cfg(unix)]
    extern "C" fn handler(sig: libc::c_int) {
        for i in 0..20 {
            if sig_of(1 << i) == Some(sig) {
                PENDING.fetch_or(1 << i, Ordering::SeqCst);
            }
        }
        // s234: wake a descriptor wait (`wait_readable`). `write` is
        // async-signal-safe; errno is kept.
        let w = WAKE_W.load(Ordering::SeqCst);
        if w >= 0 {
            // SAFETY: a one-byte write to the machine's own nonblocking
            // pipe; a full pipe already holds a wake.
            unsafe {
                let e = *errno_slot();
                let one = 1u8;
                libc::write(w, (&raw const one).cast(), 1);
                *errno_slot() = e;
            }
        }
    }

    /// s234: the wake pipe's write end, -1 until the first descriptor
    /// wait makes it (the handler reads it with an atomic load).
    #[cfg(unix)]
    static WAKE_W: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);
    #[cfg(unix)]
    /// The wake pipe's read end, -1 until a pipe was made (s239: a
    /// refusal is not remembered — the next wait asks the host again,
    /// as the runtime's `os_signal_wait_fd` does).
    static WAKE_R: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);
    /// Serializes the making of the wake pipe.
    #[cfg(unix)]
    static WAKE_MAKING: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[cfg(unix)]
    unsafe fn errno_slot() -> *mut libc::c_int {
        // SAFETY: the C library's per-thread errno location.
        #[cfg(any(target_os = "linux", target_os = "android"))]
        unsafe {
            libc::__errno_location()
        }
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        unsafe {
            libc::__error()
        }
    }

    /// What ended a [`wait_readable`].
    pub(super) enum Woke {
        /// The descriptor has something to read (or hung up).
        Ready,
        /// A listened meaning's handler ran (or one was pending).
        Signal,
        /// The timeout passed.
        Timeout,
    }

    /// s234 (`[os.signal.wait.fd]`): `poll(2)` on `f` and the wake pipe
    /// (made once, nonblocking and close-on-exec at both ends). The pipe
    /// exists and is emptied BEFORE the pending set is looked at, so a
    /// handler that runs after the look writes it and the poll wakes.
    /// `timeout_ms` -1 waits for one or the other.
    #[cfg(unix)]
    pub(super) fn wait_readable(
        f: &std::fs::File,
        set: i64,
        timeout_ms: i32,
    ) -> Result<Woke, &'static str> {
        use std::os::fd::AsRawFd as _;
        let r = wake_pipe()?;
        let mut buf = [0u8; 16];
        // SAFETY: our own nonblocking pipe; emptied, it answers EAGAIN.
        while unsafe { libc::read(r, buf.as_mut_ptr().cast(), buf.len()) } > 0 {}
        if PENDING.load(Ordering::SeqCst) & set != 0 {
            return Ok(Woke::Signal);
        }
        wait_readable_on(f.as_raw_fd(), r, timeout_ms)
    }

    /// s248 (wolf-lang#795, `[os.signal.wait.fds]`): [`wait_readable`]
    /// over several files — `Some(i)` the lowest that has something to
    /// read, `None` a wake or the timeout (the caller looks at the queue
    /// and the deadline again). The pipe is emptied and the pending set
    /// looked at before the poll, as [`wait_readable`] does.
    /// s254 (#818, `[os.signal.wait.write]`): `write[i]` asks whether
    /// `files[i]` takes a write (`POLLOUT`; select's write set) — the
    /// runtime's `wait_many`, mirrored.
    #[cfg(unix)]
    pub(super) fn wait_readable_many(
        files: &[std::fs::File],
        write: &[bool],
        set: i64,
        timeout_ms: i32,
    ) -> Result<Option<usize>, &'static str> {
        use std::os::fd::AsRawFd as _;
        let r = wake_pipe()?;
        let mut buf = [0u8; 16];
        // SAFETY: our own nonblocking pipe; emptied, it answers EAGAIN.
        while unsafe { libc::read(r, buf.as_mut_ptr().cast(), buf.len()) } > 0 {}
        if PENDING.load(Ordering::SeqCst) & set != 0 {
            return Ok(None);
        }
        let mut fds: Vec<libc::pollfd> = files
            .iter()
            .map(|f| f.as_raw_fd())
            .zip(write.iter().copied())
            .chain(std::iter::once((r, false)))
            .map(|(fd, w)| libc::pollfd {
                fd,
                events: if w { libc::POLLOUT } else { libc::POLLIN },
                revents: 0,
            })
            .collect();
        let n = fds.len();
        if !look(&mut fds, timeout_ms)? {
            return Ok(None);
        }
        if fds[..n - 1].iter().all(|p| p.revents & libc::POLLNVAL == 0) {
            return Ok(fds[..n - 1].iter().position(|p| p.revents != 0));
        }
        // macOS answers POLLNVAL for a terminal opened by path; `select(2)`
        // on it works — the runtime's `wait_many`, mirrored.
        let limit = libc::FD_SETSIZE as i64;
        if fds.iter().any(|p| i64::from(p.fd) >= limit) {
            return Err("io");
        }
        // SAFETY: a zeroed fd_set filled by FD_ZERO/FD_SET with
        // descriptors under FD_SETSIZE; a timeval or none.
        unsafe {
            let mut sel: libc::fd_set = std::mem::zeroed();
            let mut wsel: libc::fd_set = std::mem::zeroed();
            libc::FD_ZERO(&mut sel);
            libc::FD_ZERO(&mut wsel);
            let mut top = 0;
            for p in &fds {
                if p.events == libc::POLLOUT {
                    libc::FD_SET(p.fd, &mut wsel);
                } else {
                    libc::FD_SET(p.fd, &mut sel);
                }
                top = top.max(p.fd);
            }
            #[allow(clippy::useless_conversion)]
            let mut tv = libc::timeval {
                tv_sec: (timeout_ms.max(0) / 1000).into(),
                tv_usec: ((timeout_ms.max(0) % 1000) * 1000).into(),
            };
            let tvp = if timeout_ms < 0 {
                std::ptr::null_mut()
            } else {
                &raw mut tv
            };
            let got = libc::select(top + 1, &mut sel, &mut wsel, std::ptr::null_mut(), tvp);
            if got < 0 {
                let e = std::io::Error::last_os_error().raw_os_error();
                if e == Some(libc::EINTR) || e == Some(libc::EAGAIN) {
                    return Ok(None);
                }
                return Err("io");
            }
            Ok(fds[..n - 1].iter().position(|p| {
                if p.events == libc::POLLOUT {
                    libc::FD_ISSET(p.fd, &wsel)
                } else {
                    libc::FD_ISSET(p.fd, &sel)
                }
            }))
        }
    }
    /// wolf-lang#1484: whether a read of `raw` can meet an end that macOS's
    /// `poll(2)` does not report — a named FIFO (an anonymous pipe is on no
    /// device). The runtime's `ready::end_unseen_by_poll`, mirrored.
    #[cfg(target_os = "macos")]
    fn end_unseen_by_poll(raw: libc::c_int) -> bool {
        // SAFETY: a zeroed stat filled by fstat on a live descriptor.
        unsafe {
            let mut st: libc::stat = std::mem::zeroed();
            libc::fstat(raw, &mut st) == 0
                && st.st_mode & libc::S_IFMT == libc::S_IFIFO
                && st.st_dev != 0
        }
    }

    /// For a list that reads a named FIFO on macOS: `select(2)` over `fds`,
    /// past `FD_SETSIZE` too (the variant `_DARWIN_UNLIMITED_SELECT` names),
    /// then one `poll(2)` that does not park, and in each `revents` what
    /// either saw. `false`: no such FIFO, and nothing was asked; elsewhere
    /// always. `Err` is the errno. The runtime's `ready::select_then_poll`,
    /// mirrored.
    #[cfg(target_os = "macos")]
    fn looked_past_poll(fds: &mut [libc::pollfd], timeout_ms: i32) -> Result<bool, i32> {
        if !fds
            .iter()
            .any(|p| p.events & libc::POLLIN != 0 && end_unseen_by_poll(p.fd))
        {
            return Ok(false);
        }
        unsafe extern "C" {
            #[link_name = "select$DARWIN_EXTSN"]
            fn select(
                nfds: libc::c_int,
                read: *mut libc::fd_set,
                write: *mut libc::fd_set,
                error: *mut libc::fd_set,
                timeout: *mut libc::timeval,
            ) -> libc::c_int;
        }
        // An `fd_set` is 32-bit words, descriptor `d` bit `d % 32` of word
        // `d / 32`.
        let at = |fd: libc::c_int| (fd as usize / 32, 1u32 << (fd % 32));
        let top = fds.iter().map(|p| p.fd).max().unwrap_or(0);
        let mut rs = vec![0u32; at(top).0 + 1];
        let mut ws = rs.clone();
        for p in fds.iter() {
            let (word, bit) = at(p.fd);
            if p.events & libc::POLLIN != 0 {
                rs[word] |= bit;
            }
            if p.events & libc::POLLOUT != 0 {
                ws[word] |= bit;
            }
        }
        let mut tv = libc::timeval {
            tv_sec: (timeout_ms.max(0) / 1000).into(),
            tv_usec: (timeout_ms.max(0) % 1000) * 1000,
        };
        let tvp = if timeout_ms < 0 {
            std::ptr::null_mut()
        } else {
            &raw mut tv
        };
        // SAFETY: both sets hold a bit for every descriptor up to `top`; a
        // timeval or none.
        let got = unsafe {
            select(
                top + 1,
                rs.as_mut_ptr().cast(),
                ws.as_mut_ptr().cast(),
                std::ptr::null_mut(),
                tvp,
            )
        };
        let errno = || {
            std::io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(libc::EIO)
        };
        if got < 0 {
            return Err(errno());
        }
        // SAFETY: `fds.len()` live pollfds.
        if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, 0) } < 0 {
            return Err(errno());
        }
        for p in fds.iter_mut() {
            let (word, bit) = at(p.fd);
            let mut seen = 0;
            if rs[word] & bit != 0 {
                seen |= libc::POLLIN;
            }
            if ws[word] & bit != 0 {
                seen |= libc::POLLOUT;
            }
            // Where poll refuses the descriptor, what select saw alone.
            p.revents = if p.revents & libc::POLLNVAL != 0 {
                seen
            } else {
                p.revents | seen
            };
        }
        Ok(true)
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    fn looked_past_poll(_fds: &mut [libc::pollfd], _timeout_ms: i32) -> Result<bool, i32> {
        Ok(false)
    }

    /// One look over `fds`: [`looked_past_poll`], else `poll(2)`. `false`: an
    /// interruption, and the caller looks again.
    #[cfg(unix)]
    fn look(fds: &mut [libc::pollfd], timeout_ms: i32) -> Result<bool, &'static str> {
        let e = match looked_past_poll(fds, timeout_ms) {
            Ok(true) => return Ok(true),
            Ok(false) => {
                // SAFETY: `fds.len()` live pollfds.
                let got =
                    unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout_ms) };
                if got >= 0 {
                    return Ok(true);
                }
                std::io::Error::last_os_error()
                    .raw_os_error()
                    .unwrap_or(libc::EIO)
            }
            Err(e) => e,
        };
        if e == libc::EINTR || e == libc::EAGAIN {
            Ok(false)
        } else {
            Err("io")
        }
    }

    /// s290 (`[os.ready.wait]`): one look over `fds` (each with its
    /// events) and, when `set` is not 0, the wake pipe — `Some` every fd's
    /// revents when one had any, `None` a wake, a pending meaning of `set`,
    /// an interruption or the timeout. The runtime's `ready::poll_many`,
    /// mirrored: where the host's poll refuses a descriptor (POLLNVAL),
    /// `select(2)`, read and write alone. On macOS a list that reads a FIFO
    /// parks in `select(2)` ([`looked_past_poll`], wolf-lang#1484).
    #[cfg(unix)]
    pub(super) fn wait_ready_many(
        fds: &[(libc::c_int, libc::c_short)],
        set: i64,
        timeout_ms: i32,
    ) -> Result<Option<Vec<libc::c_short>>, &'static str> {
        let mut all: Vec<libc::pollfd> = fds
            .iter()
            .map(|&(fd, events)| libc::pollfd {
                fd,
                events,
                revents: 0,
            })
            .collect();
        if set != 0 {
            let r = wake_pipe()?;
            let mut buf = [0u8; 16];
            // SAFETY: our own nonblocking pipe; emptied, it answers EAGAIN.
            while unsafe { libc::read(r, buf.as_mut_ptr().cast(), buf.len()) } > 0 {}
            if PENDING.load(Ordering::SeqCst) & set != 0 {
                return Ok(None);
            }
            all.push(libc::pollfd {
                fd: r,
                events: libc::POLLIN,
                revents: 0,
            });
        }
        let n = fds.len();
        if !look(&mut all, timeout_ms)? {
            return Ok(None);
        }
        let re: Vec<libc::c_short> = if all.iter().all(|p| p.revents & libc::POLLNVAL == 0) {
            all[..n].iter().map(|p| p.revents).collect()
        } else {
            if all
                .iter()
                .any(|p| i64::from(p.fd) >= libc::FD_SETSIZE as i64)
            {
                return Err("io");
            }
            // SAFETY: zeroed fd_sets filled by FD_ZERO/FD_SET with
            // descriptors under FD_SETSIZE; a timeval or none.
            unsafe {
                let mut rs: libc::fd_set = std::mem::zeroed();
                let mut ws: libc::fd_set = std::mem::zeroed();
                libc::FD_ZERO(&mut rs);
                libc::FD_ZERO(&mut ws);
                let mut top = 0;
                for p in &all {
                    if p.events & libc::POLLIN != 0 {
                        libc::FD_SET(p.fd, &mut rs);
                    }
                    if p.events & libc::POLLOUT != 0 {
                        libc::FD_SET(p.fd, &mut ws);
                    }
                    top = top.max(p.fd);
                }
                #[allow(clippy::useless_conversion)]
                let mut tv = libc::timeval {
                    tv_sec: (timeout_ms.max(0) / 1000).into(),
                    tv_usec: ((timeout_ms.max(0) % 1000) * 1000).into(),
                };
                let tvp = if timeout_ms < 0 {
                    std::ptr::null_mut()
                } else {
                    &raw mut tv
                };
                let got = libc::select(top + 1, &mut rs, &mut ws, std::ptr::null_mut(), tvp);
                if got < 0 {
                    let e = std::io::Error::last_os_error().raw_os_error();
                    if e == Some(libc::EINTR) || e == Some(libc::EAGAIN) {
                        return Ok(None);
                    }
                    return Err("io");
                }
                all[..n]
                    .iter()
                    .map(|p| {
                        let mut r = 0;
                        if p.events & libc::POLLIN != 0 && libc::FD_ISSET(p.fd, &rs) {
                            r |= libc::POLLIN;
                        }
                        if p.events & libc::POLLOUT != 0 && libc::FD_ISSET(p.fd, &ws) {
                            r |= libc::POLLOUT;
                        }
                        r
                    })
                    .collect()
            }
        };
        Ok(re.iter().any(|&r| r != 0).then_some(re))
    }

    #[cfg(not(unix))]
    pub(super) fn wait_readable_many(
        _files: &[std::fs::File],
        _write: &[bool],
        _set: i64,
        _timeout_ms: i32,
    ) -> Result<Option<usize>, &'static str> {
        Err("unsupported")
    }

    /// s242 (wolf-lang#680, `[os.signal.checked]`): a blocking
    /// `os_signal_wait` with no other task alive waits on the HOST for a
    /// set a listen armed there — `poll(2)` on the wake pipe alone, no
    /// timer, so an idle checked program makes no context switches. The
    /// pipe is made and emptied before the pending set is looked at, as
    /// [`wait_readable`] does.
    #[cfg(unix)]
    pub(super) fn wait_signal(set: i64) -> Result<Woke, &'static str> {
        let r = wake_pipe()?;
        let mut buf = [0u8; 16];
        // SAFETY: our own nonblocking pipe; emptied, it answers EAGAIN.
        while unsafe { libc::read(r, buf.as_mut_ptr().cast(), buf.len()) } > 0 {}
        if PENDING.load(Ordering::SeqCst) & set != 0 {
            return Ok(Woke::Signal);
        }
        let mut fds = [libc::pollfd {
            fd: r,
            events: libc::POLLIN,
            revents: 0,
        }];
        // SAFETY: one live pollfd; no timeout.
        let n = unsafe { libc::poll(fds.as_mut_ptr(), 1, -1) };
        if n < 0 {
            let e = std::io::Error::last_os_error().raw_os_error();
            if e == Some(libc::EINTR) || e == Some(libc::EAGAIN) {
                return Ok(Woke::Signal);
            }
            return Err("io");
        }
        Ok(Woke::Signal)
    }
    #[cfg(not(unix))]
    pub(super) fn wait_signal(_set: i64) -> Result<Woke, &'static str> {
        Err("unsupported")
    }

    /// The wake pipe's read end, made once (s234), nonblocking and
    /// close-on-exec at both ends before the write end is published.
    #[cfg(unix)]
    fn wake_pipe() -> Result<libc::c_int, &'static str> {
        let mut r = WAKE_R.load(Ordering::SeqCst);
        if r < 0 {
            let _making = WAKE_MAKING
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            r = WAKE_R.load(Ordering::SeqCst);
            if r < 0 {
                let mut fds = [0 as libc::c_int; 2];
                // SAFETY: a plain pipe; both ends made nonblocking and
                // close-on-exec before the write end is published.
                unsafe {
                    if libc::pipe(fds.as_mut_ptr()) != 0 {
                        // A process at its descriptor limit: `io` now,
                        // and the next wait asks again (s239).
                        return Err("io");
                    }
                    for &fd in &fds {
                        let fl = libc::fcntl(fd, libc::F_GETFL);
                        libc::fcntl(fd, libc::F_SETFL, fl | libc::O_NONBLOCK);
                        libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
                    }
                }
                WAKE_W.store(fds[1], Ordering::SeqCst);
                WAKE_R.store(fds[0], Ordering::SeqCst);
                r = fds[0];
            }
        }
        Ok(r)
    }

    /// [`wait_readable`]'s wait proper: `fd` and the wake pipe's read end
    /// `r`, already emptied and the pending set already looked at.
    #[cfg(unix)]
    fn wait_readable_on(
        fd: libc::c_int,
        r: libc::c_int,
        timeout_ms: i32,
    ) -> Result<Woke, &'static str> {
        let mut fds = [
            libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: r,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        if !look(&mut fds, timeout_ms)? {
            return Ok(Woke::Signal);
        }
        let (input, woke) = if fds[0].revents & libc::POLLNVAL == 0 {
            (fds[0].revents != 0, fds[1].revents != 0)
        } else {
            // macOS answers POLLNVAL for a terminal opened by path
            // (`/dev/tty`), measured; `select(2)` on it works — the
            // runtime's `wait_two`, mirrored.
            let limit = libc::FD_SETSIZE as i64;
            if i64::from(fd) >= limit || i64::from(r) >= limit {
                return Err("io");
            }
            // SAFETY: a zeroed fd_set filled by FD_ZERO/FD_SET with two
            // descriptors under FD_SETSIZE; a timeval or none.
            unsafe {
                let mut set: libc::fd_set = std::mem::zeroed();
                libc::FD_ZERO(&mut set);
                libc::FD_SET(fd, &mut set);
                libc::FD_SET(r, &mut set);
                // `suseconds_t` is i64 on linux and i32 on macOS: the conversion
                // is a no-op on one host and a widening on the other.
                #[allow(clippy::useless_conversion)]
                let mut tv = libc::timeval {
                    tv_sec: (timeout_ms.max(0) / 1000).into(),
                    tv_usec: ((timeout_ms.max(0) % 1000) * 1000).into(),
                };
                let tvp = if timeout_ms < 0 {
                    std::ptr::null_mut()
                } else {
                    &raw mut tv
                };
                let n = libc::select(
                    fd.max(r) + 1,
                    &mut set,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    tvp,
                );
                if n < 0 {
                    let e = std::io::Error::last_os_error().raw_os_error();
                    if e == Some(libc::EINTR) || e == Some(libc::EAGAIN) {
                        return Ok(Woke::Signal);
                    }
                    return Err("io");
                }
                (libc::FD_ISSET(fd, &set), libc::FD_ISSET(r, &set))
            }
        };
        if input {
            return Ok(Woke::Ready);
        }
        if woke {
            return Ok(Woke::Signal);
        }
        Ok(Woke::Timeout)
    }
    #[cfg(not(unix))]
    pub(super) fn wait_readable(
        _f: &std::fs::File,
        _set: i64,
        _timeout_ms: i32,
    ) -> Result<Woke, &'static str> {
        Err("unsupported")
    }

    /// The signal numbers of a meaning set, for a child's hook.
    pub(super) fn signals_of(set: i64) -> [i32; 20] {
        let mut out = [0i32; 20];
        #[cfg(unix)]
        for (i, slot) in out.iter_mut().enumerate() {
            if set & (1 << i) != 0 {
                *slot = sig_of(1 << i).unwrap_or(0);
            }
        }
        #[cfg(not(unix))]
        let _ = set;
        out
    }

    /// Arm the handler for every meaning in `set` and unblock its
    /// signal on this thread (s188's rule, on the machine's one thread).
    /// windows: the in-machine model only (the console handler is
    /// `wolf_rt`'s); a terminal or child meaning there is `io`.
    pub(super) fn arm(set: i64) -> Result<(), ()> {
        #[cfg(unix)]
        for i in 0..20 {
            let bit = 1i64 << i;
            if set & bit == 0 {
                continue;
            }
            let sig = sig_of(bit).ok_or(())?;
            // SAFETY: a static handler that only does an atomic or.
            unsafe {
                let mut sa: libc::sigaction = std::mem::zeroed();
                sa.sa_sigaction = handler as extern "C" fn(libc::c_int) as usize;
                libc::sigemptyset(&mut sa.sa_mask);
                sa.sa_flags = libc::SA_RESTART;
                if libc::sigaction(sig, &sa, std::ptr::null_mut()) != 0 {
                    return Err(());
                }
                let mut m: libc::sigset_t = std::mem::zeroed();
                libc::sigemptyset(&mut m);
                libc::sigaddset(&mut m, sig);
                libc::pthread_sigmask(libc::SIG_UNBLOCK, &m, std::ptr::null_mut());
            }
        }
        #[cfg(not(unix))]
        if set & !15 != 0 {
            return Err(());
        }
        Ok(())
    }

    /// s232 (#691): let every pending signal of an armed meaning be
    /// delivered on this thread before a poll or wait looks — POSIX
    /// `pthread_sigmask` delivers at least one pending unblocked signal
    /// before it returns; repeated until a round sets no new bit.
    pub(super) fn settle(set: i64) {
        #[cfg(unix)]
        // SAFETY: this thread's own mask, put back exactly as found.
        unsafe {
            let mut m: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut m);
            let mut any = false;
            for i in 0..20 {
                if set & (1 << i) != 0
                    && let Some(sig) = sig_of(1 << i)
                {
                    libc::sigaddset(&mut m, sig);
                    any = true;
                }
            }
            if !any {
                return;
            }
            // As the runtime's settle: a call that leaves the mask as it
            // was delivers nothing (measured on linux), so block, then
            // unblock — the change delivers a pending one — then put the
            // mask back.
            for _ in 0..64 {
                let before = PENDING.load(Ordering::SeqCst);
                let mut old: libc::sigset_t = std::mem::zeroed();
                libc::pthread_sigmask(libc::SIG_BLOCK, &m, &mut old);
                libc::pthread_sigmask(libc::SIG_UNBLOCK, &m, std::ptr::null_mut());
                libc::pthread_sigmask(libc::SIG_SETMASK, &old, std::ptr::null_mut());
                if PENDING.load(Ordering::SeqCst) == before {
                    break;
                }
            }
        }
        #[cfg(not(unix))]
        let _ = set;
    }

    /// The lowest pending meaning in `set`, cleared; `None` for none.
    pub(super) fn take(set: i64) -> Option<i64> {
        loop {
            let cur = PENDING.load(Ordering::SeqCst);
            let hit = cur & set;
            if hit == 0 {
                return None;
            }
            let bit = hit & hit.wrapping_neg();
            if PENDING
                .compare_exchange(cur, cur & !bit, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                return Some(bit);
            }
        }
    }

    /// s246: what `os_signal_ignore_one` / `os_signal_default_one` set.
    pub(super) enum DispOne {
        /// A listenable meaning's signal: this bit's disposition is set.
        Meaning(i64),
        /// Another signal of the host's: its disposition is set.
        Signal,
        /// `SIGSEGV` or `SIGBUS`: nothing set (the caller refuses).
        Fault,
    }

    /// s246 (#783): `SIG_IGN` or `SIG_DFL` for one host signal (shape
    /// checked by the caller, `KILL` and `STOP` excluded) — through the
    /// set call's path when a listenable meaning has that number; the
    /// fault signals are left alone. windows `unsupported`.
    pub(super) fn disp_one(sig: i32, ignore: bool) -> Result<DispOne, &'static str> {
        #[cfg(unix)]
        {
            if sig == libc::SIGKILL || sig == libc::SIGSTOP {
                return Err("invalid");
            }
            if sig == libc::SIGSEGV || sig == libc::SIGBUS {
                return Ok(DispOne::Fault);
            }
            if let Some(bit) = (0..20).map(|i| 1i64 << i).find(|&b| sig_of(b) == Some(sig)) {
                set_disp(bit, ignore)?;
                return Ok(DispOne::Meaning(bit));
            }
            // SAFETY: a zeroed sigaction with a constant disposition.
            unsafe {
                let mut sa: libc::sigaction = std::mem::zeroed();
                sa.sa_sigaction = if ignore { libc::SIG_IGN } else { libc::SIG_DFL };
                libc::sigemptyset(&mut sa.sa_mask);
                if libc::sigaction(sig, &sa, std::ptr::null_mut()) != 0 {
                    return Err("io");
                }
            }
            Ok(DispOne::Signal)
        }
        #[cfg(not(unix))]
        {
            let _ = (sig, ignore);
            Err("unsupported")
        }
    }

    /// `SIG_IGN` or `SIG_DFL` for every meaning in `set` (validated by
    /// the caller); windows `unsupported`.
    pub(super) fn set_disp(set: i64, ignore: bool) -> Result<(), &'static str> {
        #[cfg(unix)]
        {
            for i in 0..20 {
                let bit = 1i64 << i;
                if set & bit == 0 {
                    continue;
                }
                let sig = sig_of(bit).ok_or("io")?;
                // SAFETY: a zeroed sigaction with a constant disposition.
                unsafe {
                    let mut sa: libc::sigaction = std::mem::zeroed();
                    sa.sa_sigaction = if ignore { libc::SIG_IGN } else { libc::SIG_DFL };
                    libc::sigemptyset(&mut sa.sa_mask);
                    if libc::sigaction(sig, &sa, std::ptr::null_mut()) != 0 {
                        return Err("io");
                    }
                }
            }
            Ok(())
        }
        #[cfg(not(unix))]
        {
            let _ = (set, ignore);
            Err("unsupported")
        }
    }

    /// s232 (#681): the listenable meanings the host ignores now —
    /// except `BROKEN_PIPE` while `pipe_from_record`, which is answered
    /// from what the `wolf` process inherited (when it was recorded).
    /// windows `unsupported`.
    pub(super) fn ignored(pipe_from_record: bool) -> Result<i64, &'static str> {
        #[cfg(unix)]
        {
            let mut out = 0;
            for i in 0..20 {
                let bit = 1i64 << i;
                let Some(sig) = sig_of(bit) else { continue };
                if bit == 2048 && pipe_from_record {
                    // Unrecorded (a host that is not the `wolf` binary,
                    // such as a test harness) reads as the default,
                    // what a shell starts a program with.
                    if INHERITED_PIPE.load(Ordering::SeqCst) == 1 {
                        out |= bit;
                    }
                    continue;
                }
                // SAFETY: a read-only sigaction query into a zeroed struct.
                unsafe {
                    let mut old: libc::sigaction = std::mem::zeroed();
                    if libc::sigaction(sig, std::ptr::null(), &mut old) == 0
                        && old.sa_sigaction == libc::SIG_IGN
                    {
                        out |= bit;
                    }
                }
            }
            Ok(out)
        }
        #[cfg(not(unix))]
        {
            let _ = pipe_from_record;
            Err("unsupported")
        }
    }

    /// s232 (#691): this thread's signal mask, saved by
    /// [`block_on_caller`] (a unit on windows).
    #[derive(Clone, Copy)]
    pub(super) struct Mask {
        #[cfg(unix)]
        old: libc::sigset_t,
    }

    /// Block the twenty catchable signals on the calling thread and
    /// return the mask it had.
    pub(super) fn block_on_caller() -> Mask {
        #[cfg(unix)]
        // SAFETY: zeroed sigsets filled by sigemptyset/sigaddset; this
        // thread's own mask.
        unsafe {
            let mut set: libc::sigset_t = std::mem::zeroed();
            let mut old: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            for i in 0..20 {
                if let Some(sig) = sig_of(1 << i) {
                    libc::sigaddset(&mut set, sig);
                }
            }
            libc::pthread_sigmask(libc::SIG_BLOCK, &set, &mut old);
            Mask { old }
        }
        #[cfg(not(unix))]
        Mask {}
    }

    /// The mask the process started with, when `route_to_machine` ran.
    static ROUTED: std::sync::OnceLock<Mask> = std::sync::OnceLock::new();

    /// Block the twenty on this thread, once, remembering the mask it
    /// had before.
    pub(super) fn route_to_machine() {
        let _ = ROUTED.get_or_init(block_on_caller);
    }

    /// The mask the machine's thread runs with: the process's own from
    /// before `route_to_machine`, else the caller's from before
    /// `block_on_caller`.
    pub(super) fn machine_mask(caller: Mask) -> Mask {
        ROUTED.get().copied().unwrap_or(caller)
    }

    /// Put `m` back as the calling thread's mask.
    pub(super) fn restore_here(m: Mask) {
        #[cfg(unix)]
        // SAFETY: a mask read by `block_on_caller`.
        unsafe {
            libc::pthread_sigmask(libc::SIG_SETMASK, &m.old, std::ptr::null_mut());
        }
        #[cfg(not(unix))]
        let _ = m;
    }

    /// s232 (`[os.signal.disp]`): whether the host ignores SIGPIPE now.
    pub(super) fn host_pipe_ignored() -> bool {
        #[cfg(unix)]
        // SAFETY: a read-only sigaction query into a zeroed struct.
        unsafe {
            let mut old: libc::sigaction = std::mem::zeroed();
            libc::sigaction(libc::SIGPIPE, std::ptr::null(), &mut old) == 0
                && old.sa_sigaction == libc::SIG_IGN
        }
        #[cfg(not(unix))]
        false
    }

    /// s232 (`[os.signal.disp]`, #423): a child of a program that ignores
    /// `BROKEN_PIPE` starts with it ignored — Rust's `Command` sets
    /// SIGPIPE back to the default in every child, so the child sets it
    /// ignored again, last, before it runs.
    pub(super) fn keep_pipe_ignore(cmd: &mut std::process::Command, ignored: bool) {
        #[cfg(unix)]
        if ignored {
            use std::os::unix::process::CommandExt as _;
            // SAFETY: `signal` is async-signal-safe; constant arguments.
            unsafe {
                cmd.pre_exec(|| {
                    libc::signal(libc::SIGPIPE, libc::SIG_IGN);
                    Ok(())
                });
            }
        }
        #[cfg(not(unix))]
        let _ = (cmd, ignored);
    }

    /// s241 (#740, `[os.signal.host]`): the host's last signal number —
    /// `wolf_rt::signal`'s twin: linux the C library's `SIGRTMAX`, macOS
    /// 31, any other host not measured (`None`, answered `unsupported`).
    pub(super) fn last() -> Option<i64> {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            Some(i64::from(libc::SIGRTMAX()))
        }
        #[cfg(target_os = "macos")]
        {
            Some(31)
        }
        #[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos")))]
        {
            None
        }
    }

    /// s253 (#812, `[os.signal.host.reserved]`): `wolf_rt::signal`'s twin —
    /// on linux the kernel's real-time signals from 32 up to the C
    /// library's first (`SIGRTMIN()`) are the C library's own; none
    /// elsewhere.
    /// s272 (#975): whether `sig` is one of the two fault meanings' signals
    /// (the `wolf` process's own stack guard's); none on windows.
    pub(super) fn is_fault(sig: i32) -> bool {
        #[cfg(unix)]
        {
            sig == libc::SIGSEGV || sig == libc::SIGBUS
        }
        #[cfg(not(unix))]
        {
            let _ = sig;
            false
        }
    }

    /// s272 (#975, `[os.signal.action.one]`): `sig`'s action read and never
    /// changed (`sigaction` with no new action) — 0 default, 1 ignored, 2
    /// another handler — `SIGPIPE` from the `wolf` process's inherited
    /// record while `pipe_from_record` (`ignored`'s rule); the host's
    /// refusal of the GET `io`, its number noted.
    pub(super) fn action_one(sig: i32, pipe_from_record: bool) -> Result<i64, &'static str> {
        #[cfg(unix)]
        {
            if sig == libc::SIGPIPE && pipe_from_record {
                return Ok(i64::from(INHERITED_PIPE.load(Ordering::SeqCst) == 1));
            }
            // SAFETY: a read-only sigaction query into a zeroed struct.
            unsafe {
                let mut old: libc::sigaction = std::mem::zeroed();
                if libc::sigaction(sig, std::ptr::null(), &mut old) != 0 {
                    super::fs_host_error(&std::io::Error::last_os_error());
                    return Err("io");
                }
                Ok(if old.sa_sigaction == libc::SIG_DFL {
                    0
                } else if old.sa_sigaction == libc::SIG_IGN {
                    1
                } else {
                    2
                })
            }
        }
        #[cfg(not(unix))]
        {
            let _ = (sig, pipe_from_record);
            Err("unsupported")
        }
    }

    pub(super) fn reserved(sig: i32) -> bool {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            (32..libc::SIGRTMIN()).contains(&sig)
        }
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        {
            let _ = sig;
            false
        }
    }

    /// s241: the C library's real-time range, (0, 0) on macOS.
    pub(super) fn realtime() -> Option<(i64, i64)> {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            Some((i64::from(libc::SIGRTMIN()), i64::from(libc::SIGRTMAX())))
        }
        #[cfg(target_os = "macos")]
        {
            Some((0, 0))
        }
        #[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos")))]
        {
            None
        }
    }

    /// s241 (`[os.signal.send]`, `[os.signal.host]`): the host signal a
    /// sending call's (or the text's) meaning names, as the runtime
    /// decides it — 0 (when `zero` allows), one bit of the table, or `-N`
    /// with `1 <= N <=` [`last`]; anything else `invalid`. Windows, which
    /// has no numbers, takes any `-N` past the shape and answers the
    /// call `unsupported`.
    pub(super) fn host_signal(m: i64, zero: bool) -> Result<i32, &'static str> {
        if m == 0 {
            return if zero { Ok(0) } else { Err("invalid") };
        }
        #[cfg(unix)]
        {
            if m < 0 {
                let Some(last) = last() else {
                    return Err("invalid");
                };
                return match m.checked_neg() {
                    Some(n) if (1..=last).contains(&n) => {
                        Ok(i32::try_from(n).expect("a signal number"))
                    }
                    _ => Err("invalid"),
                };
            }
            if !super::sig_one_sendable(m) {
                return Err("invalid");
            }
            sig_of(m).ok_or("invalid")
        }
        #[cfg(not(unix))]
        {
            if m < 0 || super::sig_one_sendable(m) {
                Err("unsupported")
            } else {
                Err("invalid")
            }
        }
    }

    /// s232 (#141), s241: `kill(target, sig)` — a pid above 0, `-pgid`
    /// for a group, -1 for every process (the caller has checked the
    /// shape and resolved the signal); the host's answer as a row.
    pub(super) fn kill(target: i64, sig: i32) -> Result<(), &'static str> {
        #[cfg(unix)]
        {
            let Ok(p) = libc::pid_t::try_from(target) else {
                return Err("invalid");
            };
            // SAFETY: kill with a target and a signal the caller checked.
            if unsafe { libc::kill(p, sig) } == 0 {
                return Ok(());
            }
            Err(match std::io::Error::last_os_error().raw_os_error() {
                Some(libc::ESRCH) => "not_found",
                Some(libc::EPERM) => "denied",
                Some(libc::EINVAL) => "invalid",
                _ => "io",
            })
        }
        #[cfg(not(unix))]
        {
            let _ = (target, sig);
            Err("unsupported")
        }
    }

    /// s241 (#741, `[os.signal.text]`): the C library's `strsignal`
    /// words, read with the C locale set on this thread (`uselocale`),
    /// serialized and copied out — the runtime's twin (s246, #787: 0 is
    /// signal 0, `strsignal(0)`'s words).
    pub(super) fn text(m: i64) -> Result<String, &'static str> {
        let sig = host_signal(m, true)?;
        #[cfg(unix)]
        {
            static READ: std::sync::Mutex<()> = std::sync::Mutex::new(());
            let _one = READ
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // SAFETY: a locale made from "C", on this thread only for the
            // read and put back; the text copied before the lock goes.
            // newlocale(3): with a null base, every category absent from
            // the mask uses POSIX (equivalent to C). A zero mask therefore
            // makes the whole C locale without libc-specific mask bindings.
            unsafe {
                let c_locale = libc::newlocale(0, c"C".as_ptr(), std::ptr::null_mut());
                let before = if c_locale.is_null() {
                    std::ptr::null_mut()
                } else {
                    libc::uselocale(c_locale)
                };
                let p = libc::strsignal(sig);
                let out = if p.is_null() {
                    String::new()
                } else {
                    std::ffi::CStr::from_ptr(p).to_string_lossy().into_owned()
                };
                if !c_locale.is_null() {
                    libc::uselocale(before);
                    libc::freelocale(c_locale);
                }
                Ok(out)
            }
        }
        #[cfg(not(unix))]
        {
            let _ = sig;
            Err("unsupported")
        }
    }

    /// s232: the host's number for one meaning (shape checked by the
    /// caller); windows `unsupported`.
    pub(super) fn number(m: i64) -> Result<i64, &'static str> {
        #[cfg(unix)]
        {
            sig_of(m).map(i64::from).ok_or("invalid")
        }
        #[cfg(not(unix))]
        {
            let _ = m;
            Err("unsupported")
        }
    }
}

/// s277 (wolf-lang#707, #1029, #1030, #1031, #1033; `[os.fs.at]`): the
/// descriptor walk's host calls — `wolf_rt::fs_at`'s twins (D15 keeps the
/// runtime out of this crate's graph), so the checked machine makes the
/// calls the compiled tiers make, word for word, on its own handles. A name
/// is relative to the handle, never to the machine's working directory.
mod checked_at {
    /// An empty name or an absolute one (a leading `/`), on every host: the
    /// `invalid` row, before the host.
    pub(super) fn name_ok(name: &str) -> bool {
        !name.is_empty() && !name.starts_with('/')
    }

    /// One open word with its two flags decoded (mode, no-follow,
    /// directory); `None` is `invalid` — `wolf_rt::fs_at::open_word`.
    pub(super) fn open_word(open: i64) -> Option<(i64, bool, bool)> {
        let nofollow = open & super::FS_NOFOLLOW != 0;
        let directory = open & super::FS_DIRECTORY != 0;
        let mode = open & !(super::FS_NOFOLLOW | super::FS_DIRECTORY);
        if !(0..=5).contains(&mode) {
            return None;
        }
        if directory && mode != 0 && mode != 5 {
            return None;
        }
        Some((mode, nofollow, directory))
    }

    /// Is `e` the family's `invalid` at a handle: `ENOTDIR` or `ELOOP`?
    pub(super) fn not_dir_or_loop(e: &std::io::Error) -> bool {
        #[cfg(unix)]
        {
            matches!(e.raw_os_error(), Some(libc::ENOTDIR | libc::ELOOP))
        }
        #[cfg(not(unix))]
        {
            let _ = e;
            false
        }
    }

    #[cfg(unix)]
    fn rc_of(rc: libc::c_int) -> std::io::Result<()> {
        if rc == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }

    /// `openat(2)` of a decoded open word, close-on-exec.
    #[cfg(unix)]
    pub(super) fn open_at(
        dirfd: libc::c_int,
        name: &std::ffi::CStr,
        word: (i64, bool, bool),
        perm: i64,
    ) -> std::io::Result<std::fs::File> {
        use std::os::fd::FromRawFd as _;
        let (mode, nofollow, directory) = word;
        let mut f = match mode {
            0 => libc::O_RDONLY,
            1 => libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC,
            2 => libc::O_WRONLY | libc::O_APPEND | libc::O_CREAT,
            3 => libc::O_RDWR | libc::O_CREAT,
            4 => libc::O_RDWR | libc::O_CREAT | libc::O_EXCL,
            _ => libc::O_RDONLY | libc::O_NONBLOCK,
        };
        f |= libc::O_CLOEXEC;
        if nofollow {
            f |= libc::O_NOFOLLOW;
        }
        if directory {
            f |= libc::O_DIRECTORY;
        }
        // SAFETY: a live descriptor and a NUL-terminated name.
        let raw = unsafe { libc::openat(dirfd, name.as_ptr(), f, perm as libc::c_uint) };
        if raw < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: the descriptor the host just answered, owned from here.
        Ok(unsafe { std::fs::File::from_raw_fd(raw) })
    }

    /// One stat's words, before they are a record.
    #[cfg(unix)]
    pub(super) struct Words {
        pub(super) mode: libc::mode_t,
        size: i64,
        nlink: i64,
        uid: i64,
        gid: i64,
        blocks: i64,
        dev: i64,
        ino: i64,
        rdev: i64,
        atime: (i64, i64),
        mtime: (i64, i64),
        ctime: (i64, i64),
        btime: Option<(i64, i64)>,
    }

    /// wolf-std#156 (`[os.fs.component]`): a stat's kind and identity, the
    /// record's words 0, 9 and 10 — `wolf_rt::fs_at::Words::identity`.
    #[cfg(unix)]
    impl Words {
        pub(super) fn identity(&self) -> (i64, i64, i64) {
            (kind_of_mode(self.mode), self.dev, self.ino)
        }
    }

    /// Milliseconds from the epoch for a `timespec`, toward zero on either
    /// side — `fs_modified_ms`'s word.
    #[cfg(unix)]
    fn ms_of(sec: i64, nsec: i64) -> Option<i64> {
        let total = i128::from(sec) * 1_000_000_000 + i128::from(nsec);
        let ms = if total >= 0 {
            total / 1_000_000
        } else {
            -((-total) / 1_000_000)
        };
        i64::try_from(ms).ok()
    }

    /// The record's kind for `st_mode`'s type bits.
    #[cfg(unix)]
    pub(super) fn kind_of_mode(mode: libc::mode_t) -> i64 {
        match mode & libc::S_IFMT {
            libc::S_IFREG => 0,
            libc::S_IFDIR => 1,
            libc::S_IFLNK => 3,
            libc::S_IFIFO => 4,
            libc::S_IFSOCK => 5,
            libc::S_IFCHR => 6,
            libc::S_IFBLK => 7,
            _ => 2,
        }
    }

    /// `[os.fs.stat]`'s twenty words — `fs_stat_record`'s, from the host's
    /// integers; `None` a time outside `i64` milliseconds (`io`).
    #[cfg(unix)]
    pub(super) fn record_of(w: &Words) -> Option<Vec<i64>> {
        let mut r = vec![0i64; 20];
        r[0] = kind_of_mode(w.mode);
        r[1] = w.size;
        r[2] = ms_of(w.mtime.0, w.mtime.1)?;
        r[4] = i64::from(w.mode & 0o7777);
        r[5] = w.nlink;
        r[6] = w.uid;
        r[7] = w.gid;
        r[8] = w.blocks;
        r[9] = w.dev;
        r[10] = w.ino;
        r[11] = w.rdev;
        (r[12], r[13]) = w.atime;
        (r[14], r[15]) = w.mtime;
        (r[16], r[17]) = w.ctime;
        let mut have: i64 = (1 << 18) - 1;
        if let Some((bs, bn)) = w.btime {
            r[18] = bs;
            r[19] = bn;
            have |= (1 << 18) | (1 << 19);
        }
        r[3] = have;
        Some(r)
    }

    /// One `fstatat(2)`; the birth time where the host's `stat` has one.
    #[cfg(unix)]
    pub(super) fn fstatat_words(
        dirfd: libc::c_int,
        name: &std::ffi::CStr,
        follow: bool,
    ) -> std::io::Result<Words> {
        // SAFETY: `stat` is plain integers; all-zero is a valid value.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        let flags = if follow { 0 } else { libc::AT_SYMLINK_NOFOLLOW };
        // SAFETY: a live descriptor, a NUL-terminated name, a writable stat.
        rc_of(unsafe { libc::fstatat(dirfd, name.as_ptr(), &mut st, flags) })?;
        #[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
        let btime = Some((st.st_birthtime as i64, st.st_birthtime_nsec as i64));
        #[cfg(not(any(target_os = "macos", target_os = "ios", target_os = "freebsd")))]
        let btime = None;
        Ok(Words {
            mode: st.st_mode,
            size: st.st_size as i64,
            nlink: st.st_nlink as i64,
            uid: i64::from(st.st_uid),
            gid: i64::from(st.st_gid),
            blocks: st.st_blocks as i64,
            dev: st.st_dev as i64,
            ino: st.st_ino as i64,
            rdev: st.st_rdev as i64,
            atime: (st.st_atime as i64, st.st_atime_nsec as i64),
            mtime: (st.st_mtime as i64, st.st_mtime_nsec as i64),
            ctime: (st.st_ctime as i64, st.st_ctime_nsec as i64),
            btime,
        })
    }

    /// linux's `statx(2)` record, laid out from the man page (the
    /// runtime's `Statx`).
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[repr(C)]
    #[derive(Default)]
    struct Statx {
        mask: u32,
        blksize: u32,
        attributes: u64,
        nlink: u32,
        uid: u32,
        gid: u32,
        mode: u16,
        pad0: u16,
        ino: u64,
        size: u64,
        blocks: u64,
        attributes_mask: u64,
        atime: StatxTime,
        btime: StatxTime,
        ctime: StatxTime,
        mtime: StatxTime,
        rdev_major: u32,
        rdev_minor: u32,
        dev_major: u32,
        dev_minor: u32,
        rest: [u64; 14],
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[repr(C)]
    #[derive(Default, Clone, Copy)]
    struct StatxTime {
        sec: i64,
        nsec: u32,
        pad: i32,
    }

    /// One `statx(2)` relative to `dirfd` (`fstatat(2)` where the kernel
    /// refuses it) — the runtime's `stat_words`.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    pub(super) fn stat_words(
        dirfd: libc::c_int,
        name: &std::ffi::CStr,
        follow: bool,
    ) -> std::io::Result<Words> {
        let mut x = Statx::default();
        let mut flags = libc::AT_NO_AUTOMOUNT;
        if !follow {
            flags |= libc::AT_SYMLINK_NOFOLLOW;
        }
        // SAFETY: a live descriptor, a NUL-terminated name and a 256-byte
        // writable record the kernel fills.
        let rc = unsafe {
            libc::syscall(
                libc::SYS_statx,
                dirfd,
                name.as_ptr(),
                flags,
                0x7ff_u32 | 0x800,
                &raw mut x,
            )
        };
        if rc != 0 {
            let e = std::io::Error::last_os_error();
            if matches!(e.raw_os_error(), Some(libc::ENOSYS | libc::EPERM)) {
                return fstatat_words(dirfd, name, follow);
            }
            return Err(e);
        }
        let t = |s: StatxTime| (s.sec, i64::from(s.nsec));
        Ok(Words {
            mode: libc::mode_t::from(x.mode),
            size: x.size as i64,
            nlink: i64::from(x.nlink),
            uid: i64::from(x.uid),
            gid: i64::from(x.gid),
            blocks: x.blocks as i64,
            dev: libc::makedev(x.dev_major, x.dev_minor) as i64,
            ino: x.ino as i64,
            rdev: libc::makedev(x.rdev_major, x.rdev_minor) as i64,
            atime: t(x.atime),
            mtime: t(x.mtime),
            ctime: t(x.ctime),
            btime: (x.mask & 0x800 != 0).then(|| t(x.btime)),
        })
    }

    #[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
    pub(super) fn stat_words(
        dirfd: libc::c_int,
        name: &std::ffi::CStr,
        follow: bool,
    ) -> std::io::Result<Words> {
        fstatat_words(dirfd, name, follow)
    }

    #[cfg(unix)]
    pub(super) fn unlink_at(
        dirfd: libc::c_int,
        name: &std::ffi::CStr,
        rmdir: bool,
    ) -> std::io::Result<()> {
        let flags = if rmdir { libc::AT_REMOVEDIR } else { 0 };
        // SAFETY: a live descriptor and a NUL-terminated name.
        rc_of(unsafe { libc::unlinkat(dirfd, name.as_ptr(), flags) })
    }

    #[cfg(unix)]
    pub(super) fn mkdir_at(
        dirfd: libc::c_int,
        name: &std::ffi::CStr,
        mode: i64,
    ) -> std::io::Result<()> {
        // SAFETY: a live descriptor and a NUL-terminated name.
        rc_of(unsafe { libc::mkdirat(dirfd, name.as_ptr(), mode as libc::mode_t) })
    }

    #[cfg(unix)]
    pub(super) fn symlink_at(
        target: &std::ffi::CStr,
        dirfd: libc::c_int,
        name: &std::ffi::CStr,
    ) -> std::io::Result<()> {
        // SAFETY: two NUL-terminated names and a live descriptor.
        rc_of(unsafe { libc::symlinkat(target.as_ptr(), dirfd, name.as_ptr()) })
    }

    #[cfg(unix)]
    pub(super) fn link_at(
        sfd: libc::c_int,
        src: &std::ffi::CStr,
        dfd: libc::c_int,
        dst: &std::ffi::CStr,
        follow: bool,
    ) -> std::io::Result<()> {
        let flags = if follow { libc::AT_SYMLINK_FOLLOW } else { 0 };
        // SAFETY: two live descriptors and two NUL-terminated names.
        rc_of(unsafe { libc::linkat(sfd, src.as_ptr(), dfd, dst.as_ptr(), flags) })
    }

    /// Clear `errno`, so `readdir(3)`'s end and its failure can be told apart.
    #[cfg(unix)]
    pub(super) fn errno_clear() {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        // SAFETY: the calling thread's own errno word.
        unsafe {
            *libc::__errno_location() = 0;
        }
        #[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
        // SAFETY: as above.
        unsafe {
            *libc::__error() = 0;
        }
    }

    /// The entries of the directory `d` (a duplicate of the held handle,
    /// owned and closed here), rewound first — the runtime's `list_held`.
    #[cfg(unix)]
    pub(super) fn list_held(d: std::fs::File) -> std::io::Result<Vec<Vec<u8>>> {
        use std::os::fd::IntoRawFd as _;
        let raw = d.into_raw_fd();
        // SAFETY: a descriptor this call owns; on success the stream owns it.
        let dp = unsafe { libc::fdopendir(raw) };
        if dp.is_null() {
            let e = std::io::Error::last_os_error();
            // SAFETY: still ours: fdopendir failed.
            unsafe { libc::close(raw) };
            return Err(e);
        }
        // SAFETY: a live stream.
        unsafe { libc::rewinddir(dp) };
        let mut rows = Vec::new();
        let result = loop {
            errno_clear();
            // SAFETY: a live stream.
            let ent = unsafe { libc::readdir(dp) };
            if ent.is_null() {
                let e = std::io::Error::last_os_error();
                if e.raw_os_error().unwrap_or(0) != 0 {
                    break Err(e);
                }
                break Ok(());
            }
            // SAFETY: the entry the stream answered, valid until the next read.
            let (name, dtype) = unsafe {
                (
                    std::ffi::CStr::from_ptr((*ent).d_name.as_ptr())
                        .to_bytes()
                        .to_vec(),
                    (*ent).d_type,
                )
            };
            if name == b"." || name == b".." {
                continue;
            }
            let kind = match dtype {
                libc::DT_REG => 0,
                libc::DT_DIR => 1,
                libc::DT_LNK => 3,
                libc::DT_FIFO => 4,
                libc::DT_SOCK => 5,
                libc::DT_CHR => 6,
                libc::DT_BLK => 7,
                libc::DT_UNKNOWN => match std::ffi::CString::new(name.clone()) {
                    // SAFETY: the stream's own descriptor, live.
                    Ok(c) => fstatat_words(unsafe { libc::dirfd(dp) }, &c, false)
                        .map_or(2, |w| kind_of_mode(w.mode)),
                    Err(_) => 2,
                },
                _ => 2,
            };
            let mut row = Vec::with_capacity(name.len() + 1);
            row.push(kind as u8);
            row.extend_from_slice(&name);
            rows.push(row);
        };
        // SAFETY: the stream, closed once (its descriptor with it).
        unsafe { libc::closedir(dp) };
        result.map(|()| rows)
    }
}

/// wolf-std#156 (`[os.fs.cursor]`, `[os.fs.component]`): the bounded
/// inventory calls on the machine's own handles — `wolf_rt::fs_cursor`'s
/// twin, step for step: the same limits, the same live-cursor ceiling, the
/// same order of refusals.
mod checked_cursor {
    /// Cursors open at once; one more is `budget`.
    #[cfg(unix)]
    pub(super) const LIVE: usize = 64;
    /// The longest component, in bytes.
    const COMPONENT_MAX: usize = 255;
    /// The largest maximum a link read accepts.
    pub(super) const LINK_MAX: i64 = 65536;

    /// Is `name` exactly one component — `wolf_rt::fs_cursor::component_ok`.
    pub(super) fn component_ok(name: &[u8]) -> bool {
        !name.is_empty()
            && name.len() <= COMPONENT_MAX
            && name != b"."
            && name != b".."
            && !name.contains(&b'/')
            && !name.contains(&0)
    }

    /// The open word a component open accepts: `(nonblocking, directory)`,
    /// or `None` for `invalid`.
    pub(super) fn open_word(open: i64) -> Option<(bool, bool)> {
        let directory = open & super::FS_DIRECTORY != 0;
        match open & !(super::FS_NOFOLLOW | super::FS_DIRECTORY) {
            0 => Some((false, directory)),
            5 => Some((true, directory)),
            _ => None,
        }
    }

    /// Why a call refused: a tag the call decides (`invalid`, `changed`,
    /// `budget`; with the host's number when one caused it), or a host
    /// error mapped at a handle (`ENOTDIR`/`ELOOP` `invalid`) or plainly.
    #[cfg(unix)]
    pub(super) enum Refusal {
        Tag(&'static str, Option<std::io::Error>),
        At(std::io::Error),
        Plain(std::io::Error),
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) type Cursor = crate::fs_stream_host::Inventory;
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    pub(super) enum Cursor {}

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn host_error(e: crate::fs_stream_host::Failure) -> std::io::Error {
        if e.errno == 0 {
            std::io::Error::other(e.tag)
        } else {
            std::io::Error::from_raw_os_error(e.errno)
        }
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn open(fd: libc::c_int, limits: [i64; 4]) -> std::io::Result<Cursor> {
        crate::fs_stream_host::Directory::open_at(fd)
            .map(|d| d.into_inventory(limits))
            .map_err(host_error)
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn close(c: Cursor) -> std::io::Result<()> {
        c.close().map_err(host_error)
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn next(c: &mut Cursor) -> Result<Option<Vec<u8>>, Refusal> {
        use std::os::fd::AsRawFd;
        let fd = c.file().as_raw_fd();
        let name = match c.next_name() {
            Ok(Some(n)) => n,
            Ok(None) => return Ok(None),
            Err(e) => {
                return Err(Refusal::Tag(
                    e.tag,
                    if e.errno == 0 {
                        None
                    } else {
                        Some(host_error(e))
                    },
                ));
            }
        };
        let c_name =
            std::ffi::CString::new(name.as_slice()).map_err(|_| Refusal::Tag("io", None))?;
        let kind = super::checked_at::stat_words(fd, &c_name, false)
            .map_or(255u8, |w| w.identity().0 as u8);
        let mut row = Vec::new();
        row.try_reserve_exact(name.len() + 1)
            .map_err(|_| Refusal::Tag("io", None))?;
        row.push(kind);
        row.extend_from_slice(&name);
        Ok(Some(row))
    }

    /// The kind and identity of an open descriptor (`fstat`).
    #[cfg(unix)]
    fn identity_fd(fd: libc::c_int) -> std::io::Result<(i64, i64, i64)> {
        // SAFETY: `stat` is plain integers; all-zero is a valid value.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: a live descriptor and a writable stat.
        if unsafe { libc::fstat(fd, &mut st) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok((
            super::checked_at::kind_of_mode(st.st_mode),
            st.st_dev as i64,
            st.st_ino as i64,
        ))
    }

    /// One component opened for reading by identity —
    /// `wolf_rt::fs_cursor::__wolf_rt_fs_open_component`'s steps.
    #[cfg(unix)]
    pub(super) fn open_component(
        dirfd: libc::c_int,
        name: &std::ffi::CStr,
        word: (bool, bool),
        dev: i64,
        ino: i64,
    ) -> Result<std::fs::File, Refusal> {
        use std::os::fd::FromRawFd as _;
        let (nonblocking, directory) = word;
        let (kind, d0, i0) = super::checked_at::stat_words(dirfd, name, false)
            .map(|w| w.identity())
            .map_err(Refusal::At)?;
        if (kind != 0 && kind != 1) || (directory && kind != 1) {
            return Err(Refusal::Tag("invalid", None));
        }
        if (d0, i0) != (dev, ino) {
            return Err(Refusal::Tag("changed", None));
        }
        let mut flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
        if directory {
            flags |= libc::O_DIRECTORY;
        }
        // SAFETY: a live descriptor and a NUL-terminated name.
        let raw = unsafe { libc::openat(dirfd, name.as_ptr(), flags) };
        if raw < 0 {
            let e = std::io::Error::last_os_error();
            if matches!(e.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR)) {
                return Err(Refusal::Tag("changed", Some(e)));
            }
            return Err(Refusal::Plain(e));
        }
        // SAFETY: the descriptor the host just answered, owned from here.
        let file = unsafe { std::fs::File::from_raw_fd(raw) };
        let (k1, d1, i1) = identity_fd(raw).map_err(Refusal::Plain)?;
        if (d1, i1) != (dev, ino) || (k1 != 0 && k1 != 1) {
            return Err(Refusal::Tag("changed", None));
        }
        if !nonblocking {
            // SAFETY: a live descriptor; F_GETFL/F_SETFL take and return ints.
            let fl = unsafe { libc::fcntl(raw, libc::F_GETFL) };
            if fl < 0 || unsafe { libc::fcntl(raw, libc::F_SETFL, fl & !libc::O_NONBLOCK) } < 0 {
                return Err(Refusal::Plain(std::io::Error::last_os_error()));
            }
        }
        Ok(file)
    }

    /// A link's target under a maximum —
    /// `wolf_rt::fs_cursor::__wolf_rt_fs_read_link_component`'s steps.
    #[cfg(unix)]
    pub(super) fn read_link_component(
        dirfd: libc::c_int,
        name: &std::ffi::CStr,
        max: i64,
        dev: i64,
        ino: i64,
    ) -> Result<Vec<u8>, Refusal> {
        let (kind, d0, i0) = super::checked_at::stat_words(dirfd, name, false)
            .map(|w| w.identity())
            .map_err(Refusal::At)?;
        if kind != 3 {
            return Err(Refusal::Tag("invalid", None));
        }
        if (d0, i0) != (dev, ino) {
            return Err(Refusal::Tag("changed", None));
        }
        let cap = max as usize + 1;
        let mut buf = vec![0u8; cap];
        // SAFETY: a live descriptor, a NUL-terminated name, `cap` bytes.
        let n = unsafe { libc::readlinkat(dirfd, name.as_ptr(), buf.as_mut_ptr().cast(), cap) };
        if n < 0 {
            let e = std::io::Error::last_os_error();
            if e.raw_os_error() == Some(libc::EINVAL) {
                return Err(Refusal::Tag("changed", Some(e)));
            }
            return Err(Refusal::Plain(e));
        }
        match super::checked_at::stat_words(dirfd, name, false).map(|w| w.identity()) {
            Ok((3, d1, i1)) if (d1, i1) == (dev, ino) => {}
            Ok(_) => return Err(Refusal::Tag("changed", None)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(Refusal::Tag("changed", Some(e)));
            }
            Err(e) => return Err(Refusal::At(e)),
        }
        let n = n as usize;
        if n > max as usize {
            return Err(Refusal::Tag("budget", None));
        }
        buf.truncate(n);
        Ok(buf)
    }
}

/// s219 (`[os.term]`): the terminal calls on the host descriptor a
/// handle names. windows: `unsupported`.
/// s236 (wolf-lang#633, #701, #742): who the process runs as, a file's
/// owner and the drop — `wolf_rt::ids`'s twin, call for call and step
/// for step (`[os.proc.ids]`, `[os.proc.ids.set]`, `[os.fs.owner]`).
/// The drop's rule is the runtime's: an error only with the process
/// exactly as it was; anything between ends the process.
mod checked_ids {
    /// The largest id; one below the all-ones value every host call
    /// reads as "leave this id alone".
    const ID_MAX: i64 = 0xFFFF_FFFE;
    /// The most supplementary groups one drop takes (linux's limit).
    const GROUPS_MAX: usize = 65536;

    /// An owner word: `Some(None)` leaves the id, `Some(Some(id))` sets
    /// it, `None` is `invalid`.
    pub(super) fn owner_arg(v: i64) -> Option<Option<u32>> {
        match v {
            -1 => Some(None),
            0..=ID_MAX => Some(Some(v as u32)),
            _ => None,
        }
    }

    /// The drop's arguments: the two ids and the groups sorted with
    /// repeats dropped; `None` is `invalid`.
    pub(super) fn ids_shape(uid: i64, gid: i64, groups: &[i64]) -> Option<(u32, u32, Vec<u32>)> {
        let id = |v: i64| (0..=ID_MAX).contains(&v).then_some(v as u32);
        let (u, g) = (id(uid)?, id(gid)?);
        if groups.len() > GROUPS_MAX {
            return None;
        }
        let mut set = Vec::with_capacity(groups.len());
        for &x in groups {
            set.push(id(x)?);
        }
        set.sort_unstable();
        set.dedup();
        Some((u, g, set))
    }

    /// One of the four ids by its builtin's name; `None` on a host with
    /// no such ids.
    pub(super) fn id(name: &str) -> Option<i64> {
        #[cfg(unix)]
        {
            // SAFETY: the four take nothing and cannot fail.
            Some(i64::from(unsafe {
                match name {
                    "os_uid" => libc::getuid(),
                    "os_euid" => libc::geteuid(),
                    "os_gid" => libc::getgid(),
                    _ => libc::getegid(),
                }
            }))
        }
        #[cfg(not(unix))]
        {
            let _ = name;
            None
        }
    }

    /// `getgroups`, in the host's order; a list that grew between the
    /// two calls is asked again.
    pub(super) fn groups() -> Result<Vec<u32>, &'static str> {
        #[cfg(unix)]
        {
            for _ in 0..8 {
                // SAFETY: a zero size reads the count and writes nothing.
                let n = unsafe { libc::getgroups(0, std::ptr::null_mut()) };
                if n < 0 {
                    return Err("io");
                }
                let mut buf: Vec<libc::gid_t> = vec![0; n as usize + 8];
                // SAFETY: `buf` holds `buf.len()` writable ids.
                let m = unsafe { libc::getgroups(buf.len() as libc::c_int, buf.as_mut_ptr()) };
                if m >= 0 {
                    buf.truncate(m as usize);
                    return Ok(buf);
                }
                if std::io::Error::last_os_error().raw_os_error() != Some(libc::EINVAL) {
                    return Err("io");
                }
            }
            Err("io")
        }
        #[cfg(not(unix))]
        {
            Err("unsupported")
        }
    }

    /// Is `e` the host's `EINVAL` — an id with no mapping here, or a
    /// handle with no owner to change? The `invalid` row.
    #[cfg(unix)]
    pub(super) fn no_such_id(e: &std::io::Error) -> bool {
        e.raw_os_error() == Some(libc::EINVAL)
    }

    #[cfg(unix)]
    fn host_id(v: Option<u32>) -> u32 {
        v.unwrap_or(u32::MAX)
    }

    /// One `fchownat`.
    #[cfg(unix)]
    pub(super) fn set_owner(
        path: &str,
        uid: Option<u32>,
        gid: Option<u32>,
        follow: bool,
    ) -> std::io::Result<()> {
        let c = std::ffi::CString::new(path)
            .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
        let flags = if follow { 0 } else { libc::AT_SYMLINK_NOFOLLOW };
        // SAFETY: a NUL-terminated path; the ids are plain words.
        let rc = unsafe {
            libc::fchownat(
                libc::AT_FDCWD,
                c.as_ptr(),
                host_id(uid) as libc::uid_t,
                host_id(gid) as libc::gid_t,
                flags,
            )
        };
        if rc == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }

    /// One `fchown`.
    #[cfg(unix)]
    pub(super) fn set_owner_fd(
        f: &std::fs::File,
        uid: Option<u32>,
        gid: Option<u32>,
    ) -> std::io::Result<()> {
        use std::os::fd::AsRawFd as _;
        // SAFETY: `f` is open for the length of the call.
        let rc = unsafe {
            libc::fchown(
                f.as_raw_fd(),
                host_id(uid) as libc::uid_t,
                host_id(gid) as libc::gid_t,
            )
        };
        if rc == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }

    /// The drop on a host that has none: `unsupported`, by name.
    #[cfg(not(target_os = "linux"))]
    pub(super) fn drop_to(_uid: u32, _gid: u32, _groups: &[u32]) -> Result<(), &'static str> {
        Err("unsupported")
    }

    /// Everything the drop changes, as the host reads it back.
    #[cfg(target_os = "linux")]
    #[derive(Clone, Debug, PartialEq, Eq)]
    struct Ids {
        uid: [u32; 3],
        gid: [u32; 3],
        groups: Vec<u32>,
    }

    #[cfg(target_os = "linux")]
    impl Ids {
        fn read() -> Option<Ids> {
            let (mut r, mut e, mut s) = (0, 0, 0);
            // SAFETY: three writable ids.
            if unsafe { libc::getresuid(&mut r, &mut e, &mut s) } != 0 {
                return None;
            }
            let uid = [r, e, s];
            // SAFETY: three writable ids.
            if unsafe { libc::getresgid(&mut r, &mut e, &mut s) } != 0 {
                return None;
            }
            let mut groups = groups().ok()?;
            groups.sort_unstable();
            groups.dedup();
            Some(Ids {
                uid,
                gid: [r, e, s],
                groups,
            })
        }

        fn show(&self) -> String {
            format!(
                "uid {}/{}/{} gid {}/{}/{} groups {:?}",
                self.uid[0],
                self.uid[1],
                self.uid[2],
                self.gid[0],
                self.gid[1],
                self.gid[2],
                self.groups
            )
        }
    }

    #[cfg(target_os = "linux")]
    fn refusal() -> &'static str {
        match std::io::Error::last_os_error().raw_os_error() {
            Some(libc::EPERM) => "denied",
            Some(libc::EINVAL) => "invalid",
            _ => "io",
        }
    }

    #[cfg(target_os = "linux")]
    fn setgroups(gs: &[u32]) -> bool {
        // SAFETY: `gs.len()` readable ids.
        unsafe { libc::setgroups(gs.len(), gs.as_ptr()) == 0 }
    }

    #[cfg(target_os = "linux")]
    fn setresgid(g: [u32; 3]) -> bool {
        // SAFETY: plain words.
        unsafe { libc::setresgid(g[0], g[1], g[2]) == 0 }
    }

    #[cfg(target_os = "linux")]
    fn setresuid(u: [u32; 3]) -> bool {
        // SAFETY: plain words.
        unsafe { libc::setresuid(u[0], u[1], u[2]) == 0 }
    }

    /// The drop, `wolf_rt::ids::drop_to`'s steps: the groups, the group
    /// ids, the user ids; a later refusal put back and read back; the
    /// result read back and the old ids tried.
    #[cfg(target_os = "linux")]
    pub(super) fn drop_to(uid: u32, gid: u32, groups: &[u32]) -> Result<(), &'static str> {
        let Some(before) = Ids::read() else {
            return Err("io");
        };
        let want = Ids {
            uid: [uid; 3],
            gid: [gid; 3],
            groups: groups.to_vec(),
        };
        if !setgroups(groups) {
            return Err(refusal());
        }
        if !setresgid(want.gid) {
            let t = refusal();
            return put_back(&before, &want, "the group ids were refused", t);
        }
        if !setresuid(want.uid) {
            let t = refusal();
            return put_back(&before, &want, "the user ids were refused", t);
        }
        match Ids::read() {
            Some(after) if after == want => {}
            after => half_dropped(
                "the ids read back are not the ids asked for",
                &before,
                after.as_ref(),
                &want,
            ),
        }
        if uid != 0 {
            for (i, &old) in before.uid.iter().enumerate() {
                // SAFETY: plain words.
                if old != uid
                    && !before.uid[..i].contains(&old)
                    && unsafe { libc::seteuid(old) } == 0
                {
                    half_dropped(
                        "the user id it had can still be taken back",
                        &before,
                        Ids::read().as_ref(),
                        &want,
                    );
                }
            }
            for (i, &old) in before.gid.iter().enumerate() {
                // SAFETY: plain words.
                if old != gid
                    && !before.gid[..i].contains(&old)
                    && unsafe { libc::setegid(old) } == 0
                {
                    half_dropped(
                        "the group id it had can still be taken back",
                        &before,
                        Ids::read().as_ref(),
                        &want,
                    );
                }
            }
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    fn put_back(
        before: &Ids,
        want: &Ids,
        why: &'static str,
        t: &'static str,
    ) -> Result<(), &'static str> {
        // The read-back decides, not what the two calls answer.
        let _ = setresgid(before.gid);
        let _ = setgroups(&before.groups);
        let now = Ids::read();
        if now.as_ref() == Some(before) {
            return Err(t);
        }
        half_dropped(why, before, now.as_ref(), want)
    }

    /// One line on standard error and `abort`: the process is neither
    /// who it was nor who it asked to be.
    #[cfg(target_os = "linux")]
    fn half_dropped(why: &str, before: &Ids, now: Option<&Ids>, want: &Ids) -> ! {
        use std::io::Write as _;
        let now = now.map_or_else(|| "unreadable".to_string(), Ids::show);
        let line = format!(
            "wolf: os_set_ids: {why}: asked for {}; was {}; is {now} — the process stops rather than run half-dropped\n",
            want.show(),
            before.show(),
        );
        let mut err = std::io::stderr().lock();
        let _ = err.write_all(line.as_bytes());
        let _ = err.flush();
        std::process::abort()
    }
}

mod checked_term {
    #[cfg(unix)]
    use std::os::fd::AsRawFd as _;

    /// wolf-lang#1677: the host answers a namespace or a policy decides, held
    /// here because a test cannot always have either.
    #[cfg(all(test, unix))]
    #[test]
    fn a_session_answer_of_zero_or_an_unknown_number() {
        assert_eq!(sid_answer(7, None), Ok(7));
        assert_eq!(sid_answer(0, Some(libc::ESRCH)), Err(("unsupported", 0)));
        let n = i64::from;
        assert_eq!(
            sid_answer(-1, Some(libc::ESRCH)),
            Err(("not_found", n(libc::ESRCH)))
        );
        for no in [libc::EPERM, libc::ENOSYS] {
            assert_eq!(sid_answer(-1, Some(no)), Err(("denied", n(no))));
        }
    }

    /// `f` with `SIGTTOU` blocked on this thread, the mask restored.
    #[cfg(unix)]
    pub(super) fn ttou_blocked(f: impl FnOnce() -> libc::c_int) -> libc::c_int {
        // SAFETY: zeroed sigsets filled by sigemptyset/sigaddset.
        unsafe {
            let mut set: libc::sigset_t = std::mem::zeroed();
            let mut old: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            libc::sigaddset(&mut set, libc::SIGTTOU);
            libc::pthread_sigmask(libc::SIG_BLOCK, &set, &mut old);
            let r = f();
            libc::pthread_sigmask(libc::SIG_SETMASK, &old, std::ptr::null_mut());
            r
        }
    }

    #[cfg(unix)]
    pub(super) fn pgid() -> Result<i64, &'static str> {
        // SAFETY: getpgrp cannot fail.
        Ok(i64::from(unsafe { libc::getpgrp() }))
    }
    #[cfg(not(unix))]
    pub(super) fn pgid() -> Result<i64, &'static str> {
        Err("unsupported")
    }

    /// s290 (`[os.term.session]`): the `wolf` process's session id,
    /// `getsid(0)` (it cannot fail for the caller itself).
    #[cfg(unix)]
    pub(super) fn sid() -> Result<i64, &'static str> {
        // SAFETY: getsid of this process.
        Ok(i64::from(unsafe { libc::getsid(0) }))
    }
    #[cfg(not(unix))]
    pub(super) fn sid() -> Result<i64, &'static str> {
        Err("unsupported")
    }

    /// wolf-lang#1677 (`[os.term.session.of]`): the runtime's rows. An id no
    /// process has (0 and below, past 32 bits) is `not_found` before the
    /// host; then windows `unsupported`; then the host's own answer.
    pub(super) fn sid_of(pid: i64) -> Result<i64, (&'static str, i64)> {
        let Some(p) = i32::try_from(pid).ok().filter(|p| *p > 0) else {
            return Err(("not_found", 0));
        };
        #[cfg(unix)]
        {
            // SAFETY: getsid takes a number and reads nothing of ours.
            let sid = i64::from(unsafe { libc::getsid(p) });
            sid_answer(sid, std::io::Error::last_os_error().raw_os_error())
        }
        #[cfg(not(unix))]
        {
            let _ = p;
            Err(("unsupported", 0))
        }
    }

    /// What `getsid` answered, as a row: an id above 0 is the session; 0
    /// names none (its leader is outside this process id namespace);
    /// below 0 the number tells `ESRCH` from the rest.
    #[cfg(unix)]
    pub(super) fn sid_answer(sid: i64, errno: Option<i32>) -> Result<i64, (&'static str, i64)> {
        if sid > 0 {
            return Ok(sid);
        }
        if sid == 0 {
            return Err(("unsupported", 0));
        }
        let n = errno.unwrap_or(0);
        let tag = if n == libc::ESRCH {
            "not_found"
        } else {
            "denied"
        };
        Err((tag, i64::from(n)))
    }

    /// s290 (`[os.term.session]`): `setsid()` on the `wolf` process, the
    /// runtime's rows: `EPERM` `denied`, anything else `io`, each with the
    /// host's number; windows `unsupported`.
    #[cfg(unix)]
    pub(super) fn setsid() -> Result<(), (&'static str, i64)> {
        // SAFETY: setsid on this process; it takes no argument.
        if unsafe { libc::setsid() } >= 0 {
            return Ok(());
        }
        let e = std::io::Error::last_os_error();
        let n = e.raw_os_error().map_or(0, i64::from);
        Err((
            if n == i64::from(libc::EPERM) {
                "denied"
            } else {
                "io"
            },
            n,
        ))
    }
    #[cfg(not(unix))]
    pub(super) fn setsid() -> Result<(), (&'static str, i64)> {
        Err(("unsupported", 0))
    }

    /// s241 (#762, `[os.term.group]`): `setpgid(0, pgid)` on the `wolf`
    /// process, the runtime's rows: below 0 or past a pid's width
    /// `invalid` before the host; `EPERM` `denied`, `EINVAL` `invalid`,
    /// anything else `io`; windows `unsupported` after the shape.
    pub(super) fn set_pgid(pgid: i64) -> Result<(), &'static str> {
        if pgid < 0 || pgid > i64::from(i32::MAX) {
            return Err("invalid");
        }
        #[cfg(unix)]
        {
            let g = libc::pid_t::try_from(pgid).map_err(|_| "invalid")?;
            // SAFETY: setpgid on this process with a checked group id.
            if unsafe { libc::setpgid(0, g) } == 0 {
                return Ok(());
            }
            Err(match std::io::Error::last_os_error().raw_os_error() {
                Some(libc::EPERM) => "denied",
                Some(libc::EINVAL) => "invalid",
                _ => "io",
            })
        }
        #[cfg(not(unix))]
        {
            Err("unsupported")
        }
    }

    #[cfg(unix)]
    pub(super) fn foreground(f: &std::fs::File) -> Result<i64, &'static str> {
        // SAFETY: a descriptor the machine holds.
        let pg = unsafe { libc::tcgetpgrp(f.as_raw_fd()) };
        if pg < 0 { Err("io") } else { Ok(i64::from(pg)) }
    }
    #[cfg(not(unix))]
    pub(super) fn foreground(_f: &std::fs::File) -> Result<i64, &'static str> {
        Err("unsupported")
    }

    #[cfg(unix)]
    pub(super) fn set_foreground(f: &std::fs::File, pgid: i64) -> Result<(), &'static str> {
        let Ok(pg) = libc::pid_t::try_from(pgid) else {
            return Err("io");
        };
        if pg <= 0 {
            return Err("io");
        }
        let fd = f.as_raw_fd();
        // SAFETY: a descriptor the machine holds and a plain group id.
        if ttou_blocked(|| unsafe { libc::tcsetpgrp(fd, pg) }) < 0 {
            Err("io")
        } else {
            Ok(())
        }
    }
    #[cfg(not(unix))]
    pub(super) fn set_foreground(_f: &std::fs::File, _pgid: i64) -> Result<(), &'static str> {
        Err("unsupported")
    }

    #[cfg(unix)]
    fn get(fd: libc::c_int) -> Result<libc::termios, &'static str> {
        // SAFETY: a zeroed termios filled by tcgetattr.
        unsafe {
            let mut t: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(fd, &mut t) < 0 {
                return Err("io");
            }
            Ok(t)
        }
    }

    #[cfg(unix)]
    pub(super) fn mode_of(f: &std::fs::File) -> Result<i64, &'static str> {
        let t = get(f.as_raw_fd())?;
        let mut m = 0i64;
        if t.c_lflag & libc::ICANON != 0 {
            m |= 1;
        }
        if t.c_lflag & libc::ECHO != 0 {
            m |= 2;
        }
        if t.c_lflag & libc::ISIG != 0 {
            m |= 4;
        }
        // s234 (#719): flow (IXON, an input flag) and extended (IEXTEN).
        if t.c_iflag & libc::IXON != 0 {
            m |= 8;
        }
        if t.c_lflag & libc::IEXTEN != 0 {
            m |= 16;
        }
        // s248 (#802): RAW_CR (ICRNL clear), RAW_OUTPUT (OPOST clear),
        // STRIP8 (ISTRIP set) — the runtime's three, bit for bit.
        if t.c_iflag & libc::ICRNL == 0 {
            m |= 32;
        }
        if t.c_oflag & libc::OPOST == 0 {
            m |= 64;
        }
        if t.c_iflag & libc::ISTRIP != 0 {
            m |= 128;
        }
        // s272 (#976): RAW_LF (ONLCR clear), the runtime's bit 24.
        if t.c_oflag & libc::ONLCR == 0 {
            m |= 1 << 24;
        }
        m |= i64::from(t.c_cc[libc::VMIN]) << 8;
        m |= i64::from(t.c_cc[libc::VTIME]) << 16;
        Ok(m)
    }
    #[cfg(not(unix))]
    pub(super) fn mode_of(_f: &std::fs::File) -> Result<i64, &'static str> {
        Err("unsupported")
    }

    #[cfg(unix)]
    pub(super) fn set_mode(f: &std::fs::File, m: i64) -> Result<(), &'static str> {
        let fd = f.as_raw_fd();
        let mut t = get(fd)?;
        for (bit, flag) in [
            (1, libc::ICANON),
            (2, libc::ECHO),
            (4, libc::ISIG),
            (16, libc::IEXTEN),
        ] {
            if m & bit != 0 {
                t.c_lflag |= flag;
            } else {
                t.c_lflag &= !flag;
            }
        }
        if m & 8 != 0 {
            t.c_iflag |= libc::IXON;
        } else {
            t.c_iflag &= !libc::IXON;
        }
        // s248 (#802): the runtime's three, bit for bit.
        if m & 32 != 0 {
            t.c_iflag &= !libc::ICRNL;
        } else {
            t.c_iflag |= libc::ICRNL;
        }
        if m & 64 != 0 {
            t.c_oflag &= !libc::OPOST;
        } else {
            t.c_oflag |= libc::OPOST;
        }
        if m & 128 != 0 {
            t.c_iflag |= libc::ISTRIP;
        } else {
            t.c_iflag &= !libc::ISTRIP;
        }
        // s272 (#976): RAW_LF clears ONLCR, the runtime's bit 24.
        if m & 1 << 24 != 0 {
            t.c_oflag &= !libc::ONLCR;
        } else {
            t.c_oflag |= libc::ONLCR;
        }
        t.c_cc[libc::VMIN] = ((m >> 8) & 0xFF) as libc::cc_t;
        t.c_cc[libc::VTIME] = ((m >> 16) & 0xFF) as libc::cc_t;
        // SAFETY: a descriptor the machine holds; a termios tcgetattr filled.
        if ttou_blocked(|| unsafe { libc::tcsetattr(fd, libc::TCSADRAIN, &t) }) < 0 {
            Err("io")
        } else {
            Ok(())
        }
    }
    #[cfg(not(unix))]
    pub(super) fn set_mode(_f: &std::fs::File, _m: i64) -> Result<(), &'static str> {
        Err("unsupported")
    }

    /// s234 (`[os.term.size]`): rows and columns (`TIOCGWINSZ`).
    #[cfg(unix)]
    pub(super) fn size(f: &std::fs::File) -> Result<(i64, i64), &'static str> {
        // SAFETY: a zeroed winsize filled by the ioctl.
        unsafe {
            let mut w: libc::winsize = std::mem::zeroed();
            if libc::ioctl(f.as_raw_fd(), libc::TIOCGWINSZ, &mut w) < 0 {
                return Err("io");
            }
            Ok((i64::from(w.ws_row), i64::from(w.ws_col)))
        }
    }
    #[cfg(not(unix))]
    pub(super) fn size(_f: &std::fs::File) -> Result<(i64, i64), &'static str> {
        Err("unsupported")
    }

    /// s234 (`[os.term.chars]`): the twelve special characters in
    /// `wolf_rt::term::chars`'s order — erase, kill, interrupt, quit,
    /// suspend, end of file, word erase, literal next, start, stop,
    /// reprint, discard — -1 for one disabled (0 on linux, 255 on macOS
    /// and the BSDs, measured with `stty intr undef`).
    #[cfg(unix)]
    pub(super) fn chars(f: &std::fs::File) -> Result<[i64; 12], &'static str> {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        const DISABLED: libc::cc_t = 0;
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        const DISABLED: libc::cc_t = 0xFF;
        let t = get(f.as_raw_fd())?;
        let idx = [
            libc::VERASE,
            libc::VKILL,
            libc::VINTR,
            libc::VQUIT,
            libc::VSUSP,
            libc::VEOF,
            libc::VWERASE,
            libc::VLNEXT,
            libc::VSTART,
            libc::VSTOP,
            libc::VREPRINT,
            libc::VDISCARD,
        ];
        let mut out = [0i64; 12];
        for (slot, &i) in out.iter_mut().zip(idx.iter()) {
            let c = t.c_cc[i];
            *slot = if c == DISABLED { -1 } else { i64::from(c) };
        }
        Ok(out)
    }
    #[cfg(not(unix))]
    pub(super) fn chars(_f: &std::fs::File) -> Result<[i64; 12], &'static str> {
        Err("unsupported")
    }

    // ---- s292: the pseudo-terminal and its settings, in the `wolf`
    // process. `wolf_rt::term`'s rules and its op table, transcribed (the
    // runtime is not a dependency of this crate); the driver's row holds
    // the two tables equal (`pty_lanes.rs`).

    /// The value a disabled special character reads as: 0 on linux, 255
    /// on macOS and the BSDs.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    const DISABLED: u8 = 0;
    #[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
    const DISABLED: u8 = 0xFF;

    /// `wolf_rt::term::PTY_OPEN`: one pty open at a time in this process.
    #[cfg(unix)]
    static PTY_OPEN: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// `wolf_rt::term::attr::kind`, by kind: 0 a character, 1 a flag, 2
    /// the size, 3 a speed; `None` outside the vocabulary.
    pub(super) fn attr_kind(op: i64) -> Option<u8> {
        match op {
            1..=18 => Some(0),
            30..=42 | 50..=62 | 70..=75 | 92 | 93 => Some(1),
            90 | 91 => Some(2),
            128 | 129 => Some(3),
            _ => None,
        }
    }

    /// `wolf_rt::term::attr::fits`.
    pub(super) fn attr_fits(kind: u8, v: i64) -> bool {
        match kind {
            0 => (-1..=255).contains(&v),
            1 | 2 => (0..=1).contains(&v),
            _ => (0..=4_294_967_295).contains(&v),
        }
    }

    /// `wolf_rt::term::attr::SPEEDS`.
    #[cfg(unix)]
    pub(super) const SPEEDS: [i64; 19] = [
        0, 50, 75, 110, 134, 150, 200, 300, 600, 1200, 1800, 2400, 4800, 9600, 19200, 38400, 57600,
        115200, 230400,
    ];

    /// `wolf_rt::term::attr::OPS`.
    #[cfg(unix)]
    pub(super) const OPS: [i64; 56] = [
        1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 30, 31, 32, 33, 34, 35, 36,
        37, 38, 39, 40, 41, 42, 50, 51, 52, 53, 54, 55, 56, 57, 58, 59, 60, 61, 62, 70, 71, 72, 73,
        74, 75, 90, 91, 92, 93, 128, 129,
    ];

    /// `wolf_rt::term::Field`, variant for variant (the row compares their
    /// renderings).
    #[cfg(unix)]
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) enum Field {
        Cc(usize),
        Iflag(libc::tcflag_t),
        Oflag(libc::tcflag_t),
        Lflag(libc::tcflag_t),
        Cflag(libc::tcflag_t),
        Csize(libc::tcflag_t),
        Ispeed,
        Ospeed,
    }

    /// `wolf_rt::term::field`: linux lacks 11, 15, 17; macOS 15, 16, 37,
    /// 52, 71.
    #[cfg(unix)]
    pub(super) fn field(op: i64) -> Option<Field> {
        use Field::{Cc, Cflag, Csize, Iflag, Ispeed, Lflag, Oflag, Ospeed};
        Some(match op {
            1 => Cc(libc::VINTR),
            2 => Cc(libc::VQUIT),
            3 => Cc(libc::VERASE),
            4 => Cc(libc::VKILL),
            5 => Cc(libc::VEOF),
            6 => Cc(libc::VEOL),
            7 => Cc(libc::VEOL2),
            8 => Cc(libc::VSTART),
            9 => Cc(libc::VSTOP),
            10 => Cc(libc::VSUSP),
            #[cfg(target_os = "macos")]
            11 => Cc(libc::VDSUSP),
            12 => Cc(libc::VREPRINT),
            13 => Cc(libc::VWERASE),
            14 => Cc(libc::VLNEXT),
            #[cfg(any(target_os = "linux", target_os = "android"))]
            16 => Cc(libc::VSWTC),
            #[cfg(target_os = "macos")]
            17 => Cc(libc::VSTATUS),
            18 => Cc(libc::VDISCARD),
            30 => Iflag(libc::IGNPAR),
            31 => Iflag(libc::PARMRK),
            32 => Iflag(libc::INPCK),
            33 => Iflag(libc::ISTRIP),
            34 => Iflag(libc::INLCR),
            35 => Iflag(libc::IGNCR),
            36 => Iflag(libc::ICRNL),
            #[cfg(any(target_os = "linux", target_os = "android"))]
            37 => Iflag(libc::IUCLC),
            38 => Iflag(libc::IXON),
            39 => Iflag(libc::IXANY),
            40 => Iflag(libc::IXOFF),
            41 => Iflag(libc::IMAXBEL),
            #[cfg(any(target_os = "linux", target_os = "android", target_os = "macos"))]
            42 => Iflag(libc::IUTF8),
            50 => Lflag(libc::ISIG),
            51 => Lflag(libc::ICANON),
            #[cfg(any(target_os = "linux", target_os = "android"))]
            52 => Lflag(libc::XCASE),
            53 => Lflag(libc::ECHO),
            54 => Lflag(libc::ECHOE),
            55 => Lflag(libc::ECHOK),
            56 => Lflag(libc::ECHONL),
            57 => Lflag(libc::NOFLSH),
            58 => Lflag(libc::TOSTOP),
            59 => Lflag(libc::IEXTEN),
            60 => Lflag(libc::ECHOCTL),
            61 => Lflag(libc::ECHOKE),
            62 => Lflag(libc::PENDIN),
            70 => Oflag(libc::OPOST),
            #[cfg(any(target_os = "linux", target_os = "android"))]
            71 => Oflag(libc::OLCUC),
            72 => Oflag(libc::ONLCR),
            73 => Oflag(libc::OCRNL),
            74 => Oflag(libc::ONOCR),
            75 => Oflag(libc::ONLRET),
            90 => Csize(libc::CS7),
            91 => Csize(libc::CS8),
            92 => Cflag(libc::PARENB),
            93 => Cflag(libc::PARODD),
            128 => Ispeed,
            129 => Ospeed,
            _ => return None,
        })
    }

    /// `wolf_rt::term::sys::SPEED_CODES`.
    #[cfg(unix)]
    const SPEED_CODES: [libc::speed_t; 19] = [
        libc::B0,
        libc::B50,
        libc::B75,
        libc::B110,
        libc::B134,
        libc::B150,
        libc::B200,
        libc::B300,
        libc::B600,
        libc::B1200,
        libc::B1800,
        libc::B2400,
        libc::B4800,
        libc::B9600,
        libc::B19200,
        libc::B38400,
        libc::B57600,
        libc::B115200,
        libc::B230400,
    ];

    #[cfg(unix)]
    pub(super) fn speed_known(rate: i64) -> bool {
        SPEEDS.contains(&rate)
    }

    /// A speed's code in `t`. On linux the kernel keeps it in `c_cflag`
    /// (`CBAUD` with `CBAUDEX`), one speed for input and output, as musl
    /// and glibc before 2.42 keep it; the runtime reads and writes those bits
    /// itself, so it names no C library's speed calls there (glibc 2.42
    /// versions them, and a static link against `libc.a` resolves no
    /// versioned name).
    #[cfg(target_os = "linux")]
    fn speed_of(t: &libc::termios, _input: bool) -> libc::speed_t {
        t.c_cflag & (libc::CBAUD | libc::CBAUDEX)
    }
    /// macOS: `speed_t` is the rate itself, and its calls are unversioned.
    #[cfg(all(unix, not(target_os = "linux")))]
    fn speed_of(t: &libc::termios, input: bool) -> libc::speed_t {
        // SAFETY: a termios tcgetattr filled.
        unsafe {
            if input {
                libc::cfgetispeed(t)
            } else {
                libc::cfgetospeed(t)
            }
        }
    }

    /// `code` written as the input or output speed, every other field as
    /// found. On linux an input speed of 0 means "the output's" and sets
    /// nothing (as musl's `cfsetispeed`); its read-back then names the
    /// output's speed.
    #[cfg(target_os = "linux")]
    fn put_speed(t: &mut libc::termios, input: bool, code: libc::speed_t) {
        if input && code == libc::B0 {
            return;
        }
        t.c_cflag = (t.c_cflag & !(libc::CBAUD | libc::CBAUDEX)) | code;
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    fn put_speed(t: &mut libc::termios, input: bool, code: libc::speed_t) {
        // SAFETY: a termios tcgetattr filled and a code from the table.
        unsafe {
            if input {
                libc::cfsetispeed(t, code);
            } else {
                libc::cfsetospeed(t, code);
            }
        }
    }

    #[cfg(unix)]
    fn speed_code(rate: i64) -> Option<libc::speed_t> {
        let i = SPEEDS.iter().position(|&r| r == rate)?;
        Some(SPEED_CODES[i])
    }

    #[cfg(unix)]
    fn speed_rate(code: libc::speed_t) -> Option<i64> {
        let i = SPEED_CODES.iter().position(|&c| c == code)?;
        Some(SPEEDS[i])
    }

    /// The table's rendering, line for line `wolf_rt::term::attr_table`'s.
    #[cfg(unix)]
    pub(super) fn attr_table() -> Vec<String> {
        let mut out = Vec::new();
        for op in OPS {
            match field(op) {
                Some(f) => out.push(format!("{op} {f:?}")),
                None => out.push(format!("{op} lacks")),
            }
        }
        for (rate, code) in SPEEDS.iter().zip(SPEED_CODES.iter()) {
            out.push(format!("speed {rate} {code}"));
        }
        out.push(format!("disabled {DISABLED}"));
        out
    }

    #[cfg(unix)]
    fn read_field(t: &libc::termios, f: Field) -> Result<i64, &'static str> {
        let on = |flags: libc::tcflag_t, m: libc::tcflag_t| i64::from(flags & m != 0);
        Ok(match f {
            Field::Cc(i) => {
                let c = t.c_cc[i];
                if c == DISABLED { -1 } else { i64::from(c) }
            }
            Field::Iflag(m) => on(t.c_iflag, m),
            Field::Oflag(m) => on(t.c_oflag, m),
            Field::Lflag(m) => on(t.c_lflag, m),
            Field::Cflag(m) => on(t.c_cflag, m),
            Field::Csize(cs) => i64::from(t.c_cflag & libc::CSIZE == cs),
            Field::Ispeed => speed_rate(speed_of(t, true)).ok_or("unsupported")?,
            Field::Ospeed => speed_rate(speed_of(t, false)).ok_or("unsupported")?,
        })
    }

    #[cfg(unix)]
    fn write_field(t: &mut libc::termios, f: Field, v: i64) {
        let put = |flags: &mut libc::tcflag_t, m: libc::tcflag_t| {
            if v != 0 {
                *flags |= m;
            } else {
                *flags &= !m;
            }
        };
        match f {
            Field::Cc(i) => t.c_cc[i] = if v < 0 { DISABLED } else { v as libc::cc_t },
            Field::Iflag(m) => put(&mut t.c_iflag, m),
            Field::Oflag(m) => put(&mut t.c_oflag, m),
            Field::Lflag(m) => put(&mut t.c_lflag, m),
            Field::Cflag(m) => put(&mut t.c_cflag, m),
            Field::Csize(cs) => {
                if v == 1 {
                    t.c_cflag = (t.c_cflag & !libc::CSIZE) | cs;
                }
            }
            Field::Ispeed | Field::Ospeed => {
                if let Some(code) = speed_code(v) {
                    put_speed(t, f == Field::Ispeed, code);
                }
            }
        }
    }

    #[cfg(unix)]
    fn kept_as(f: Field, v: i64) -> i64 {
        match f {
            Field::Cc(_) if v < 0 || v as libc::cc_t == DISABLED => -1,
            Field::Csize(_) => 1,
            _ => v,
        }
    }

    /// s292 (`[os.term.attr]`): one setting of the terminal `f` holds.
    #[cfg(unix)]
    pub(super) fn attr(f: &std::fs::File, place: Field) -> Result<i64, &'static str> {
        let t = get(f.as_raw_fd())?;
        read_field(&t, place)
    }

    /// s292 (`[os.term.attr]`): `wolf_rt::term::set_attr` past the shape
    /// and the host: set, read back, and put back what was found when the
    /// host did not keep it.
    #[cfg(unix)]
    pub(super) fn set_attr(f: &std::fs::File, place: Field, v: i64) -> Result<(), &'static str> {
        let fd = f.as_raw_fd();
        let found = get(fd)?;
        if matches!(place, Field::Csize(_)) && v == 0 {
            return Ok(());
        }
        let mut t = found;
        write_field(&mut t, place, v);
        // SAFETY: a descriptor the machine holds; a termios tcgetattr filled.
        let set =
            |t: &libc::termios| ttou_blocked(|| unsafe { libc::tcsetattr(fd, libc::TCSADRAIN, t) });
        // The setting is read back whatever `tcsetattr` answered: C
        // libraries answer the same kernel differently (glibc 2.42 answers
        // 0 for CS7 on a pty, which keeps CS8; glibc 2.39 `EINVAL`).
        let rc = set(&t);
        let back = get(fd)?;
        if read_field(&back, place) != Ok(kept_as(place, v)) {
            let _ = set(&found);
            return Err("unsupported");
        }
        if rc < 0 {
            return Err("io");
        }
        Ok(())
    }

    /// s292 (`[os.term.size.set]`): the four fields (`TIOCSWINSZ`); the
    /// shape is the caller's.
    #[cfg(unix)]
    pub(super) fn set_size(f: &std::fs::File, w: [i64; 4]) -> Result<(), &'static str> {
        let ws = libc::winsize {
            ws_row: w[0] as u16,
            ws_col: w[1] as u16,
            ws_xpixel: w[2] as u16,
            ws_ypixel: w[3] as u16,
        };
        // SAFETY: a winsize for the ioctl on a descriptor the machine holds.
        if unsafe { libc::ioctl(f.as_raw_fd(), libc::TIOCSWINSZ, &ws) } < 0 {
            Err("io")
        } else {
            Ok(())
        }
    }

    #[cfg(target_os = "macos")]
    unsafe extern "C" {
        fn ptsname_r(fd: libc::c_int, buf: *mut libc::c_char, len: libc::size_t) -> libc::c_int;
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    use libc::ptsname_r;

    #[cfg(unix)]
    fn name_of(fd: libc::c_int) -> Option<std::ffi::CString> {
        let mut buf = [0 as libc::c_char; 128];
        // SAFETY: a buffer of its stated length.
        if unsafe { ptsname_r(fd, buf.as_mut_ptr(), buf.len()) } != 0 {
            return None;
        }
        // SAFETY: ptsname_r wrote a NUL-terminated name.
        Some(unsafe { std::ffi::CStr::from_ptr(buf.as_ptr()) }.to_owned())
    }

    /// s292 (`[os.term.pty]`): the slave's name for the master `f` holds.
    #[cfg(unix)]
    pub(super) fn pty_name(f: &std::fs::File) -> Result<String, &'static str> {
        let name = name_of(f.as_raw_fd()).ok_or("io")?;
        name.into_string().map_err(|_| "io")
    }

    /// s292 (`[os.term.pty]`): `wolf_rt::term::open_pty` in the `wolf`
    /// process — the master and a slave, both close-on-exec and opened
    /// with `O_NOCTTY`, under one lock; a refusal is `io` with the host's
    /// number, and closes whatever was opened.
    #[cfg(unix)]
    pub(super) fn open_pty() -> Result<(std::fs::File, std::fs::File), (&'static str, i64)> {
        use std::os::fd::FromRawFd as _;
        let fail = || {
            let n = std::io::Error::last_os_error()
                .raw_os_error()
                .map_or(0, i64::from);
            ("io", n)
        };
        let _one = PTY_OPEN.lock().unwrap_or_else(|p| p.into_inner());
        // SAFETY: posix_openpt answers a descriptor this process owns or -1.
        let m = unsafe { libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC) };
        if m < 0 {
            return Err(fail());
        }
        // SAFETY: `m` is ours; the File closes it on every early return.
        let master = unsafe { std::fs::File::from_raw_fd(m) };
        // SAFETY: the master just opened.
        if unsafe { libc::grantpt(m) } != 0 || unsafe { libc::unlockpt(m) } != 0 {
            return Err(fail());
        }
        let Some(name) = name_of(m) else {
            return Err(fail());
        };
        // SAFETY: a NUL-terminated path; a descriptor we own or -1.
        let s = unsafe {
            libc::open(
                name.as_ptr(),
                libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC,
            )
        };
        if s < 0 {
            return Err(fail());
        }
        // SAFETY: `s` is ours.
        Ok((master, unsafe { std::fs::File::from_raw_fd(s) }))
    }
}

/// s292 (`[os.term.attr]`): the checked machine's transcription of the
/// runtime's op table, rendered line for line as `wolf_rt::term::attr_table`
/// renders it — the driver's row holds them equal on each host.
#[cfg(unix)]
pub fn pty_attr_table() -> Vec<String> {
    checked_term::attr_table()
}

/// A file an fs call reads through: a standard stream duplicated for
/// the call, or a slot of the machine's table.
enum FsHandle<'a> {
    Std(std::fs::File),
    Table(&'a std::fs::File),
}

impl std::ops::Deref for FsHandle<'_> {
    type Target = std::fs::File;
    fn deref(&self) -> &std::fs::File {
        match self {
            FsHandle::Std(f) => f,
            FsHandle::Table(f) => f,
        }
    }
}

/// s254 (`[os.fs.open.nofollow]`): the open mode's no-follow bit —
/// `wolf_rt::fs::fs_mode::NOFOLLOW`.
const FS_NOFOLLOW: i64 = 16;

/// s277 (`[os.fs.open.directory]`): the open mode's directory bit —
/// `wolf_rt::fs::fs_mode::DIRECTORY`.
const FS_DIRECTORY: i64 = 32;

/// Did an open of `mode` fail because one of its two flags refused the
/// name? The host's `ELOOP` (freebsd's `EMLINK`) under the no-follow bit,
/// `ENOTDIR` under the directory bit (s277) — the runtime's `open_code`.
fn fs_open_flag_refused(e: &std::io::Error, mode: i64) -> bool {
    #[cfg(unix)]
    {
        let link = if cfg!(target_os = "freebsd") {
            libc::EMLINK
        } else {
            libc::ELOOP
        };
        (mode & FS_NOFOLLOW != 0 && e.raw_os_error() == Some(link))
            || (mode & FS_DIRECTORY != 0 && e.raw_os_error() == Some(libc::ENOTDIR))
    }
    #[cfg(not(unix))]
    {
        let _ = (e, mode);
        false
    }
}

/// s200 (#405): is `fd` one of the three standard streams?
fn fs_is_std(fd: i64) -> bool {
    (0..FS_FIRST_HANDLE as i64).contains(&fd)
}

thread_local! {
    /// s200 (#407, `[os.fs.error]`): the host's number for the fs call in
    /// flight — cleared by [`Machine::io_fs_builtin`] on entry, set by
    /// [`fs_host_error`] when the host refuses, and copied into the
    /// machine's word when the call returns. The machine runs on one
    /// thread, so the transport cannot cross runs.
    static FS_HOST_ERROR: std::cell::Cell<i64> = const { std::cell::Cell::new(0) };
}

/// Note the host's number for `e` (0 when std built the error itself).
fn fs_host_error(e: &std::io::Error) {
    FS_HOST_ERROR.with(|c| c.set(e.raw_os_error().map_or(0, i64::from)));
}

/// wolf-lang#1399 (`[os.fs.error]`): `fs_close`'s close, with the host's
/// answer — `wolf_rt::fs`'s `close_file`, mirrored (the runtime is not a
/// dependency of this crate, D15). A `File`'s drop discards the answer, and
/// some write errors arrive only there. Made once and never retried,
/// `EINTR` included. Windows keeps the drop.
#[cfg(unix)]
fn close_reporting(file: std::fs::File) -> std::io::Result<()> {
    use std::os::fd::IntoRawFd as _;
    let fd = file.into_raw_fd();
    // SAFETY: `into_raw_fd` took the descriptor out of the `File`, so
    // nothing else closes it; it is closed here once.
    if unsafe { libc::close(fd) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(not(unix))]
fn close_reporting(file: std::fs::File) -> std::io::Result<()> {
    drop(file);
    Ok(())
}

/// `os_error_text(code)`: `wolf_rt::fs::os_error_text`'s answer — std's
/// rendering of the host's message without its ` (os error N)` suffix,
/// "" for a code at or below zero or outside the host's `i32`. The
/// runtime is not a dependency of this crate (D15), so the dozen lines
/// are mirrored and the driver's parity test holds them equal.
pub fn host_error_text(code: i64) -> String {
    let Some(n) = i32::try_from(code).ok().filter(|n| *n > 0) else {
        return String::new();
    };
    let full = std::io::Error::from_raw_os_error(n).to_string();
    let suffix = format!(" (os error {n})");
    full.strip_suffix(&suffix)
        .unwrap_or(&full)
        .trim_end()
        .to_string()
}

/// Descriptor 0, 1 or 2, duplicated (`dup`; `DuplicateHandle`): the
/// duplicate shares the stream's offset, so a seek through it is a
/// seek of the stream, and dropping it closes only the duplicate.
/// s260 (#642): write `bytes` to `f` as far as it takes them — the count
/// written and the error that stopped the write, if one did (`write_all`
/// answers the error alone, and the count is the copy's answer).
fn write_counted(f: &std::fs::File, bytes: &[u8]) -> (usize, Option<std::io::Error>) {
    use std::io::Write as _;
    let mut w = 0;
    let mut g = f;
    while w < bytes.len() {
        match g.write(&bytes[w..]) {
            Ok(0) => return (w, Some(std::io::ErrorKind::WriteZero.into())),
            Ok(n) => w += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return (w, Some(e)),
        }
    }
    (w, None)
}

fn std_stream_dup(fd: i64) -> Option<std::fs::File> {
    #[cfg(unix)]
    {
        use std::os::fd::AsFd as _;
        let owned = match fd {
            0 => std::io::stdin().as_fd().try_clone_to_owned(),
            1 => std::io::stdout().as_fd().try_clone_to_owned(),
            2 => std::io::stderr().as_fd().try_clone_to_owned(),
            _ => return None,
        };
        owned.ok().map(std::fs::File::from)
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsHandle as _;
        let owned = match fd {
            0 => std::io::stdin().as_handle().try_clone_to_owned(),
            1 => std::io::stdout().as_handle().try_clone_to_owned(),
            2 => std::io::stderr().as_handle().try_clone_to_owned(),
            _ => return None,
        };
        owned.ok().map(std::fs::File::from)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = fd;
        None
    }
}

/// s199: is `f` a disk file, by the host's own classification?
/// `wolf_rt::fs::is_disk`'s twin: unix `true` (the mode bits and
/// `ESPIPE` already tell), windows `GetFileType == FILE_TYPE_DISK` —
/// std's metadata calls an anonymous pipe a regular file there
/// (wolf-lang CI run 37062798818, job 111023227162).
#[cfg(windows)]
fn fs_is_disk(f: &std::fs::File) -> bool {
    use std::os::windows::io::AsRawHandle as _;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetFileType(h: *mut core::ffi::c_void) -> u32;
    }
    const FILE_TYPE_DISK: u32 = 1;
    // SAFETY: the handle is `f`'s, live for the duration of the call.
    unsafe { GetFileType(f.as_raw_handle()) == FILE_TYPE_DISK }
}

#[cfg(not(windows))]
fn fs_is_disk(_f: &std::fs::File) -> bool {
    true
}

/// The `OpenOptions` of one of `[os.fs.open]`'s six modes, or `None`
/// for a mode outside the set — `wolf_rt::fs::open_options`'s twin,
/// shared by the open family and `fs_open_perm` (s230). s254
/// (`[os.fs.open.nofollow]`): bit 16 adds `O_NOFOLLOW` to any of them;
/// windows refuses the bit (`None`). s277 (`[os.fs.open.directory]`): bit
/// 32 adds `O_DIRECTORY` to the two read modes and is `None` beside any
/// other; windows refuses it too.
fn fs_open_options(mode: i64) -> Option<std::fs::OpenOptions> {
    let nofollow = mode & FS_NOFOLLOW != 0;
    let directory = mode & FS_DIRECTORY != 0;
    let mode = mode & !(FS_NOFOLLOW | FS_DIRECTORY);
    if (nofollow || directory) && !cfg!(unix) {
        return None;
    }
    if directory && mode != 0 && mode != 5 {
        return None;
    }
    let mut o = std::fs::OpenOptions::new();
    #[cfg(unix)]
    let extra = {
        let mut x = 0;
        if nofollow {
            x |= libc::O_NOFOLLOW;
        }
        if directory {
            x |= libc::O_DIRECTORY;
        }
        x
    };
    #[cfg(unix)]
    if extra != 0 {
        use std::os::unix::fs::OpenOptionsExt as _;
        o.custom_flags(extra);
    }
    match mode {
        0 => o.read(true),
        1 => o.write(true).create(true).truncate(true),
        2 => o.append(true).create(true),
        3 => o.read(true).write(true).create(true),
        4 => o.read(true).write(true).create_new(true),
        // s149 (#289, `[os.fs.open]`): mode 5 is mode 0 carrying
        // `O_NONBLOCK` where the host has it, so an open cannot park
        // on a fifo nobody writes. The checked machine opens the same
        // file the same way — parity by construction, and the handle
        // it hands back behaves as mode 0's on every regular file.
        5 => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt as _;
                o.read(true).custom_flags(libc::O_NONBLOCK | extra)
            }
            #[cfg(not(unix))]
            {
                o.read(true)
            }
        }
        _ => return None,
    };
    Some(o)
}

/// s230 (`[os.fs.times]`): one of `fs_set_times`'s two times —
/// `wolf_rt::fs_change::TimeArg`'s twin.
#[derive(Clone, Copy)]
enum FsTime {
    At(i64, i64),
    Now,
    Leave,
}

/// A `(seconds, nanoseconds)` pair decoded: nanoseconds `0..=999999999`
/// with the seconds, `-1` "now", `-2` "leave"; `None` is `invalid`.
fn fs_time_arg(s: i64, ns: i64) -> Option<FsTime> {
    match ns {
        -1 => Some(FsTime::Now),
        -2 => Some(FsTime::Leave),
        0..=999_999_999 => Some(FsTime::At(s, ns)),
        _ => None,
    }
}

/// s230 (`[os.fs.times]`): one `utimensat` — `wolf_rt::fs_change::
/// set_times`'s twin, call for call.
#[cfg(unix)]
fn fs_set_times(path: &str, a: FsTime, m: FsTime, follow: bool) -> std::io::Result<()> {
    fn spec(t: FsTime) -> libc::timespec {
        // SAFETY: `timespec` is plain integers; all-zero is a value.
        let mut ts: libc::timespec = unsafe { std::mem::zeroed() };
        match t {
            FsTime::At(s, ns) => {
                ts.tv_sec = s as libc::time_t;
                ts.tv_nsec = ns as _;
            }
            FsTime::Now => ts.tv_nsec = libc::UTIME_NOW as _,
            FsTime::Leave => ts.tv_nsec = libc::UTIME_OMIT as _,
        }
        ts
    }
    let c = std::ffi::CString::new(path)
        .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
    let times = [spec(a), spec(m)];
    let flags = if follow { 0 } else { libc::AT_SYMLINK_NOFOLLOW };
    // SAFETY: a NUL-terminated path and two initialized timespecs.
    if unsafe { libc::utimensat(libc::AT_FDCWD, c.as_ptr(), times.as_ptr(), flags) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// windows: the times set on a handle opened for
/// `FILE_WRITE_ATTRIBUTES` — `wolf_rt::fs_change::set_times`'s twin.
#[cfg(windows)]
fn fs_set_times(path: &str, a: FsTime, m: FsTime, follow: bool) -> std::io::Result<()> {
    use std::os::windows::fs::OpenOptionsExt as _;
    const FILE_WRITE_ATTRIBUTES: u32 = 0x0100;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    fn at(s: i64, ns: i64) -> std::io::Result<std::time::SystemTime> {
        let epoch = std::time::UNIX_EPOCH;
        let t = if s >= 0 {
            epoch.checked_add(std::time::Duration::new(s as u64, ns as u32))
        } else {
            epoch
                .checked_sub(std::time::Duration::from_secs(s.unsigned_abs()))
                .and_then(|t| t.checked_add(std::time::Duration::new(0, ns as u32)))
        };
        t.ok_or_else(|| std::io::Error::from(std::io::ErrorKind::InvalidInput))
    }
    let now = std::time::SystemTime::now();
    let mut ft = std::fs::FileTimes::new();
    match a {
        FsTime::At(s, ns) => ft = ft.set_accessed(at(s, ns)?),
        FsTime::Now => ft = ft.set_accessed(now),
        FsTime::Leave => {}
    }
    match m {
        FsTime::At(s, ns) => ft = ft.set_modified(at(s, ns)?),
        FsTime::Now => ft = ft.set_modified(now),
        FsTime::Leave => {}
    }
    let mut flags = FILE_FLAG_BACKUP_SEMANTICS;
    if !follow {
        flags |= FILE_FLAG_OPEN_REPARSE_POINT;
    }
    let f = std::fs::OpenOptions::new()
        .access_mode(FILE_WRITE_ATTRIBUTES)
        .custom_flags(flags)
        .open(path)?;
    f.set_times(ft)
}

/// s218 (`[os.fs.stat]`): the record's `kind` for a host file type —
/// `wolf_rt::fs::stat_kind_of`'s twin: 0 file, 1 directory, 2 anything
/// else, 3 link, 4 fifo, 5 socket, 6 character device, 7 block device.
fn fs_stat_kind(ft: std::fs::FileType) -> i64 {
    if ft.is_symlink() {
        return 3;
    }
    if ft.is_dir() {
        return 1;
    }
    if ft.is_file() {
        return 0;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt as _;
        if ft.is_fifo() {
            return 4;
        }
        if ft.is_socket() {
            return 5;
        }
        if ft.is_char_device() {
            return 6;
        }
        if ft.is_block_device() {
            return 7;
        }
    }
    2
}

/// s218: whole seconds (floored) and nanoseconds `0..1e9` from the Unix
/// epoch — `wolf_rt::fs::split_time`'s twin.
fn fs_split_time(t: std::time::SystemTime) -> Option<(i64, i64)> {
    match t.duration_since(std::time::UNIX_EPOCH) {
        Ok(d) => Some((
            i64::try_from(d.as_secs()).ok()?,
            i64::from(d.subsec_nanos()),
        )),
        Err(before) => {
            let d = before.duration();
            let s = i64::try_from(d.as_secs()).ok()?;
            let ns = i64::from(d.subsec_nanos());
            if ns == 0 {
                Some((-s, 0))
            } else {
                Some((-s - 1, 1_000_000_000 - ns))
            }
        }
    }
}

/// s218 (`[os.fs.stat]`): the 20-word record — `wolf_rt::fs::stat_record`'s
/// twin, word for word: `[kind, size, modified_ms, have, mode, nlink, uid,
/// gid, blocks, dev, ino, rdev, atime s/ns, mtime s/ns, ctime s/ns, btime
/// s/ns]`, bit `i` of `have` set when word `i` was answered. `None` is the
/// family's `io` (a size or a modification time outside `i64`).
fn fs_stat_record(md: &std::fs::Metadata) -> Option<Vec<i64>> {
    let mut r = vec![0i64; 20];
    let mut have: i64 = 0;
    let mut set = |r: &mut Vec<i64>, i: usize, v: i64| {
        r[i] = v;
        have |= 1 << i;
    };
    set(&mut r, 0, fs_stat_kind(md.file_type()));
    set(&mut r, 1, i64::try_from(md.len()).ok()?);
    let ms = match md.modified().ok()?.duration_since(std::time::UNIX_EPOCH) {
        Ok(d) => i64::try_from(d.as_millis()).ok()?,
        Err(before) => -i64::try_from(before.duration().as_millis()).ok()?,
    };
    set(&mut r, 2, ms);
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        set(&mut r, 4, i64::from(md.mode() & 0o7777));
        set(&mut r, 5, md.nlink() as i64);
        set(&mut r, 6, i64::from(md.uid()));
        set(&mut r, 7, i64::from(md.gid()));
        set(&mut r, 8, md.blocks() as i64);
        set(&mut r, 9, md.dev() as i64);
        set(&mut r, 10, md.ino() as i64);
        set(&mut r, 11, md.rdev() as i64);
        set(&mut r, 12, md.atime());
        set(&mut r, 13, md.atime_nsec());
        set(&mut r, 14, md.mtime());
        set(&mut r, 15, md.mtime_nsec());
        set(&mut r, 16, md.ctime());
        set(&mut r, 17, md.ctime_nsec());
    }
    #[cfg(not(unix))]
    {
        if let Some((s, ns)) = md.accessed().ok().and_then(fs_split_time) {
            set(&mut r, 12, s);
            set(&mut r, 13, ns);
        }
        if let Some((s, ns)) = md.modified().ok().and_then(fs_split_time) {
            set(&mut r, 14, s);
            set(&mut r, 15, ns);
        }
    }
    if let Some((s, ns)) = md.created().ok().and_then(fs_split_time) {
        set(&mut r, 18, s);
        set(&mut r, 19, ns);
    }
    r[3] = have | (1 << 3);
    Some(r)
}

/// s218 (`[os.fs.readlink]`): a `readlink` failure that says "not a
/// link" — `EINVAL` on unix, `ERROR_NOT_A_REPARSE_POINT` on windows.
fn fs_not_a_link(e: &std::io::Error) -> bool {
    e.kind() == std::io::ErrorKind::InvalidInput
        || (cfg!(windows) && e.raw_os_error() == Some(4390))
}

/// One positional read at `off`, the cursor untouched — `pread` on
/// unix; on windows `seek_read` moves the file pointer, so it is put
/// back. `wolf_rt::fs::read_at`'s twin; an interrupted read is retried.
fn fs_read_at_host(f: &std::fs::File, buf: &mut [u8], off: u64) -> std::io::Result<usize> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt as _;
        loop {
            match f.read_at(buf, off) {
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                r => return r,
            }
        }
    }
    #[cfg(windows)]
    {
        use std::io::{Seek as _, SeekFrom};
        use std::os::windows::fs::FileExt as _;
        let mut g = f;
        let at = g.stream_position()?;
        let r = f.seek_read(buf, off);
        g.seek(SeekFrom::Start(at))?;
        r
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (f, buf, off);
        Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
    }
}
