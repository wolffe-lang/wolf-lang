//! The bidirectional body checker (Targets 2, 4, 5).
//!
//! Two judgments — check (`e ⇐ T`) and synthesize (`e ⇒ T`) — on the
//! Pfenning recipe: intro forms check, elim forms synthesize, and the
//! only annotations are item signatures. Inside bodies the DK
//! "complete and easy" discipline runs on a union-find of existential
//! variables with levels ([`crate::unify`]); locals are monomorphic
//! (no let-generalization — a local helper that needs polymorphism
//! becomes a named item).
//!
//! Every constraint carries provenance: a source span plus a
//! machine-readable [`Reason`], threaded through unification so a
//! mismatch reports *where the requirement came from* as a because
//! chain, with structural type diffs for large types and one concrete
//! hint per message.
//!
//! **The ledger-honesty contract:** constructs not yet typeable
//! return [`BodyResult::NotYetCheckable`] — never a guess. Today
//! that set is: region/concurrency expressions (c04/c05), the unsafe
//! tier (c04/c10), std generic data and builtin-type methods,
//! indexing/slicing (`e[…]`, `^n`), and the small c14-backlog tail
//! (loop values, nested items, bound methods as values).
//! String-interpolation holes are accepted at any sized
//! primitive/`str` type; full format-spec validation is s16.
//!
//! The surface is closed: full patterns with Maranget
//! exhaustiveness (`exhaust`, E0801/E0802), method resolution with
//! the X1 receiver-mode law (inherent → in-scope traits; E0803/E0804/
//! E0807), enum variants, trait default bodies against archetype
//! `Self`, the closed coercion set ([`crate::coerce`]) and completed
//! `as` casts (E0805), and open error rows (`! {A, ..}`).
//!
//! The error channel types for real: `!T` carries a
//! structural row, ok-injection generalizes to row-typed contexts,
//! `?` propagates by width check + injection re-tagging (E0602/E0606),
//! `else`/`else |err|` default and handle, `errdefer` is
//! fallible-only, and each `?`/`else`/raise site is a trace point
//! recorded in [`TypedBody`] (the s32 hook). Width subtyping lives in
//! the CHECKING direction here ([`Checker::expect_unify`],
//! [`Checker::row_subset`]) — never inside the unifier.
//!
//! Checking is `(&SigTables, body) → BodyResult` with no shared
//! mutable state — each body is an independent inference problem
//! (Target 5; parallelized in [`crate::typecheck`]).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use wolf_ast::{
    Arg, ArgList, AssignStmt, BinExpr, Block, BracketApply, CallExpr, CastExpr, ClosureExpr,
    ConstDecl, DeferStmt, ExprStmt, FieldInit, FnDecl, ForExpr, FreezeExpr, FromEndExpr, GreenNode,
    IfExpr, InBlock, LetDecl, MatchArm, MatchExpr, MemberExpr, ParenExpr, PathExpr, PrefixExpr,
    RangeExpr, RegionBlock, RegionCap, RegionValue, ReturnExpr, ScopeExpr, SelectExpr, StringExpr,
    StructLit, SyntaxKind, TupleExpr, UnsafeBlock, VarDecl, WhenExpr, WhileExpr, is_expr_kind,
    is_type_kind,
};

use wolf_diag::{Applicability, Diagnostic, Suggestion, codes};
use wolf_span::Span;

use crate::exhaust;
use crate::graph::{BindTarget, ItemKind, Package, Vis};
use crate::prelude;
use crate::sig::{FnSig, GenericSig, ItemSig, Lower, ParamSig, SigTables, StructSig, bindings_for};
use crate::traits::{self, TraitMethod, TraitRef};
use crate::types::{
    MetaTy, PayloadKind, Prim, TyId, TyKind, TypeTable, diff, payload_kind, render, subst,
};
use crate::unify::{NumKind, UnifyErr, VarStore, join, unify};

// ------------------------------------------------------------ contract --

/// Why a body cannot be checked yet: the construct's name and where it
/// sits. Returned instead of guessing (the ledger-honesty contract).
#[derive(Debug, Clone)]
pub struct NotYet {
    pub construct: &'static str,
    pub span: Span,
}

/// The range refusal when the refused range is an `else` fallback
/// (wolf-lang#949, wolf-lang#932). `s[i else 0 + 2..]` is `s[i else (0 + 2..)]`
/// by `[gram.amb.else]`, so the open-ended range the ledger declines is
/// the fallback the program did not mean; the refusal names it.
pub const ELSE_FALLBACK_RANGE: &str =
    "an open-ended or end-relative range as an `else` fallback (slicing)";

/// The refusal of a proc completion value that is not an integer or
/// `()`: the exit reason keeps one word ([conc.proc.join]).
const PROC_RESULT_BEYOND_INT: &str = "proc completion values beyond the int slot";

/// A coded explanation for the byte-view representation refusal (#947).
/// It remains a ledger refusal (exit 4); the code does not reject new
/// programs or change which uses can lend.
pub fn ledger_diagnostic(construct: &str, span: Span) -> Option<Diagnostic> {
    if !construct.starts_with("a lent `bytes()` view")
        && !construct.starts_with("assignment to a lent `bytes()` view")
    {
        return None;
    }
    Some(Diagnostic::error(wolf_diag::codes::E1016, span,
        "the compiled tier cannot use this lent byte view here")
        .with_note(construct)
        .with_note("copy the view to materialize an independent List[byte], or bind text.bytes() before the call; `wolf --explain E1016` shows both patterns"))
}

/// The note a refusal carries to its reader, by construct (wolf-lang#949,
/// wolf-lang#932): the driver prints it under the refusal
/// and `conform-run` records it as `x-unsupported-note`. `None` for
/// every construct with nothing to add.
pub fn ledger_note(construct: &str) -> Option<&'static str> {
    // wolf-lang#1480: the limit stays, so the refusal names the
    // supported hand-backs.
    if construct == PROC_RESULT_BEYOND_INT {
        return Some(
            "A proc's join hands back an integer or `()`. To hand back bytes, send them on a \
             `channel[byte]` before the proc exits and rebuild the list after the join (see \
             `corpus/conc/chan_bytes_after_join.lu`); to hand back storage, move a closed \
             region on `channel[region]`.",
        );
    }
    (construct == ELSE_FALLBACK_RANGE).then_some(
        "the `else` fallback extends to the end of the expression; parenthesise `(… else 0)`",
    )
}

/// The per-body result contract.
#[derive(Debug)]
#[allow(clippy::large_enum_variant)] // Checked is the overwhelmingly common case
pub enum BodyResult {
    /// Fully typed: the body's own table and the recorded types.
    Checked(TypedBody),
    /// A construct outside the checkable set was encountered.
    NotYetCheckable(NotYet),
    /// The body is checkable and wrong.
    Errors(Vec<Diagnostic>),
}

/// How one `recv.method(args)` call dispatches: resolution is
/// fixed and recorded — c04 reads receivers/modes from here, c05
/// lowers the call (static and `dyn` calls resolve identically by
/// name; the strategy is invisible at this layer).
#[derive(Debug, Clone)]
pub enum Dispatch {
    /// An inherent-impl method of the receiver's own type.
    Inherent { ty: String, method: String },
    /// A trait method, through the coherence-unique impl (or the
    /// witness table when `dyn_call`).
    Trait {
        module: usize,
        name: String,
        method: String,
        dyn_call: bool,
    },
    /// `[type.method.resolve]` step (2) (wolf-lang#409): the `pub fn` `name` of
    /// the receiver type's home module (`[type.method.home]`), called
    /// as the free call with the receiver first — `xs.any(p)` IS
    /// `list.any(xs, p)`, one instance, one lowering.
    Home { module: usize, name: String },
}

/// The declared mode surface of one resolved call site (c04):
/// everything `wolf_mem`'s call-site mode agreement and exclusivity
/// checking need, recorded here so the resolution logic lives in one
/// place. Keyed by the call expression's span in [`TypedBody::calls`].
#[derive(Debug, Clone)]
pub struct CallSig {
    /// The callee label as diagnostics render it (`f`, `P.norm`).
    pub callee: String,
    /// The declaration locus (the "declared here" secondary), when
    /// the callee is a declared item (fn-typed values have none).
    pub decl_span: Option<Span>,
    /// `params[0]` is the receiver: the call site spells it as
    /// `recv.m(…)` / `(mut recv).m(…)`, not in the argument list.
    pub has_self: bool,
    /// Enum-variant construction (`Color.Rgb(1, 2, 3)`): arguments
    /// are payload values (moved in), and call-site modes are not
    /// part of the surface.
    pub ctor: bool,
    /// The callee's declared parameters (modes, spans, view sets).
    /// For fn-typed callees these are synthesized mode-`read`
    /// entries — a `fn` type cannot declare `mut`/`take`.
    pub params: Vec<crate::sig::ParamSig>,
    /// A call through the `import c` namespace (`c.malloc(…)`):
    /// unsafe-tier by rule, gated to `unsafe` blocks by wolf_mem
    /// (E1301) and recorded as an attribution fact for c10.
    pub c_call: bool,
    /// This named call crosses a C variadic boundary, including exports.
    pub variadic: bool,
}

impl CallSig {
    /// Compiler-owned raw cursor operations are not external symbols.
    /// A same-named declared function or local function value is NOT one.
    pub fn is_va_builtin(&self) -> bool {
        self.c_call
            && self.decl_span.is_none()
            && matches!(
                self.callee.as_str(),
                "va_start" | "va_arg" | "va_copy" | "va_end"
            )
    }
}

/// Which rule admitted an `as` cast. `Numeric` lowers to a real
/// conversion in c05; `Adapter` and `Identity` are layout no-ops (the
/// layout-identity fact).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CastKind {
    Numeric,
    Adapter,
    Identity,
    /// A raw-tier pointer bridge: `*T ↔ *U` (free retyping,
    /// same tag), integer→pointer (provenance resolved among exposed
    /// tags, `[mem.prov.expose]`), pointer→integer (exposes the tag),
    /// or region→pointer (the region's backing base, for FFI and
    /// allocator work). Typing admits the cast anywhere; `wolf_mem`
    /// gates it to `unsafe` blocks (E1301) and records the expose
    /// fact.
    Raw,
    /// `de9b737` — trait-object construction: `place as dyn Trait`.
    /// Explicit, never a coercion; the operand must denote a PLACE
    /// (binding, field, index — a temporary has no home, E0810), and
    /// the source type must carry the coherence-unique impl of the
    /// dyn-safe trait (E0811). `wolf_mem` sees the cast as a lend of
    /// the place; lowering emits the (data, vtable) pair
    /// (`[abi.native.dyn]`).
    Unsize,
    /// `a900b8c` — `char as int`: TOTAL. Every scalar value fits an
    /// `int`; lowering is a plain zero-extension of the 32-bit scalar.
    CharToInt,
    /// `a900b8c` — `int as char`: TRAPS (overflow, the trapping-cast family) when
    /// the value is not a Unicode scalar — negative, above
    /// `0x10FFFF`, or inside the surrogate gap `0xD800..=0xDFFF`. The
    /// gap check is what keeps "every `str` is valid UTF-8" an
    /// invariant: a `char` holding a surrogate could never be encoded.
    IntToChar,
    /// wolf-lang#229 — `byte as int`: TOTAL. Every octet fits an `int`;
    /// lowering is a zero-extension of the 8-bit cell (the domain has
    /// no negatives, so never a sign-extension).
    ByteToInt,
    /// wolf-lang#229 — `int as byte`: TRUNCATES, never traps. The value's
    /// low eight bits are kept and the rest discarded (`256 as byte`
    /// is `0`, `-1 as byte` is `255`) — the one narrowing `as` with a
    /// ruled low-bits meaning, because a byte type exists to hold the
    /// low octet of whatever arithmetic produced it.
    IntToByte,
}

/// The typed HIR of one body — minimal but real: every recorded
/// expression and local binding with its final (defaulted) type, plus
/// the body's own interned table (per-function independence).
#[derive(Debug)]
pub struct TypedBody {
    pub table: TypeTable,
    /// Solved substitutions at generic calls, including parameters absent
    /// from the result. The closed Map key rule follows these edges.
    pub instantiations: Vec<Instantiation>,
    /// (span, payload type) per `channel[T](n)` whose payload names no type
    /// it may not carry. A `T` of the function's own is checked where a
    /// caller picks it ([conc.chan.type], wolf-lang#1512).
    pub channel_payloads: Vec<(Span, TyId)>,
    /// (span, type) per checked expression, in visit order.
    pub exprs: Vec<(Span, TyId)>,
    /// (name, span, type) per local binding.
    pub locals: Vec<(String, Span, TyId)>,
    /// wolf-lang#210 — the type-dependent half of the binding table: every
    /// member name this body resolved (a field through `.`, a struct
    /// literal or pattern field, an enum variant in value, call or
    /// pattern position, a method or associated function), as (use
    /// token span, declaration name-token span). The declaration may
    /// sit in another file. The resolver's `Resolution::refs` carries
    /// the lexical half; `wolf lsp` navigates both.
    pub member_refs: Vec<(Span, Span)>,
    /// Every `defer`/`errdefer` in declaration order: `true` =
    /// `errdefer` (error-path-only). Lowering builds the strict-LIFO
    /// interleave from exactly this record; no unwinding anywhere.
    pub cleanups: Vec<(Span, bool)>,
    /// Error-trace hook points: every `?` propagation,
    /// `else` observation, and error-tag injection site, in visit
    /// order. Debug builds write one trace entry per point ([abi.err.
    /// trace]); the runtime buffer is s32's.
    pub trace_points: Vec<Span>,
    /// Comptime call sites (s16): every call to a `comptime fn`
    /// or reflection intrinsic in this (runtime) body, in visit
    /// order. The package-level comptime pass evaluates exactly
    /// these ([`crate::ctfe::run_package`]).
    pub comptime_calls: Vec<Span>,
    /// Folded comptime values (`3d5cee6`): the subset of `comptime_calls`
    /// whose evaluation succeeded with a runtime-shaped value, keyed
    /// by call-site span. Both executing lanes read the constant from
    /// here instead of stepping into (or refusing) the comptime call.
    pub comptime_folds: Vec<(Span, crate::ctfe::Fold)>,
    /// Warnings from an otherwise-clean body (E0802 unreachable arms):
    /// the body still counts as `Checked` — warnings never fail a
    /// rung — but every one is surfaced and snapshot-reviewed.
    pub warnings: Vec<Diagnostic>,
    /// Every method-call dispatch decision, in visit order.
    pub dispatch: Vec<(Span, Dispatch)>,
    /// Every `as` cast: (site, source type, target type, kind).
    pub casts: Vec<(Span, TyId, TyId, CastKind)>,
    /// Every coercion the checker inserted, in visit order: the
    /// closed set of [`crate::coerce`], nothing else — c04 extends the
    /// table (tier adjustments) without reopening the checker.
    pub coercions: Vec<(Span, crate::coerce::Coercion)>,
    /// Per-`match` facts: (span, exhaustive-without-default). The lowering's
    /// decision trees start from exactly this annotation.
    pub matches: Vec<(Span, bool)>,
    /// Every resolved call site's declared mode surface, in visit
    /// order: direct calls, method calls (`has_self`),
    /// qualified trait calls, fn-typed-value calls, and enum-variant
    /// construction (`ctor`). `wolf_mem` reads argument modes and
    /// view sets from here — never by re-resolving.
    pub calls: Vec<(Span, CallSig)>,
    /// The `8f49989` conc lowering handoff: per `s.spawn(fn() { … })` call
    /// site (keyed by the METHOD-CALL expression's span), the task
    /// closure's capture set in first-use order — every enclosing
    /// binding the closure body reads, with its final type. Captures
    /// are by-copy (S-10; E1101 already rejected the dangerous
    /// shapes), so this list IS the closure environment layout input
    /// for wolf_wir. Bindings are named — lowering resolves each name
    /// in its own scope at the spawn site.
    pub task_captures: Vec<(Span, Vec<TaskCapture>)>,
    /// `[type.unit.discard]`: the `!()` tails this body discards in a
    /// unit context, in visit order — W0601 sites for the typed wave,
    /// beside the non-trailing statements it finds on its own.
    pub unit_discards: Vec<Span>,
    /// wolf-lang#373 (wolf-lang#355, `[mem.region.proc]`): every function this
    /// body names in a `spawn proc f(args)`, as the resolved
    /// `(module, item name)` — the same pair `named_fn_target`
    /// answers, so an imported entry is recorded in the module that
    /// DEFINES it. `wolf_mem` reads the package-wide union to decide
    /// which bodies lower with a proc-local ambient region instead of
    /// the caller's; it must never re-resolve the name itself.
    pub proc_entries: Vec<(usize, String)>,
}

/// One generic call substitution, in the containing body's type table.
#[derive(Debug, Clone)]
pub struct Instantiation {
    pub callee: Callee,
    pub span: Span,
    pub arguments: BTreeMap<String, TyId>,
}

/// What an instantiation runs. A trait method names no one body: the
/// impl that `Self` selects runs its own method, or the trait's default
/// when it writes none, exactly as both machines route the call.
#[derive(Debug, Clone)]
pub enum Callee {
    /// A function or inherent method, by its declaration's name span.
    Declared(Span),
    /// A trait method; `arguments` binds `Self` and the method's own
    /// generics by the trait's names.
    Trait { trait_ref: TraitRef, method: String },
}

/// One captured binding of a task closure (the `8f49989` handoff record).
#[derive(Debug, Clone)]
pub struct TaskCapture {
    /// The binding's name, resolvable at the spawn site.
    pub name: String,
    /// The binding's (zonked) type.
    pub ty: TyId,
}

impl TypedBody {
    /// Render a local's final type (test/tooling surface).
    pub fn local_type(&self, name: &str) -> Option<String> {
        self.locals
            .iter()
            .find(|(n, _, _)| n == name)
            .map(|(_, _, t)| render(&self.table, *t, &|_| Err("_")))
    }
}

/// One body to check: a function body, an item initializer, or
/// an impl member body.
#[derive(Debug, Clone)]
pub struct BodyRef {
    pub module: usize,
    pub file: usize,
    /// Item name (diagnostics + bench identity).
    pub name: String,
    /// Ordinal among the file root's item nodes.
    pub decl: usize,
    /// For impl member bodies: the member's ordinal among the impl's
    /// item nodes (`None` for top-level bodies).
    pub member: Option<usize>,
}

// ---------------------------------------------------------- provenance --

/// Machine-readable constraint provenance: *why* a type was
/// required. Rendered as the because chain of a mismatch.
#[derive(Debug, Clone)]
pub enum Reason {
    ReturnOfFn(String),
    ArgOfCall {
        callee: String,
        index: usize,
    },
    IfCondition,
    WhileCondition,
    MatchGuard,
    LetAnnotation(String),
    OpOperands(String),
    AssignTo(String),
    StructField(String),
    ForRange,
    /// A list literal's element, checked against the first element's
    /// type or against the expectation's (wolf-lang#357, `[type.list.lit]`).
    ListElement,
    Pattern,
    /// An `if` without `else` produces `()`.
    BareIf,
    /// Loop bodies produce `()`.
    LoopBody,
    ClosureBody,
    /// `return` inside a closure returns from the closure (#268,
    /// `[type.closure.return]`): its operand types against the
    /// closure's own result, never the enclosing function's.
    ClosureReturn,
    GlobalInit(String),
    /// An error tag's declared payload type.
    TagPayload {
        tag: String,
        index: usize,
    },
    /// The `else` fallback produces the ok half of the fallible value.
    ElseFallback,
    /// A method call's receiver.
    Receiver(String),
    /// The target of `in r { … }` must be a region value (X4).
    InTarget,
    /// The operand of `freeze` must be a region value
    /// (`[mem.region.freeze.1]`) — or a region block, which types as
    /// its body's value.
    FreezeTarget,
    /// A `when` operand must be a sync value (`[conc.when.order]`).
    WhenOperand,
    /// A select arm's source must be a channel (`[conc.select.ready]`).
    SelectSource,
    /// A region's `cap:` budget is a byte count (wolf-lang#204,
    /// `[mem.region.cap.1]`).
    RegionCap,
}

impl Reason {
    /// "…, but {phrase} `T`" — the requirement rendered mid-sentence.
    fn phrase(&self) -> String {
        match self {
            Reason::ReturnOfFn(f) => format!("`{f}` must return"),
            Reason::ArgOfCall { callee, index } => {
                format!(
                    "`{callee}` needs its {} argument to be",
                    ordinal(*index + 1)
                )
            }
            Reason::IfCondition => "an `if` condition must be".to_string(),
            Reason::WhileCondition => "a `while` condition must be".to_string(),
            Reason::MatchGuard => "a match guard must be".to_string(),
            Reason::LetAnnotation(n) => format!("`{n}` is declared as"),
            Reason::OpOperands(op) => format!("the other side of `{op}` makes it"),
            Reason::AssignTo(p) => format!("`{p}` is"),
            Reason::StructField(n) => format!("the field `{n}` is"),
            Reason::ForRange => "the range's start makes this".to_string(),
            Reason::ListElement => "the list's first element makes this".to_string(),
            Reason::Pattern => "the pattern requires".to_string(),
            Reason::BareIf => "an `if` without `else` produces".to_string(),
            Reason::LoopBody => "a loop body produces".to_string(),
            Reason::ClosureBody => "the closure's context needs".to_string(),
            Reason::ClosureReturn => "the closure returns".to_string(),
            Reason::GlobalInit(n) => format!("`{n}` is declared as"),
            Reason::TagPayload { tag, index } => {
                format!(
                    "the tag `{tag}` declares its {} payload as",
                    ordinal(*index + 1)
                )
            }
            Reason::ElseFallback => "the `else` fallback must produce".to_string(),
            Reason::Receiver(m) => format!("`{m}`'s receiver must be"),
            Reason::InTarget => "the target of `in` must be".to_string(),
            Reason::FreezeTarget => "the target of `freeze` must be".to_string(),
            Reason::WhenOperand => "a `when` operand must be".to_string(),
            Reason::SelectSource => "a select arm receives from".to_string(),
            Reason::RegionCap => "a region's `cap:` budget is a byte count —".to_string(),
        }
    }

    /// The secondary-span label of the because locus.
    fn because_label(&self) -> &'static str {
        match self {
            Reason::ReturnOfFn(_) => "the return type is declared here",
            Reason::ArgOfCall { .. } => "the parameter is declared here",
            Reason::IfCondition | Reason::WhileCondition | Reason::MatchGuard => {
                "the condition starts here"
            }
            Reason::LetAnnotation(_) => "the annotation is here",
            Reason::OpOperands(_) => "this operand fixed the type",
            Reason::AssignTo(_) => "the assignment target is here",
            Reason::StructField(_) => "the field is declared here",
            Reason::ForRange => "the start endpoint is here",
            Reason::ListElement => "the first element is here",
            Reason::Pattern => "the pattern is here",
            Reason::BareIf => "there is no `else` branch on this `if`",
            Reason::LoopBody => "the loop starts here",
            Reason::ClosureBody => "the closure starts here",
            Reason::ClosureReturn => "the closure starts here",
            Reason::GlobalInit(_) => "the annotation is here",
            Reason::TagPayload { .. } => "the row is declared here",
            Reason::ElseFallback => "the fallible expression is here",
            Reason::Receiver(_) => "the method is declared here",
            Reason::InTarget => "the `in` block starts here",
            Reason::FreezeTarget => "the `freeze` is here",
            Reason::WhenOperand => "the `when` set is acquired here",
            Reason::SelectSource => "the select arm is here",
            Reason::RegionCap => "the region is created here",
        }
    }
}

fn ordinal(n: usize) -> String {
    let suffix = match (n % 10, n % 100) {
        (1, 11) | (2, 12) | (3, 13) => "th",
        (1, _) => "st",
        (2, _) => "nd",
        (3, _) => "rd",
        _ => "th",
    };
    format!("{n}{suffix}")
}

/// A checking-mode expectation: the required type plus its provenance.
#[derive(Debug, Clone)]
struct Expect {
    ty: TyId,
    reason: Reason,
    /// The because locus (`None` when the reason is self-evident at
    /// the primary span).
    because: Option<Span>,
}

// -------------------------------------------------------------- checker --

type R<T> = Result<T, NotYet>;

/// Brackets hold expressions; a missing type name is a program
/// error, while a shape we cannot read as a type is still a refusal.
enum BracketTypeError {
    Unresolved { name: String, span: Span },
    Declined(NotYet),
}

struct LoopCtx {
    saw_break: bool,
}

/// The impl-search depth rail for blanket-impl chains.
const SAT_DEPTH: u32 = 8;

/// `[type.min.zip]` (wolf-lang#1090, wolf-lang#708): every use of the free `zip`,
/// declined with the clause's reason.
const FREE_ZIP: &str = "the prelude's free `zip`, which no clause gives a meaning \
                        (`std.list`'s method `xs.zip(ys)` is the spelling)";

/// Why a type must satisfy a trait (trait obligations, discharged at
/// body end once inputs are solved).
#[derive(Debug, Clone)]
enum OblOrigin {
    /// Instantiating `callee`'s generic parameter `param`.
    Instantiation { callee: String, param: String },
    /// A qualified call `Trait.method(…)` constrains its `Self`.
    Qualified { method: String },
    /// An operator on a user type dispatches through its trait
    /// (`[type.trait.op]`, wolf-lang#328): `+` needs `Add`, `==` needs `Eq`.
    Operator { op: String },
}

/// The shape an operator trait's method must have (`[type.trait.op]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OpShape {
    /// `fn m(self, other: Self) -> Self` — `+ - * / %`.
    Arith,
    /// `fn neg(self) -> Self` — prefix `-`.
    Neg,
    /// `fn eq(self, other: Self) -> bool` — `==` / `!=`.
    Eq,
    /// `fn cmp(self, other: Self) -> Ordering` — `< <= > >= <=>`.
    Cmp,
}

#[derive(Debug, Clone)]
struct Obligation {
    ty: TyId,
    tr: TraitRef,
    /// Primary span: the call-site argument (or call) to blame.
    span: Span,
    /// Where the bound was declared (the secondary).
    bound_span: Option<Span>,
    origin: OblOrigin,
}

/// One integer literal pattern or range end (`[gram.pat.lit]`,
/// wolf-lang#1058): where it is, the `{integer}` var it took, its value.
#[derive(Debug, Clone)]
struct LitPat {
    span: Span,
    ty: TyId,
    value: i128,
    /// A range's exclusive high end carries its low end's text, so the
    /// end one past the maximum can be answered with the inclusive range.
    exclusive_after: Option<String>,
}

/// How a binding the checker made was introduced: what E0410 needs to know
/// about a name in the cases only a type can decide (wolf-lang#1079).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Origin {
    /// A parameter, a `var`, a `const`, a `when` operand, an item: nothing
    /// this checker refuses a write to.
    Plain,
    /// A `let` binder; the span is its `let` keyword (E0410's secondary
    /// label and fix-it anchor).
    Let(Span),
    /// A name a pattern binds outside `let` and `var`: a `match` arm, a
    /// `for` header, an `else |…|` handler, a `select` receive. It binds
    /// as `let` does (`[gram.pat.let]`).
    Pattern,
}

/// The checker's view of binding provenance, beside its lexical scopes
/// (wolf-lang#1079). The resolve rung reports E0410 for every write it can see is to
/// a `let`; a bare arm name is a test or a binding by the scrutinee's type
/// (`[gram.pat.binder]`), so the writes through an arm that tested and
/// bound nothing are this checker's (`[gram.pat.nullary.scope]`).
#[derive(Default)]
struct BindState {
    /// Parallel to `Checker::scopes`: each binding's origin and binder span.
    origins: Vec<Vec<(Origin, Span)>>,
    /// The origin [`Checker::bind`] records; set around a binder's pattern.
    origin: Option<Origin>,
    /// Per `match` arm (and refutable `else` handler) being checked: the
    /// index of the scope its pattern binds into, and each bare name that
    /// pattern read as a case test rather than a binding.
    arm_tests: Vec<(usize, Vec<(String, Span)>)>,
    /// One frame per pattern (or parameter list) being bound: each name it
    /// has bound, where, at what type (`[gram.pat.names]`, E0827). An
    /// or-pattern's alternatives each take a frame of their own.
    names: Vec<(NameFrame, BoundNames)>,
    /// W0605: simple binders mapped to the call that produced their
    /// value. Key by the name token's span, not the spelling (shadowing).
    producers: HashMap<Span, Span>,
    /// Bare holes and their call origins, checked after row inference.
    holes: Vec<(Span, TyId, Option<Span>)>,
}

/// The names one pattern (or parameter list) bound: each name, the binder's
/// span, and its type (`[gram.pat.names]`).
type BoundNames = Vec<(String, Span, TyId)>;

/// What a [`BindState::names`] frame is the names of: E0827's wording.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NameFrame {
    Pattern,
    Params,
}

struct Checker<'a> {
    sigs: &'a SigTables,
    module: usize,
    file: usize,
    lo: Lower<'a>,
    vars: VarStore,
    /// Lexical scopes: `(name, type)`. Binding *immutability* (E0410)
    /// is the resolve rung's law since `6bfff9a` (DIV-2026-010) — this
    /// checker no longer tracks `let` provenance.
    scopes: Vec<Vec<(String, TyId)>>,
    /// wolf-lang#466 (wolf-lang#485): per scope, the entries of `scopes` that a
    /// nested fn with a `mut` or `take` parameter bound — (index in
    /// the scope, index into `nested_fns`). A fn TYPE carries no
    /// modes, so a call through the name reads the declaration here.
    scope_fns: Vec<Vec<(usize, u32)>>,
    /// The declared parameters of each moded nested fn.
    nested_fns: Vec<Vec<ParamSig>>,
    /// The callee path of the moded nested-fn call being checked: its
    /// one sanctioned use (every other use is a value, refused).
    nested_callee: Option<Span>,
    diags: Vec<Diagnostic>,
    exprs: Vec<(Span, TyId)>,
    locals: Vec<(String, Span, TyId)>,
    /// (return type, fn name, because span) of the enclosing function.
    ret: Option<(TyId, String, Span)>,
    generics: Vec<String>,
    /// Rigid name → declared bounds (the archetype facts).
    bounds: traits::Bounds,
    /// Rigid name → (declaration span, has any bound) for the
    /// add-this-bound suggestion.
    generic_info: BTreeMap<String, (Span, bool)>,
    /// The impl self type when checking an impl member body.
    self_ty: Option<TyId>,
    /// Bound obligations, discharged after defaulting.
    obligations: Vec<Obligation>,
    /// Satisfaction cache keyed on (type, trait) — the trait contract.
    sat_cache: HashMap<(TyId, usize, String), bool>,
    /// The receiver of the `Map` index the assignment being checked
    /// writes through (wolf-lang#324): set by [`Self::bracket_place_type`],
    /// read once by [`Self::check_assign`] to turn a compound operator
    /// into E0417. `None` between statements.
    map_index_place: Option<(Span, String)>,
    level: u32,
    in_closure: bool,
    /// Inside a `defer`/`errdefer` expression (wolf-lang#509, `[type.row.defer]`):
    /// the keyword's span and whether it is an `errdefer`. A `?` that
    /// would leave the enclosing function from here is E0611 — the
    /// function is already leaving when the expression runs. Cleared
    /// at a closure boundary: a `?` in a closure's body is the
    /// closure's own.
    in_defer: Option<(Span, bool)>,
    loops: Vec<LoopCtx>,
    /// `defer`/`errdefer` sites in declaration order.
    cleanups: Vec<(Span, bool)>,
    /// `?` / `else` / tag-injection trace hook points.
    trace_points: Vec<Span>,
    /// Comptime call sites in visit order (s16 → the ctfe pass).
    comptime_calls: Vec<Span>,
    /// Inside a `comptime fn` body: its own calls evaluate only when
    /// the evaluator walks them — never registered as root sites.
    in_comptime_fn: bool,
    in_variadic: bool,
    va_start_seen: Option<Span>,
    /// Row-sealing mode: tags raised or propagated by this body
    /// are absorbed here instead of width-checked; diagnostics are
    /// discarded by the caller ([`collect_body_rows`]).
    collect: Option<RowSink>,
    /// Where an extend-the-row fix-it inserts, for this function.
    row_fix: Option<RowFix>,
    /// Method-dispatch decisions in visit order.
    dispatch: Vec<(Span, Dispatch)>,
    /// `as` casts in visit order.
    casts: Vec<(Span, TyId, TyId, CastKind)>,
    /// Inserted coercions in visit order.
    coercions: Vec<(Span, crate::coerce::Coercion)>,
    /// Every `match` in the body, checked for exhaustiveness and
    /// reachability at body end, once types are final.
    match_recs: Vec<MatchRec>,
    /// Per-match exhaustiveness facts, filled by [`Checker::check_matches`].
    match_facts: Vec<(Span, bool)>,
    /// Resolved call-site mode surfaces in visit order.
    calls: Vec<(Span, CallSig)>,
    instantiations: Vec<Instantiation>,
    /// Sendable channel payloads in visit order.
    channel_payloads: Vec<(Span, TyId)>,
    /// Range expressions sitting in a SLICE position that the
    /// bracket syntax does not spell — today exactly `s.get(a..b)`'s
    /// argument (#164). `[mem.str.get]`: "End-relative endpoints
    /// (`^n`) and open ends resolve exactly as in `s[a..b]` before
    /// the domain question is asked", so the range is typed by
    /// [`Checker::check_slice_endpoints`], not by the general
    /// range-value rule that refuses those forms.
    slice_pos_ranges: HashSet<Span>,
    /// The fallback operand of every `else` checked so far (wolf-lang#949,
    /// wolf-lang#932): a refused range that IS one of these is reported
    /// as [`ELSE_FALLBACK_RANGE`], because the program meant
    /// `(x else 0) + 2..` and the fallback swallowed the range.
    else_fallbacks: HashSet<Span>,
    /// Member resolutions (wolf-lang#210): (use span, declaration name span).
    member_refs: Vec<(Span, Span)>,
    /// Every tag name spelled in an error row of the item under check
    /// — the resolver's lowercase-deferral set, recomputed here so a
    /// lowercase name it deferred is refused honestly instead of
    /// silently ([`crate::resolve::lexical_row_tags`], #4).
    row_tags: BTreeSet<String>,
    /// wolf-lang#348: the enum a checked position expects, while its
    /// expression is synthesized — the bare-variant fix-it leads with it.
    expect_enum: Option<String>,
    /// wolf-lang#1085: the span of the expression being checked against
    /// the enclosing function's result (a `return` operand or the body's
    /// tail) while it is synthesized — the one position where an
    /// undeclared capitalized name could have been meant as a raise.
    raise_operand: Option<Span>,
    /// wolf-lang#347: `{integer}` var roots that defaulted to `i32`
    /// although a bound on them rejects `i32` — with the integer types
    /// that DO satisfy every bound (none, or more than one).
    literal_default_miss: HashMap<u32, Vec<Prim>>,
    /// wolf-lang#458: the integer literals an unannotated binding's
    /// initializer term is built from (report spans, as
    /// [`Checker::check_literal_fit`] keys them). Such a literal has no
    /// context of its own (`[type.numlit.propagate]`: adoption does not
    /// cross a binding), so it takes `i32` and must fit it, whatever a
    /// later use of the binding decides for the VALUE.
    binding_lits: HashSet<Span>,
    /// wolf-lang#1135: each such literal term whose exact value does not
    /// fit `i32` though every literal in it does (its span and its
    /// value). The term has its literals' missing context, so its value
    /// takes `i32` as theirs do, whatever a later use decides for the
    /// binding: [`Checker::check_literal_fit`] reports each as E0415.
    binding_terms: Vec<(Span, i128)>,
    /// wolf-lang#1058 (`[gram.pat.lit]`): every integer literal pattern
    /// and range end, as it was checked — the `{integer}` var it took
    /// (unified with the scrutinee) and its value.
    /// [`Checker::check_literal_fit`] ranges each against its final type,
    /// as it ranges an expression's literals.
    lit_pats: Vec<LitPat>,
    /// The `{integer}` var roots [`Checker::finish_defaulting`] gave a
    /// type, so a literal pattern's E0415 can say its `i32` is the
    /// default's (`[type.numlit.default]`), not an annotation's.
    defaulted_ints: HashSet<u32>,
    /// Lexically enclosing `when` blocks, outermost first
    /// ([conc.when.nonest]): a non-empty stack makes another `when`
    /// E1103. The stack survives into closures deliberately — the
    /// clause's word is *lexically*.
    when_stack: Vec<Span>,
    /// Binding provenance for the checker's E0410 (wolf-lang#1079).
    binds: BindState,
    /// wolf-lang#373: `spawn proc f(args)` targets resolved in this body
    /// (`[mem.region.proc]`), in visit order.
    proc_entries: Vec<(usize, String)>,
    /// Inside the argument of a `s.spawn(…)` call ([conc.task.spawn]):
    /// the scope depth at the spawn site and the spawn call's span.
    /// An assignment whose target binding sits below that depth writes
    /// captured enclosing state — E1101, unless the binding is a
    /// `sync` type or a `when`-body payload rebind.
    spawn_ctx: Option<(usize, Span)>,
    /// Per-closure raised-row frames (`8f49989` closure rows): a `?` inside
    /// a closure absorbs its operand's tags into the innermost frame,
    /// and the closure's return type wraps into `!T` with the union.
    closure_rows: Vec<Vec<(String, Vec<TyId>)>>,
    /// The innermost closure's result type and span (#268,
    /// `[type.closure.return]`): what a `return` inside a closure
    /// types against — the context's result on a checked closure, a
    /// fresh var the body's tail also meets on a synthesized one, the
    /// declared return type on a nested fn. Pushed and popped beside
    /// `closure_rows`. Only a named nested function has a name span;
    /// unlike a closure, it does not infer a row from its body.
    closure_rets: Vec<(TyId, Span, Option<Span>)>,
    /// Active task-capture collection frames (`8f49989` handoff): pushed
    /// around a spawn argument's checking; a local resolving BELOW
    /// the frame's depth limit records into the frame — the
    /// resolution-driven capture set, S-10's by-copy law made data.
    capture_frames: Vec<CaptureFrame>,
    /// Finished capture sets, keyed by spawn call-site span (`8f49989`).
    /// `fc7fdec`: every closure ALSO records its own set, keyed by the
    /// closure expression's span — the same resolution-driven
    /// machinery, so the WIR and mem tiers read one record for both
    /// the spawn form and the general closure value.
    task_captures: Vec<(Span, Vec<TaskCapture>)>,
    /// The most recently finished closure's raised row (`8f49989`): what
    /// its `?`s absorbed, empty when it cannot fail. The spawn typing
    /// consumes this to type the scope re-raise ([conc.task.fail]).
    last_closure_row: Vec<(String, Vec<TyId>)>,
    /// `[type.unit.discard]` (wolf-lang#288, wolf-lang#275): every `!()` tail
    /// accepted where `()` was expected — a loop body's, an else-less
    /// `if`'s, a unit function's. The block's value is `()`, nothing
    /// consumes the tail, and the typed wave warns W0601 at each.
    unit_discards: Vec<Span>,
}

/// One in-flight capture-collection frame (`8f49989`).
struct CaptureFrame {
    /// Bindings at depths below this capture (the spawn site's depth).
    limit: usize,
    /// (name, type) in first-use order, deduped by name.
    caps: Vec<(String, TyId)>,
}

/// One `match` recorded for the body-end exhaustiveness pass:
/// patterns already lowered to the engine's IR during typing, the
/// scrutinee zonked when the pass runs.
struct MatchRec {
    /// The `match` keyword-to-brace span (E0801's primary).
    span: Span,
    scrut: TyId,
    /// (lowered pattern, has-guard, pattern span) per arm.
    arms: Vec<(exhaust::Pat, bool, Span)>,
}

/// The sink of a row-collection pass (row sealing): every tag the
/// body raises or propagates, with payload types in the body's table.
#[derive(Debug, Default)]
pub(crate) struct RowSink {
    pub tags: Vec<(String, Vec<TyId>)>,
}

impl RowSink {
    fn add(&mut self, name: &str, payload: Vec<TyId>) {
        if !self.tags.iter().any(|(n, _)| n == name) {
            self.tags.push((name.to_string(), payload));
        }
    }
}

/// How to machine-extend the enclosing function's error row.
#[derive(Clone, Copy, Debug)]
enum RowFix {
    /// An explicit `! {…}` exists: insert `, Tag` before its `}`.
    ExtendRow { insert_at: Span },
    /// A `-> T` with no row: append ` ! {Tag}` after the return type.
    AddRow { insert_at: Span },
}

/// What a width check found lacking: the tags the receiving row does
/// not include (name + payload types, for exact rendering), payload
/// conflicts on shared tags `(tag, found, wanted)`, and an abstract
/// tail that blocked the check.
#[derive(Debug, Default)]
struct RowLack {
    missing: Vec<(String, Vec<TyId>)>,
    conflicts: Vec<(String, String, String)>,
    abstract_tail: Option<String>,
    /// The value's row is open (`..`) but the receiving row is closed:
    /// the unlisted remainder has nowhere to go.
    open_into_closed: bool,
}

impl RowLack {
    fn is_empty(&self) -> bool {
        self.missing.is_empty()
            && self.conflicts.is_empty()
            && self.abstract_tail.is_none()
            && !self.open_into_closed
    }
}

/// The extend-the-row fix-it site of a signature, if one exists. An
/// inferred (`-> !T`) row absorbs everything, so it never needs one.
fn row_fix_of(sig: &FnSig, table: &TypeTable) -> Option<RowFix> {
    if let Some(rs) = sig.row_span {
        // Insert just before the row's closing `}`.
        let at = rs.hi.saturating_sub(1);
        return Some(RowFix::ExtendRow {
            insert_at: Span::new(rs.file, at, at),
        });
    }
    let ret_span = sig.ret_span?;
    match table.kind(sig.ret) {
        // `-> !T` (inferred or member empty-row): nothing to extend.
        TyKind::ErrUnion(..) => None,
        _ => Some(RowFix::AddRow {
            insert_at: Span::new(ret_span.file, ret_span.hi, ret_span.hi),
        }),
    }
}

/// Check one body against the elaborated signatures. Pure in
/// `(&Package, &SigTables, &BodyRef)` — no shared mutable state.
pub fn check_body(pkg: &Package, sigs: &SigTables, body: &BodyRef) -> BodyResult {
    let _progress = wolf_span::progress::span(
        "unit",
        &pkg.modules[body.module].dotted(),
        "typecheck",
        &body.name,
    );
    let outer = pkg.files[body.file]
        .parse
        .root
        .nodes()
        .filter(|n| n.kind.is_item())
        .nth(body.decl)
        .expect("body decl index valid");
    let node = match body.member {
        None => outer,
        Some(mi) => outer
            .nodes()
            .filter(|n| n.kind.is_item())
            .nth(mi)
            .expect("impl member index valid"),
    };
    // #34 — a nested error row (`T ! {a} ! {b}`, or `!T ! {a}`)
    // FLATTENS at signature elaboration ([`Lower::err_union_flat`]);
    // by the time a body checks, the layers are one union and nothing
    // here needs to know they were ever spelled apart.
    let mut c = Checker {
        sigs,
        module: body.module,
        file: body.file,
        lo: Lower::new(pkg, sigs.table.clone()),
        vars: VarStore::new(),
        scopes: Vec::new(),
        scope_fns: Vec::new(),
        nested_fns: Vec::new(),
        nested_callee: None,
        diags: Vec::new(),
        exprs: Vec::new(),
        locals: Vec::new(),
        ret: None,
        generics: Vec::new(),
        bounds: traits::Bounds::new(),
        generic_info: BTreeMap::new(),
        self_ty: None,
        binds: BindState::default(),
        obligations: Vec::new(),
        sat_cache: HashMap::new(),
        map_index_place: None,
        level: 0,
        in_closure: false,
        in_defer: None,
        loops: Vec::new(),
        cleanups: Vec::new(),
        trace_points: Vec::new(),
        comptime_calls: Vec::new(),
        in_comptime_fn: false,
        in_variadic: false,
        va_start_seen: None,
        collect: None,
        row_fix: None,
        dispatch: Vec::new(),
        casts: Vec::new(),
        coercions: Vec::new(),
        match_recs: Vec::new(),
        match_facts: Vec::new(),
        calls: Vec::new(),
        instantiations: Vec::new(),
        channel_payloads: Vec::new(),
        slice_pos_ranges: HashSet::new(),
        else_fallbacks: HashSet::new(),
        member_refs: Vec::new(),
        row_tags: BTreeSet::new(),
        expect_enum: None,
        raise_operand: None,
        literal_default_miss: HashMap::new(),
        binding_lits: HashSet::new(),
        binding_terms: Vec::new(),
        lit_pats: Vec::new(),
        defaulted_ints: HashSet::new(),
        when_stack: Vec::new(),
        spawn_ctx: None,
        proc_entries: Vec::new(),
        closure_rows: Vec::new(),
        closure_rets: Vec::new(),
        capture_frames: Vec::new(),
        task_captures: Vec::new(),
        last_closure_row: Vec::new(),
        unit_discards: Vec::new(),
    };
    let outcome = match body.member {
        None => c.run(node, body),
        Some(mi) if outer.kind == SyntaxKind::TraitDecl => {
            c.run_trait_member(outer, node, body, mi)
        }
        Some(mi) => c.run_impl_member(node, body, mi),
    };
    match outcome {
        Err(nyc) => BodyResult::NotYetCheckable(nyc),
        Ok(()) => {
            c.finish_defaulting();
            c.discharge_obligations();
            // Exhaustiveness/reachability runs once types are final:
            // E0801 errors, E0802 warnings.
            c.check_matches();
            // Literal-fit runs once types are final too (E0415): a
            // value the decided type cannot hold is the front end's
            // rejection, never lowering's [const-range] ICE (#151).
            c.check_literal_fit(node);
            // wolf-lang#573 (`[abi.layout.packed]`): a packed field is never
            // lent (E0819) — once types are final.
            c.check_packed_lends(node);
            c.warn_fallible_holes();
            // Cascade suppression: diagnostics inside parse-wrecked
            // regions stay quiet.
            let mut sink = wolf_diag::Diagnostics::new();
            for &region in &c.lo.pkg.files[body.file].parse.error_regions {
                sink.suppress(region);
            }
            let mut diags = Vec::new();
            for d in c.diags {
                sink.push(d);
            }
            diags.extend(sink.into_vec());
            wolf_diag::sort_diagnostics(&mut diags);
            // Warnings never fail a body: an error-free body checks,
            // carrying its warnings in the typed HIR.
            let has_errors = diags
                .iter()
                .any(|d| d.severity == wolf_diag::Severity::Error);
            if !has_errors {
                // Zonk the recorded types to their final solutions.
                let exprs = c
                    .exprs
                    .iter()
                    .map(|&(s, t)| (s, zonk(&mut c.lo.table, &c.vars, t)))
                    .collect();
                let locals = c
                    .locals
                    .iter()
                    .map(|(n, s, t)| (n.clone(), *s, zonk(&mut c.lo.table, &c.vars, *t)))
                    .collect();
                let casts = c
                    .casts
                    .iter()
                    .map(|&(s, f, t, k)| {
                        (
                            s,
                            zonk(&mut c.lo.table, &c.vars, f),
                            zonk(&mut c.lo.table, &c.vars, t),
                            k,
                        )
                    })
                    .collect();
                // A call surface recorded while its parameter
                // slots were still inference variables (the
                // `TyKind::Var` callee arm) carries them unsolved:
                // zonk every recorded call the way the expression
                // and local tables are zonked (#311).
                let calls_zonked = {
                    let mut cs = c.calls;
                    for (_, sig) in &mut cs {
                        for p in &mut sig.params {
                            p.ty = zonk(&mut c.lo.table, &c.vars, p.ty);
                        }
                    }
                    cs
                };
                let task_captures = {
                    let mut tc = c.task_captures;
                    for (_, caps) in &mut tc {
                        for cap in caps {
                            cap.ty = zonk(&mut c.lo.table, &c.vars, cap.ty);
                        }
                    }
                    tc
                };
                let instantiations = c
                    .instantiations
                    .into_iter()
                    .map(|mut inst| {
                        for ty in inst.arguments.values_mut() {
                            *ty = zonk(&mut c.lo.table, &c.vars, *ty);
                        }
                        inst
                    })
                    .collect();
                let channel_payloads = c
                    .channel_payloads
                    .iter()
                    .map(|&(s, t)| (s, zonk(&mut c.lo.table, &c.vars, t)))
                    .collect();
                BodyResult::Checked(TypedBody {
                    table: c.lo.table,
                    instantiations,
                    channel_payloads,
                    exprs,
                    locals,
                    cleanups: c.cleanups,
                    trace_points: c.trace_points,
                    comptime_calls: c.comptime_calls,
                    comptime_folds: Vec::new(),
                    warnings: diags,
                    dispatch: c.dispatch,
                    casts,
                    coercions: c.coercions,
                    matches: c.match_facts,
                    calls: calls_zonked,
                    member_refs: c.member_refs,
                    task_captures,
                    unit_discards: c.unit_discards,
                    proc_entries: c.proc_entries,
                })
            } else {
                BodyResult::Errors(diags)
            }
        }
    }
}

/// Row-collection entry (row sealing): run the checker over `body` in
/// absorb mode — tags raised into the function's own (marked) row and
/// rows propagated into it by `?`/return are recorded instead of
/// width-checked. Diagnostics are discarded: the final per-body check
/// re-runs against the sealed row and owns all reports. A
/// NotYetCheckable refusal yields whatever was collected up to it (the
/// refusal already stops the file's rung). Returns the tags (payload
/// types zonked and defaulted) plus the table they live in.
pub(crate) fn collect_body_rows(
    pkg: &Package,
    sigs: &SigTables,
    body: &BodyRef,
) -> (Vec<(String, Vec<TyId>)>, TypeTable) {
    let node = pkg.files[body.file]
        .parse
        .root
        .nodes()
        .filter(|n| n.kind.is_item())
        .nth(body.decl)
        .expect("body decl index valid");
    let mut c = Checker {
        sigs,
        module: body.module,
        file: body.file,
        lo: Lower::new(pkg, sigs.table.clone()),
        vars: VarStore::new(),
        scopes: Vec::new(),
        scope_fns: Vec::new(),
        nested_fns: Vec::new(),
        nested_callee: None,
        diags: Vec::new(),
        exprs: Vec::new(),
        locals: Vec::new(),
        ret: None,
        generics: Vec::new(),
        bounds: traits::Bounds::new(),
        generic_info: BTreeMap::new(),
        self_ty: None,
        binds: BindState::default(),
        obligations: Vec::new(),
        sat_cache: HashMap::new(),
        map_index_place: None,
        level: 0,
        in_closure: false,
        in_defer: None,
        loops: Vec::new(),
        cleanups: Vec::new(),
        trace_points: Vec::new(),
        comptime_calls: Vec::new(),
        in_comptime_fn: false,
        in_variadic: false,
        va_start_seen: None,
        collect: Some(RowSink::default()),
        row_fix: None,
        dispatch: Vec::new(),
        casts: Vec::new(),
        coercions: Vec::new(),
        match_recs: Vec::new(),
        match_facts: Vec::new(),
        calls: Vec::new(),
        instantiations: Vec::new(),
        channel_payloads: Vec::new(),
        slice_pos_ranges: HashSet::new(),
        else_fallbacks: HashSet::new(),
        member_refs: Vec::new(),
        row_tags: BTreeSet::new(),
        expect_enum: None,
        raise_operand: None,
        literal_default_miss: HashMap::new(),
        binding_lits: HashSet::new(),
        binding_terms: Vec::new(),
        lit_pats: Vec::new(),
        defaulted_ints: HashSet::new(),
        when_stack: Vec::new(),
        spawn_ctx: None,
        proc_entries: Vec::new(),
        closure_rows: Vec::new(),
        closure_rets: Vec::new(),
        capture_frames: Vec::new(),
        task_captures: Vec::new(),
        last_closure_row: Vec::new(),
        unit_discards: Vec::new(),
    };
    let _ = c.run(node, body);
    // Solve what the body pinned, then default the rest so payload
    // types leave as concrete as they will ever be.
    c.finish_defaulting();
    let sink = c.collect.take().unwrap_or_default();
    let tags: Vec<(String, Vec<TyId>)> = sink
        .tags
        .into_iter()
        .map(|(n, p)| {
            (
                n,
                p.into_iter()
                    .map(|t| zonk(&mut c.lo.table, &c.vars, t))
                    .collect(),
            )
        })
        .collect();
    (tags, c.lo.table)
}

/// Deep-resolve every solved variable in `ty`; unresolved vars remain.
fn zonk(table: &mut TypeTable, vars: &VarStore, ty: TyId) -> TyId {
    let resolved = vars.shallow(table, ty);
    match table.kind(resolved).clone() {
        TyKind::Wrapping(t) => {
            let z = zonk(table, vars, t);
            table.intern(TyKind::Wrapping(z))
        }
        TyKind::ErrUnion(t, row) => {
            let z = zonk(table, vars, t);
            let r = zonk(table, vars, row);
            table.intern(TyKind::ErrUnion(z, r))
        }
        TyKind::Row { tags, tail } => {
            let ztags: Vec<(String, Vec<TyId>)> = tags
                .into_iter()
                .map(|(n, p)| (n, p.into_iter().map(|t| zonk(table, vars, t)).collect()))
                .collect();
            let ztail = tail.map(|t| zonk(table, vars, t));
            // A tail solved to a concrete row folds into the host.
            match ztail.map(|t| table.kind(t).clone()) {
                Some(TyKind::Row {
                    tags: tt,
                    tail: inner,
                }) => {
                    let mut merged = ztags;
                    merged.extend(tt);
                    table.row(merged, inner)
                }
                _ => table.row(ztags, ztail),
            }
        }
        TyKind::Range(t) => {
            let z = zonk(table, vars, t);
            table.intern(TyKind::Range(z))
        }
        // `2c6980a`: an applied nominal's arguments zonk through — a
        // `Pair[T, U]` literal solved its parameters by unification
        // and the recorded type must carry the solutions, not vars.
        TyKind::Nominal { module, name, args } if !args.is_empty() => {
            let zargs: Vec<TyId> = args.into_iter().map(|t| zonk(table, vars, t)).collect();
            table.intern(TyKind::Nominal {
                module,
                name,
                args: zargs,
            })
        }
        // The Tier-2 wrappers and the builtin containers zonk
        // through — a `shared T`/`List[T]` whose element carries a
        // solved var must not reach `TypedBody` half-resolved.
        TyKind::Ptr(t) => {
            let z = zonk(table, vars, t);
            table.intern(TyKind::Ptr(z))
        }
        TyKind::Shared(t) => {
            let z = zonk(table, vars, t);
            table.intern(TyKind::Shared(z))
        }
        TyKind::Handle(t) => {
            let z = zonk(table, vars, t);
            table.intern(TyKind::Handle(z))
        }
        TyKind::Weak(t) => {
            let z = zonk(table, vars, t);
            table.intern(TyKind::Weak(z))
        }
        TyKind::Distinct(t) => {
            let z = zonk(table, vars, t);
            table.intern(TyKind::Distinct(z))
        }
        TyKind::List(t) => {
            let z = zonk(table, vars, t);
            table.intern(TyKind::List(z))
        }
        TyKind::Pool(t) => {
            let z = zonk(table, vars, t);
            table.intern(TyKind::Pool(z))
        }
        TyKind::Map(k, v) => {
            let k = zonk(table, vars, k);
            let v = zonk(table, vars, v);
            table.intern(TyKind::Map(k, v))
        }
        TyKind::Proj(base, name) => {
            let z = zonk(table, vars, base);
            table.intern(TyKind::Proj(z, name))
        }
        TyKind::Tuple(ts) => {
            let z: Vec<TyId> = ts.into_iter().map(|t| zonk(table, vars, t)).collect();
            table.intern(TyKind::Tuple(z))
        }
        TyKind::Fn(ps, r) => {
            let zp: Vec<TyId> = ps.into_iter().map(|t| zonk(table, vars, t)).collect();
            let zr = zonk(table, vars, r);
            table.intern(TyKind::Fn(zp, zr))
        }
        _ => resolved,
    }
}

impl<'a> Checker<'a> {
    // ------------------------------------------------------ plumbing ---

    fn pkg(&self) -> &'a Package {
        self.lo.pkg
    }

    fn src(&self) -> &[u8] {
        &self.pkg().files[self.file].raw.src
    }

    fn text(&self, span: Span) -> String {
        let src = self.src();
        String::from_utf8_lossy(&src[span.lo as usize..span.hi as usize]).into_owned()
    }

    fn push_scope(&mut self) {
        self.scopes.push(Vec::new());
        self.scope_fns.push(Vec::new());
        self.binds.origins.push(Vec::new());
    }

    fn pop_scope(&mut self) {
        self.scopes.pop();
        self.scope_fns.pop();
        self.binds.origins.pop();
    }

    /// wolf-lang#466: the moded nested fn the innermost binding of
    /// `name` is, if it is one (shadowing-correct: a later `let` of
    /// the same name hides it).
    fn lookup_moded_nested_fn(&self, name: &str) -> Option<u32> {
        for (depth, scope) in self.scopes.iter().enumerate().rev() {
            if let Some(i) = scope.iter().rposition(|(n, _)| n == name) {
                return self
                    .scope_fns
                    .get(depth)
                    .and_then(|fs| fs.iter().find(|&&(at, _)| at == i))
                    .map(|&(_, id)| id);
            }
        }
        None
    }

    fn bind(&mut self, name: String, span: Span, ty: TyId) {
        self.note_bound_name(&name, span, ty);
        self.locals.push((name.clone(), span, ty));
        if let Some(top) = self.scopes.last_mut() {
            top.push((name, ty));
            let origin = self.binds.origin.unwrap_or(Origin::Plain);
            if let Some(o) = self.binds.origins.last_mut() {
                o.push((origin, span));
            }
        }
    }

    /// Open a frame of bound names: one pattern, or one parameter list
    /// (`[gram.pat.names]`).
    fn open_names(&mut self, frame: NameFrame) {
        self.binds.names.push((frame, Vec::new()));
    }

    /// Close the innermost frame of bound names, handing back its names.
    fn close_names(&mut self) -> BoundNames {
        self.binds.names.pop().map(|(_, n)| n).unwrap_or_default()
    }

    /// E0827 (`[gram.pat.names]`, wolf-lang#1062, #1073): a name the open
    /// pattern or parameter list has already bound. `"_"` binds nothing.
    fn note_bound_name(&mut self, name: &str, span: Span, ty: TyId) {
        let Some((frame, names)) = self.binds.names.last_mut() else {
            return;
        };
        if name == "_" {
            return;
        }
        let Some(&(_, first, _)) = names.iter().find(|(n, ..)| n == name) else {
            names.push((name.to_string(), span, ty));
            return;
        };
        let (place, note) = match frame {
            NameFrame::Pattern => (
                "this pattern",
                "a pattern binds each name once ([gram.pat.names]): a second binding \
                 would hide the first one's value. Give one of them another name, or \
                 match the value you do not need with `_`.",
            ),
            NameFrame::Params => (
                "this parameter list",
                "a parameter list binds each name once ([gram.pat.names]): the later \
                 parameter would hide the earlier one for the whole body. Give one of \
                 them another name.",
            ),
        };
        self.diags.push(
            Diagnostic::error(
                codes::E0827,
                span,
                format!("`{name}` is bound twice in {place}"),
            )
            .with_label("bound again here")
            .with_secondary(first, "first bound here")
            .with_note(note),
        );
    }

    /// `[gram.pat.or]` (wolf-lang#1061): every alternative of an
    /// or-pattern binds the same names, each at one type. `alts` holds each
    /// alternative's span and the names it bound. A name another alternative
    /// binds and this one does not is E0828 at this alternative; a name
    /// bound at two types is E0401 at the later binding.
    fn or_pattern_agreement(&mut self, alts: &[(Span, BoundNames)]) {
        let mut all: BoundNames = Vec::new();
        for (_, names) in alts {
            for (n, s, t) in names {
                match all.iter().find(|(m, ..)| m == n) {
                    None => all.push((n.clone(), *s, *t)),
                    Some(&(_, first, first_ty)) => {
                        let snap = self.vars.snapshot();
                        if unify(&mut self.lo.table, &mut self.vars, first_ty, *t).is_err() {
                            self.vars.rollback(snap);
                            let here = self.show(*t);
                            let there = self.show(first_ty);
                            self.diags.push(
                                Diagnostic::error(
                                    codes::E0401,
                                    *s,
                                    format!(
                                        "`{n}` is `{there}` in one alternative of this \
                                         or-pattern and `{here}` in this one"
                                    ),
                                )
                                .with_label(format!("`{n}` is `{here}` here"))
                                .with_secondary(first, format!("`{n}` is `{there}` here"))
                                .with_note(
                                    "each name an or-pattern binds has one type, since the \
                                     arm's body sees it whichever alternative matched \
                                     ([gram.pat.or]). Give the two values different names \
                                     in two arms, or match them so they bind one type.",
                                ),
                            );
                        }
                    }
                }
            }
        }
        for (alt, names) in alts {
            for (n, first, _) in &all {
                if names.iter().any(|(m, ..)| m == n) {
                    continue;
                }
                self.diags.push(
                    Diagnostic::error(
                        codes::E0828,
                        *alt,
                        format!(
                            "`{n}` is bound by another alternative of this or-pattern, \
                             but not by this one"
                        ),
                    )
                    .with_label(format!("this alternative binds no `{n}`"))
                    .with_secondary(*first, format!("`{n}` is bound here"))
                    .with_note(format!(
                        "every alternative of an or-pattern binds the same names, because \
                         the arm's body sees `{n}` whichever alternative matched \
                         ([gram.pat.or]). Bind `{n}` in this alternative too, or write \
                         the alternatives as separate arms."
                    )),
                );
            }
        }
    }

    /// The innermost binding of `name` in the lexical scopes: its scope
    /// index and origin. `None` for a name the scopes do not hold (module
    /// state, or an error already reported).
    fn binding_origin(&self, name: &str) -> Option<(usize, Origin, Option<Span>)> {
        for (depth, scope) in self.scopes.iter().enumerate().rev() {
            if let Some(i) = scope.iter().rposition(|(n, _)| n == name) {
                let (origin, span) = self
                    .binds
                    .origins
                    .get(depth)
                    .and_then(|o| o.get(i))
                    .map_or((Origin::Plain, None), |(o, s)| (*o, Some(*s)));
                return Some((depth, origin, span));
            }
        }
        None
    }

    /// wolf-lang#1062, the third case (`[gram.pat.let]`): an assignment
    /// whose root is a name a pattern bound outside `let` and `var`.
    fn check_pattern_binding_write(&mut self, place: &GreenNode) {
        let Some((root, ident, through_field)) = crate::letcheck::assigned_root(place) else {
            return;
        };
        let name = self.text(ident);
        let Some((_, Origin::Pattern, Some(binder))) = self.binding_origin(&name) else {
            return;
        };
        let span = if through_field { place.span } else { root.span };
        let message = if through_field {
            format!("`{name}` is bound by a pattern, so its fields cannot be assigned either")
        } else {
            format!("`{name}` is bound by a pattern, so it cannot be assigned")
        };
        self.diags.push(
            Diagnostic::error(codes::E0410, span, message)
                .with_label("this assignment needs a mutable binding")
                .with_secondary(binder, "bound here, as `let` binds")
                .with_note(format!(
                    "a name a pattern binds outside `let` and `var` (in a `match` arm, a \
                     `for` header, an `else |…|` handler or a `select` receive) binds as \
                     `let` does ([gram.pat.let]): it holds its own value, never a place in \
                     what was matched, so no write to it could reach that. To update it, \
                     shadow it with a `var` at the start of the body: `var {name} = {name}`."
                )),
        );
    }

    /// wolf-lang#1059 (`[gram.pat.nullary.scope]`): an assignment whose
    /// root is a `let` that an enclosing arm's bare name tested and did
    /// not shadow. The resolve rung read that name as the arm's binding,
    /// so the write was this checker's to refuse; it is the resolve rung's
    /// E0410 exactly, with the arm's test named.
    fn check_arm_let_write(&mut self, place: &GreenNode) {
        let Some((root, ident, through_field)) = crate::letcheck::assigned_root(place) else {
            return;
        };
        let name = self.text(ident);
        let (depth, kw) = match self.binding_origin(&name) {
            Some((depth, Origin::Let(kw), _)) => (depth, kw),
            Some(_) => return,
            None => match self.sigs.get(self.module, &name) {
                Some(ItemSig::Global(g)) if g.kind == crate::sig::GlobalKind::Let => match g.let_kw
                {
                    Some(kw) => (0, kw),
                    None => return,
                },
                _ => return,
            },
        };
        let local = self.binding_origin(&name).is_some();
        let Some(test) = self.binds.arm_tests.iter().rev().find_map(|(arm, tests)| {
            let outside = !local || depth < *arm;
            tests
                .iter()
                .find(|(n, _)| outside && *n == name)
                .map(|(_, s)| *s)
        }) else {
            return;
        };
        let span = if through_field { place.span } else { root.span };
        self.diags.push(
            crate::letcheck::e0410(&name, span, kw, through_field)
                .with_secondary(
                    test,
                    format!("this pattern tests `{name}` and binds nothing"),
                )
                .with_note(
                    "a bare name that spells a case of the scrutinee's type tests it and \
                     binds nothing, so inside its arm every name resolves as it does \
                     outside the `match` ([gram.pat.nullary.scope]).",
                ),
        );
    }

    /// The innermost binding of `name`. Shadowing-correct by
    /// construction: the first match in reverse scope order decides.
    fn lookup_local(&self, name: &str) -> Option<TyId> {
        self.lookup_local_depth(name).map(|(_, t)| t)
    }

    /// [`Self::lookup_local`] with the binding's scope depth — the
    /// capture classifier's input (`8f49989`: depth below the spawn site's
    /// limit means the closure captures the binding).
    fn lookup_local_depth(&self, name: &str) -> Option<(usize, TyId)> {
        for (depth, scope) in self.scopes.iter().enumerate().rev() {
            for (n, t) in scope.iter().rev() {
                if n == name {
                    return Some((depth, *t));
                }
            }
        }
        None
    }

    /// A local resolved at `depth`: record it into every active
    /// capture frame whose spawn site sits above it (`8f49989` — the
    /// resolution-driven capture set; by-copy per S-10).
    fn note_capture(&mut self, depth: usize, name: &str, ty: TyId) {
        for frame in &mut self.capture_frames {
            if depth < frame.limit && !frame.caps.iter().any(|(n, _)| n == name) {
                frame.caps.push((name.to_string(), ty));
            }
        }
    }

    fn error_ty(&mut self) -> TyId {
        self.lo.table.error()
    }

    fn record(&mut self, span: Span, ty: TyId) -> TyId {
        self.exprs.push((span, ty));
        ty
    }

    /// Render with unresolved vars shown by their literal kind.
    fn show(&self, ty: TyId) -> String {
        let vars = &self.vars;
        render(&self.lo.table, ty, &|v| match vars.probe(v) {
            Some(t) => Ok(t),
            None => Err(vars.kind_of(v).placeholder()),
        })
    }

    fn fresh(&mut self, kind: NumKind, origin: Span) -> TyId {
        self.vars
            .fresh(&mut self.lo.table, self.level, kind, origin)
    }

    fn shallow(&self, ty: TyId) -> TyId {
        self.vars.shallow(&self.lo.table, ty)
    }

    fn kind_of(&self, ty: TyId) -> TyKind {
        self.lo.table.kind(self.shallow(ty)).clone()
    }

    /// Lower a body-level type node: rigid names in scope, `Self`
    /// substituted by the impl self type, concrete projections
    /// normalized through the package's impls.
    fn lower_ty(&mut self, node: &GreenNode) -> TyId {
        let names = self.generics.clone();
        let mut with_self = names;
        if self.self_ty.is_some() && !with_self.iter().any(|n| n == "Self") {
            with_self.push("Self".to_string());
        }
        let t = self.lo.lower_type(self.module, self.file, &with_self, node);
        let t = match self.self_ty {
            Some(st) => {
                let map: BTreeMap<String, TyId> = [("Self".to_string(), st)].into();
                subst(&mut self.lo.table, t, &map)
            }
            None => t,
        };
        traits::normalize_projections(self.sigs, &mut self.lo.table, &mut self.vars, t)
    }

    // ------------------------------------------------------- entry ----

    fn run(&mut self, node: &GreenNode, body: &BodyRef) -> R<()> {
        self.row_tags =
            crate::resolve::lexical_row_tags(node, self.src(), self.lo.pkg, self.module, self.file);
        match node.kind {
            SyntaxKind::FnDecl => self.run_fn(node, body),
            SyntaxKind::ConstDecl | SyntaxKind::LetDecl | SyntaxKind::VarDecl => {
                self.run_global(node, body)
            }
            _ => Err(NotYet {
                construct: "this item's body",
                span: node.span,
            }),
        }
    }

    fn run_fn(&mut self, node: &GreenNode, body: &BodyRef) -> R<()> {
        let sig = match self.sigs.get(self.module, &body.name) {
            Some(ItemSig::Fn(f)) => f.clone(),
            _ => {
                return Err(NotYet {
                    construct: "a body without an elaborated signature",
                    span: node.span,
                });
            }
        };
        let d = FnDecl::cast(node).expect("kind");
        self.in_comptime_fn = sig.comptime;
        self.in_variadic = sig.variadic;
        self.install_generics(&sig.generics);
        self.validate_sig_projections(&sig);
        let because = sig.ret_span.unwrap_or(sig.name_span);
        self.ret = Some((sig.ret, body.name.clone(), because));
        self.row_fix = row_fix_of(&sig, &self.lo.table);
        self.push_scope();
        self.open_names(NameFrame::Params);
        for p in &sig.params {
            self.bind(p.name.clone(), p.span, p.ty);
        }
        self.close_names();
        let Some(block) = d.body() else {
            self.pop_scope();
            return Ok(()); // extern/bodyless: nothing to check
        };
        // `[type.fn.ret]` (wolf-lang#296, #284): the body's value — its tail,
        // `()` when it ends in a statement — is checked against the
        // declared result, the ok half of a fallible one; a `()` tail
        // under `-> str` or `-> !int` is E0401 at the tail naming the
        // declaration, never a status the runtime invents.
        let exp = Expect {
            ty: sig.ret,
            reason: Reason::ReturnOfFn(body.name.clone()),
            because: Some(because),
        };
        self.check_fn_block(block, &exp)?;
        self.pop_scope();
        Ok(())
    }

    /// An impl member body: the body of a method or associated
    /// const inside an `impl` block. `Self` is the impl's self type;
    /// the archetype facts are the impl's bounds plus the method's.
    fn run_impl_member(&mut self, node: &GreenNode, body: &BodyRef, member: usize) -> R<()> {
        self.row_tags =
            crate::resolve::lexical_row_tags(node, self.src(), self.lo.pkg, self.module, self.file);
        let Some(imp) = self
            .sigs
            .impls
            .iter()
            .find(|i| i.file == body.file && i.decl == body.decl)
        else {
            return Err(NotYet {
                construct: "an impl member without an elaborated header",
                span: node.span,
            });
        };
        self.self_ty = Some(imp.self_ty);
        self.install_generics(&imp.generics.clone());
        match node.kind {
            SyntaxKind::FnDecl => {
                let Some(m) = imp.methods.iter().find(|m| m.member == member).cloned() else {
                    return Err(NotYet {
                        construct: "an impl member without an elaborated signature",
                        span: node.span,
                    });
                };
                let d = FnDecl::cast(node).expect("kind");
                self.in_comptime_fn = m.sig.comptime;
                self.install_generics(&m.sig.generics);
                self.validate_sig_projections(&m.sig);
                let because = m.sig.ret_span.unwrap_or(m.sig.name_span);
                self.ret = Some((m.sig.ret, m.name.clone(), because));
                self.row_fix = row_fix_of(&m.sig, &self.lo.table);
                self.push_scope();
                self.open_names(NameFrame::Params);
                for p in &m.sig.params {
                    self.bind(p.name.clone(), p.span, p.ty);
                }
                self.close_names();
                let Some(block) = d.body() else {
                    self.pop_scope();
                    return Ok(());
                };
                let exp = Expect {
                    ty: m.sig.ret,
                    reason: Reason::ReturnOfFn(m.name.clone()),
                    because: Some(because),
                };
                self.check_fn_block(block, &exp)?;
                self.pop_scope();
                Ok(())
            }
            SyntaxKind::ConstDecl => {
                let c = imp.consts.iter().find(|c| c.member == member).cloned();
                let d = ConstDecl::cast(node);
                let init = d.and_then(|c| c.init());
                if let Some(init) = init {
                    self.push_scope();
                    match c {
                        Some(c) => {
                            let exp = Expect {
                                ty: c.ty,
                                reason: Reason::GlobalInit(c.name.clone()),
                                because: Some(c.name_span),
                            };
                            self.check_expr(init, &exp)?;
                        }
                        None => {
                            self.synth_expr(init)?;
                        }
                    }
                    self.pop_scope();
                }
                Ok(())
            }
            _ => Err(NotYet {
                construct: "this impl member's body",
                span: node.span,
            }),
        }
    }

    /// A trait member's *default* body: checked once against the
    /// trait's own archetype — `Self` is rigid with exactly this trait
    /// as its bound (the golden rule), so everything the body
    /// does must be provable from the trait's own surface.
    fn run_trait_member(
        &mut self,
        outer: &GreenNode,
        node: &GreenNode,
        body: &BodyRef,
        _member: usize,
    ) -> R<()> {
        self.row_tags =
            crate::resolve::lexical_row_tags(node, self.src(), self.lo.pkg, self.module, self.file);
        let Some(tname_tok) = wolf_ast::TraitDecl::cast(outer).and_then(|d| d.name()) else {
            return Err(NotYet {
                construct: "a trait member without a named trait",
                span: node.span,
            });
        };
        let tname = self.text(tname_tok.span);
        let tr = TraitRef {
            module: self.module,
            name: tname,
        };
        let Some(td) = self.sigs.traits.get(&tr).cloned() else {
            return Err(NotYet {
                construct: "a trait member without an elaborated trait",
                span: node.span,
            });
        };
        if !td.params.is_empty() {
            return Err(NotYet {
                construct: "default bodies of parameterized traits",
                span: node.span,
            });
        }
        self.install_generics(&[GenericSig {
            name: "Self".to_string(),
            span: td.name_span,
            bounds: vec![crate::sig::BoundRef {
                module: tr.module,
                name: tr.name.clone(),
                span: td.name_span,
            }],
        }]);
        // An associated const's default initializer.
        if node.kind == SyntaxKind::ConstDecl {
            let c = td
                .assoc_consts
                .iter()
                .find(|c| c.name == body.name)
                .cloned();
            let init = ConstDecl::cast(node).and_then(|c| c.init());
            if let Some(init) = init {
                self.push_scope();
                match c {
                    Some(c) => {
                        let exp = Expect {
                            ty: c.ty,
                            reason: Reason::GlobalInit(c.name.clone()),
                            because: Some(c.name_span),
                        };
                        self.check_expr(init, &exp)?;
                    }
                    None => {
                        self.synth_expr(init)?;
                    }
                }
                self.pop_scope();
            }
            return Ok(());
        }
        let Some(m) = td.methods.iter().find(|m| m.name == body.name).cloned() else {
            return Err(NotYet {
                construct: "a trait member without an elaborated signature",
                span: node.span,
            });
        };
        let d = FnDecl::cast(node).expect("kind");
        self.in_comptime_fn = m.sig.comptime;
        self.install_generics(&m.sig.generics);
        self.validate_sig_projections(&m.sig);
        let because = m.sig.ret_span.unwrap_or(m.sig.name_span);
        self.ret = Some((m.sig.ret, m.name.clone(), because));
        self.row_fix = row_fix_of(&m.sig, &self.lo.table);
        self.push_scope();
        self.open_names(NameFrame::Params);
        for p in &m.sig.params {
            self.bind(p.name.clone(), p.span, p.ty);
        }
        self.close_names();
        let Some(block) = d.body() else {
            self.pop_scope();
            return Ok(());
        };
        let exp = Expect {
            ty: m.sig.ret,
            reason: Reason::ReturnOfFn(m.name.clone()),
            because: Some(because),
        };
        self.check_fn_block(block, &exp)?;
        self.pop_scope();
        Ok(())
    }

    /// Bring a generic parameter list into scope: rigid names, bound
    /// facts, and the add-this-bound spans.
    fn install_generics(&mut self, gens: &[GenericSig]) {
        for g in gens {
            if !self.generics.contains(&g.name) {
                self.generics.push(g.name.clone());
            }
            self.bounds.insert(g.name.clone(), g.bounds.clone());
            self.generic_info
                .insert(g.name.clone(), (g.span, !g.bounds.is_empty()));
        }
    }

    /// Golden-rule validation of the signature itself: every
    /// projection `T.Item` written in the signature must be provable
    /// from `T`'s bounds (a bound trait declaring `Item`).
    fn validate_sig_projections(&mut self, sig: &FnSig) {
        let mut sites: Vec<(TyId, Span)> = sig.params.iter().map(|p| (p.ty, p.span)).collect();
        sites.push((sig.ret, sig.ret_span.unwrap_or(sig.name_span)));
        for (ty, span) in sites {
            self.validate_projections_in(ty, span);
        }
    }

    fn validate_projections_in(&mut self, ty: TyId, span: Span) {
        match self.lo.table.kind(ty).clone() {
            TyKind::Proj(base, name) => {
                if let TyKind::Rigid(param) = self.lo.table.kind(base).clone()
                    && self.assoc_type_provider(&param, &name).is_none()
                {
                    self.golden_rule_missing(
                        span,
                        &param,
                        &format!("an associated type `{name}`"),
                        self.suggest_assoc_provider(&name),
                    );
                }
                self.validate_projections_in(base, span);
            }
            TyKind::Wrapping(t)
            | TyKind::Range(t)
            | TyKind::Ptr(t)
            | TyKind::Shared(t)
            | TyKind::Handle(t)
            | TyKind::Weak(t)
            | TyKind::Distinct(t)
            | TyKind::List(t)
            | TyKind::Pool(t) => self.validate_projections_in(t, span),
            TyKind::Map(k, v) => {
                self.validate_projections_in(k, span);
                self.validate_projections_in(v, span);
            }
            TyKind::ErrUnion(t, row) => {
                self.validate_projections_in(t, span);
                self.validate_projections_in(row, span);
            }
            TyKind::Row { tags, tail } => {
                for (_, payload) in tags {
                    for t in payload {
                        self.validate_projections_in(t, span);
                    }
                }
                if let Some(t) = tail {
                    self.validate_projections_in(t, span);
                }
            }
            TyKind::Tuple(ts) => {
                for t in ts {
                    self.validate_projections_in(t, span);
                }
            }
            TyKind::Fn(ps, r) => {
                for t in ps {
                    self.validate_projections_in(t, span);
                }
                self.validate_projections_in(r, span);
            }
            _ => {}
        }
    }

    /// The bound trait of `param` that declares associated type
    /// `name`, if exactly one does.
    fn assoc_type_provider(&self, param: &str, name: &str) -> Option<TraitRef> {
        let bs = self.bounds.get(param)?;
        let mut hit = None;
        for b in bs {
            let tr = TraitRef {
                module: b.module,
                name: b.name.clone(),
            };
            if let Some(td) = self.sigs.traits.get(&tr)
                && td.assoc_types.iter().any(|a| a.name == name)
            {
                if hit.is_some() {
                    return None; // ambiguous: not provable as written
                }
                hit = Some(tr);
            }
        }
        hit
    }

    /// A trait (anywhere in the package) declaring associated type
    /// `name` — suggestion fodder for the add-this-bound hint.
    fn suggest_assoc_provider(&self, name: &str) -> Option<String> {
        let mut hits = self
            .sigs
            .traits
            .values()
            .filter(|td| td.assoc_types.iter().any(|a| a.name == name))
            .map(|td| td.name.clone());
        let first = hits.next()?;
        if hits.next().is_some() {
            None
        } else {
            Some(first)
        }
    }

    fn run_global(&mut self, node: &GreenNode, body: &BodyRef) -> R<()> {
        let sig_ty = match self.sigs.get(self.module, &body.name) {
            Some(ItemSig::Global(g)) => g.ty,
            _ => None,
        };
        let init = node.nodes().find(|n| is_expr_kind(n.kind));
        let ann_span = node
            .nodes()
            .find(|n| is_type_kind(n.kind))
            .map(|n| n.span)
            .unwrap_or(node.span);
        if let Some(init) = init {
            match sig_ty {
                Some(ty) => {
                    let exp = Expect {
                        ty,
                        reason: Reason::GlobalInit(body.name.clone()),
                        because: Some(ann_span),
                    };
                    self.push_scope();
                    self.check_expr(init, &exp)?;
                    self.pop_scope();
                }
                None => {
                    // Missing annotation is E0407 (already reported by
                    // signature elaboration); still walk the body.
                    self.push_scope();
                    self.synth_expr(init)?;
                    self.pop_scope();
                }
            }
        }
        Ok(())
    }

    // ---------------------------------------------- expectations ------

    /// `actual ⇐ exp`, with the `!T` rules of the checking direction
    /// (the error model): ok-injection (`T ⇐ !T`), and **width-only row
    /// subtyping** at this boundary — a narrower fallible value flows
    /// into a wider row. Subtyping lives HERE, never inside the
    /// unifier. The trials run on a unifier snapshot — the
    /// speculative machinery, exercised from day one.
    fn expect_unify(&mut self, span: Span, actual: TyId, exp: &Expect) {
        let expected = self.shallow(exp.ty);
        if let TyKind::ErrUnion(inner, erow) = self.lo.table.kind(expected).clone() {
            let snap = self.vars.snapshot();
            if unify(&mut self.lo.table, &mut self.vars, actual, expected).is_ok() {
                return;
            }
            self.vars.rollback(snap);
            let act = self.shallow(actual);
            if let TyKind::ErrUnion(a_ok, a_row) = self.lo.table.kind(act).clone() {
                // Width at the checking boundary: the value's row must
                // fit inside the expected row (tags-missing named
                // exactly; E0602/E0606).
                let inner_exp = Expect {
                    ty: inner,
                    reason: exp.reason.clone(),
                    because: exp.because,
                };
                if let Err(e) = unify(&mut self.lo.table, &mut self.vars, a_ok, inner) {
                    self.report_unify_err(span, a_ok, &inner_exp, e);
                }
                self.require_row_widening(span, a_row, erow, exp.because);
                return;
            }
            let inner_exp = Expect {
                ty: inner,
                reason: exp.reason.clone(),
                because: exp.because,
            };
            if let Err(e) = unify(&mut self.lo.table, &mut self.vars, actual, inner) {
                self.report_unify_err(span, actual, &inner_exp, e);
            }
            return;
        }
        if let Err(e) = unify(&mut self.lo.table, &mut self.vars, actual, exp.ty) {
            self.report_unify_err(span, actual, exp, e);
        }
    }

    /// `[type.unit.discard]` (wolf-lang#288, wolf-lang#275; widened at wolf-lang#338,
    /// wolf-lang#326): a `!T` value where `()` is expected is a warned
    /// discard, never a mismatch — the block's value is `()`, nothing
    /// consumes the tail, and W0601 (the typed wave, from
    /// [`TypedBody::unit_discards`]) says the value and the row with it
    /// are lost.
    ///
    /// wolf-lang#288 admitted `!()` only, on the reading that a `!int` tail
    /// where `()` is expected is a mismatch on the `int` exactly as a
    /// plain `int` tail is. It is not: a bare `xs.pop()` STATEMENT in
    /// the same body is already this warning, so the tail answered
    /// E0401 ("must return `()`") for a program the line above would
    /// only have warned about — and the mismatch's wording sent the
    /// reader to manufacture a value nobody wants. The plain `int`
    /// tail keeps E0401; what moves is the row, which is the thing
    /// being discarded. Answers whether the rule applied (the caller
    /// then skips the unification that would have refused it).
    fn unit_discard(&mut self, span: Span, actual: TyId, exp: &Expect) -> bool {
        let expected = self.shallow(exp.ty);
        if !matches!(self.lo.table.kind(expected), TyKind::Unit) {
            return false;
        }
        let act = self.shallow(actual);
        if !matches!(self.lo.table.kind(act), TyKind::ErrUnion(..)) {
            return false;
        }
        self.unit_discards.push(span);
        true
    }

    fn report_unify_err(&mut self, span: Span, actual: TyId, exp: &Expect, err: UnifyErr) {
        match err {
            UnifyErr::Occurs { var, ty } => self.report_occurs(span, var, ty),
            UnifyErr::Mismatch => self.report_mismatch(span, actual, exp),
            UnifyErr::NeedsWitness => self.report_needs_witness(span, actual, exp),
        }
    }

    /// E0707 — const-generic equality beyond the linear line: the
    /// forms may be equal, but the compiler will not guess, and the
    /// line is documented right here (s16, report 02 Needs-work #8).
    fn report_needs_witness(&mut self, span: Span, actual: TyId, exp: &Expect) {
        let a = self.show(actual);
        let e = self.show(exp.ty);
        let mut d = Diagnostic::error(
            codes::E0707,
            span,
            format!("`{a}` and `{e}` may be equal, but proving it needs a witness"),
        )
        .with_label("these const expressions differ beyond linear arithmetic");
        if let Some(because) = exp.because {
            d = d.with_secondary(because, exp.reason.because_label());
        }
        d = d
            .with_note(
                "const-expression equality is decided in three steps, and the line \
                 is fixed: (1) closed expressions evaluate and compare by value; \
                 (2) `+`/`-` arithmetic over generic parameters compares by ring \
                 normalization, so `N + 1` equals `1 + N`; (3) anything beyond — \
                 `*`, `/`, `%`, shifts, bit operators — needs an explicit witness. \
                 This pair sits at step 3.",
            )
            .with_note(
                "state the equality where the reader can see it: a comptime \
                 `assert` on the sizes involved, or rewrite both spellings into \
                 the same `+`/`-` form.",
            );
        self.diags.push(d);
    }

    /// E0404 — render the cycle.
    fn report_occurs(&mut self, span: Span, var: TyId, ty: TyId) {
        let inner = self.show(ty);
        let _ = var;
        self.diags.push(
            Diagnostic::error(
                codes::E0404,
                span,
                "this would need an infinite type".to_string(),
            )
            .with_label(format!(
                "call it `t`: `t` would have to be `{inner}` with `t` itself \
                 inside — the substitution never terminates"
            ))
            .with_note(
                "no finite type satisfies a cycle like `t = fn(t) -> …`; this \
                 usually means a function is applied to itself — name the \
                 intended type explicitly to break the cycle."
                    .to_string(),
            ),
        );
    }

    /// E0401 — expected/actual with the because chain, a structural
    /// diff for large types, and one concrete hint.
    fn report_mismatch(&mut self, span: Span, actual: TyId, exp: &Expect) {
        let a = self.show(actual);
        let e = self.show(exp.ty);
        let mut d = Diagnostic::error(
            codes::E0401,
            span,
            format!("this is `{a}`, but {} `{e}`", exp.reason.phrase()),
        )
        .with_label(format!("found `{a}` here"));
        if let Some(because) = exp.because {
            d = d.with_secondary(because, exp.reason.because_label());
        }
        d = d.with_note(format!("expected `{e}`, found `{a}`"));
        // Structural diff: same constructor, differing parts named.
        let mut parts = Vec::new();
        let vars = &self.vars;
        diff(
            &self.lo.table,
            exp.ty,
            actual,
            &|v| match vars.probe(v) {
                Some(t) => Ok(t),
                None => Err(vars.kind_of(v).placeholder()),
            },
            &mut parts,
            "top",
        );
        if !parts.is_empty() && !parts.iter().any(|p| p.starts_with("top:")) {
            for p in parts.iter().take(3) {
                d = d.with_note(format!("the types differ in {p}"));
            }
        }
        if let Some(hint) = self.mismatch_hint(exp.ty, actual) {
            d = d.with_note(hint);
        }
        self.diags.push(d);
    }

    /// One concrete hint, when a classic applies.
    fn mismatch_hint(&self, expected: TyId, actual: TyId) -> Option<String> {
        let e = self.kind_of(expected);
        let a = self.kind_of(actual);
        let numeric = |k: &TyKind| match k {
            TyKind::Prim(p) => p.is_integer() || p.is_float(),
            TyKind::Wrapping(_) => true,
            TyKind::Var(v) => matches!(
                self.vars.kind_of(*v),
                NumKind::Integer | NumKind::IntFrozen | NumKind::Float | NumKind::Num
            ),
            _ => false,
        };
        // The argument-vs-return classic: the function itself where its
        // result was meant.
        if let TyKind::Fn(params, ret) = &a
            && params.is_empty()
            && self.shallow(*ret) == self.shallow(expected)
        {
            return Some(
                "this is the function itself; add `()` to call it and use its result.".to_string(),
            );
        }
        match (&e, &a) {
            // wolf-lang#229: `int` -> `byte` without `as`. A literal adopts
            // no byte and a value never narrows implicitly; the cast is
            // the spelling, and it keeps the low eight bits. wolf-lang#236
            // (#231): with `bytes()` and the io readers speaking
            // `List[byte]`, the common site is a byte COMPARED against
            // an int literal (`b == 10`), where widening the byte is
            // the fix the blast radius reads — the note names `as int`
            // first and `as byte` second.
            (TyKind::Prim(Prim::Byte), _) if numeric(&a) => Some(
                "`byte` adopts no literal and takes no `int` implicitly \
                 ([type.byte]): widen the byte — `b as int` — or narrow this \
                 side with `as byte`, which keeps the value's low eight bits \
                 ([type.byte.cast])."
                    .to_string(),
            ),
            (TyKind::Prim(Prim::Int), TyKind::Prim(Prim::Byte)) => Some(
                "a `byte` widens only through the spelled cast ([type.byte.cast]): \
                 write `b as int`."
                    .to_string(),
            ),
            (_, TyKind::Prim(Prim::Byte)) if numeric(&e) => Some(format!(
                "a `byte` widens only through the spelled cast ([type.byte.cast]): \
                 `b as int`, then `as {}` — other widths cast through `int`.",
                self.show(expected)
            )),
            (TyKind::Prim(Prim::Bool), _) if numeric(&a) => {
                Some("wolf has no truthiness: write the comparison out, e.g. `x != 0`.".to_string())
            }
            (TyKind::Prim(Prim::Str), _) if numeric(&a) => Some(
                "build strings with interpolation: \"{value}\" formats any primitive.".to_string(),
            ),
            (_, _) if numeric(&e) && numeric(&a) => Some(format!(
                "wolf never converts numbers implicitly; convert explicitly, \
                 e.g. `x as {}`.",
                self.show(expected)
            )),
            _ => None,
        }
    }

    /// E0409 — an operator applied to a type outside its family. A
    /// `!T` is outside every family (`[type.row.operand]`, s148/#284:
    /// a row is two values and no operator reads it — `?`, `else` and
    /// `match` are the whole of its handling), so `n + 1` on a `!int`
    /// lands here with the row named as the found type.
    fn report_bad_operand(&mut self, span: Span, op: &str, needs: &str, found: TyId) {
        let f = self.show(found);
        let mut d = Diagnostic::error(
            codes::E0409,
            span,
            format!("`{op}` cannot be applied to `{f}`"),
        )
        .with_label(format!("this is `{f}`"))
        .with_note(format!("`{op}` works on {needs}."));
        if op == "&&" || op == "||" || op == "!" {
            d = d.with_note(
                "wolf has no truthiness: write the comparison out, e.g. `x != 0`.".to_string(),
            );
        }
        self.diags.push(d);
    }

    /// E0409, the mixed-operand face: `+`/`+=` joins a `str` with
    /// a `str` or a `char` (#278) and nothing else — the conversion
    /// is spelled inside an interpolation hole, and the cost model
    /// rides as the note's neighbor so `+=` in a loop is never
    /// mistaken for an amortized push.
    fn report_str_plus_mix(&mut self, op: &str, span: Span, other: TyId) {
        let o = self.show(other);
        self.diags.push(
            Diagnostic::error(
                codes::E0409,
                span,
                format!("`{op}` cannot join `str` and `{o}`"),
            )
            .with_label(format!("this is `{o}`"))
            .with_note(format!(
                "`{op}` joins a `str` with a `str` or a `char` (D62). Spell any \
                 other conversion inside an interpolation hole: `t += \"{{count}}\"` \
                 formats any primitive."
            ))
            .with_note(
                "each `+` builds a fresh `str` — interpolation's cost model; \
                 `std.strbuf` is the builder for heavy loops."
                    .to_string(),
            ),
        );
    }

    // ---------------------------------------------- error rows ---

    /// The enclosing function's error row, if it is fallible.
    fn caller_row(&self) -> Option<TyId> {
        let (ret, _, _) = self.ret.as_ref()?;
        match self.kind_of(*ret) {
            TyKind::ErrUnion(_, row) => Some(row),
            _ => None,
        }
    }

    /// Render one tag as source spells it (`Io(IoError)`).
    fn tag_str(&self, name: &str, payload: &[TyId]) -> String {
        let vars = &self.vars;
        crate::types::render_tag(&self.lo.table, name, payload, &|v| match vars.probe(v) {
            Some(t) => Ok(t),
            None => Err(vars.kind_of(v).placeholder()),
        })
    }

    /// Normalize a row for width checking: resolve solved tails and
    /// fold them into the host row.
    fn resolve_row(&mut self, row: TyId) -> TyId {
        let head = self.shallow(row);
        zonk(&mut self.lo.table, &self.vars, head)
    }

    /// Width-only row subtyping (`sub ⊆ sup`), CHECKING direction only
    /// — never inside the unifier. Payloads of shared tags unify
    /// pointwise (they are invariant).
    fn row_subset(&mut self, sub: TyId, sup: TyId) -> Result<(), RowLack> {
        let sub = self.resolve_row(sub);
        let sup = self.resolve_row(sup);
        if sub == sup {
            return Ok(());
        }
        let ks = self.lo.table.kind(sub).clone();
        let kp = self.lo.table.kind(sup).clone();
        match (ks, kp) {
            (TyKind::Error | TyKind::Never, _) | (_, TyKind::Error | TyKind::Never) => Ok(()),
            // Markers appear only for the fn being collected: its own
            // row flowing into itself (recursion) is vacuously fine.
            (TyKind::InferredRow { .. }, _) | (_, TyKind::InferredRow { .. }) => Ok(()),
            // An unsolved row variable at a boundary assumes the
            // boundary's row (checking direction pins it).
            (TyKind::Var(_), _) => {
                let _ = unify(&mut self.lo.table, &mut self.vars, sub, sup);
                Ok(())
            }
            (_, TyKind::Var(_)) => {
                let _ = unify(&mut self.lo.table, &mut self.vars, sup, sub);
                Ok(())
            }
            (TyKind::Rigid(a), TyKind::Rigid(b)) if a == b => Ok(()),
            (TyKind::Rigid(a), TyKind::Row { tail: Some(t), .. }) if matches!(self.kind_of(t), TyKind::Rigid(b) if b == a) => {
                Ok(())
            }
            (TyKind::Rigid(a), _) => Err(RowLack {
                abstract_tail: Some(a),
                ..RowLack::default()
            }),
            (
                TyKind::Row {
                    tags: ta,
                    tail: tla,
                },
                TyKind::Row {
                    tags: tb,
                    tail: tlb,
                },
            ) => {
                let mut lack = RowLack::default();
                let sup_open = tlb.is_some_and(|t| matches!(self.kind_of(t), TyKind::OpenTail));
                let sub_open = tla.is_some_and(|t| matches!(self.kind_of(t), TyKind::OpenTail));
                if sub_open && !sup_open {
                    lack.open_into_closed = true;
                }
                for (n, pa) in &ta {
                    match tb.iter().find(|(m, _)| m == n) {
                        // An open receiving row admits every tag; only
                        // shared-tag payloads can still disagree.
                        None if sup_open => {}
                        None => lack.missing.push((n.clone(), pa.clone())),
                        Some((_, pb)) => {
                            if pa.len() != pb.len() {
                                lack.conflicts.push((
                                    n.clone(),
                                    self.tag_str(n, pa),
                                    self.tag_str(n, pb),
                                ));
                                continue;
                            }
                            let snap = self.vars.snapshot();
                            let mut ok = true;
                            for (x, y) in pa.iter().zip(pb.iter()) {
                                if unify(&mut self.lo.table, &mut self.vars, *x, *y).is_err() {
                                    ok = false;
                                    break;
                                }
                            }
                            if !ok {
                                self.vars.rollback(snap);
                                lack.conflicts.push((
                                    n.clone(),
                                    self.tag_str(n, pa),
                                    self.tag_str(n, pb),
                                ));
                            }
                        }
                    }
                }
                match tla.map(|t| self.kind_of(t)) {
                    None => {}
                    Some(TyKind::OpenTail) => {} // handled by sub_open above
                    Some(TyKind::Rigid(e)) => {
                        let sup_has_same_tail = tlb
                            .is_some_and(|t| matches!(self.kind_of(t), TyKind::Rigid(f) if f == e));
                        if !sup_has_same_tail {
                            lack.abstract_tail = Some(e);
                        }
                    }
                    Some(TyKind::Var(_)) => {
                        // Pin the open remainder to what the boundary
                        // still allows: sup's tags not already in sub.
                        let remainder: Vec<(String, Vec<TyId>)> = tb
                            .iter()
                            .filter(|(m, _)| !ta.iter().any(|(n, _)| n == m))
                            .cloned()
                            .collect();
                        let rem = self.lo.table.row(remainder, tlb);
                        let tail = tla.expect("tail present");
                        let _ = unify(&mut self.lo.table, &mut self.vars, tail, rem);
                    }
                    Some(_) => {}
                }
                if lack.is_empty() { Ok(()) } else { Err(lack) }
            }
            (
                TyKind::Row {
                    tags,
                    tail: Some(t),
                },
                TyKind::Rigid(b),
            ) if tags.is_empty() && matches!(self.kind_of(t), TyKind::Rigid(e) if e == b) => Ok(()),
            (TyKind::Row { tags, .. }, TyKind::Rigid(b)) => {
                let mut lack = RowLack {
                    abstract_tail: Some(b),
                    ..RowLack::default()
                };
                lack.missing
                    .extend(tags.iter().map(|(n, p)| (n.clone(), p.clone())));
                Err(lack)
            }
            _ => Ok(()),
        }
    }

    /// `sub ⊆ sup` at a boundary, reporting E0602/E0606 on failure —
    /// or absorbing `sub` into the collection sink when `sup` is this
    /// function's own inferred-row marker (sealing mode).
    fn require_row_widening(&mut self, span: Span, sub: TyId, sup: TyId, because: Option<Span>) {
        if matches!(self.kind_of(sup), TyKind::InferredRow { .. }) && self.collect.is_some() {
            self.absorb_row(sub);
            return;
        }
        match self.row_subset(sub, sup) {
            Ok(()) => {}
            Err(lack) => self.report_row_lack(span, lack, because),
        }
    }

    /// Record every tag of `row` into the collection sink.
    fn absorb_row(&mut self, row: TyId) {
        let row = self.resolve_row(row);
        if let TyKind::Row { tags, .. } = self.lo.table.kind(row).clone()
            && let Some(sink) = self.collect.as_mut()
        {
            for (n, p) in tags {
                sink.add(&n, p);
            }
        }
    }

    /// E0602 (tags the receiving row lacks — named exactly, with the
    /// signature-extending fix-it) and E0606 (payload conflicts on
    /// shared tags). Never renders whole rows.
    fn report_row_lack(&mut self, span: Span, lack: RowLack, because: Option<Span>) {
        if self.collect.is_some() {
            return; // collection passes never report
        }
        let fn_name = self
            .ret
            .as_ref()
            .map(|(_, n, _)| n.clone())
            .unwrap_or_else(|| "this function".to_string());
        if !lack.missing.is_empty() {
            let rendered: Vec<String> = lack
                .missing
                .iter()
                .map(|(n, p)| self.tag_str(n, p))
                .collect();
            let listed = rendered
                .iter()
                .map(|t| format!("`{t}`"))
                .collect::<Vec<_>>()
                .join(", ");
            let mut d = Diagnostic::error(
                codes::E0602,
                span,
                format!(
                    "this can also fail with {listed}, which `{fn_name}`'s row does not include"
                ),
            )
            .with_label(if rendered.len() == 1 {
                "the missing tag escapes here"
            } else {
                "the missing tags escape here"
            });
            if let Some(b) = because {
                d = d.with_secondary(b, "the receiving row is declared here");
            }
            d = d.with_note(
                "rows compose by union: `?` re-tags errors into the wider row by \
                 injection — there is no conversion to write, only tags to admit.",
            );
            match self.row_fix {
                Some(RowFix::ExtendRow { insert_at }) => {
                    d = d.with_suggestion(Suggestion::new(
                        format!("extend the row with {listed}"),
                        vec![(insert_at, format!(", {}", rendered.join(", ")))],
                        Applicability::Maybe,
                    ));
                }
                Some(RowFix::AddRow { insert_at }) => {
                    d = d.with_suggestion(Suggestion::new(
                        format!("declare the row: `! {{{}}}`", rendered.join(", ")),
                        vec![(insert_at, format!(" ! {{{}}}", rendered.join(", ")))],
                        Applicability::Maybe,
                    ));
                }
                None => {}
            }
            d = d.with_row_diff(wolf_diag::RowDiff {
                missing: rendered,
                extra: Vec::new(),
            });
            self.diags.push(d);
        }
        for (tag, found, wanted) in &lack.conflicts {
            let mut d = Diagnostic::error(
                codes::E0606,
                span,
                format!(
                    "the tag `{tag}` carries `{found}` here, but the receiving row \
                     declares `{wanted}`"
                ),
            )
            .with_label("the payloads disagree");
            if let Some(b) = because {
                d = d.with_secondary(b, "the receiving row is declared here");
            }
            d = d.with_note(
                "tag names are structural, so a shared name is the same tag — its \
                 payload types must agree everywhere it appears; align them, or \
                 use two different tag names.",
            );
            self.diags.push(d);
        }
        if lack.open_into_closed {
            let mut d = Diagnostic::error(
                codes::E0602,
                span,
                format!("this value's error row is open (`..`), but `{fn_name}`'s row is closed"),
            )
            .with_label("the `..` admits tags the receiving row does not");
            if let Some(b) = because {
                d = d.with_secondary(b, "the receiving row is declared here");
            }
            d = d.with_note(
                "an open row declares *at least* its listed tags; only another \
                 open row can absorb the unlisted remainder.",
            );
            if let Some(RowFix::ExtendRow { insert_at }) = self.row_fix {
                d = d.with_suggestion(Suggestion::new(
                    "open the receiving row: `..`".to_string(),
                    vec![(insert_at, ", ..".to_string())],
                    Applicability::Maybe,
                ));
            }
            self.diags.push(d);
        }
        if let Some(e) = &lack.abstract_tail {
            let mut d = Diagnostic::error(
                codes::E0602,
                span,
                format!(
                    "these errors flow into the abstract row `{e}`, which cannot be \
                     assumed to include them"
                ),
            )
            .with_label("abstract row boundary");
            if let Some(b) = because {
                d = d.with_secondary(b, "the receiving row is declared here");
            }
            d = d.with_note(format!(
                "`{e}` is a row variable — the caller chooses its tags, so a body \
                 can only propagate `{e}` itself; give the receiving row the same \
                 tail, or make the tags concrete on both sides."
            ));
            self.diags.push(d);
        }
    }

    /// Inject an error tag into `row`: a bit-level re-tag, never
    /// a conversion. In sealing mode the tag is absorbed instead.
    fn inject_tag(
        &mut self,
        span: Span,
        tag: &str,
        args: &[&GreenNode],
        row: TyId,
        because: Option<Span>,
    ) -> R<()> {
        self.trace_points.push(span);
        let row = self.resolve_row(row);
        match self.lo.table.kind(row).clone() {
            TyKind::InferredRow { .. } => {
                let mut ptys = Vec::new();
                for a in args {
                    ptys.push(self.synth_expr(a)?);
                }
                if let Some(sink) = self.collect.as_mut() {
                    sink.add(tag, ptys);
                }
                Ok(())
            }
            TyKind::Row { tags, tail } => {
                match tags.iter().find(|(n, _)| n == tag) {
                    Some((_, payload)) => {
                        let payload = payload.clone();
                        if args.len() != payload.len() {
                            let found =
                                format!("{tag}({})", if args.is_empty() { "" } else { "…" });
                            let declared = self.tag_str(tag, &payload);
                            let mut d = Diagnostic::error(
                                codes::E0606,
                                span,
                                format!(
                                    "the tag `{tag}` carries {} payload{}, but this raise \
                                     gives it {}",
                                    payload.len(),
                                    if payload.len() == 1 { "" } else { "s" },
                                    args.len()
                                ),
                            )
                            .with_label(format!("raised as `{found}`"))
                            .with_note(format!(
                                "the row declares `{declared}`; a tag's payload list is \
                                 part of its identity — match it exactly."
                            ));
                            if let Some(b) = because {
                                d = d.with_secondary(b, "the row is declared here");
                            }
                            self.diags.push(d);
                            for a in args {
                                self.synth_expr(a)?;
                            }
                            return Ok(());
                        }
                        for (i, (a, p)) in args.iter().zip(payload.iter()).enumerate() {
                            let exp = Expect {
                                ty: *p,
                                reason: Reason::TagPayload {
                                    tag: tag.to_string(),
                                    index: i,
                                },
                                because,
                            };
                            self.check_expr(a, &exp)?;
                        }
                        Ok(())
                    }
                    None => {
                        let mut ptys = Vec::new();
                        for a in args {
                            ptys.push(self.synth_expr(a)?);
                        }
                        // With an abstract tail, the one report is the
                        // abstract-row story; otherwise it is the
                        // missing tag with its fix-it.
                        let mut lack = RowLack::default();
                        match tail.map(|t| self.kind_of(t)) {
                            // An open row admits raises of new tags —
                            // the Roc growing-tag-union story.
                            Some(TyKind::OpenTail) => return Ok(()),
                            Some(TyKind::Rigid(e)) => lack.abstract_tail = Some(e),
                            _ => lack.missing.push((tag.to_string(), ptys)),
                        }
                        self.report_row_lack(span, lack, because);
                        Ok(())
                    }
                }
            }
            TyKind::Rigid(e) => {
                for a in args {
                    self.synth_expr(a)?;
                }
                let lack = RowLack {
                    abstract_tail: Some(e),
                    ..RowLack::default()
                };
                self.report_row_lack(span, lack, because);
                Ok(())
            }
            TyKind::Var(_) => {
                // An open row variable (a closure checked against a
                // row-polymorphic signature): the raise pins it to the
                // closed row containing exactly this tag.
                let mut ptys = Vec::new();
                for a in args {
                    ptys.push(self.synth_expr(a)?);
                }
                let closed = self.lo.table.row(vec![(tag.to_string(), ptys)], None);
                let _ = unify(&mut self.lo.table, &mut self.vars, row, closed);
                Ok(())
            }
            _ => {
                for a in args {
                    self.synth_expr(a)?;
                }
                Ok(())
            }
        }
    }

    // ---------------------------------------------- the golden rule ----

    /// The rigid (archetype) name of `ty`, if it is one.
    fn rigid_name(&self, ty: TyId) -> Option<String> {
        match self.kind_of(ty) {
            TyKind::Rigid(n) => Some(n),
            _ => None,
        }
    }

    /// E0501 — a generic body uses a capability its bounds do not
    /// provide (definition-site). `capability` is mid-sentence
    /// ("`+`", "the method `show` of `Show`"); `add_bound` names a
    /// trait that would grant it, wired to a machine edit when the
    /// parameter has no bounds yet.
    fn golden_rule_missing(
        &mut self,
        span: Span,
        param: &str,
        capability: &str,
        add_bound: Option<String>,
    ) {
        let mut d = Diagnostic::error(
            codes::E0501,
            span,
            format!("the bounds on `{param}` do not provide {capability}"),
        )
        .with_label(format!("`{param}` could be any type here"));
        if let Some((decl, has_bounds)) = self.generic_info.get(param).copied() {
            d = d.with_secondary(decl, format!("`{param}` is declared here"));
            if let Some(tr) = add_bound {
                if has_bounds {
                    d = d.with_note(format!(
                        "add `+ {tr}` to `{param}`'s bounds to make this provable."
                    ));
                } else {
                    let insert = Span::new(decl.file, decl.hi, decl.hi);
                    d = d.with_suggestion(Suggestion::new(
                        format!("add the bound: `{param}: {tr}`"),
                        vec![(insert, format!(": {tr}"))],
                        Applicability::Maybe,
                    ));
                }
            }
        }
        d = d.with_note(
            "generic bodies are checked once against their bounds (the golden \
             rule, D28): everything a body does with a parameter must be provable \
             from the bounds alone, so instantiation can never fail inside it.",
        );
        self.diags.push(d);
    }

    /// E0501 for an operator on an archetype whose bounds do not
    /// name the operator's trait (`[type.trait.op]`, wolf-lang#328): the note
    /// says which bound to add — "add `T: Add` to the bound" — and a
    /// machine edit inserts it when the parameter has no bounds yet.
    /// `tr` is `None` for the operators no trait covers (`!`, `&&`,
    /// `||`, the bitwise family): those say so and point at a
    /// concrete type.
    fn golden_rule_op(&mut self, span: Span, param: &str, op: &str, tr: Option<(&str, &str)>) {
        let mut d = Diagnostic::error(
            codes::E0501,
            span,
            format!("the bounds on `{param}` say nothing about `{op}`"),
        )
        .with_label(format!("`{param}` could be any type here"));
        match tr {
            Some((trait_name, method)) => {
                let info = self.generic_info.get(param).copied();
                if let Some((decl, _)) = info {
                    d = d.with_secondary(decl, format!("`{param}` is declared here"));
                }
                d = d.with_note(format!(
                    "add `{param}: {trait_name}` to the bound — `{op}` on a type parameter \
                     dispatches through `{trait_name}.{method}` ([type.trait.op]), and a \
                     generic body may use only what its bounds provide."
                ));
                match info {
                    Some((decl, false)) => {
                        let insert = Span::new(decl.file, decl.hi, decl.hi);
                        d = d.with_suggestion(Suggestion::new(
                            format!("add the bound: `{param}: {trait_name}`"),
                            vec![(insert, format!(": {trait_name}"))],
                            Applicability::Maybe,
                        ));
                    }
                    Some((_, true)) => {
                        d = d.with_note(format!(
                            "`{param}` has bounds already: add `+ {trait_name}` to them."
                        ));
                    }
                    None => {}
                }
            }
            None => {
                d = d.with_note(
                    "no trait covers this operator: `!`, `&&` and `||` are `bool`'s and \
                     the bitwise operators are the integers' alone this edition \
                     ([type.trait.op]); take a concrete type here.",
                );
            }
        }
        self.diags.push(d);
    }

    /// The operator ↔ trait table (`[type.trait.op]`, wolf-lang#328): the
    /// trait and method an operator dispatches through when an
    /// operand is a type parameter or a user type, and the shape the
    /// method must have. `prefix` selects `-x` over `a - b`.
    fn op_trait(op: SyntaxKind, prefix: bool) -> Option<(&'static str, &'static str, OpShape)> {
        Some(match (op, prefix) {
            (SyntaxKind::Plus, false) => ("Add", "add", OpShape::Arith),
            (SyntaxKind::Minus, false) => ("Sub", "sub", OpShape::Arith),
            (SyntaxKind::Star, false) => ("Mul", "mul", OpShape::Arith),
            (SyntaxKind::Slash, false) => ("Div", "div", OpShape::Arith),
            (SyntaxKind::Percent, false) => ("Rem", "rem", OpShape::Arith),
            (SyntaxKind::Minus, true) => ("Neg", "neg", OpShape::Neg),
            (SyntaxKind::EqEq | SyntaxKind::NotEq, false) => ("Eq", "eq", OpShape::Eq),
            (
                SyntaxKind::Lt
                | SyntaxKind::Gt
                | SyntaxKind::LtEq
                | SyntaxKind::GtEq
                | SyntaxKind::Spaceship,
                false,
            ) => ("Ord", "cmp", OpShape::Cmp),
            _ => return None,
        })
    }

    /// An operator whose left operand is a type parameter or a user
    /// type dispatches through its trait (`[type.trait.op]`, wolf-lang#328):
    /// `a + b` is `Add.add(a, b)`, `-a` is `Neg.neg(a)`, `a == b` is
    /// `Eq.eq(a, b)` (negated for `!=`), `a < b` is `Ord.cmp(a, b)`
    /// read against `Less`. Homogeneous: the right operand is the
    /// left's type, the arithmetic result is that type. `None` when
    /// the left operand is not a candidate — the caller's builtin
    /// path proceeds (two primitives never dispatch). On a type
    /// parameter the bound must name the trait (E0501, add it); on a
    /// user type the trait must be in scope (E0301) and implemented
    /// (E0502, discharged with the body's other obligations); the
    /// trait's method must have the table's shape (E0514). The
    /// dispatch record at the operator's span is what both machines
    /// read to run the impl.
    fn operator_dispatch(
        &mut self,
        e: &GreenNode,
        lhs: &GreenNode,
        lt: TyId,
        rhs: Option<(&GreenNode, TyId)>,
        op: SyntaxKind,
        op_text: &str,
    ) -> R<Option<TyId>> {
        let Some((tname, method, shape)) = Self::op_trait(op, rhs.is_none()) else {
            return Ok(None);
        };
        let bool_ = self.lo.table.prim(Prim::Bool);
        let lt = self.shallow(lt);
        let rigid = match self.kind_of(lt) {
            TyKind::Rigid(n) => Some(n),
            TyKind::Nominal { .. } => None,
            _ => return Ok(None),
        };
        // The answer when the dispatch cannot be resolved: no cascade
        // off the operator, a `bool` where a comparison was written.
        let poisoned = match shape {
            OpShape::Arith | OpShape::Neg => self.error_ty(),
            OpShape::Eq | OpShape::Cmp => bool_,
        };
        let tr = match &rigid {
            Some(n) => match self
                .bounds
                .get(n)
                .and_then(|bs| bs.iter().find(|b| b.name == tname))
            {
                Some(b) => TraitRef {
                    module: b.module,
                    name: b.name.clone(),
                },
                None => {
                    self.golden_rule_op(lhs.span, n, op_text, Some((tname, method)));
                    if let Some((r, _)) = rhs {
                        let _ = r;
                    }
                    return Ok(Some(poisoned));
                }
            },
            None => match self
                .trait_target(tname)
                .or_else(|| self.op_trait_reachable(tname, lt))
            {
                Some(tr) => tr,
                None => {
                    let shown = self.show(lt);
                    self.diags.push(
                        Diagnostic::error(
                            codes::E0301,
                            lhs.span,
                            format!(
                                "`{op_text}` on `{shown}` needs the trait `{tname}`, and no \
                                 `{tname}` is in scope or reachable from this file"
                            ),
                        )
                        .with_label(format!("this is `{shown}`, not a primitive"))
                        .with_note(format!(
                            "an operator on a user type dispatches through its trait \
                             ([type.trait.op]): `{op_text}` is `{tname}.{method}`. The trait is \
                             looked for under that name in scope, then in `{shown}`'s own \
                             module, then in the modules this file imports (std.ops and std.cmp \
                             declare the eight) — declare it, or import the module that does, \
                             and give `{shown}` an `impl {tname}`."
                        )),
                    );
                    return Ok(Some(poisoned));
                }
            },
        };
        let Some(td) = self.sigs.traits.get(&tr) else {
            return Ok(Some(poisoned));
        };
        let Some(m) = td.method(method).cloned() else {
            let decl = td.name_span;
            self.diags.push(
                Diagnostic::error(
                    codes::E0514,
                    lhs.span,
                    format!("`{tname}` has no method `{method}`, so `{op_text}` cannot dispatch through it"),
                )
                .with_label(format!("`{op_text}` is `{tname}.{method}` here"))
                .with_secondary(decl, format!("`{tname}` is declared here"))
                .with_note(Self::op_shape_note(tname, method, shape)),
            );
            return Ok(Some(poisoned));
        };
        if !self.op_method_fits(&m, shape) {
            self.diags.push(
                Diagnostic::error(
                    codes::E0514,
                    lhs.span,
                    format!(
                        "`{tname}.{method}` is not `{}`, so `{op_text}` cannot dispatch through it",
                        Self::op_shape_spelling(method, shape)
                    ),
                )
                .with_label(format!("`{op_text}` is `{tname}.{method}` here"))
                .with_secondary(m.name_span, "the method is declared here")
                .with_note(Self::op_shape_note(tname, method, shape)),
            );
            return Ok(Some(poisoned));
        }
        if let Some((rn, rt)) = rhs {
            let exp = Expect {
                ty: lt,
                reason: Reason::OpOperands(op_text.to_string()),
                because: Some(lhs.span),
            };
            self.expect_unify(rn.span, rt, &exp);
        }
        if rigid.is_none() {
            self.obligate(
                lt,
                tr.clone(),
                lhs.span,
                None,
                OblOrigin::Operator {
                    op: op_text.to_string(),
                },
            );
        }
        self.dispatch.push((
            e.span,
            Dispatch::Trait {
                module: tr.module,
                name: tr.name.clone(),
                method: method.to_string(),
                dyn_call: false,
            },
        ));
        // An operator instantiates the trait method at the operand's
        // type like any call does; without this edge a default body
        // reached through an operator escaped the instance checks.
        self.note_instantiation(
            Callee::Trait {
                trait_ref: tr.clone(),
                method: method.to_string(),
            },
            e.span,
            &[("Self".to_string(), lt)].into(),
        );
        Ok(Some(match shape {
            OpShape::Arith | OpShape::Neg => lt,
            OpShape::Eq => bool_,
            OpShape::Cmp if op == SyntaxKind::Spaceship => {
                let map: BTreeMap<String, TyId> = [("Self".to_string(), lt)].into();
                let ret = subst(&mut self.lo.table, m.sig.ret, &map);
                self.normalize(ret)
            }
            OpShape::Cmp => bool_,
        }))
    }

    /// Does the trait method have the operator table's shape? The
    /// receiver and every other operand are `Self`; the result is
    /// `Self` for arithmetic and negation, `bool` for `eq`, and a
    /// nominal (`Ordering`) for `cmp`.
    fn op_method_fits(&self, m: &TraitMethod, shape: OpShape) -> bool {
        let arity = match shape {
            OpShape::Neg => 1,
            _ => 2,
        };
        if m.sig.params.len() != arity {
            return false;
        }
        let is_self = |t: TyId| matches!(self.lo.table.kind(t), TyKind::Rigid(n) if n == "Self");
        if !m.sig.params.iter().all(|p| is_self(p.ty)) {
            return false;
        }
        match shape {
            OpShape::Arith | OpShape::Neg => is_self(m.sig.ret),
            OpShape::Eq => matches!(self.lo.table.kind(m.sig.ret), TyKind::Prim(Prim::Bool)),
            OpShape::Cmp => matches!(self.lo.table.kind(m.sig.ret), TyKind::Nominal { .. }),
        }
    }

    fn op_shape_spelling(method: &str, shape: OpShape) -> String {
        match shape {
            OpShape::Arith => format!("fn {method}(self, other: Self) -> Self"),
            OpShape::Neg => format!("fn {method}(self) -> Self"),
            OpShape::Eq => format!("fn {method}(self, other: Self) -> bool"),
            OpShape::Cmp => format!("fn {method}(self, other: Self) -> Ordering"),
        }
    }

    fn op_shape_note(tname: &str, method: &str, shape: OpShape) -> String {
        format!(
            "the operator traits are homogeneous this edition ([type.trait.op]): `{tname}` \
             must declare `{}` — one type in, the same type out — for `{tname}.{method}` to \
             be an operator; heterogeneous operands wait on a stated need.",
            Self::op_shape_spelling(method, shape)
        )
    }

    /// Record a bound obligation, discharged after defaulting.
    fn obligate(
        &mut self,
        ty: TyId,
        tr: TraitRef,
        span: Span,
        bound_span: Option<Span>,
        origin: OblOrigin,
    ) {
        self.obligations.push(Obligation {
            ty,
            tr,
            span,
            bound_span,
            origin,
        });
    }

    /// The (type, trait) satisfaction query, cached (the trait contract).
    fn trait_satisfied(&mut self, ty: TyId, tr: &TraitRef) -> bool {
        let key = (ty, tr.module, tr.name.clone());
        if let Some(&hit) = self.sat_cache.get(&key) {
            return hit;
        }
        let ok = traits::satisfies(
            self.sigs,
            &mut self.lo.table,
            &mut self.vars,
            &self.bounds,
            ty,
            tr.module,
            &tr.name,
            SAT_DEPTH,
        );
        self.sat_cache.insert(key, ok);
        ok
    }

    /// Discharge every recorded obligation. Runs after defaulting, so
    /// inputs are as solved as they will ever be: archetypes answer
    /// from bounds (E0501, definition-site); concrete types answer by
    /// impl search (E0502, call-site — the errors name the unmet
    /// bound and never enter the callee).
    fn discharge_obligations(&mut self) {
        let obls = std::mem::take(&mut self.obligations);
        for o in obls {
            let defaulted = match self.lo.table.kind(o.ty) {
                TyKind::Var(r) => self.literal_default_miss.get(&self.vars.root(*r)).cloned(),
                _ => None,
            };
            let t = zonk(&mut self.lo.table, &self.vars, o.ty);
            match self.lo.table.kind(t).clone() {
                // Unsolved: either defaulting already reported E0405,
                // or another error owns this body — one root cause,
                // one diagnostic.
                TyKind::Var(_) => continue,
                TyKind::Rigid(param) => {
                    if !self.trait_satisfied(t, &o.tr) {
                        let capability = match &o.origin {
                            OblOrigin::Instantiation { callee, param: gp } => {
                                format!("`{}`, which `{callee}` requires of `{gp}`", o.tr.name)
                            }
                            OblOrigin::Qualified { method } => {
                                format!("`{}` (needed to call `{}.{method}`)", o.tr.name, o.tr.name)
                            }
                            OblOrigin::Operator { op } => {
                                format!("`{}` (needed for `{op}`)", o.tr.name)
                            }
                        };
                        let mut sub = None;
                        if self.generic_info.contains_key(&param) {
                            sub = Some(o.tr.name.clone());
                        }
                        self.golden_rule_missing(o.span, &param, &capability, sub);
                        if let Some(bs) = o.bound_span
                            && let Some(d) = self.diags.last_mut()
                        {
                            *d = d
                                .clone()
                                .with_secondary(bs, "the required bound is declared here");
                        }
                    }
                }
                _ => {
                    if !self.trait_satisfied(t, &o.tr) {
                        let shown = self.show(t);
                        let what = match &o.origin {
                            OblOrigin::Instantiation { callee, param } => format!(
                                "`{shown}` does not implement `{}`, which `{callee}` requires of `{param}`",
                                o.tr.name
                            ),
                            OblOrigin::Qualified { method } => format!(
                                "`{shown}` does not implement `{}`, so `{}.{method}` cannot take it",
                                o.tr.name, o.tr.name
                            ),
                            OblOrigin::Operator { op } => format!(
                                "`{shown}` does not implement `{}`, so `{op}` cannot take it",
                                o.tr.name
                            ),
                        };
                        let mut d = Diagnostic::error(codes::E0502, o.span, what)
                            .with_label(format!("this is `{shown}`"));
                        if let Some(bs) = o.bound_span {
                            d = d.with_secondary(bs, "the bound is declared here");
                        }
                        if let Some(hits) = &defaulted {
                            let shown_hits: Vec<String> =
                                hits.iter().map(|p| format!("`{}`", p.name())).collect();
                            d = d.with_note(match shown_hits.as_slice() {
                                [] => format!(
                                    "this is an integer literal with nothing to pin its type but `{}`, so \
                                     it takes the literal default, `i32` ([type.numlit.default]) — and \
                                     no integer type implements `{}`.",
                                    match &o.origin {
                                        OblOrigin::Instantiation { param, .. } => param.clone(),
                                        _ => "the bound".to_string(),
                                    },
                                    o.tr.name
                                ),
                                many => {
                                    let (last, rest) = many.split_last().expect("two or more");
                                    let list = format!("{} and {last}", rest.join(", "));
                                    let quant = if many.len() == 2 { "both" } else { "all" };
                                    format!(
                                        "this is an integer literal with nothing to pin its type but the \
                                         bound, and {list} {quant} implement `{}` — so it takes the \
                                         literal default, `i32` ([type.numlit.default]). Say which one: \
                                         `let n: {} = …`, or a spelled cast.",
                                        o.tr.name,
                                        hits[0].name()
                                    )
                                }
                            });
                        }
                        if let OblOrigin::Operator { op } = &o.origin {
                            d = d.with_note(format!(
                                "an operator on a user type dispatches through its trait \
                                 ([type.trait.op]): write `impl {} for {shown}` and `{op}` \
                                 runs it.",
                                o.tr.name
                            ));
                        } else {
                            d = d.with_note(format!(
                                "write `impl {} for {shown}` in the trait's module or the \
                                 type's module — or, when both are foreign, adapt: \
                                 `type Local = distinct {shown}` and implement the trait \
                                 for the adapter.",
                                o.tr.name
                            ));
                        }
                        self.diags.push(d);
                    }
                }
            }
        }
    }

    // ------------------------------------------------------- blocks ----

    fn split_block<'n>(&self, b: Block<'n>) -> (Vec<&'n GreenNode>, Option<&'n GreenNode>) {
        let stmts: Vec<&GreenNode> = b.statements().collect();
        let trailing = b.trailing_expr();
        let take = if trailing.is_some() {
            stmts.len().saturating_sub(1)
        } else {
            stmts.len()
        };
        (stmts[..take].to_vec(), trailing)
    }

    fn check_block(&mut self, b: Block<'_>, exp: &Expect) -> R<()> {
        self.push_scope();
        let (stmts, trailing) = self.split_block(b);
        for s in stmts {
            self.check_stmt(s)?;
        }
        match trailing {
            Some(t) => self.check_expr(t, exp)?,
            None => {
                let unit = self.lo.table.unit();
                self.expect_unify(b.syntax().span, unit, exp);
            }
        }
        self.pop_scope();
        Ok(())
    }

    /// A fn body against its declared result (`[type.fn.ret]`). `bc173bf`
    /// (wolf-lang#572, `[type.fn.never]`, ruling owed): under `-> never`
    /// the body's value must itself be bottom — a call to a `never` fn,
    /// `assert(false)`, a `loop` with no `break` — because the unifier
    /// lets bottom meet every type in BOTH directions, so checking `()`
    /// against `never` would pass; the body is synthesized and its type
    /// asked instead.
    fn check_fn_block(&mut self, b: Block<'_>, exp: &Expect) -> R<()> {
        if !matches!(self.kind_of(exp.ty), TyKind::Never) {
            return self.check_block(b, exp);
        }
        let t = self.synth_block(b)?;
        if !matches!(self.kind_of(t), TyKind::Never | TyKind::Error) {
            let span = self.block_value_span(b);
            self.report_mismatch(span, t, exp);
            self.note_never_reaches_end();
        }
        Ok(())
    }

    /// The note a `-> never` fn's E0401 carries (`[type.fn.never]`).
    fn note_never_reaches_end(&mut self) {
        if let Some(d) = self.diags.last_mut() {
            d.notes.push(
                "a fn declared `-> never` never returns ([type.fn.never]): its body \
                 must not reach its end and holds no `return`. End it in a call to \
                 another `never` fn, in `assert(false)`, or in a `loop` with no \
                 `break`."
                    .to_string(),
            );
        }
    }

    fn synth_block(&mut self, b: Block<'_>) -> R<TyId> {
        self.push_scope();
        let (stmts, trailing) = self.split_block(b);
        for s in stmts {
            self.check_stmt(s)?;
        }
        let ty = match trailing {
            Some(t) => self.synth_expr(t)?,
            None => self.lo.table.unit(),
        };
        self.pop_scope();
        Ok(ty)
    }

    /// The span best naming a block's value (for branch diagnostics).
    fn block_value_span(&self, b: Block<'_>) -> Span {
        b.trailing_expr().map(|e| e.span).unwrap_or(b.syntax().span)
    }

    // ----------------------------------------------- regions (X4) ----

    /// `region(strategy?)` — a first-class region value. The
    /// strategy (arena default, `rc`, `pool(T)`) changes cost, never
    /// safety (`[mem.region.create.1]`), so the type is plain
    /// `region`; the memory checker reads the strategy from syntax.
    fn synth_region_value(&mut self, e: &GreenNode) -> R<TyId> {
        let d = RegionValue::cast(e).expect("kind");
        self.check_region_strategy(d.strategy());
        self.check_region_cap(d.cap(), e)?;
        Ok(self.lo.table.intern(TyKind::RegionTy))
    }

    /// The `cap: expr` clause (wolf-lang#204, `[mem.region.cap.1]`): a
    /// creation-time byte budget — an `int`, evaluated at region
    /// creation. The budget's DOMAIN (nonnegative) is the runtime's
    /// contract check (`[mem.region.cap.2]`, trap `alloc-contract` at
    /// the creating site), the same split every allocation size
    /// already has.
    fn check_region_cap(&mut self, cap: Option<RegionCap<'_>>, e: &GreenNode) -> R<()> {
        let Some(cap) = cap else { return Ok(()) };
        let Some(v) = cap.value() else { return Ok(()) };
        let int = self.lo.table.prim(Prim::Int);
        let exp = Expect {
            ty: int,
            reason: Reason::RegionCap,
            because: Some(e.span),
        };
        self.check_expr(v, &exp)?;
        Ok(())
    }

    /// `region name? (: strategy)? { … }` — the block sugar:
    /// create + open + scope + free (`[mem.region.create.1]`). The
    /// name binds a `region`-typed value over the body; the block's
    /// value is the body's value (allocation placement is the memory
    /// checker's question, not typing's).
    fn synth_region_block(&mut self, e: &GreenNode) -> R<TyId> {
        let d = RegionBlock::cast(e).expect("kind");
        self.check_region_strategy(d.strategy());
        // The cap expr types OUTSIDE the region's scope (it evaluates
        // at creation, before the name binds).
        self.check_region_cap(d.cap(), e)?;
        self.push_scope();
        if let Some(name) = d.name() {
            let region = self.lo.table.intern(TyKind::RegionTy);
            let nm = self.text(name.span);
            self.bind(nm, name.span, region);
        }
        let ty = match d.body() {
            Some(b) => self.synth_block(b)?,
            None => self.error_ty(),
        };
        self.pop_scope();
        Ok(ty)
    }

    /// `in r { … }` — rebind the ambient region over the block
    /// (`[mem.region.create.3]`): the target must be a region value;
    /// the block's value is the `in` expression's value.
    fn synth_in_block(&mut self, e: &GreenNode) -> R<TyId> {
        let d = InBlock::cast(e).expect("kind");
        if let Some(r) = d.region() {
            let region = self.lo.table.intern(TyKind::RegionTy);
            let exp = Expect {
                ty: region,
                reason: Reason::InTarget,
                because: Some(e.span),
            };
            self.check_expr(r, &exp)?;
        }
        match d.body() {
            Some(b) => self.synth_block(b),
            None => Ok(self.error_ty()),
        }
    }

    /// `freeze r` — promotion to `imm` (`[mem.region.freeze.1]`).
    /// Typing only: `freeze region { … }` yields the block's value
    /// (now deeply immutable — the memory checker enforces that);
    /// `freeze r` on a region value yields `region` (the state change
    /// is the memory checker's fact, not a new type).
    fn synth_freeze(&mut self, e: &GreenNode) -> R<TyId> {
        let d = FreezeExpr::cast(e).expect("kind");
        let Some(operand) = d.expr() else {
            return Ok(self.error_ty());
        };
        if operand.kind == SyntaxKind::RegionBlock {
            return self.synth_region_block(operand);
        }
        let region = self.lo.table.intern(TyKind::RegionTy);
        let exp = Expect {
            ty: region,
            reason: Reason::FreezeTarget,
            because: Some(e.span),
        };
        self.check_expr(operand, &exp)?;
        Ok(region)
    }

    // ------------------------------------ the conc surface (spec 03) ----

    /// `scope name? { … }` — the structured-concurrency block
    /// ([conc.task.scope]). The name binds a `scope`-typed handle
    /// over the body (handles are ordinary values); the block's
    /// value is the body's value, produced after the join
    /// ([conc.task.join] is the runtime's fact, not typing's).
    fn synth_scope(&mut self, e: &GreenNode) -> R<TyId> {
        let d = ScopeExpr::cast(e).expect("kind");
        self.push_scope();
        if let Some(name) = d.name() {
            let handle = self.lo.table.intern(TyKind::TaskScope);
            let nm = self.text(name.span);
            self.bind(nm, name.span, handle);
        }
        let ty = match d.body() {
            Some(b) => self.synth_block(b)?,
            None => self.error_ty(),
        };
        self.pop_scope();
        Ok(ty)
    }

    /// `spawn proc f(args)` — spawn `f` as a proc under the root
    /// supervisor ([conc.task.root]); the value is the opaque proc
    /// handle ([conc.proc.1]). The callee types exactly like a direct
    /// call (the CallSig records at this span for lowering); its
    /// completion value is the v0 int slot of `normal(value)` —
    /// richer completion values ride the `dae8ea0` row work. A fallible
    /// callee's row is ABSORBED by the proc boundary: it becomes the
    /// `error(tag)` exit reason, never a propagation into the
    /// spawner ([conc.proc.exit]).
    fn synth_spawn(&mut self, e: &GreenNode) -> R<TyId> {
        let d = wolf_ast::SpawnExpr::cast(e).expect("kind");
        let Some(path) = d.proc_path() else {
            return Ok(self.error_ty());
        };
        let segs: Vec<_> = path.segments().collect();
        let [seg] = segs.as_slice() else {
            return Err(NotYet {
                construct: "a dotted proc path (module procs)",
                span: e.span,
            });
        };
        let name = self.text(seg.span);
        if self.lookup_local(&name).is_some() {
            return Err(NotYet {
                construct: "`spawn proc` through a fn value (indirect calls)",
                span: e.span,
            });
        }
        let Some((module, item)) = self.named_fn_target(&name) else {
            self.diags.push(
                Diagnostic::error(
                    codes::E0301,
                    seg.span,
                    format!("cannot find `{name}` for `spawn proc`"),
                )
                .with_label("no function by this name")
                .with_note("`spawn proc f(args)` names a function item ([conc.task.root])."),
            );
            return Ok(self.error_ty());
        };
        // wolf-lang#373 (wolf-lang#355, `[mem.region.proc]`): record the entry
        // before typing the call. A proc's body allocates into the
        // PROC's own region, not its spawner's — `wolf_mem` cannot
        // learn that without knowing which bodies are proc entries,
        // and this is the one place the name is resolved.
        let entry = (module, item.clone());
        if !self.proc_entries.contains(&entry) {
            self.proc_entries.push(entry);
        }
        let ret = self.call_named(&item, module, seg.span, e, d.args())?;
        // v0 completion values: the int slot (or nothing), possibly
        // behind an error row (the row becomes `error(tag)`).
        let ok_half = match self.kind_of(ret) {
            TyKind::ErrUnion(ok, _) => ok,
            _ => ret,
        };
        let int_ok = match self.kind_of(ok_half) {
            TyKind::Unit | TyKind::Error | TyKind::Never => true,
            TyKind::Prim(p) => p.is_integer(),
            TyKind::Var(v) => matches!(
                self.vars.kind_of(v),
                NumKind::Integer | NumKind::IntFrozen | NumKind::Any
            ),
            _ => false,
        };
        if !int_ok {
            return Err(NotYet {
                construct: PROC_RESULT_BEYOND_INT,
                span: e.span,
            });
        }
        // wolf-lang#430 (wolf-lang#110, ruled by B21): the handle carries the
        // completion type, so `p.join()` can hand it back. A callee
        // that returns nothing joins as `Proc[()]` — the join still
        // reports the exit CLASS, which is the part that was never
        // missing. An inference variable is pinned to `int` here
        // rather than carried: the wire slot is one i64
        // ([conc.proc.exit]'s `normal(value)`), and a handle whose
        // completion type is still open would let two joins of the
        // same proc disagree.
        let value_ty = match self.kind_of(ok_half) {
            TyKind::Unit | TyKind::Error | TyKind::Never => ok_half,
            TyKind::Var(_) => {
                let int_ = self.lo.table.prim(Prim::Int);
                let _ = unify(&mut self.lo.table, &mut self.vars, ok_half, int_);
                int_
            }
            _ => ok_half,
        };
        Ok(self.lo.table.intern(TyKind::Proc(value_ty)))
    }

    /// `select { pat from ch => body, timeout(d) => body, … }` —
    /// readiness choice over channels ([conc.select.ready]). Each
    /// arm's source must be a channel; a simple binder pattern takes
    /// the element type over the arm's body. The whole `select` is a
    /// statement shape at v0 and types as unit.
    fn synth_select(&mut self, e: &GreenNode) -> R<TyId> {
        let d = SelectExpr::cast(e).expect("kind");
        for arm in d.arms() {
            let body = arm.body();
            let head = arm
                .syntax()
                .nodes()
                .filter(|n| is_expr_kind(n.kind))
                .find(|n| body.is_none_or(|b| !std::ptr::eq(*n as *const _, b as *const _)));
            self.push_scope();
            if arm.is_timeout() {
                // The duration is numeric at v0; the real duration
                // type is the std surface's.
                if let Some(dur) = head {
                    let int_ = self.lo.table.prim(Prim::Int);
                    let exp = Expect {
                        ty: int_,
                        reason: Reason::ArgOfCall {
                            callee: "timeout".to_string(),
                            index: 0,
                        },
                        because: None,
                    };
                    self.check_expr(dur, &exp)?;
                }
            } else {
                let elem = self.fresh(NumKind::Any, arm.syntax().span);
                if let Some(src) = head {
                    let chan = self.lo.table.intern(TyKind::Chan(elem));
                    let exp = Expect {
                        ty: chan,
                        reason: Reason::SelectSource,
                        because: None,
                    };
                    self.check_expr(src, &exp)?;
                }
                if let Some(pat) = arm.pattern() {
                    match pat.kind {
                        SyntaxKind::IdentPat => {
                            if let Some(t) = pat.child_token(SyntaxKind::Ident) {
                                let name = self.text(t.span);
                                // A receive binds as `let` does (`[gram.pat.let]`).
                                let outer = self.binds.origin.replace(Origin::Pattern);
                                self.bind(name, t.span, elem);
                                self.binds.origin = outer;
                            }
                        }
                        SyntaxKind::WildcardPat => {}
                        // `exit(reason) from m` — the monitor-delivery
                        // arm (`8f49989`; [conc.proc.2]): the source is a
                        // `channel[ExitReason]` and the payload binds
                        // the reason value.
                        SyntaxKind::PathPat
                            if pat
                                .nodes()
                                .find_map(wolf_ast::Path::cast)
                                .and_then(|p| p.segments().next())
                                .is_some_and(|t| self.text(t.span) == "exit") =>
                        {
                            let reason_t = self.lo.table.intern(TyKind::ExitReason);
                            let exp = Expect {
                                ty: reason_t,
                                reason: Reason::Pattern,
                                because: Some(pat.span),
                            };
                            self.expect_unify(pat.span, elem, &exp);
                            let payload: Vec<_> = pat
                                .nodes()
                                .filter(|n| n.kind == SyntaxKind::IdentPat)
                                .collect();
                            match payload.as_slice() {
                                [one] => {
                                    if let Some(t) = one.child_token(SyntaxKind::Ident) {
                                        let name = self.text(t.span);
                                        let outer = self.binds.origin.replace(Origin::Pattern);
                                        self.bind(name, t.span, reason_t);
                                        self.binds.origin = outer;
                                    }
                                }
                                _ => {
                                    self.pop_scope();
                                    return Err(NotYet {
                                        construct: "this `exit(…)` arm payload shape",
                                        span: pat.span,
                                    });
                                }
                            }
                        }
                        // Other destructuring arms stay refused.
                        _ => {
                            self.pop_scope();
                            return Err(NotYet {
                                construct: "this select-arm pattern shape",
                                span: pat.span,
                            });
                        }
                    }
                }
            }
            if let Some(b) = body {
                self.synth_expr(b)?;
            }
            self.pop_scope();
        }
        // `[conc.select.ready]` (wolf-lang#1143): a cancellation that
        // reaches a blocked select with a timeout arm runs that arm; one
        // with no timeout arm leaves the select as the `cancelled` error
        // value of the enclosing function, exactly as `?` propagates it
        // from a receive. So such a select is a `?` of the row
        // `{cancelled}`: an inferred row (`-> !T`, a closure's) gains the
        // tag, a declared row without it is E0602 at the `select`, and a
        // function with no row is E0604 there.
        let can_block_uncapped =
            d.arms().any(|a| !a.is_timeout()) && !d.arms().any(|a| a.is_timeout());
        if can_block_uncapped {
            // The diagnostics point at the `select` keyword.
            let at = e
                .child_token(SyntaxKind::SelectKw)
                .map_or(e.span, |t| t.span);
            self.select_cancel_edge(at);
        }
        Ok(self.lo.table.unit())
    }

    /// The `?`-shaped edge a cancellation takes out of a select with no
    /// timeout arm (`[conc.select.ready]`): `{cancelled}` raised into the
    /// enclosing row as `?` raises a receive's.
    fn select_cancel_edge(&mut self, span: Span) {
        let row = self
            .lo
            .table
            .row(vec![("cancelled".to_string(), Vec::new())], None);
        if self.in_closure {
            // A closure's row is inferred: the innermost frame collects.
            if let Some(frame) = self.closure_rows.last_mut()
                && !frame.iter().any(|(n, _)| n == "cancelled")
            {
                frame.push(("cancelled".to_string(), Vec::new()));
            }
            return;
        }
        match self.caller_row() {
            Some(crow) => {
                let because = self.ret.as_ref().map(|(_, _, b)| *b);
                self.require_row_widening(span, row, crow, because);
            }
            None => self.report_select_without_row(span),
        }
    }

    /// E0604 at a select that can block, has no timeout arm and sits in
    /// a function with no row: its cancellation has nowhere to go
    /// (`[conc.select.ready]`, wolf-lang#1143).
    fn report_select_without_row(&mut self, span: Span) {
        if self.collect.is_some() {
            return;
        }
        let fn_name = self
            .ret
            .as_ref()
            .map(|(_, n, _)| n.clone())
            .unwrap_or_else(|| "this function".to_string());
        let mut d = Diagnostic::error(
            codes::E0604,
            span,
            format!("this `select` can be cancelled while it waits, but `{fn_name}` cannot fail"),
        )
        .with_label("a cancellation here would have nowhere to go");
        if let Some((_, _, because)) = self.ret.as_ref() {
            d = d.with_secondary(*because, "the signature declares no error row");
        }
        if let Some(RowFix::AddRow { insert_at }) = self.row_fix {
            d = d.with_suggestion(Suggestion::new(
                format!("make `{fn_name}` fallible: `! {{cancelled}}`"),
                vec![(insert_at, " ! {cancelled}".to_string())],
                Applicability::Maybe,
            ));
        }
        d = d.with_note(
            "a cancellation that reaches a blocked `select` runs its `timeout(…)` arm when it \
             has one, and otherwise leaves the `select` as the `cancelled` error value of the \
             function, as `?` would from a receive [conc.select.ready]. Give the `select` a \
             timeout arm, or give the function a row that admits `cancelled` (`-> !T` infers \
             one).",
        );
        self.diags.push(d);
    }

    /// `when (a, b, …) { … }` — whole-set acquisition
    /// ([conc.when.order]). Operands must be `Mutex` values; simple
    /// paths rebind to their payloads over the body
    /// ([conc.when.body]), so reads and writes inside go to the
    /// payload. A `when` lexically inside another `when` body is
    /// E1103 ([conc.when.nonest]) — detected here, body still
    /// checked (one root cause, no cascade).
    fn synth_when(&mut self, e: &GreenNode) -> R<TyId> {
        let d = WhenExpr::cast(e).expect("kind");
        if let Some(&outer) = self.when_stack.last() {
            self.diags.push(
                Diagnostic::error(codes::E1103, e.span, "`when` blocks do not nest")
                    .with_label("this would acquire while a set is already held")
                    .with_secondary(outer, "the enclosing `when` holds its whole set here")
                    .with_note(
                        "`when` acquires its entire operand set at once, in one \
                         canonical order — that is what makes lock-order deadlock \
                         impossible ([conc.when.nodeadlock]); a nested `when` is \
                         incremental acquisition by another spelling. Merge the \
                         operands into the outer set (`when (a, b, c) { … }`), or \
                         end the outer block before acquiring the next set.",
                    ),
            );
        }
        self.push_scope();
        for op in d.operands() {
            let payload = self.fresh(NumKind::Any, op.span);
            let mx = self.lo.table.intern(TyKind::Mutex(payload));
            let exp = Expect {
                ty: mx,
                reason: Reason::WhenOperand,
                because: None,
            };
            self.check_expr(op, &exp)?;
            if op.kind == SyntaxKind::PathExpr
                && let Some(t) = PathExpr::cast(op).and_then(|p| p.ident())
            {
                let name = self.text(t.span);
                self.bind(name, t.span, payload);
            }
        }
        self.when_stack.push(e.span);
        let ty = match d.body() {
            Some(b) => self.synth_block(b),
            None => Ok(self.error_ty()),
        };
        self.when_stack.pop();
        self.pop_scope();
        ty
    }

    /// Is `t` sendable through a channel ([conc.chan.type])? `Copy`
    /// data, region values (moved on send), and `sync` types qualify;
    /// unsolved inference leftovers pass so E1102 never fires on a
    /// wreck. `imm` is a region-state fact, not a type, so frozen
    /// aggregates are conservatively unsendable here — send the
    /// region, or share the frozen value by capture instead.
    ///
    /// wolf-lang#315 (`[conc.chan.payload]`, wolf-lang#268): a payload is any
    /// value the type system can move — so a struct, an enum or a
    /// tuple whose every field is itself a payload is one (the
    /// channel owns it in flight; the receiver takes it on `recv`).
    /// A field that is a region-interior container (`List`) still
    /// makes the whole unsendable: send the region.
    fn sendable(&mut self, t: TyId) -> bool {
        self.sendable_at(t, 0)
    }

    fn sendable_at(&mut self, t: TyId, depth: usize) -> bool {
        // A nominal cannot contain itself by value, but generics can
        // spell a long chain; bound the walk rather than trust it.
        if depth > 32 {
            return false;
        }
        let kind = self.kind_of(t);
        match payload_kind(&kind) {
            // A parameter is checked where a caller picks it (wolf-lang#1512).
            PayloadKind::Sent | PayloadKind::Param(_) => true,
            PayloadKind::Region => depth == 0,
            PayloadKind::Parts(xs) => xs.iter().all(|x| self.sendable_at(*x, depth + 1)),
            PayloadKind::Never => false,
            PayloadKind::Nominal => {
                let TyKind::Nominal { module, name, args } = kind else {
                    return false;
                };
                let (generics, fields): (Vec<String>, Vec<TyId>) =
                    match self.sigs.get(module as usize, &name).cloned() {
                        Some(ItemSig::Struct(sig)) => {
                            (sig.generics, sig.fields.iter().map(|f| f.ty).collect())
                        }
                        Some(ItemSig::Enum {
                            generics, variants, ..
                        }) => (
                            generics,
                            variants
                                .iter()
                                .flat_map(|v| v.payload.iter().copied())
                                .collect(),
                        ),
                        _ => return false,
                    };
                let inst_map: std::collections::BTreeMap<String, TyId> =
                    generics.into_iter().zip(args.iter().copied()).collect();
                fields.into_iter().all(|f| {
                    let f = if inst_map.is_empty() {
                        f
                    } else {
                        crate::types::subst(&mut self.lo.table, f, &inst_map)
                    };
                    self.sendable_at(f, depth + 1)
                })
            }
        }
    }

    /// `channel[T](n)` — the channel constructor ([conc.chan.type]).
    /// The payload must be sendable (E1102); the capacity is an
    /// integer, and omitting it is the rendezvous default
    /// ([conc.chan.default] — `n = 0`, [conc.chan.buf]).
    fn call_channel_ctor(
        &mut self,
        b: BracketApply<'_>,
        e: &GreenNode,
        args: Option<ArgList<'_>>,
    ) -> R<TyId> {
        let ty_nodes: Vec<_> = b
            .args()
            .into_iter()
            .flat_map(|a| a.args())
            .filter_map(Arg::value)
            .collect();
        let elem = match ty_nodes.as_slice() {
            [one] => match self.type_from_bracket_arg(one) {
                Some(t) => t,
                None => {
                    return Err(NotYet {
                        construct: "this channel payload shape (generic data)",
                        span: e.span,
                    });
                }
            },
            _ => {
                return Err(NotYet {
                    construct: "this channel instantiation (generic data)",
                    span: e.span,
                });
            }
        };
        if self.sendable(elem) {
            self.channel_payloads.push((e.span, elem));
        } else {
            let shown = self.show(elem);
            let span = ty_nodes.first().map(|n| n.span).unwrap_or(e.span);
            let list = match self.kind_of(elem) {
                TyKind::List(t) => Some(matches!(self.kind_of(t), TyKind::Prim(Prim::Byte))),
                _ => None,
            };
            self.diags.push(
                crate::sig::payload_refusal(&shown, list, span)
                    .with_label("not a sendable payload type"),
            );
        }
        let arg_nodes: Vec<_> = args.into_iter().flat_map(|a| a.args()).collect();
        match arg_nodes.as_slice() {
            // No capacity: rendezvous ([conc.chan.default]).
            [] => {}
            [one] => {
                if let Some(v) = Arg::value(*one) {
                    let int_ = self.lo.table.prim(Prim::Int);
                    let exp = Expect {
                        ty: int_,
                        reason: Reason::ArgOfCall {
                            callee: "channel".to_string(),
                            index: 0,
                        },
                        because: None,
                    };
                    self.check_expr(v, &exp)?;
                }
            }
            more => {
                self.wrong_arg_count("channel", e.span, None, 1, more.len());
                if let Some(a) = args {
                    self.synth_args_loosely(a)?;
                }
            }
        }
        self.calls.push((
            e.span,
            CallSig {
                callee: "channel".to_string(),
                decl_span: None,
                has_self: false,
                ctor: true,
                params: Vec::new(),
                c_call: false,
                variadic: false,
            },
        ));
        Ok(self.lo.table.intern(TyKind::Chan(elem)))
    }

    /// `Mutex(v)` — the sync-cell constructor (the `sync` verb
    /// surface). One argument, the payload; acquisition is the `when`
    /// construct, so the type carries no methods.
    fn call_mutex_ctor(&mut self, e: &GreenNode, args: Option<ArgList<'_>>) -> R<TyId> {
        let arg_nodes: Vec<_> = args.into_iter().flat_map(|a| a.args()).collect();
        let payload = match arg_nodes.as_slice() {
            [one] => match Arg::value(*one) {
                Some(v) => self.synth_expr(v)?,
                None => self.error_ty(),
            },
            more => {
                self.wrong_arg_count("Mutex", e.span, None, 1, more.len());
                if let Some(a) = args {
                    self.synth_args_loosely(a)?;
                }
                self.error_ty()
            }
        };
        self.calls.push((
            e.span,
            CallSig {
                callee: "Mutex".to_string(),
                decl_span: None,
                has_self: false,
                ctor: true,
                params: Vec::new(),
                c_call: false,
                variadic: false,
            },
        ));
        Ok(self.lo.table.intern(TyKind::Mutex(payload)))
    }

    /// E1101 — an assignment inside a spawned task's closure whose
    /// target is a binding captured from the enclosing function
    /// ([conc.task.spawn]). Sync-typed state is exempt (the clause's
    /// carve-out); `when`-body payload rebinds are naturally exempt
    /// (they bind inside the closure's scopes). The three fixes are
    /// the book's: a channel, a `Mutex` in a `when`, or `par` with a
    /// reduction.
    fn check_task_capture_write(&mut self, place: &GreenNode) {
        let Some((depth_limit, spawn_span)) = self.spawn_ctx else {
            return;
        };
        let Some((name, span)) = self.place_root_ident(place) else {
            return;
        };
        let mut found = None;
        'outer: for (i, scope) in self.scopes.iter().enumerate().rev() {
            for (n, t) in scope.iter().rev() {
                if *n == name {
                    found = Some((i, *t));
                    break 'outer;
                }
            }
        }
        let Some((depth, ty)) = found else {
            return; // module state is not a capture
        };
        if depth >= depth_limit {
            return; // task-local, or a `when` payload rebind
        }
        if matches!(
            self.kind_of(ty),
            TyKind::Error | TyKind::Chan(_) | TyKind::Mutex(_) | TyKind::TaskScope
        ) {
            return; // sync state is the clause's carve-out
        }
        self.diags.push(
            Diagnostic::error(
                codes::E1101,
                span,
                format!(
                    "this task writes to `{name}`, which it captures from the enclosing function"
                ),
            )
            .with_label("tasks cannot mutate captured state")
            .with_secondary(spawn_span, "the task's closure captures it at this spawn")
            .with_note(
                "task captures are copies, `imm` shares, or region moves (D14) — \
                 never mutable windows onto the parent's locals; two tasks writing \
                 one binding is the data race the memory model forbids. Three ways \
                 out: send results over a `channel` and let one owner mutate; \
                 guard truly shared state with a `Mutex` acquired in a `when` \
                 block; or give each task its own copy and combine the results \
                 after the scope joins.",
            ),
        );
    }

    /// E1101, the lend half (`810973c`, #71). A write to captured state is
    /// not only an assignment: `(mut xs).push(1)` and `f(mut xs)` hand
    /// the callee an exclusive window onto the binding, and for
    /// handle-backed state (`List`, `Pool`, a `Shared` cell) the write
    /// lands on the parent's allocation, not on the task's copy — the
    /// race the assignment form is rejected for, one spelling over.
    /// So a `mut` lend of a captured binding IS a write under
    /// [conc.task.spawn], in either position.
    ///
    /// `take` is deliberately not here: consuming a captured binding is
    /// the move tier's question (E1001 use-after-move on the parent's
    /// copy), not the capture law's, and the two diagnostics would
    /// stack on one span.
    fn check_task_capture_lends(&mut self, call: CallExpr<'_>) {
        if self.spawn_ctx.is_none() {
            return; // not inside a task closure: nothing to check
        }
        // Receiver position: `(mut place).method(…)`.
        if let Some(base) = call
            .callee()
            .filter(|c| c.kind == SyntaxKind::MemberExpr)
            .and_then(MemberExpr::cast)
            .and_then(|m| m.base())
            && base.kind == SyntaxKind::ParenExpr
            && let Some(p) = ParenExpr::cast(base)
            && p.mode() == Some(wolf_ast::ParamMode::Mut)
            && let Some(inner) = p.expr()
        {
            self.check_task_capture_write(inner);
        }
        // Argument position: `f(mut place)` / `r.m(mut place)`.
        if let Some(args) = call.args() {
            for a in args.args() {
                if a.mode() == Some(wolf_ast::ParamMode::Mut)
                    && let Some(v) = a.value()
                    && is_expr_kind(v.kind)
                {
                    self.check_task_capture_write(v);
                }
            }
        }
    }

    /// The root binding name of an assignable place: strip member,
    /// index, and paren steps down to the base path.
    fn place_root_ident(&self, place: &GreenNode) -> Option<(String, Span)> {
        match place.kind {
            SyntaxKind::PathExpr => {
                let t = PathExpr::cast(place)?.ident()?;
                Some((self.text(t.span), t.span))
            }
            SyntaxKind::MemberExpr => self.place_root_ident(MemberExpr::cast(place)?.base()?),
            SyntaxKind::ParenExpr => self.place_root_ident(ParenExpr::cast(place)?.expr()?),
            SyntaxKind::BracketApply => self.place_root_ident(BracketApply::cast(place)?.callee()?),
            _ => None,
        }
    }

    // ----------------------------------------- the unsafe tier ----

    /// `unsafe { … }` — the tier-3 ring. Typing-wise it is a plain
    /// block (its value is the body's value); the boundary rules —
    /// which operations demand the ring, what re-enters the safe
    /// world — are wolf_mem's (E1301/E1304/E1305), so typing stays
    /// permissive and the escape hatch stays *simpler* than the tier
    /// being escaped (the anti-Stacked-Borrows posture).
    fn synth_unsafe(&mut self, e: &GreenNode) -> R<TyId> {
        let d = UnsafeBlock::cast(e).expect("kind");
        match d.body() {
            Some(b) => self.synth_block(b),
            None => Ok(self.error_ty()),
        }
    }

    /// `borrow r from p` — re-entry door 1 ([mem.unsafe.door]): the
    /// claim "p points into region r's live allocation" yields the
    /// pointee as a safe value governed by r's rules. Operands
    /// synthesize *loosely*: wrong operand shapes are the door-misuse
    /// catalog error (E1305, wolf_mem), never a bare type mismatch —
    /// one door, one diagnostic.
    fn synth_borrow_from(&mut self, e: &GreenNode) -> R<TyId> {
        let d = wolf_ast::BorrowExpr::cast(e).expect("kind");
        if let Some(r) = d.borrowed() {
            self.synth_expr(r)?;
        }
        let src_ty = match d.source() {
            Some(p) => self.synth_expr(p)?,
            None => self.error_ty(),
        };
        match self.kind_of(src_ty) {
            TyKind::Ptr(t) => Ok(t),
            _ => Ok(self.error_ty()),
        }
    }

    /// Validate a parsed `: rc` / `: pool(T)` strategy node: the pool
    /// element type elaborates (validation only); the strategy itself
    /// is a cost fact carried to the memory checker, not a type.
    fn check_region_strategy(&mut self, strat: Option<&GreenNode>) {
        if let Some(s) = strat
            && let Some(ty_node) = s.nodes().find(|n| is_type_kind(n.kind))
        {
            let _ = self.lower_ty(ty_node);
        }
    }

    // --------------------------------------------------- statements ----

    fn check_stmt(&mut self, s: &GreenNode) -> R<()> {
        match s.kind {
            SyntaxKind::ExprStmt => {
                if let Some(e) = ExprStmt::cast(s).and_then(|x| x.expr()) {
                    self.synth_expr(e)?;
                }
                Ok(())
            }
            SyntaxKind::AssignStmt => self.check_assign(s),
            SyntaxKind::DeferStmt => {
                let d = DeferStmt::cast(s);
                let is_err = d.is_some_and(|d| d.is_errdefer());
                // `errdefer` runs only on the error path, so it needs
                // one to exist (E0607). Capture rules match `defer`.
                if is_err && self.caller_row().is_none() && self.collect.is_none() {
                    let fn_name = self
                        .ret
                        .as_ref()
                        .map(|(_, n, _)| n.clone())
                        .unwrap_or_else(|| "this function".to_string());
                    let kw = s
                        .tokens()
                        .find(|t| t.kind == SyntaxKind::ErrdeferKw)
                        .map(|t| t.span)
                        .unwrap_or(s.span);
                    let mut diag = Diagnostic::error(
                        codes::E0607,
                        kw,
                        format!(
                            "`errdefer` runs only on the error path, but `{fn_name}` cannot fail"
                        ),
                    )
                    .with_label("this cleanup could never run");
                    if let Some((_, _, because)) = self.ret.as_ref() {
                        diag = diag.with_secondary(*because, "the signature declares no error row");
                    }
                    diag = diag
                        .with_note(
                            "use plain `defer` for cleanup that runs on every exit; keep \
                             `errdefer` only in a function with an error row.",
                        )
                        .with_suggestion(Suggestion::new(
                            "run the cleanup on every exit: `defer`",
                            vec![(kw, "defer".to_string())],
                            Applicability::Maybe,
                        ));
                    self.diags.push(diag);
                }
                if let Some(e) = d.and_then(|d| d.expr()) {
                    // wolf-lang#509 (`[type.row.defer]`): the deferred
                    // expression runs while the function is leaving,
                    // so a `?` in it has nowhere to go — `synth_try`
                    // refuses it (E0611) while this is set.
                    let kw = s
                        .tokens()
                        .find(|t| matches!(t.kind, SyntaxKind::DeferKw | SyntaxKind::ErrdeferKw))
                        .map(|t| t.span)
                        .unwrap_or(s.span);
                    let was = self.in_defer.replace((kw, is_err));
                    let r = self.synth_expr(e);
                    self.in_defer = was;
                    r?;
                }
                // Declaration order recorded; lowering builds the strict
                // LIFO interleave of `defer`/`errdefer` from this.
                self.cleanups.push((s.span, is_err));
                Ok(())
            }
            // `assume noalias p, q` — operands synthesize
            // loosely; "not raw pointers" is the malformed-assume
            // catalog error (E1304, wolf_mem), and the `unsafe` ring
            // requirement is E1301 there too.
            SyntaxKind::AssumeStmt => {
                if let Some(a) = wolf_ast::AssumeStmt::cast(s) {
                    for op in a.exprs() {
                        self.synth_expr(op)?;
                    }
                }
                Ok(())
            }
            // A comma group checks as the sequence of single bindings,
            // left to right — a later binder may read an earlier
            // one.
            SyntaxKind::LetDecl => {
                let origin = s
                    .tokens()
                    .find(|t| t.kind == SyntaxKind::LetKw)
                    .map_or(Origin::Plain, |t| Origin::Let(t.span));
                if let Some(d) = LetDecl::cast(s) {
                    for b in d.binders() {
                        self.check_binding_stmt(Some((b.pattern, b.ty, b.init)), b.node, origin)?;
                    }
                }
                Ok(())
            }
            SyntaxKind::VarDecl => {
                if let Some(d) = VarDecl::cast(s) {
                    for b in d.binders() {
                        self.check_binding_stmt(
                            Some((b.pattern, b.ty, b.init)),
                            b.node,
                            Origin::Plain,
                        )?;
                    }
                }
                Ok(())
            }
            SyntaxKind::ConstDecl => {
                let d = ConstDecl::cast(s);
                let name = d.and_then(|c| c.name());
                let ann = d.and_then(|c| c.ty());
                let init = d.and_then(|c| c.init());
                let ty = self.binding_init(ann, init, name.map(|t| self.text(t.span)), s.span)?;
                if let Some(n) = name {
                    let nm = self.text(n.span);
                    self.bind(nm, n.span, ty);
                }
                Ok(())
            }
            // A nested named fn (#116b): checks as a capture-free fn
            // value — a closure with a name — and binds like a `let`
            // (visible after its declaration; no recursion, exactly a
            // `let`'s scoping). The scoped-out shapes refuse by name:
            // generics, rows on the nested return, unannotated
            // parameters, and captures of enclosing locals (bind a
            // closure for those — its env machinery owns captures).
            SyntaxKind::FnDecl => self.check_nested_fn(s),
            // Other nested items in statement position wait for a
            // restructuring of item environments (a nested type is an
            // item with a signature).
            k if k.is_item() => Err(NotYet {
                construct: "a nested item declaration",
                span: s.span,
            }),
            _ => Ok(()),
        }
    }

    #[allow(clippy::type_complexity)]
    fn check_binding_stmt(
        &mut self,
        parts: Option<(Option<&GreenNode>, Option<&GreenNode>, Option<&GreenNode>)>,
        stmt: &GreenNode,
        origin: Origin,
    ) -> R<()> {
        let Some((pat, ann, init)) = parts else {
            return Ok(());
        };
        let Some(pat) = pat else {
            // A recovered wreck without a pattern: walk the pieces so
            // real errors inside them surface, bind nothing, mint no
            // variable (nothing could ever pin it).
            if let Some(i) = init {
                self.synth_expr(i)?;
            }
            return Ok(());
        };
        let name = single_ident(pat, self.src());
        let ty = self.binding_init(ann, init, name, stmt.span)?;
        if pat.kind == SyntaxKind::IdentPat
            && matches!(self.kind_of(ty), TyKind::ErrUnion(..) | TyKind::Var(_))
            && let Some(token) = pat.child_token(SyntaxKind::Ident)
            && let Some(call) = init.and_then(|expr| self.result_call(expr))
        {
            self.binds.producers.insert(token.span, call);
        }
        // The binder's names carry its provenance (wolf-lang#1079); the initializer
        // above was checked first, so nothing inside it takes this origin.
        let outer = self.binds.origin.replace(origin);
        self.open_names(NameFrame::Pattern);
        let bound = self.bind_pattern(pat, ty);
        self.close_names();
        self.binds.origin = outer;
        bound
    }

    /// The shared `annotation? = init?` typing of let/var/const.
    fn binding_init(
        &mut self,
        ann: Option<&GreenNode>,
        init: Option<&GreenNode>,
        name: Option<String>,
        stmt_span: Span,
    ) -> R<TyId> {
        match (ann, init) {
            (Some(a), Some(i)) => {
                let ty = self.lower_ty(a);
                let exp = Expect {
                    ty,
                    reason: Reason::LetAnnotation(name.unwrap_or_else(|| "this binding".into())),
                    because: Some(a.span),
                };
                self.check_expr(i, &exp)?;
                Ok(ty)
            }
            (Some(a), None) => Ok(self.lower_ty(a)),
            (None, Some(i)) => {
                // No annotation: the initializer's type IS this binding's
                // type, and naming it freezes an unresolved integer
                // literal into a VALUE (`[type.numlit.value]`) —
                // it may still resolve its width from later use, but it
                // can no longer adopt a float the way the bare literal
                // could. Annotated bindings above never reach here, so a
                // literal checked directly against a float annotation
                // still adopts (`[type.numlit.adopt]`).
                self.note_binding_literals(i);
                let ty = self.synth_expr(i)?;
                if let TyKind::Var(v) = self.kind_of(ty) {
                    self.vars.freeze_value(v);
                }
                Ok(ty)
            }
            // Neither annotation nor initializer: definite-assignment
            // analysis is c04; type-wise this is a fresh existential
            // (E0405 if no later use pins it).
            (None, None) => Ok(self.fresh(NumKind::Any, stmt_span)),
        }
    }

    /// wolf-lang#458 (`[type.numlit.propagate]`, `[type.numlit.value]`):
    /// record the integer literals of an unannotated binding's
    /// initializer when that initializer is a LITERAL TERM — literals
    /// joined by parentheses, unary minus and `+ - * / %`, nothing else.
    /// Such a term has no context of its own: its type reaches it only
    /// through the binding, and adoption does not cross a binding. A
    /// term with any other operand (`packed / 10000000000`) takes that
    /// operand's type, which is its own context, and records nothing.
    fn note_binding_literals(&mut self, e: &GreenNode) {
        let mut lits = Vec::new();
        if self.literal_term(e, &mut lits) {
            self.binding_lits.extend(lits);
            // wolf-lang#1135: the term's VALUE takes `i32` as its literals
            // do, so a term whose value does not fit is refused as a
            // literal that does not fit is.
            if let Some(v) = self.literal_term_value(e)
                && let Some((lo, hi)) = crate::wave::int_range(Prim::I32)
                && (v < lo || v > hi)
                && !self.binding_terms.iter().any(|(s, _)| *s == e.span)
            {
                self.binding_terms.push((e.span, v));
            }
        }
    }

    /// wolf-lang#1135: the exact value of a literal term (see
    /// [`Checker::literal_term`]), each operation applied in the term's
    /// own order to exact integers, division and remainder truncating
    /// toward zero as the checked operations do, so `2147483647 / 2 * 2`
    /// is `2147483646`. `None` when the term has a literal that is not
    /// an integer or does not fit `i32` (E0415 reports that literal
    /// itself), a zero divisor (the program's own `div-zero`), or a step
    /// past `i128`.
    fn literal_term_value(&self, e: &GreenNode) -> Option<i128> {
        let (lo, hi) = crate::wave::int_range(Prim::I32)?;
        match e.kind {
            SyntaxKind::LiteralExpr | SyntaxKind::PrefixExpr
                if crate::wave::literal_value(Some(e), self.src()).is_some() =>
            {
                crate::wave::literal_value(Some(e), self.src()).filter(|v| lo <= *v && *v <= hi)
            }
            SyntaxKind::PrefixExpr => {
                let minus = e
                    .tokens()
                    .next()
                    .is_some_and(|t| t.kind == SyntaxKind::Minus);
                if !minus {
                    return None;
                }
                self.literal_term_value(e.nodes().next()?)?.checked_neg()
            }
            SyntaxKind::ParenExpr => self.literal_term_value(e.nodes().next()?),
            SyntaxKind::BinExpr => {
                let d = BinExpr::cast(e).expect("kind");
                let op = d.op()?.kind;
                let a = self.literal_term_value(d.lhs()?)?;
                let b = self.literal_term_value(d.rhs()?)?;
                match op {
                    SyntaxKind::Plus => a.checked_add(b),
                    SyntaxKind::Minus => a.checked_sub(b),
                    SyntaxKind::Star => a.checked_mul(b),
                    SyntaxKind::Slash => a.checked_div(b),
                    SyntaxKind::Percent => a.checked_rem(b),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// Is `e` a literal term? Collects the report span of each integer
    /// literal in it (a `-literal` reports as the prefix, as
    /// [`Checker::check_literal_fit`] keys it).
    fn literal_term(&self, e: &GreenNode, out: &mut Vec<Span>) -> bool {
        match e.kind {
            SyntaxKind::LiteralExpr => {
                if crate::wave::literal_value(Some(e), self.src()).is_some() {
                    out.push(e.span);
                }
                true
            }
            SyntaxKind::PrefixExpr => {
                if crate::wave::literal_value(Some(e), self.src()).is_some() {
                    out.push(e.span);
                    return true;
                }
                let minus = e
                    .tokens()
                    .next()
                    .is_some_and(|t| t.kind == SyntaxKind::Minus);
                match e.nodes().next() {
                    Some(inner) if minus => self.literal_term(inner, out),
                    _ => false,
                }
            }
            SyntaxKind::ParenExpr => match e.nodes().next() {
                Some(inner) => self.literal_term(inner, out),
                None => false,
            },
            SyntaxKind::BinExpr => {
                let d = BinExpr::cast(e).expect("kind");
                let arith = matches!(
                    d.op().map(|t| t.kind),
                    Some(
                        SyntaxKind::Plus
                            | SyntaxKind::Minus
                            | SyntaxKind::Star
                            | SyntaxKind::Slash
                            | SyntaxKind::Percent
                    )
                );
                match (arith, d.lhs(), d.rhs()) {
                    (true, Some(l), Some(r)) => {
                        self.literal_term(l, out) && self.literal_term(r, out)
                    }
                    _ => false,
                }
            }
            _ => false,
        }
    }

    fn bind_pattern(&mut self, pat: &GreenNode, ty: TyId) -> R<()> {
        match pat.kind {
            SyntaxKind::IdentPat => {
                if let Some(t) = pat.child_token(SyntaxKind::Ident) {
                    let name = self.text(t.span);
                    self.bind(name, t.span, ty);
                }
                Ok(())
            }
            SyntaxKind::WildcardPat => Ok(()),
            SyntaxKind::BindingPat => {
                if let Some(t) = pat.child_token(SyntaxKind::Ident) {
                    let name = self.text(t.span);
                    self.bind(name, t.span, ty);
                }
                for sub in pat.nodes().filter(|n| wolf_ast::is_pattern_kind(n.kind)) {
                    self.bind_pattern(sub, ty)?;
                }
                Ok(())
            }
            SyntaxKind::TuplePat => {
                let subs: Vec<&GreenNode> = pat
                    .nodes()
                    .filter(|n| wolf_ast::is_pattern_kind(n.kind))
                    .collect();
                let elem_tys: Vec<TyId> = match self.kind_of(ty) {
                    TyKind::Tuple(ts) if ts.len() == subs.len() => ts,
                    TyKind::Error => vec![self.error_ty(); subs.len()],
                    TyKind::Var(_) => {
                        let fresh: Vec<TyId> = subs
                            .iter()
                            .map(|s| self.fresh(NumKind::Any, s.span))
                            .collect();
                        let tup = self.lo.table.intern(TyKind::Tuple(fresh.clone()));
                        let exp = Expect {
                            ty: tup,
                            reason: Reason::Pattern,
                            because: Some(pat.span),
                        };
                        self.expect_unify(pat.span, ty, &exp);
                        fresh
                    }
                    _ => {
                        let shown = self.show(ty);
                        self.diags.push(
                            Diagnostic::error(
                                codes::E0401,
                                pat.span,
                                format!("this pattern unpacks a tuple, but the value is `{shown}`"),
                            )
                            .with_label("tuple pattern here")
                            .with_note(format!("expected a tuple, found `{shown}`")),
                        );
                        vec![self.error_ty(); subs.len()]
                    }
                };
                for (sub, t) in subs.into_iter().zip(elem_tys) {
                    self.bind_pattern(sub, t)?;
                }
                Ok(())
            }
            SyntaxKind::StructPat => {
                // `[gram.pat.struct]` (wolf-lang#186, #179): irrefutable exactly
                // when its sub-patterns are — admitted in binders.
                match self.struct_pattern_fields(pat, ty)? {
                    Some(cols) => {
                        for (sub, fty) in cols {
                            if let Some(sub) = sub {
                                self.bind_pattern(sub, fty)?;
                            }
                        }
                    }
                    None => {
                        // Shape errors already reported; bind the
                        // sub-patterns loosely so their names exist.
                        let d = wolf_ast::StructPat::cast(pat).expect("kind");
                        let err = self.error_ty();
                        let subs: Vec<&GreenNode> =
                            d.fields().filter_map(|f| f.pattern()).collect();
                        for sub in subs {
                            self.bind_pattern(sub, err)?;
                        }
                    }
                }
                Ok(())
            }
            _ => {
                // E0806 — a refutable pattern where matching cannot
                // fail: `let`/`var`/`for`/params/`else |p|`.
                self.diags.push(
                    Diagnostic::error(
                        codes::E0806,
                        pat.span,
                        "this pattern can fail to match, but a binding cannot".to_string(),
                    )
                    .with_label("refutable pattern")
                    .with_note(
                        "`let`, `var`, `for`, and parameters bind every value \
                         unconditionally; test and destructure with `match` \
                         instead: `match value { Pattern(x) => …, _ => … }`.",
                    ),
                );
                Ok(())
            }
        }
    }

    /// Resolve a struct pattern against the value it takes apart
    /// (`[gram.pat.struct]`, wolf-lang#186 #179): the struct comes from the
    /// SCRUTINEE's type (type-directed, the #4 posture — the pattern's
    /// path must agree); each named field's sub-pattern is paired with
    /// the field's own type (generic arguments substituted, `2c6980a`), in
    /// DECLARATION order — `None` sub-patterns are fields the pattern
    /// leaves to `..`. Field-list errors are this method's: unknown
    /// field E0403 (the member-access code, typo suggestions),
    /// duplicate/missing-without-`..`/empty E0814. `Ok(None)` means
    /// the pattern cannot be resolved against this value (reported
    /// here unless the type is already an error).
    #[allow(clippy::type_complexity)]
    fn struct_pattern_fields<'p>(
        &mut self,
        pat: &'p GreenNode,
        scrut: TyId,
    ) -> R<Option<Vec<(Option<&'p GreenNode>, TyId)>>> {
        let d = wolf_ast::StructPat::cast(pat).expect("kind");
        // The scrutinee's nominal, distinct wrappers stripped (the
        // eval_match domain posture).
        let mut t = scrut;
        for _ in 0..32 {
            match self.kind_of(t) {
                TyKind::Distinct(inner) => t = inner,
                _ => break,
            }
        }
        let path_text = d.path().map(|p| self.text(p.span)).unwrap_or_default();
        let path_last = path_text
            .rsplit('.')
            .next()
            .unwrap_or(path_text.as_str())
            .to_string();
        let (module, name, args) = match self.kind_of(t) {
            TyKind::Nominal { module, name, args } => (module as usize, name, args),
            TyKind::Error => return Ok(None),
            TyKind::Var(_) => {
                // No type to direct from: resolve the pattern's own
                // path (the struct-literal route) and let unification
                // hand the fields back. Bare names only — a dotted
                // path with an unknown scrutinee is a corner nothing
                // spells today.
                let Some((module, name)) = self.named_struct_target(&path_last) else {
                    self.pattern_shape_err(
                        pat.span,
                        format!("cannot resolve `{path_last}` to a struct here"),
                        "annotate the value's type, or import the struct".to_string(),
                    );
                    return Ok(None);
                };
                let Some(ItemSig::Struct(sig)) = self.sigs.get(module, &name).cloned() else {
                    self.pattern_shape_err(
                        pat.span,
                        format!("`{path_last}` is not a struct"),
                        "only structs are taken apart by field".to_string(),
                    );
                    return Ok(None);
                };
                let fresh: Vec<TyId> = sig
                    .generics
                    .iter()
                    .map(|_| self.fresh(NumKind::Any, pat.span))
                    .collect();
                let nom = self.lo.table.intern(TyKind::Nominal {
                    module: module as u32,
                    name: name.clone(),
                    args: fresh.clone(),
                });
                let exp = Expect {
                    ty: nom,
                    reason: Reason::Pattern,
                    because: Some(pat.span),
                };
                self.expect_unify(pat.span, scrut, &exp);
                (module, name, fresh)
            }
            _ => {
                let shown = self.show(scrut);
                self.pattern_shape_err(
                    pat.span,
                    format!("this pattern takes a struct apart, but the value is `{shown}`"),
                    "match the value's own shape, or bind it to a name".to_string(),
                );
                return Ok(None);
            }
        };
        let Some(ItemSig::Struct(sig)) = self.sigs.get(module, &name).cloned() else {
            let shown = self.show(scrut);
            self.pattern_shape_err(
                pat.span,
                format!("this pattern takes a struct apart, but the value is `{shown}`"),
                "match the value's own shape, or bind it to a name".to_string(),
            );
            return Ok(None);
        };
        // The pattern's path must NAME the scrutinee's struct — the
        // type already decided which struct this is; a disagreeing
        // path is reported and the value's own fields govern.
        if !path_last.is_empty() && path_last != name {
            self.pattern_shape_err(
                d.path().map(|p| p.span).unwrap_or(pat.span),
                format!("the pattern names `{path_last}`, but the value is `{name}`"),
                format!("write `{name} {{ … }}` — the scrutinee's type decides"),
            );
        }
        // `2c6980a`: field types answer under the application's arguments.
        let inst_map: std::collections::BTreeMap<String, TyId> = sig
            .generics
            .iter()
            .cloned()
            .zip(args.iter().copied())
            .collect();
        let fields: Vec<wolf_ast::FieldPat<'_>> = d.fields().collect();
        if fields.is_empty() {
            self.diags.push(
                Diagnostic::error(
                    codes::E0814,
                    pat.span,
                    "this struct pattern names no fields".to_string(),
                )
                .with_label("empty field list")
                .with_note(
                    "a pattern that ignores every field is spelled `_`; name at least \
                     one field, with `..` for the rest ([gram.pat.struct])."
                        .to_string(),
                ),
            );
            return Ok(None);
        }
        let mut seen: Vec<String> = Vec::new();
        let mut by_decl: Vec<Option<&'p GreenNode>> = vec![None; sig.fields.len()];
        for f in &fields {
            let Some(nspan) = f.name_span() else { continue };
            let fname = self.text(nspan);
            if seen.contains(&fname) {
                self.diags.push(
                    Diagnostic::error(
                        codes::E0814,
                        nspan,
                        format!("the field `{fname}` appears twice in this pattern"),
                    )
                    .with_label("second appearance")
                    .with_note("each field is taken apart at most once.".to_string()),
                );
                continue;
            }
            seen.push(fname.clone());
            let Some(i) = sig.fields.iter().position(|sf| sf.name == fname) else {
                self.unknown_field(&name, &sig, nspan, &fname);
                // Type the orphan sub-pattern loosely so its names
                // still bind.
                if let Some(sub) = f.pattern() {
                    let err = self.error_ty();
                    self.bind_pattern(sub, err)?;
                }
                continue;
            };
            self.member_refs.push((nspan, sig.fields[i].span));
            by_decl[i] = f.pattern();
        }
        if !d.has_rest() {
            let missing: Vec<&str> = sig
                .fields
                .iter()
                .filter(|sf| !seen.contains(&sf.name))
                .map(|sf| sf.name.as_str())
                .collect();
            if !missing.is_empty() {
                let list = missing
                    .iter()
                    .map(|m| format!("`{m}`"))
                    .collect::<Vec<_>>()
                    .join(", ");
                self.diags.push(
                    Diagnostic::error(
                        codes::E0814,
                        pat.span,
                        format!(
                            "this `{name}` pattern is missing the field{} {list}",
                            if missing.len() == 1 { "" } else { "s" }
                        ),
                    )
                    .with_label("missing fields")
                    .with_secondary(sig.name_span, format!("`{name}` is defined here"))
                    .with_note(
                        "name every field, or say the rest is deliberate with `..` \
                         ([gram.pat.struct] — loud by default, exactly as the struct \
                         literal's E0408)."
                            .to_string(),
                    ),
                );
            }
        }
        let mut out = Vec::with_capacity(sig.fields.len());
        for (i, sf) in sig.fields.iter().enumerate() {
            let fty = if inst_map.is_empty() {
                sf.ty
            } else {
                crate::types::subst(&mut self.lo.table, sf.ty, &inst_map)
            };
            out.push((by_decl[i], fty));
        }
        Ok(Some(out))
    }

    fn check_assign(&mut self, s: &GreenNode) -> R<()> {
        let Some(a) = AssignStmt::cast(s) else {
            return Ok(());
        };
        let Some(place) = a.place() else {
            return Ok(());
        };
        // E0410 — `let` is immutable — is the RESOLVE rung's law
        // (`6bfff9a`, DIV-2026-010): binding structure is lexical, so the
        // rejection fires before this checker ever runs. The one write it
        // cannot see is through an arm whose bare name tested and bound
        // nothing, since only the scrutinee's type says so
        // (`[gram.pat.nullary.scope]`, wolf-lang#1059): that E0410 is ours.
        self.check_arm_let_write(place);
        self.check_pattern_binding_write(place);
        // E1101 — a task closure writing captured enclosing state
        // ([conc.task.spawn]) — is this rung's, checked on the place
        // before its type (the capture law is about the binding).
        self.check_task_capture_write(place);
        let place_ty = self.place_type(place)?;
        // A later read of a variable need not be its initializer. In
        // particular, do not blame a call from a different branch.
        if !self.binds.producers.is_empty()
            && let Some((name, _)) = self.place_root_ident(place)
            && let Some((_, _, Some(binder))) = self.binding_origin(&name)
        {
            self.binds.producers.remove(&binder);
        }
        let place_text = self.text(place.span);
        let op = a.op().map(|t| t.kind);
        if let Some(op_kind) = op
            && op_kind != SyntaxKind::Eq
        {
            // wolf-lang#324 (`[mem.map.absent]`, E0417): `m[k] op= v` has no
            // place to read-modify-write — the key may be absent, and
            // `m[k]` is a row. E0416's sibling; the note names the two
            // spellings that do the work (`else` + `=`, `map.tally`).
            if let Some(map_place) = self.map_index_place.take() {
                let op_text = a.op().map(|t| self.text(t.span)).unwrap_or_default();
                self.report_map_compound(place.span, map_place, &place_text, &op_text);
                if let Some(v) = a.value() {
                    self.synth_expr(v)?;
                }
                return Ok(());
            }
            let op_text = a.op().map(|t| self.text(t.span)).unwrap_or_default();
            // `s += u` is `s = s + u` — legal exactly when
            // both are `str`, or the value is a `char` (#278,
            // `[type.str.concat]`: a char is text, appended as its
            // scalar's UTF-8 bytes); the `int` mix keeps E0409 with
            // the interpolation-hole note.
            if op_kind == SyntaxKind::PlusEq
                && matches!(self.kind_of(place_ty), TyKind::Prim(Prim::Str))
            {
                if let Some(v) = a.value() {
                    let vt = self.synth_expr(v)?;
                    let sp = self.lo.table.prim(Prim::Str);
                    if !matches!(self.kind_of(vt), TyKind::Prim(Prim::Char))
                        && unify(&mut self.lo.table, &mut self.vars, vt, sp).is_err()
                    {
                        self.report_str_plus_mix("+=", v.span, vt);
                    }
                }
                return Ok(());
            }
            let (kind, needs) = match op_kind {
                SyntaxKind::PlusEq
                | SyntaxKind::MinusEq
                | SyntaxKind::StarEq
                | SyntaxKind::SlashEq
                | SyntaxKind::PercentEq => (NumKind::Num, "numbers"),
                _ => (NumKind::Integer, "integer types"),
            };
            let probe = self.fresh(kind, place.span);
            if unify(&mut self.lo.table, &mut self.vars, place_ty, probe).is_err() {
                self.report_bad_operand(place.span, &op_text, needs, place_ty);
            }
        }
        self.map_index_place = None;
        if let Some(v) = a.value() {
            let exp = Expect {
                ty: place_ty,
                reason: Reason::AssignTo(place_text),
                because: Some(place.span),
            };
            self.check_expr(v, &exp)?;
        }
        Ok(())
    }

    /// E0417 — `m[k] op= v` (wolf-lang#324, `[mem.map.absent]`): the `Map`
    /// index is not a place, because the entry may not exist. The
    /// fix is the two-statement spelling or std's `tally`.
    fn report_map_compound(
        &mut self,
        place: Span,
        recv: (Span, String),
        place_text: &str,
        op: &str,
    ) {
        let (recv_span, recv_text) = recv;
        let plain = op.trim_end_matches('=');
        self.diags.push(
            Diagnostic::error(
                codes::E0417,
                place,
                format!("cannot update `{place_text}` in place: the key may be absent"),
            )
            .with_label("a `Map` index is a row, not a place")
            .with_secondary(recv_span, format!("`{recv_text}` is a `Map`"))
            .with_note(
                "`m[k]` is `V ! {none}` ([mem.map.absent]): reading it asks whether the key \
                 is bound, and an absent key has no value to update. `m[k] = v` alone \
                 inserts or replaces."
                    .to_string(),
            )
            .with_note(format!(
                "spell the two halves — `{place_text} = ({place_text} else 0) {plain} …` — or \
                 count with std's named operation, `map.tally(mut {recv_text}, k)` \
                 (`use std.map`), which is that statement for an `int`-valued map."
            )),
        );
    }

    /// The type of an assignable place. Mutability/exclusivity are
    /// c04's checks; this is typing only.
    fn place_type(&mut self, place: &GreenNode) -> R<TyId> {
        match place.kind {
            SyntaxKind::PathExpr => {
                let Some(t) = PathExpr::cast(place).and_then(|p| p.ident()) else {
                    return Ok(self.error_ty());
                };
                let name = self.text(t.span);
                if let Some(ty) = self.lookup_local(&name) {
                    return Ok(ty);
                }
                match self.sigs.get(self.module, &name) {
                    Some(ItemSig::Global(g)) => match g.ty {
                        Some(ty) => Ok(ty),
                        None => Err(NotYet {
                            construct: "assignment to an unannotated global",
                            span: place.span,
                        }),
                    },
                    _ => Ok(self.error_ty()), // resolution already spoke
                }
            }
            SyntaxKind::MemberExpr => self.synth_member(place),
            SyntaxKind::ParenExpr => match ParenExpr::cast(place).and_then(|p| p.expr()) {
                Some(inner) => self.place_type(inner),
                None => Ok(self.error_ty()),
            },
            // `l[i] = v` (the container-element write, unblocked at
            // s70/#55) and the raw-pointer write `p[i] = v`
            // (wolf_mem gates the latter to `unsafe` blocks, E1301).
            // The receiver synthesizes like the read; what the bracket
            // read refuses stays NotYetCheckable, and a `str` index or
            // slice is never a place — E0416 (wolf-lang#296, #293), not
            // conservatism.
            SyntaxKind::BracketApply => self.bracket_place_type(place),
            // wolf-lang#565: `*p = v` writes the pointee, as `p[0] = v` does.
            SyntaxKind::PrefixExpr
                if PrefixExpr::cast(place)
                    .and_then(|d| d.op())
                    .is_some_and(|t| t.kind == SyntaxKind::Star) =>
            {
                match PrefixExpr::cast(place).and_then(|d| d.operand()) {
                    Some(operand) => self.deref_type(operand),
                    None => Ok(self.error_ty()),
                }
            }
            // The conservatism ledger's `assignment through this
            // place`, narrowed at wolf-lang#296 (#293) to what sema does not
            // type as a place yet: a tuple on the left (`(a, b) = …`,
            // destructuring assignment — unruled), a deref, a call
            // result, a literal. None of these is a `str` write; the
            // `str` case is a type error and reports above.
            _ => Err(NotYet {
                construct: "assignment through this place",
                span: place.span,
            }),
        }
    }

    /// wolf-lang#565: the type `*p` reads or writes — the pointee of a `*T`.
    /// Any other operand is E0409, the bad-operand family's code
    /// (wolf has no references to dereference: `&` is not a pointer).
    fn deref_type(&mut self, operand: &GreenNode) -> R<TyId> {
        let t = self.synth_expr(operand)?;
        match self.kind_of(t) {
            TyKind::Ptr(elem) => Ok(elem),
            TyKind::Error | TyKind::Never => Ok(self.error_ty()),
            _ => {
                self.report_bad_operand(
                    operand.span,
                    "*",
                    "a raw pointer `*T` (`[mem.unsafe.raw.1]`)",
                    t,
                );
                Ok(self.error_ty())
            }
        }
    }

    /// The type of a `recv[idx]` PLACE (#55): `List[T]` elements and
    /// raw-pointer cells type exactly as their reads do. A `str` index
    /// or slice is refused as a type error (E0416, `[mem.str.imm]`: a
    /// `str` never changes and a slice is a view, not a place — wolf-lang#296,
    /// #293). What stays conservatism is the receiver whose bracket
    /// READ is itself not served yet — generic application, the std
    /// containers beyond `List` — and a tuple index. A `Pool` cell is a
    /// place since wolf-lang#442 (`[mem.shared.handle.3]`).
    fn bracket_place_type(&mut self, place: &GreenNode) -> R<TyId> {
        let Some(d) = BracketApply::cast(place) else {
            return Ok(self.error_ty());
        };
        let Some(recv) = d.callee() else {
            return Ok(self.error_ty());
        };
        let recv_ty = self.synth_expr(recv)?;
        match self.kind_of(recv_ty) {
            TyKind::List(elem) => {
                let int_ = self.lo.table.prim(Prim::Int);
                self.check_index_arg(d.args(), int_, "List index")?;
                Ok(elem)
            }
            TyKind::Ptr(elem) => {
                let int_ = self.lo.table.prim(Prim::Int);
                self.check_index_arg(d.args(), int_, "raw pointer index")?;
                Ok(elem)
            }
            // wolf-lang#442 (`[mem.shared.handle.3]`): `pool[h] = v` — the pool
            // is the place base and the handle is the index, so the
            // place types as the payload exactly as the read does.
            // The index argument is a `handle T`, never an `int`: a
            // handle is not a position and the type says so.
            TyKind::Pool(elem) => {
                let h = self.lo.table.intern(TyKind::Handle(elem));
                self.check_index_arg(d.args(), h, "pool handle")?;
                Ok(elem)
            }
            // wolf-lang#324 (`[mem.map.absent]`): `m[k] = v` inserts when `k` is
            // absent and replaces when it is bound — the place types
            // as `V`. The compound spellings are E0417, decided by the
            // assignment once it knows the operator (`map_index_place`).
            TyKind::Map(k, v) => {
                self.check_index_arg(d.args(), k, "Map key")?;
                let recv_text = self.text(recv.span);
                self.map_index_place = Some((recv.span, recv_text));
                Ok(v)
            }
            TyKind::Prim(Prim::Str) => {
                let is_slice = d
                    .args()
                    .into_iter()
                    .flat_map(|a| a.args())
                    .filter_map(Arg::value)
                    .next()
                    .is_some_and(|n| n.kind == SyntaxKind::RangeExpr);
                let recv_text = self.text(recv.span);
                self.report_str_place(place.span, recv.span, &recv_text, is_slice);
                Ok(self.error_ty())
            }
            TyKind::Error | TyKind::Never => Ok(self.error_ty()),
            _ => Err(NotYet {
                construct: "assignment through this place",
                span: place.span,
            }),
        }
    }

    /// E0416 — `s[a..b] = v` / `s[i] = v` on a `str` (#293). The
    /// language rules it (`[mem.str.imm]`: a `str` never changes;
    /// `[mem.str.view]`: a slice is a view), so the refusal is a type
    /// error in sema's voice, not the driver's "cannot compile this
    /// yet"; the note spells the fix the book teaches.
    fn report_str_place(&mut self, place: Span, recv: Span, recv_text: &str, is_slice: bool) {
        let (what, a_what) = if is_slice {
            ("slice", "a slice")
        } else {
            ("index", "an index")
        };
        self.diags.push(
            Diagnostic::error(
                codes::E0416,
                place,
                format!("cannot assign through a `str` {what}: `{recv_text}` is immutable"),
            )
            .with_label(format!("{a_what} of a `str` is a view, not a place"))
            .with_secondary(recv, "this is a `str`".to_string())
            .with_note(
                "a `str` never changes after it is built ([mem.str.imm]); an index or \
                 slice reads its bytes and cannot be written through, on any lane."
                    .to_string(),
            )
            .with_note(format!(
                "build the new text and assign it to `{recv_text}`: slice the pieces out \
                 and write `{recv_text} = \"{{head}}{{bit}}{{tail}}\"`, or \
                 `{recv_text} = head + bit + tail`; `std.strbuf` is the builder for \
                 a hot loop."
            )),
        );
    }

    // -------------------------------------------------- expressions ----

    fn check_expr(&mut self, e: &GreenNode, exp: &Expect) -> R<()> {
        match e.kind {
            SyntaxKind::ParenExpr => {
                if let Some(inner) = ParenExpr::cast(e).and_then(|p| p.expr()) {
                    return self.check_expr(inner, exp);
                }
                Ok(())
            }
            SyntaxKind::Block => {
                let b = Block::cast(e).expect("kind");
                self.record(e.span, exp.ty);
                self.check_block(b, exp)
            }
            // `unsafe { … }` in checking position checks its body
            // against the expectation — coercions (`int` ⇒ `!int` at a
            // fn tail) work exactly as for a plain block.
            SyntaxKind::UnsafeBlock => {
                let d = UnsafeBlock::cast(e).expect("kind");
                self.record(e.span, exp.ty);
                match d.body() {
                    Some(b) => self.check_block(b, exp),
                    None => Ok(()),
                }
            }
            SyntaxKind::IfExpr => {
                if let Some(unit_exp) = self.bare_if_at_fallible_unit(e, exp) {
                    self.record(e.span, unit_exp.ty);
                    self.check_if(e, &unit_exp)?;
                    let unit = unit_exp.ty;
                    self.expect_unify(e.span, unit, exp);
                    return Ok(());
                }
                self.record(e.span, exp.ty);
                self.check_if(e, exp)
            }
            SyntaxKind::MatchExpr => {
                self.record(e.span, exp.ty);
                self.check_match(e, Some(exp)).map(|_| ())
            }
            SyntaxKind::ClosureExpr => self.check_closure(e, exp),
            SyntaxKind::TupleExpr => self.check_tuple(e, exp),
            SyntaxKind::ListLit => self.check_list(e, exp),
            // Divergence checks itself; `Never ⇐ T` always holds.
            SyntaxKind::ReturnExpr | SyntaxKind::BreakExpr | SyntaxKind::ContinueExpr => {
                self.synth_expr(e).map(|_| ())
            }
            SyntaxKind::ElseExpr => {
                self.record(e.span, exp.ty);
                self.synth_else(e, Some(exp)).map(|_| ())
            }
            _ => {
                // The `!T` tag forms: a deferred
                // (capitalized, unresolved) name checks against the
                // expected row by membership — payloads pointwise,
                // missing tags named exactly (E0602).
                if let TyKind::ErrUnion(ok, row) = self.kind_of(exp.ty) {
                    if let Some(span) = self.deferred_tag(e, Some(row)) {
                        let name = self.text(span);
                        // #348: a name the row does not declare but an
                        // enum in scope does is that enum's variant,
                        // spelled bare — say so instead of a missing tag.
                        let hint = match self.kind_of(ok) {
                            TyKind::Nominal { name, .. } => Some(name),
                            _ => None,
                        };
                        let prev = std::mem::replace(&mut self.expect_enum, hint);
                        let reported =
                            !self.row_declares(row, &name) && self.bare_variant_value(span, &name);
                        self.expect_enum = prev;
                        if reported {
                            let err = self.error_ty();
                            self.record(span, err);
                            return Ok(());
                        }
                        self.inject_tag(span, &name, &[], row, exp.because)?;
                        self.record(span, exp.ty);
                        return Ok(());
                    }
                    if e.kind == SyntaxKind::CallExpr
                        && let Some(c) = CallExpr::cast(e)
                        && let Some(callee) = c.callee()
                        && let Some(cspan) = self.deferred_tag(callee, Some(row))
                    {
                        let name = self.text(cspan);
                        let mut args: Vec<&GreenNode> = Vec::new();
                        for a in c.args().into_iter().flat_map(|a| a.args()) {
                            if let Some(v) = Arg::value(a) {
                                args.push(v);
                            }
                        }
                        self.inject_tag(e.span, &name, &args, row, exp.because)?;
                        self.record(e.span, exp.ty);
                        return Ok(());
                    }
                    // The priced hazard ([gram.expr.tagident]): the
                    // bare name IS a tag the expected row declares,
                    // but a local (or generic) wins — resolution's
                    // normal shadowing, warned so the collision is
                    // never silent.
                    self.warn_shadowed_tag(e, row);
                }
                let hint = match self.kind_of(exp.ty) {
                    TyKind::Nominal { name, .. } => Some(name),
                    TyKind::ErrUnion(ok, _) => match self.kind_of(ok) {
                        TyKind::Nominal { name, .. } => Some(name),
                        _ => None,
                    },
                    _ => None,
                };
                let prev = std::mem::replace(&mut self.expect_enum, hint);
                let raise = matches!(exp.reason, Reason::ReturnOfFn(_)).then_some(e.span);
                let prev_raise = std::mem::replace(&mut self.raise_operand, raise);
                let t = self.synth_expr(e);
                self.expect_enum = prev;
                self.raise_operand = prev_raise;
                let t = t?;
                if self.unit_discard(e.span, t, exp) {
                    return Ok(());
                }
                self.expect_unify(e.span, t, exp);
                Ok(())
            }
        }
    }

    fn synth_expr(&mut self, e: &GreenNode) -> R<TyId> {
        let ty = self.synth_expr_inner(e)?;
        Ok(self.record(e.span, ty))
    }

    fn synth_expr_inner(&mut self, e: &GreenNode) -> R<TyId> {
        // A type-shaped node in value position (call arguments like
        // `typeinfo(*T)`): types are comptime values of kind `type`
        // (s16). The node elaborates for validation only.
        if is_type_kind(e.kind) {
            let _ = self.lower_ty(e);
            return Ok(self.lo.table.intern(TyKind::TypeTy));
        }
        match e.kind {
            SyntaxKind::LiteralExpr => Ok(self.synth_literal(e)),
            SyntaxKind::StringExpr => self.synth_string(e),
            SyntaxKind::PathExpr => self.synth_path(e),
            SyntaxKind::ParenExpr => match ParenExpr::cast(e).and_then(|p| p.expr()) {
                Some(inner) => self.synth_expr(inner),
                None => Ok(self.error_ty()),
            },
            SyntaxKind::TupleExpr => {
                let d = TupleExpr::cast(e).expect("kind");
                let mut tys = Vec::new();
                for elem in d.elems() {
                    tys.push(self.synth_expr(elem)?);
                }
                Ok(self.lo.table.intern(TyKind::Tuple(tys)))
            }
            SyntaxKind::ListLit => self.synth_list(e),
            SyntaxKind::Block => self.synth_block(Block::cast(e).expect("kind")),
            SyntaxKind::PrefixExpr => self.synth_prefix(e),
            SyntaxKind::BinExpr => self.synth_bin(e),
            SyntaxKind::CastExpr => self.synth_cast(e),
            SyntaxKind::RangeExpr => self.synth_range(e),
            SyntaxKind::CallExpr => self.synth_call(e),
            SyntaxKind::MemberExpr => self.synth_member(e),
            SyntaxKind::StructLit => self.synth_struct_lit(e),
            SyntaxKind::IfExpr => self.synth_if(e),
            SyntaxKind::MatchExpr => self.check_match(e, None),
            SyntaxKind::ForExpr => self.synth_for(e),
            SyntaxKind::WhileExpr => self.synth_while(e),
            SyntaxKind::LoopExpr => self.synth_loop(e),
            SyntaxKind::ClosureExpr => self.synth_closure(e),
            SyntaxKind::ReturnExpr => self.synth_return(e),
            SyntaxKind::BreakExpr => self.synth_break(e),
            SyntaxKind::ContinueExpr => Ok(self.lo.table.never()),
            SyntaxKind::TryExpr => self.synth_try(e),
            SyntaxKind::ElseExpr => self.synth_else(e, None),
            // ---- outside the checkable set: honest refusals ----------
            SyntaxKind::BracketApply => self.synth_bracket(e),
            SyntaxKind::FromEndExpr => Err(NotYet {
                construct: "end-relative `^n` position",
                span: e.span,
            }),
            // ---- the region surface (X4): the three creation /
            // ambient forms type here; inference and the region rules
            // live in wolf_mem. `freeze` changes what a region *is*
            // (deep imm promotion) and comes later.
            SyntaxKind::RegionBlock => self.synth_region_block(e),
            SyntaxKind::RegionValue => self.synth_region_value(e),
            SyntaxKind::InBlock => self.synth_in_block(e),
            SyntaxKind::FreezeExpr => self.synth_freeze(e),
            // ---- the conc surface (spec 03): scope/spawn/select/when
            // TYPE here — capture law E1101, sendability E1102, the
            // nesting ban E1103 all live on this typing. LOWERING
            // (wolf_mem's conc split, wir shapes, the runtime) stays
            // an honest refusal downstream.
            SyntaxKind::ScopeExpr => self.synth_scope(e),
            SyntaxKind::SelectExpr => self.synth_select(e),
            SyntaxKind::WhenExpr => self.synth_when(e),
            // `spawn proc f(args)` — the proc surface (`8f49989`):
            // handles, monitors, exit reasons ([conc.proc.model]).
            SyntaxKind::SpawnExpr => self.synth_spawn(e),
            // ---- the unsafe tier: `unsafe { }` types as its
            // body's value inside a fully safe signature
            // ([mem.unsafe.scope]); `borrow r from p` is re-entry
            // door 1 ([mem.unsafe.door]). The ring *rules* (E13xx)
            // are wolf_mem's — typing is permissive by design.
            SyntaxKind::UnsafeBlock => self.synth_unsafe(e),
            SyntaxKind::BorrowExpr => self.synth_borrow_from(e),
            // Inline C and asm have no pinned semantics yet (c10:
            // later) — only the rule that they are unsafe-tier.
            SyntaxKind::InlineC | SyntaxKind::AsmExpr => Err(NotYet {
                construct: "inline C / asm typing",
                span: e.span,
            }),
            // Broken trees type as `<error>`, silently.
            _ => Ok(self.error_ty()),
        }
    }

    // ---------------------------------------------------- leaf forms ---

    /// Literals are polymorphic over the closed kinds `{integer}` /
    /// `{float}`, checked against context first; `i32`/`f64` default
    /// by rule at body end (never a solver).
    fn synth_literal(&mut self, e: &GreenNode) -> TyId {
        let Some(t) = e.tokens().next() else {
            return self.error_ty();
        };
        match t.kind {
            SyntaxKind::Int => self.fresh(NumKind::Integer, e.span),
            SyntaxKind::Float => self.fresh(NumKind::Float, e.span),
            SyntaxKind::TrueKw | SyntaxKind::FalseKw => self.lo.table.prim(Prim::Bool),
            // `'a'` (`a900b8c`): concretely `char`, never a numeric
            // inference var — a char literal adopts nothing and
            // nothing adopts it (the casts are the only bridges).
            SyntaxKind::Char => self.lo.table.prim(Prim::Char),
            _ => self.error_ty(),
        }
    }

    /// Follow simple aliases through the lexical binding table while
    /// the scopes of the use are still open.
    fn result_call(&self, mut expr: &GreenNode) -> Option<Span> {
        while let Some(paren) = ParenExpr::cast(expr) {
            expr = paren.expr()?;
        }
        if expr.kind == SyntaxKind::CallExpr {
            return Some(expr.span);
        }
        let name = self.text(PathExpr::cast(expr)?.ident()?.span);
        let (_, _, binder) = self.binding_origin(&name)?;
        self.binds.producers.get(&binder?).copied()
    }

    /// `[type.interp.union]`: a hole reads the union without handling
    /// it. The rendering stays legal; the warning is about the possible
    /// use of a failure as ordinary text, not the branch taken at run time.
    fn warn_fallible_holes(&mut self) {
        if self.binds.holes.is_empty()
            || self.pkg().modules[self.module]
                .path
                .first()
                .is_some_and(|s| s == "std")
        {
            return;
        }
        for (span, ty, call) in std::mem::take(&mut self.binds.holes) {
            let ty = zonk(&mut self.lo.table, &self.vars, ty);
            let TyKind::ErrUnion(_, row) = self.lo.table.kind(ty) else {
                continue;
            };
            if matches!(self.lo.table.kind(*row), TyKind::Row { tags, tail: None } if tags.is_empty())
            {
                continue;
            }
            let mut diag = Diagnostic::warning(
                codes::W0605,
                span,
                format!("this `{}` hole can print a failure as text", self.show(ty)),
            )
            .with_label("the error row is not handled")
            .with_note("handle the result with `else` or `match`, or propagate it with `?`.");
            if let Some(site) = call
                && site != span
            {
                diag = diag.with_secondary(site, "this call produced the result");
            }
            self.diags.push(diag);
        }
    }

    /// Whole strings are `str`. Interpolation holes synthesize and are
    /// accepted at any sized primitive / `str` type. Format specs are
    /// comptime-known (the grammar admits no computed spec except the
    /// nested-hole form, which stays an honest lane refusal), so they
    /// parse and validate HERE: a malformed spec is E0412 and a spec
    /// that does not fit the hole's type is E0413 — at the span inside
    /// the user's literal, never a runtime surprise (`5be3dd2`, #28).
    fn synth_string(&mut self, e: &GreenNode) -> R<TyId> {
        let d = StringExpr::cast(e).expect("kind");
        for i in d.interps() {
            let mut hole_ty = None;
            if let Some(expr) = i.expr() {
                let t = self.synth_expr(expr)?;
                self.hole_ok(expr.span, t)?;
                if i.format_spec().is_none()
                    && matches!(self.kind_of(t), TyKind::ErrUnion(..) | TyKind::Var(_))
                {
                    let call = self.result_call(expr);
                    self.binds.holes.push((expr.span, t, call));
                }
                hole_ty = Some(t);
            }
            if let Some(spec) = i.format_spec() {
                let computed = spec.nodes().any(|n| n.kind == SyntaxKind::Interp);
                // A spec's own `{…}` holes (e.g. interpolated widths).
                for nested in spec.nodes().filter_map(wolf_ast::Interp::cast) {
                    if let Some(expr) = nested.expr() {
                        let t = self.synth_expr(expr)?;
                        self.hole_ok(expr.span, t)?;
                    }
                }
                if !computed {
                    self.check_format_spec(spec, hole_ty);
                }
            }
        }
        Ok(self.lo.table.prim(Prim::Str))
    }

    /// Parse and validate one non-computed format spec against its
    /// hole's type. Diagnoses; never fails the body.
    fn check_format_spec(&mut self, spec: &GreenNode, hole_ty: Option<TyId>) {
        let text = self.text(spec.span);
        let src = text.strip_prefix(':').unwrap_or(&text);
        let parsed = match crate::fmtspec::parse(src) {
            Ok(p) => p,
            Err(err) => {
                self.diags.push(
                    Diagnostic::error(codes::E0412, spec.span, err.message())
                        .with_label("in this format spec"),
                );
                return;
            }
        };
        // `[type.interp.union]` (wolf-lang#350, wolf-lang#323): a `!T` hole is
        // two values and a spec describes one. `{m[k]}` prints the ok
        // payload or the row, which is this clause's own rule; a spec
        // on it would be padding a number on one path and a tag's name
        // on the other, and the type-directed fields (`x`, `.3`, `+`)
        // have no payload to be checked against until the row is
        // handled. Both machines already refused it — the checked
        // tier at `fmt_hole`, the WIR emitter at `emit_value` — but
        // sema let it through, so a program that said `{m[k]:>5}` got
        // `unsupported — a format spec on a non-primitive value` at
        // run time on both tiers, which reads as a missing feature and
        // is a typing question. E0413 at the spec, naming the spelling
        // that works: handle the row, then format the value.
        if let Some(t) = hole_ty
            && matches!(self.kind_of(self.shallow(t)), TyKind::ErrUnion(..))
        {
            let shown = self.show(t);
            self.diags.push(
                Diagnostic::error(
                    codes::E0413,
                    spec.span,
                    format!("a format spec does not fit `{shown}` — it is two values, and a spec describes one"),
                )
                .with_label("in this format spec")
                .with_note(
                    "a `!T` hole prints its ok payload when it holds one and its row when it \
                     does not ([type.interp.union]), so fill, width and the type-directed \
                     fields have no one value to describe. Handle the row first and format \
                     what is left: `{x else 0:>5}`, `{x?:>5}`, or a `match` over it \
                     ([type.row.operand]'s posture, applied to specs).",
                ),
            );
            return;
        }
        let Some(class) = hole_ty.and_then(|t| self.hole_class(t)) else {
            // The hole's numeric class is genuinely open (a generic
            // parameter, an error type) — the lanes stay honest about
            // anything that slips this far.
            return;
        };
        if let Err(mm) = crate::fmtspec::validate(&parsed, class) {
            self.diags.push(
                Diagnostic::error(codes::E0413, spec.span, mm.message())
                    .with_label("in this format spec"),
            );
        }
    }

    /// The format-spec class of a hole type, when it is resolved
    /// enough to have one. Unresolved numeric literals classify by
    /// their `NumKind` (an integer literal is an integer hole even
    /// before defaulting picks its width).
    fn hole_class(&self, ty: TyId) -> Option<crate::fmtspec::HoleClass> {
        use crate::fmtspec::HoleClass;
        match self.kind_of(ty) {
            TyKind::Prim(Prim::Str) => Some(HoleClass::Str),
            TyKind::Prim(Prim::Bool) => Some(HoleClass::Bool),
            TyKind::Prim(Prim::F32 | Prim::F64) => Some(HoleClass::Float),
            // `{c}` prints the CHARACTER, so a char hole takes
            // the str spec surface (fill/align/width), never the
            // numeric one — `{c:x}` is the E0413 it looks like.
            TyKind::Prim(Prim::Char) => Some(HoleClass::Str),
            TyKind::Prim(_) | TyKind::Wrapping(_) => Some(HoleClass::Int),
            TyKind::Var(v) => match self.vars.kind_of(v) {
                NumKind::Integer | NumKind::IntFrozen => Some(HoleClass::Int),
                NumKind::Float => Some(HoleClass::Float),
                _ => None,
            },
            _ => None,
        }
    }

    /// `[type.interp]`: follow only the types rendered by a hole. The
    /// body table extends the signature table, so field and payload ids
    /// are valid here too. A List can close a cycle (`[type.rec]`).
    fn hole_reaches_map(&self, ty: TyId) -> bool {
        let mut pending = vec![ty];
        let mut seen = HashSet::new();
        while let Some(next) = pending.pop() {
            let id = self.shallow(next);
            if !seen.insert(id) {
                continue;
            }
            match self.lo.table.kind(id) {
                TyKind::Map(..) => return true,
                TyKind::List(elem) | TyKind::Distinct(elem) => pending.push(*elem),
                TyKind::Tuple(items) => pending.extend(items),
                TyKind::ErrUnion(ok, row) => pending.extend([*ok, *row]),
                TyKind::Row { tags, tail } => {
                    pending.extend(tags.iter().flat_map(|(_, payload)| payload));
                    pending.extend(tail);
                }
                TyKind::Nominal { module, name, args } if args.is_empty() => {
                    match self.sigs.get(*module as usize, name) {
                        Some(ItemSig::Struct(s)) => pending.extend(s.fields.iter().map(|f| f.ty)),
                        Some(ItemSig::Enum { variants, .. }) => {
                            pending.extend(variants.iter().flat_map(|v| &v.payload));
                        }
                        Some(ItemSig::Distinct { base, .. }) => pending.push(*base),
                        _ => {}
                    }
                }
                _ => {}
            }
        }
        false
    }

    /// What a hole may hold (wolf-lang#272, wolf-lang#268 — `[type.interp.value]`):
    /// every primitive as before, and the values both machines render
    /// the same bytes for — `()`, tuples, non-generic structs and
    /// enums, `!T` unions, caught rows, exit reasons, lists. What still
    /// refuses is named by its reason: an applied generic (the std
    /// surface), the shared tier, and the handles no clause promises a
    /// rendering for (a channel, a proc, a region, a scope, a pointer,
    /// a fn — the interpreter prints its own bookkeeping there, and a
    /// program must not come to depend on it).
    fn hole_ok(&mut self, span: Span, ty: TyId) -> R<()> {
        const MAP_HOLE: &str = "string interpolation of a `Map` (iterate `pairs()`)";
        let construct = match self.kind_of(ty) {
            TyKind::Map(..) => MAP_HOLE,
            TyKind::List(_)
            | TyKind::Distinct(_)
            | TyKind::Tuple(_)
            | TyKind::ErrUnion(..)
            | TyKind::Row { .. }
            | TyKind::Nominal { .. }
                if self.hole_reaches_map(ty) =>
            {
                MAP_HOLE
            }
            TyKind::Prim(_)
            | TyKind::Wrapping(_)
            | TyKind::Distinct(_)
            | TyKind::Error
            | TyKind::Never
            | TyKind::Var(_)
            | TyKind::Unit
            | TyKind::Tuple(_)
            | TyKind::ErrUnion(..)
            | TyKind::Row { .. }
            | TyKind::ExitReason
            | TyKind::List(_) => return Ok(()),
            TyKind::Nominal { module, name, args } => {
                let generic = !args.is_empty()
                    || matches!(
                        self.sigs.get(module as usize, &name),
                        Some(ItemSig::Struct(StructSig { generic: true, .. }))
                            | Some(ItemSig::Enum { generic: true, .. })
                    );
                if !generic {
                    return Ok(());
                }
                "string interpolation of an applied generic value (the std surface)"
            }
            TyKind::Unsupported(_) => {
                "string interpolation of an applied generic value (the std surface)"
            }
            TyKind::Shared(_) | TyKind::Handle(_) | TyKind::Weak(_) | TyKind::Pool(_) => {
                "string interpolation of a shared-tier value"
            }
            TyKind::Rigid(_) | TyKind::Proj(..) => {
                "string interpolation of a generic parameter's value"
            }
            _ => {
                "string interpolation of a value with no promised rendering (a channel, proc, \
                 region, scope, pointer or fn)"
            }
        };
        Err(NotYet { construct, span })
    }

    /// A capitalized name that resolves nowhere is a candidate
    /// error-row tag — resolution deferred it to us; we accept it
    /// only against an opaque `!T` row and refuse elsewhere. A
    /// *lowercase* name is a candidate only when the expected `row`
    /// declares it (#4) — or, with no expectation in sight, when the
    /// enclosing item spells it in some error row ([`Self::row_tags`]),
    /// which routes it to the honest refusal instead of silence.
    fn deferred_tag(&self, e: &GreenNode, row: Option<TyId>) -> Option<Span> {
        if e.kind != SyntaxKind::PathExpr {
            return None;
        }
        let t = PathExpr::cast(e)?.ident()?;
        let name = self.text(t.span);
        if !name.chars().next().is_some_and(char::is_uppercase) {
            let candidate = match row {
                Some(r) => self.row_declares(r, &name),
                None => self.row_tags.contains(&name),
            };
            if !candidate {
                return None;
            }
        }
        // `01ab40c` / wolf-lang#30 — a raise-position bare identifier
        // resolves against the *declared row first*: when the
        // expected row declares this tag, the tag wins over module
        // items, imports, prelude names and builtin types. Without
        // this, `return hex` inside module `hex` under `! {hex}`
        // silently returned the module value and the caller's `else`
        // never fired (the silent-wrong class). Locals and generics
        // still shadow — they are the tightest scope, and a collision
        // there is visible in the same function.
        if let Some(r) = row
            && self.row_declares(r, &name)
            && self.lookup_local(&name).is_none()
            && !self.generics.contains(&name)
            && name != "Self"
        {
            return Some(t.span);
        }
        if self.lookup_local(&name).is_some()
            || self.generics.contains(&name)
            || name == "Self"
            || self.pkg().tables[self.module].get(&name).is_some()
            || bindings_for(self.pkg(), self.module, self.file)
                .iter()
                .any(|b| b.name == name)
            || prelude::in_prelude(&name)
            || prelude::is_builtin_type(&name)
        {
            return None;
        }
        Some(t.span)
    }

    /// W0305 at a checked position ([gram.expr.tagident]): the
    /// bare identifier names a tag the EXPECTED row declares, but a
    /// local binding or generic parameter shadows it — the local wins
    /// (resolution's rule everywhere), and the collision is warned at
    /// the use so the two readings are never silent. Fires exactly
    /// when [`Self::deferred_tag`] declined FOR that reason.
    fn warn_shadowed_tag(&mut self, e: &GreenNode, row: TyId) {
        if e.kind != SyntaxKind::PathExpr {
            return;
        }
        let Some(t) = PathExpr::cast(e).and_then(|p| p.ident()) else {
            return;
        };
        let name = self.text(t.span);
        if !self.row_declares(row, &name) || name == "Self" {
            return;
        }
        let shadowed_by = if self.lookup_local(&name).is_some() {
            "a local binding"
        } else if self.generics.contains(&name) {
            "a generic parameter"
        } else {
            return;
        };
        self.diags.push(
            Diagnostic::warning(
                codes::W0305,
                t.span,
                format!("the row tag `{name}` is shadowed by {shadowed_by} here"),
            )
            .with_label("the local wins")
            .with_note(
                "the expected row declares this word as a tag, but locals shadow \
                 (resolution's rule everywhere) — this expression is the local's \
                 value, never the tag. Rename one of the two; tags are cheap to \
                 rename because they exist only in rows, raises, and arms.",
            ),
        );
    }

    /// Does this row type declare the tag?
    fn row_declares(&self, row: TyId, name: &str) -> bool {
        match self.kind_of(row) {
            TyKind::Row { tags, .. } => tags.iter().any(|(n, _)| n == name),
            _ => false,
        }
    }

    /// wolf-lang#348: the enums this file names directly that declare a
    /// variant `name` — `(the enum's spelling here, the variant's
    /// declaration)`: module-local enums, then item imports.
    fn variant_homes(&self, name: &str) -> Vec<(String, Span)> {
        let mut out: Vec<(String, Span)> = Vec::new();
        if let Some(items) = self.sigs.modules.get(self.module) {
            for (ename, sig) in items {
                if let ItemSig::Enum { variants, .. } = sig
                    && let Some(v) = variants.iter().find(|v| v.name == name)
                {
                    out.push((ename.clone(), v.span));
                }
            }
        }
        for b in bindings_for(self.pkg(), self.module, self.file) {
            if let BindTarget::Item {
                module,
                name: iname,
            } = &b.target
                && let Some(ItemSig::Enum { variants, .. }) = self.sigs.get(*module, iname)
                && let Some(v) = variants.iter().find(|v| v.name == name)
                && !out.iter().any(|(sp, _)| *sp == b.name)
            {
                out.push((b.name.clone(), v.span));
            }
        }
        out
    }

    /// wolf-lang#348 (`[gram.expr.variant]`): a bare capitalized name
    /// in value position that resolves to nothing, but that an enum in
    /// scope declares as a variant. A variant value is spelled with its
    /// enum; the bare spelling is an error-row tag's, which is why
    /// it did not resolve. E0301 with the qualified spelling as the fix,
    /// instead of a decline that told the reader nothing. Returns
    /// whether it reported.
    fn bare_variant_value(&mut self, span: Span, name: &str) -> bool {
        let mut homes = self.variant_homes(name);
        // The enum the position expects leads, and decides the edit.
        let expected = self
            .expect_enum
            .as_ref()
            .and_then(|want| homes.iter().position(|(e, _)| e == want));
        if let Some(i) = expected {
            let h = homes.remove(i);
            homes.insert(0, h);
        }
        let Some((enum_name, decl)) = homes.first().cloned() else {
            return false;
        };
        let mut d = Diagnostic::error(
            codes::E0301,
            span,
            format!("`{name}` is a variant of `{enum_name}`, and a variant value is spelled with its enum"),
        )
        .with_label(format!("write `{enum_name}.{name}`"))
        .with_secondary(decl, format!("`{name}` is declared here, in `{enum_name}`"))
        .with_note(format!(
            "a variant belongs to its enum, so a value names both: `{enum_name}.{name}`. A bare \
             capitalized name is how an error-row tag is spelled, which is why this one did \
             not resolve. In a `match` arm the bare name is fine: the scrutinee's type \
             already says which enum."
        ));
        if homes.len() > 1 {
            let others: Vec<String> = homes[1..].iter().map(|(e, _)| format!("`{e}`")).collect();
            d = d.with_note(format!(
                "`{name}` is also a variant of {} here; qualify it with the enum you mean.",
                others.join(", ")
            ));
        }
        d = d.with_suggestion(Suggestion::new(
            format!("write `{enum_name}.{name}`"),
            vec![(
                Span::new(span.file, span.lo, span.lo),
                format!("{enum_name}."),
            )],
            if homes.len() == 1 || expected.is_some() {
                Applicability::MachineApplicable
            } else {
                Applicability::Maybe
            },
        ));
        self.diags.push(d);
        true
    }

    /// wolf-lang#1085: a deferred tag that no error row takes where
    /// it stands — the expected type carries none. Reports and returns
    /// `true`, except for `[type.unit.discard]`'s recorded decline: a tag
    /// the enclosing *fallible* function spells, in a unit position (or
    /// any such tag inside a closure), stays the caller's `NotYet`.
    ///
    /// A tag the function spells, where it cannot fail, is E0604 — the
    /// error would leave a function with no row, `?`'s case. A name no
    /// row of the function spells names nothing: `[gram.expr.tagident]`'s
    /// "a bare identifier no expected row declares … misses with E0301".
    fn tag_without_row(&mut self, span: Span, name: &str, at_raise: bool) -> bool {
        let ret = if self.in_closure {
            None
        } else {
            self.ret.clone()
        };
        let fallible = ret
            .as_ref()
            .is_some_and(|(r, ..)| matches!(self.kind_of(*r), TyKind::ErrUnion(..)));
        if self.row_tags.contains(name) {
            let Some((_, fname, because)) = ret.filter(|_| !fallible) else {
                return false;
            };
            self.report_tag_cannot_fail(span, name, &fname, because);
            return true;
        }
        self.report_undeclared_tag(span, name, ret, fallible, at_raise);
        true
    }

    /// E0604 at a tag the enclosing function spells in some row, where the
    /// function's own signature has none: the fix `?` gets there.
    fn report_tag_cannot_fail(&mut self, span: Span, name: &str, fname: &str, because: Span) {
        let mut d = Diagnostic::error(
            codes::E0604,
            span,
            format!("`{name}` is an error tag, and `{fname}` cannot fail"),
        )
        .with_label("an error here would have nowhere to go")
        .with_secondary(because, "the signature declares no error row");
        if let Some(RowFix::AddRow { insert_at }) = self.row_fix {
            d = d.with_suggestion(Suggestion::new(
                format!("make `{fname}` fallible: `! {{{name}}}`"),
                vec![(insert_at, format!(" ! {{{name}}}"))],
                Applicability::Maybe,
            ));
        }
        d = d.with_note(
            "errors travel in the declared row, never a side channel: make the \
             function fallible (`-> !T`, or an explicit row), or handle the error \
             where it arises with `else`.",
        );
        self.diags.push(d);
    }

    /// E0301 at a capitalized name that names nothing (wolf-lang#1085).
    /// It reads as an error tag, and no row takes one here; the notes say
    /// so, and name the fixes the position allows: the constant declared
    /// or imported (the qualified spelling when an imported module
    /// defines it), `-> !T` at a raise of a function that cannot fail,
    /// `return Name` inside one that can.
    fn report_undeclared_tag(
        &mut self,
        span: Span,
        name: &str,
        ret: Option<(TyId, String, Span)>,
        fallible: bool,
        at_raise: bool,
    ) {
        let mut d = Diagnostic::error(
            codes::E0301,
            span,
            format!("nothing named `{name}` is in scope"),
        )
        .with_label("not found");
        let homes = self.imported_item_homes(name);
        if let Some(home) = homes.first() {
            d = d
                .with_note(format!(
                    "`{home}.{name}` is defined: an imported module's items are reached \
                     through the module's name"
                ))
                .with_suggestion(Suggestion::new(
                    format!("write `{home}.{name}`"),
                    vec![(Span::new(span.file, span.lo, span.lo), format!("{home}."))],
                    if homes.len() == 1 {
                        Applicability::MachineApplicable
                    } else {
                        Applicability::Maybe
                    },
                ));
        }
        d = d.with_note(
            "a bare capitalized name that names nothing is read as an error tag, and a \
             tag is a value only where an error row takes it: the operand of `return` \
             or the tail of a function that can fail, a call argument, or an annotated \
             `let`",
        );
        let constant =
            format!("if `{name}` is a constant, declare it, or import the module that defines it");
        match ret {
            Some((rt, fname, because)) if !fallible && at_raise => {
                let ok = self.show(rt);
                d = d
                    .with_secondary(
                        because,
                        format!("`{fname}` cannot fail: its return type has no error row"),
                    )
                    .with_note(format!(
                        "{constant}; if it is an error, make `{fname}` fallible: `-> !{ok}`"
                    ));
            }
            Some(_) if fallible => {
                d = d.with_note(format!(
                    "{constant}; to raise it as an error here, write `return {name}`"
                ));
            }
            _ => d = d.with_note(constant),
        }
        self.diags.push(d);
    }

    /// The import bindings of this file whose module defines a visible
    /// item `name` — the homes a bare spelling of it may have meant.
    fn imported_item_homes(&self, name: &str) -> Vec<String> {
        let mut out = Vec::new();
        for b in bindings_for(self.pkg(), self.module, self.file) {
            if let BindTarget::PkgModule(m) = b.target
                && self.pkg().tables[m]
                    .get(name)
                    .is_some_and(|item| item.vis != Vis::Private)
                && !out.contains(&b.name)
            {
                out.push(b.name.clone());
            }
        }
        out
    }

    /// E0301 at a provisional stand-in nothing defines (wolf-lang#1083).
    fn report_undefined_stand_in(&mut self, span: Span, name: &str) {
        let all: Vec<String> = prelude::PRELUDE_PROVISIONAL
            .iter()
            .map(|n| format!("`{n}`"))
            .collect();
        self.diags.push(
            Diagnostic::error(codes::E0301, span, format!("nothing defines `{name}`"))
                .with_label("a provisional prelude name with no definition")
                .with_note(format!(
                    "`{name}` is one of the prelude's provisional stand-ins ({}): each \
                     resolves everywhere so that the oldest example programs can define \
                     it, and none means anything until a program does",
                    all.join(", ")
                ))
                .with_note(format!(
                    "define `{name}` in this module, or import the module that defines it \
                     and reach it through the module's name"
                )),
        );
    }

    fn synth_path(&mut self, e: &GreenNode) -> R<TyId> {
        let Some(t) = PathExpr::cast(e).and_then(|p| p.ident()) else {
            return Ok(self.error_ty());
        };
        let name = self.text(t.span);
        if let Some((depth, ty)) = self.lookup_local_depth(&name) {
            // wolf-lang#466: a nested fn with a `mut`/`take` parameter
            // is called by its name and nowhere else — a fn value
            // carries no modes, so a call through it would pass the
            // caller's place by value into a body that writes it.
            if self.nested_callee != Some(e.span) && self.lookup_moded_nested_fn(&name).is_some() {
                return Err(NotYet {
                    construct: "a nested fn with `mut` or `take` parameters used as a value \
                                (a fn type carries no modes; call it by name)",
                    span: e.span,
                });
            }
            self.note_capture(depth, &name, ty);
            return Ok(ty);
        }
        if name == "self" {
            // Bound as a local inside impl member bodies; bare
            // elsewhere it is the receiver machinery.
            return Err(NotYet {
                construct: "`self` receivers",
                span: e.span,
            });
        }
        if self.generics.contains(&name) || name == "Self" {
            // Types are comptime values (s16): a generic
            // parameter in expression position is a `type`-kinded
            // value.
            return Ok(self.lo.table.intern(TyKind::TypeTy));
        }
        // File-scoped imports next (the resolver's order).
        for b in bindings_for(self.pkg(), self.module, self.file) {
            if b.name == name {
                return match &b.target {
                    BindTarget::Item { module, name } => {
                        self.item_value_ty(*module, &name.clone(), e.span)
                    }
                    BindTarget::PkgModule(_) | BindTarget::StdModule(_) => Err(NotYet {
                        construct: "a module namespace used as a value",
                        span: e.span,
                    }),
                    BindTarget::StdItem => Err(NotYet {
                        construct: "a std stub item (the std surface)",
                        span: e.span,
                    }),
                    BindTarget::CNamespace => Err(NotYet {
                        construct: "the `c` namespace (FFI)",
                        span: e.span,
                    }),
                    BindTarget::Poisoned => Ok(self.error_ty()),
                };
            }
        }
        if self.pkg().tables[self.module].get(&name).is_some() {
            return self.item_value_ty(self.module, &name, e.span);
        }
        if name == "print" || name == "print_raw" {
            let str_ = self.lo.table.prim(Prim::Str);
            let unit = self.lo.table.unit();
            return Ok(self.lo.table.intern(TyKind::Fn(vec![str_], unit)));
        }
        if name == "VaList" {
            if let Some(d) =
                crate::attrs::variadic_target_diagnostic(&crate::attrs::build_target(), e.span)
            {
                self.diags.push(d);
            }
            return Ok(self.lo.table.intern(TyKind::TypeTy));
        }
        if prelude::in_prelude(&name) {
            // wolf-lang#1083: a provisional stand-in resolves so that the
            // oldest corpus programs can define it; one nothing defines has
            // nothing behind it, which is the program's error.
            if prelude::PRELUDE_PROVISIONAL.contains(&name.as_str()) {
                self.report_undefined_stand_in(e.span, &name);
                return Ok(self.error_ty());
            }
            // The census (wolf-lang#708): every other ambient name answers
            // by its class. A prelude type is a `type`-kinded value, as a
            // builtin type is.
            if prelude::kind(&name) == Some(prelude::Kind::Type) {
                return Ok(self.lo.table.intern(TyKind::TypeTy));
            }
            // `[type.min.zip]`: the free `zip` has no meaning, wherever it
            // is used. (`min` is `[type.min]`'s; as a value it is a builtin.)
            if name == "zip" {
                return Err(NotYet {
                    construct: FREE_ZIP,
                    span: e.span,
                });
            }
            // A builtin function or intrinsic used as a value: lupin runs
            // it, so this is the compiler's limit, named.
            return Err(NotYet {
                construct: "a builtin function used as a value (call it by name)",
                span: e.span,
            });
        }
        if prelude::is_builtin_type(&name) {
            // A builtin type name is a `type`-kinded comptime value.
            return Ok(self.lo.table.intern(TyKind::TypeTy));
        }
        if self.deferred_tag(e, None).is_some() {
            if self.bare_variant_value(t.span, &name) {
                return Ok(self.error_ty());
            }
            let at_raise = self.raise_operand == Some(e.span);
            if self.tag_without_row(t.span, &name, at_raise) {
                return Ok(self.error_ty());
            }
            return Err(NotYet {
                construct: "an error-row tag outside `!T` context",
                span: e.span,
            });
        }
        // Unresolved: resolution already reported E0301.
        Ok(self.error_ty())
    }

    /// A module item used as a value.
    fn item_value_ty(&mut self, module: usize, name: &str, span: Span) -> R<TyId> {
        match self.sigs.get(module, name) {
            Some(ItemSig::Fn(f)) => {
                if f.variadic {
                    self.diags.push(Diagnostic::error(
                        codes::E0823,
                        span,
                        format!(
                            "`{name}` is variadic — call it by name, not through a function value"
                        ),
                    ).with_note("Write a named call with its arguments, or write a wrapper with a fixed parameter list."));
                    return Ok(self.error_ty());
                }
                if !f.generics.is_empty() {
                    return Err(NotYet {
                        construct: "a generic function used as a value (comptime)",
                        span,
                    });
                }
                // wolf-lang#484 (wolf-lang#489): a fn type carries no modes
                // (`[gram.type]`, `[type.fn.value]`), so a call through
                // the value could not spell `mut` or `take` (X1,
                // `[mem.tier0.mode.mut]`) and would pass the caller's
                // place as a `read` into a body that writes or consumes
                // it. Refused by name, as wolf-lang#485 refuses a moded nested fn
                // used as a value (#466); a call by name is unaffected
                // (`call_named` never comes here).
                if f.params.iter().any(|p| p.mode.is_some()) {
                    return Err(NotYet {
                        construct: "a fn with `mut` or `take` parameters used as a value \
                                    (a fn type carries no modes; call it by name)",
                        span,
                    });
                }
                let params: Vec<TyId> = f.params.iter().map(|p| p.ty).collect();
                let ret = f.ret;
                Ok(self.lo.table.intern(TyKind::Fn(params, ret)))
            }
            Some(ItemSig::Global(g)) => match g.ty {
                Some(t) => Ok(t),
                None => Err(NotYet {
                    construct: "an item without a declared type (E0407 upstream)",
                    span,
                }),
            },
            Some(
                ItemSig::Struct(_)
                | ItemSig::Enum { .. }
                | ItemSig::Alias { .. }
                | ItemSig::Distinct { .. },
            ) => {
                // Types are comptime values (s16).
                Ok(self.lo.table.intern(TyKind::TypeTy))
            }
            Some(ItemSig::Trait) => Err(NotYet {
                construct: "a trait used as a value (comptime)",
                span,
            }),
            // wolf-lang#357: an error-set alias is a spelling for tags, not a
            // value and not a type (`[type.err.alias.transparent]`) —
            // it has no identity a program can observe, so there is
            // nothing here to be.
            Some(ItemSig::ErrorSet { .. }) => Err(NotYet {
                construct: "an error-set alias used as a value (it names tags, not a type)",
                span,
            }),
            None => Ok(self.error_ty()),
        }
    }

    // ------------------------------------------------------ operators --

    fn synth_prefix(&mut self, e: &GreenNode) -> R<TyId> {
        let d = PrefixExpr::cast(e).expect("kind");
        let op = d.op().map(|t| t.kind);
        let Some(operand) = d.operand() else {
            return Ok(self.error_ty());
        };
        match op {
            Some(SyntaxKind::Not) => {
                let t = self.synth_expr(operand)?;
                let bool_ = self.lo.table.prim(Prim::Bool);
                if let Some(n) = self.rigid_name(t) {
                    self.golden_rule_op(operand.span, &n, "!", None);
                    return Ok(bool_);
                }
                // `bc173bf` (wolf-lang#575, `[type.int.not]`, ruling owed):
                // `!` on an integer is the bitwise complement, at the
                // operand's own type — a literal adopts the type its
                // context expects first, as `-` does. A `byte` widens
                // to `int` first (`[type.byte.op]`: every bitwise
                // operator does). `bool` keeps logical not.
                if matches!(self.kind_of(t), TyKind::Prim(Prim::Byte)) {
                    return Ok(self.lo.table.prim(Prim::Int));
                }
                let integral = match self.kind_of(t) {
                    TyKind::Prim(p) => p.is_integer(),
                    TyKind::Wrapping(_) => true,
                    TyKind::Var(v) => {
                        matches!(self.vars.kind_of(v), NumKind::Integer | NumKind::IntFrozen)
                    }
                    _ => false,
                };
                if integral {
                    return Ok(t);
                }
                if unify(&mut self.lo.table, &mut self.vars, t, bool_).is_err() {
                    self.report_bad_operand(operand.span, "!", "`bool` and the integer types", t);
                }
                Ok(bool_)
            }
            Some(SyntaxKind::Minus) => {
                let t = self.synth_expr(operand)?;
                // A type parameter or a user type negates through
                // `Neg.neg` ([type.trait.op]).
                if let Some(r) =
                    self.operator_dispatch(e, operand, t, None, SyntaxKind::Minus, "-")?
                {
                    return Ok(r);
                }
                // `-b` on a byte widens first ([type.byte.op]):
                // the negation is `int`'s and so is the result.
                if matches!(self.kind_of(t), TyKind::Prim(Prim::Byte)) {
                    return Ok(self.lo.table.prim(Prim::Int));
                }
                let probe = self.fresh(NumKind::Num, e.span);
                if unify(&mut self.lo.table, &mut self.vars, t, probe).is_err() {
                    self.report_bad_operand(operand.span, "-", "numbers", t);
                }
                Ok(t)
            }
            Some(SyntaxKind::MoveKw | SyntaxKind::CopyKw) => self.synth_expr(operand),
            Some(SyntaxKind::Amp) => Err(NotYet {
                construct: "borrow expressions",
                span: e.span,
            }),
            // wolf-lang#565 (`[mem.unsafe.raw.1]`): `*p` is the pointee of a
            // raw pointer, `p[0]` spelled as a dereference; wolf_mem
            // gates it to `unsafe` (E1301), as it gates `p[i]`.
            Some(SyntaxKind::Star) => self.deref_type(operand),
            // Prefix `shared` builds the Tier-2 RC cell from an
            // owned value ([mem.shared.rc.1]); the cell's type wraps
            // the payload's.
            Some(SyntaxKind::SharedKw) => {
                let t = self.synth_expr(operand)?;
                Ok(self.lo.table.intern(TyKind::Shared(t)))
            }
            _ => Ok(self.error_ty()),
        }
    }

    /// `[type.row.operand]` (s148/#284, s154/#297): a `!T` is two
    /// values and no operator reads it, so an operator applied to one
    /// is E0409 — **on either side**. The fact refused is the same
    /// whichever operand carries the row, and a code that depended on
    /// the side would be a rule about position: `1 + n` and `n + 1`,
    /// `5 <= n` and `n <= 5` are one refusal. Reports the leftmost row
    /// once (the second operand's echo is the same root cause) and
    /// answers whether it refused, so the caller skips the family
    /// probe and the unification that would have named the other side.
    fn row_operand(
        &mut self,
        op: &str,
        needs: &str,
        lhs: &GreenNode,
        lt: TyId,
        rhs: &GreenNode,
        rt: TyId,
    ) -> bool {
        for (side, t) in [(lhs, lt), (rhs, rt)] {
            if matches!(self.kind_of(t), TyKind::ErrUnion(..)) {
                self.report_bad_operand(side.span, op, needs, t);
                // The clause's own reason, once the family note has
                // said what the operator wants: a row is two values,
                // and `?`, `else` and `match` are the whole of how one
                // is handled.
                if let Some(d) = self.diags.last_mut() {
                    d.notes.push(format!(
                        "a `!T` is two values, never one, and no operator reads it \
                         ([type.row.operand]): `?`, `else` and `match` are the whole \
                         of how a row is handled. Handle it first — `n? {op} …`, \
                         `(n else 0) {op} …` — and operate on what it yields."
                    ));
                }
                return true;
            }
        }
        false
    }

    /// `[type.row.operand]` (o1, wolf-lang#879): a member read (`r.len`,
    /// `r.field`) and a method call (`r.f(…)`) read their base as an
    /// operator reads its operand, so on a `!T` each is the operator's
    /// refusal — E0409 at the base, with `row_operand`'s handle-first
    /// note spelled for the dot. `what` is the member as written after
    /// the base (`.len`, `.starts_with(…)`). The one text for both
    /// sites, `synth_member` and `concrete_method_call`.
    fn report_row_member(&mut self, span: Span, found: TyId, what: &str) {
        let f = self.show(found);
        // The fix-its name the base when it is a name or a field path
        // (`rest`, `cfg.rest`); anything longer is `r`.
        let text = self.text(span);
        let base = if !text.is_empty()
            && text.len() <= 32
            && !text.starts_with(|c: char| c.is_ascii_digit() || c == '.')
            && text
                .chars()
                .all(|c| c.is_alphanumeric() || c == '_' || c == '.')
        {
            text
        } else {
            "r".to_string()
        };
        // The `else` fallback a reader would type for the value half.
        let fallback = match self.kind_of(found) {
            TyKind::ErrUnion(ok, _) => match self.kind_of(ok) {
                TyKind::Prim(Prim::Str) => "\"\"",
                TyKind::Prim(Prim::Bool) => "false",
                TyKind::Prim(p) if p.is_integer() => "0",
                TyKind::Prim(p) if p.is_float() => "0.0",
                _ => "…",
            },
            _ => "…",
        };
        self.diags.push(
            Diagnostic::error(
                codes::E0409,
                span,
                format!("`{what}` cannot be applied to `{f}`"),
            )
            .with_label(format!("this is `{f}`"))
            .with_note(format!(
                "a `!T` is two values, never one, and no operator reads it \
                 ([type.row.operand]): a member read and a method call read their \
                 base as an operator reads its operand, and `?`, `else` and `match` \
                 are the whole of how a row is handled. Handle it first — \
                 `{base}?{what}`, `({base} else {fallback}){what}` — and read what \
                 it yields."
            )),
        );
    }

    fn synth_bin(&mut self, e: &GreenNode) -> R<TyId> {
        let d = BinExpr::cast(e).expect("kind");
        let (Some(lhs), Some(rhs)) = (d.lhs(), d.rhs()) else {
            // Broken operand: type as <error>, no cascade.
            if let Some(one) = d.lhs().or(d.rhs()) {
                self.synth_expr(one)?;
            }
            return Ok(self.error_ty());
        };
        let op_kind = d.op().map(|t| t.kind);
        let op_text = d.op().map(|t| self.text(t.span)).unwrap_or_default();
        match op_kind {
            Some(SyntaxKind::AmpAmp | SyntaxKind::PipePipe) => {
                let bool_ = self.lo.table.prim(Prim::Bool);
                let mut reported = false;
                for side in [lhs, rhs] {
                    let t = self.synth_expr(side)?;
                    if let Some(n) = self.rigid_name(t) {
                        if !reported {
                            self.golden_rule_op(side.span, &n, &op_text, None);
                            reported = true;
                        }
                        continue;
                    }
                    if unify(&mut self.lo.table, &mut self.vars, t, bool_).is_err() && !reported {
                        // One report per operator — the second operand's
                        // echo is the same root cause.
                        self.report_bad_operand(side.span, &op_text, "`bool`", t);
                        if side.span == rhs.span && matches!(self.kind_of(t), TyKind::Unit) {
                            let guard = if op_kind == Some(SyntaxKind::AmpAmp) {
                                "if cond then action()"
                            } else {
                                "if !cond then action()"
                            };
                            self.diags.last_mut().expect("operand diagnostic").notes.push(
                                format!("for a unit-returning action, write `{guard}`; logical operands must both be bool."),
                            );
                        }
                        reported = true;
                    }
                }
                Ok(bool_)
            }
            Some(SyntaxKind::EqEq | SyntaxKind::NotEq) => {
                let lt = self.synth_expr(lhs)?;
                let rt = self.synth_expr(rhs)?;
                if self.row_operand(&op_text, "values", lhs, lt, rhs, rt) {
                    return Ok(self.lo.table.prim(Prim::Bool));
                }
                // A type parameter or a user type compares through
                // `Eq.eq` ([type.trait.op]); `!=` is its negation.
                if let Some(r) = self.operator_dispatch(
                    e,
                    lhs,
                    lt,
                    Some((rhs, rt)),
                    op_kind.expect("op"),
                    &op_text,
                )? {
                    return Ok(r);
                }
                self.equatable(lhs.span, lt)?;
                let exp = Expect {
                    ty: lt,
                    reason: Reason::OpOperands(op_text),
                    because: Some(lhs.span),
                };
                self.expect_unify(rhs.span, rt, &exp);
                Ok(self.lo.table.prim(Prim::Bool))
            }
            Some(
                SyntaxKind::Lt
                | SyntaxKind::Gt
                | SyntaxKind::LtEq
                | SyntaxKind::GtEq
                | SyntaxKind::Spaceship,
            ) => {
                let lt = self.synth_expr(lhs)?;
                let rt = self.synth_expr(rhs)?;
                if self.row_operand(&op_text, "numbers", lhs, lt, rhs, rt) {
                    return Ok(if op_kind == Some(SyntaxKind::Spaceship) {
                        self.lo.table.prim(Prim::Int)
                    } else {
                        self.lo.table.prim(Prim::Bool)
                    });
                }
                // A type parameter or a user type orders through
                // `Ord.cmp` ([type.trait.op]); `<=>` answers the
                // `Ordering` itself.
                if let Some(r) = self.operator_dispatch(
                    e,
                    lhs,
                    lt,
                    Some((rhs, rt)),
                    op_kind.expect("op"),
                    &op_text,
                )? {
                    return Ok(r);
                }
                // `char` orders by scalar value: total, defined,
                // no locale — the same temperament as str's byte order.
                if matches!(self.kind_of(lt), TyKind::Prim(Prim::Char)) {
                    let exp = Expect {
                        ty: lt,
                        reason: Reason::OpOperands(op_text.clone()),
                        because: Some(lhs.span),
                    };
                    self.expect_unify(rhs.span, rt, &exp);
                    return Ok(if op_kind == Some(SyntaxKind::Spaceship) {
                        self.lo.table.prim(Prim::Int)
                    } else {
                        self.lo.table.prim(Prim::Bool)
                    });
                }
                // `byte` orders by octet value ([type.byte.op]):
                // total, closed over two bytes — the unsigned compare.
                // A byte against an int is the mismatch it looks like
                // (widen the byte); no adoption bridges it.
                if matches!(self.kind_of(lt), TyKind::Prim(Prim::Byte)) {
                    let exp = Expect {
                        ty: lt,
                        reason: Reason::OpOperands(op_text.clone()),
                        because: Some(lhs.span),
                    };
                    self.expect_unify(rhs.span, rt, &exp);
                    return Ok(if op_kind == Some(SyntaxKind::Spaceship) {
                        self.lo.table.prim(Prim::Int)
                    } else {
                        self.lo.table.prim(Prim::Bool)
                    });
                }
                // `str` orders too: byte-lexicographic, total, defined
                // (the #7 ruling — lupin's byte order, no collation).
                if matches!(self.kind_of(lt), TyKind::Prim(Prim::Str)) {
                    let exp = Expect {
                        ty: lt,
                        reason: Reason::OpOperands(op_text),
                        because: Some(lhs.span),
                    };
                    self.expect_unify(rhs.span, rt, &exp);
                    return Ok(if op_kind == Some(SyntaxKind::Spaceship) {
                        self.lo.table.prim(Prim::Int)
                    } else {
                        self.lo.table.prim(Prim::Bool)
                    });
                }
                // A row on either side left above (`[type.row.operand]`,
                // #297); what is left is an ordinary family probe.
                let probe = self.fresh(NumKind::Num, lhs.span);
                if unify(&mut self.lo.table, &mut self.vars, lt, probe).is_err() {
                    self.report_bad_operand(lhs.span, &op_text, "numbers", lt);
                }
                let exp = Expect {
                    ty: lt,
                    reason: Reason::OpOperands(op_text.clone()),
                    because: Some(lhs.span),
                };
                self.expect_unify(rhs.span, rt, &exp);
                if op_kind == Some(SyntaxKind::Spaceship) {
                    // `<=>` three-way compare: `int` (spec 02 owns the
                    // final ordering-type answer; int is the v0 read).
                    Ok(self.lo.table.prim(Prim::Int))
                } else {
                    Ok(self.lo.table.prim(Prim::Bool))
                }
            }
            Some(
                SyntaxKind::Plus
                | SyntaxKind::Minus
                | SyntaxKind::Star
                | SyntaxKind::Slash
                | SyntaxKind::Percent,
            ) => {
                // Checked arithmetic (X3): typing assumes nothing about
                // wrapping — `wrapping[T]` is just another number type.
                let lt = self.synth_expr(lhs)?;
                let rt = self.synth_expr(rhs)?;
                if self.row_operand(&op_text, "numbers", lhs, lt, rhs, rt) {
                    return Ok(self.error_ty());
                }
                // A type parameter or a user type dispatches through
                // `Add.add` and its four siblings ([type.trait.op]);
                // two primitives never do.
                if let Some(r) = self.operator_dispatch(
                    e,
                    lhs,
                    lt,
                    Some((rhs, rt)),
                    op_kind.expect("op"),
                    &op_text,
                )? {
                    return Ok(r);
                }
                // `s + u` is legal exactly when BOTH are
                // `str` and means `"{s}{u}"` — a builtin on the
                // builtin type, like `==` on `str`; no trait bridge
                // (primitive spellings untouched). #278 (`[type.str.concat]`): a
                // `char` on either side is the same append — `s + c`
                // is `"{s}{c}"`, `c + s` is `"{c}{s}"` — because a
                // char is text with one rendering. The `int` mixes
                // keep E0409 (`[type.str.concat.mix]`).
                if op_kind == Some(SyntaxKind::Plus) {
                    let l_str = matches!(self.kind_of(lt), TyKind::Prim(Prim::Str));
                    let r_str = matches!(self.kind_of(rt), TyKind::Prim(Prim::Str));
                    let l_char = matches!(self.kind_of(lt), TyKind::Prim(Prim::Char));
                    let r_char = matches!(self.kind_of(rt), TyKind::Prim(Prim::Char));
                    if (l_str && (r_str || r_char)) || (l_char && r_str) {
                        return Ok(self.lo.table.prim(Prim::Str));
                    }
                    if l_str || r_str {
                        let (span, other) = if l_str {
                            (rhs.span, rt)
                        } else {
                            (lhs.span, lt)
                        };
                        self.report_str_plus_mix("+", span, other);
                        return Ok(self.error_ty());
                    }
                }
                if let Some(t) = self.byte_operand_widens(lhs, lt, rhs, rt, &op_text) {
                    return Ok(t);
                }
                let probe = self.fresh(NumKind::Num, lhs.span);
                if unify(&mut self.lo.table, &mut self.vars, lt, probe).is_err() {
                    self.report_bad_operand(lhs.span, &op_text, "numbers", lt);
                }
                let exp = Expect {
                    ty: lt,
                    reason: Reason::OpOperands(op_text),
                    because: Some(lhs.span),
                };
                self.expect_unify(rhs.span, rt, &exp);
                Ok(lt)
            }
            Some(
                SyntaxKind::Amp
                | SyntaxKind::Pipe
                | SyntaxKind::Caret
                | SyntaxKind::Shl
                | SyntaxKind::Shr,
            ) => {
                let lt = self.synth_expr(lhs)?;
                let rt = self.synth_expr(rhs)?;
                if self.row_operand(&op_text, "integer types", lhs, lt, rhs, rt) {
                    return Ok(self.error_ty());
                }
                if let Some(n) = self.rigid_name(lt) {
                    self.golden_rule_op(lhs.span, &n, &op_text, None);
                    return Ok(self.error_ty());
                }
                if let Some(t) = self.byte_operand_widens(lhs, lt, rhs, rt, &op_text) {
                    return Ok(t);
                }
                let probe = self.fresh(NumKind::Integer, lhs.span);
                if unify(&mut self.lo.table, &mut self.vars, lt, probe).is_err() {
                    self.report_bad_operand(lhs.span, &op_text, "integer types", lt);
                }
                let exp = Expect {
                    ty: lt,
                    reason: Reason::OpOperands(op_text),
                    because: Some(lhs.span),
                };
                self.expect_unify(rhs.span, rt, &exp);
                Ok(lt)
            }
            _ => {
                self.synth_expr(lhs)?;
                self.synth_expr(rhs)?;
                Ok(self.error_ty())
            }
        }
    }

    /// wolf-lang#229 (`[type.byte.op]`): a `byte` operand of an arithmetic
    /// or bitwise operator widens to `int` and the term is `int`. The
    /// other side must be an `int` (a literal adopts `int`; a `byte`
    /// widens too); anything else is the ordinary mismatch against
    /// `int`, reported at the non-byte operand. `None` when neither
    /// operand is a byte — the caller's numeric path proceeds.
    fn byte_operand_widens(
        &mut self,
        lhs: &GreenNode,
        lt: TyId,
        rhs: &GreenNode,
        rt: TyId,
        op_text: &str,
    ) -> Option<TyId> {
        let l_byte = matches!(self.kind_of(lt), TyKind::Prim(Prim::Byte));
        let r_byte = matches!(self.kind_of(rt), TyKind::Prim(Prim::Byte));
        if !l_byte && !r_byte {
            return None;
        }
        let int_ = self.lo.table.prim(Prim::Int);
        let (because, other_span, other_ty) = if l_byte {
            (lhs.span, rhs.span, rt)
        } else {
            (rhs.span, lhs.span, lt)
        };
        if !(l_byte && r_byte) {
            let exp = Expect {
                ty: int_,
                reason: Reason::OpOperands(op_text.to_string()),
                because: Some(because),
            };
            self.expect_unify(other_span, other_ty, &exp);
        }
        Some(int_)
    }

    /// `==`/`!=` compare the primitive family builtin; a type
    /// parameter or a user type went through `Eq.eq` before this is
    /// asked (`[type.trait.op]`). What is left — containers, tuples,
    /// fn values, handles — has no equality this edition.
    fn equatable(&mut self, span: Span, ty: TyId) -> R<()> {
        match self.kind_of(ty) {
            TyKind::Prim(_)
            | TyKind::Wrapping(_)
            | TyKind::Var(_)
            | TyKind::Error
            | TyKind::Never => Ok(()),
            _ => Err(NotYet {
                construct: "`==` on a container, tuple or handle (no `Eq` for these this edition)",
                span,
            }),
        }
    }

    fn synth_cast(&mut self, e: &GreenNode) -> R<TyId> {
        let d = CastExpr::cast(e).expect("kind");
        let src_ty = match d.expr() {
            Some(x) => self.synth_expr(x)?,
            None => self.error_ty(),
        };
        let target = match d.ty() {
            Some(t) => self.lower_ty(t),
            None => self.error_ty(),
        };
        let numeric = |k: &TyKind, vars: &VarStore| match k {
            TyKind::Prim(p) => p.is_integer() || p.is_float(),
            TyKind::Wrapping(_) => true,
            TyKind::Var(v) => matches!(
                vars.kind_of(*v),
                NumKind::Integer
                    | NumKind::IntFrozen
                    | NumKind::Float
                    | NumKind::Num
                    | NumKind::Any
            ),
            TyKind::Error | TyKind::Never => true,
            _ => false,
        };
        let sk = self.kind_of(src_ty);
        let tk = self.kind_of(target);
        // `a900b8c`: the char casts — the only numeric bridges `char`
        // has. `char as int` is TOTAL (every scalar fits); `int as
        // char` TRAPS on a non-scalar value (negative, > 0x10FFFF, or
        // the surrogate gap 0xD800..=0xDFFF — the trapping-cast family).
        // Everything else against `char` falls to E0805 below.
        if matches!(sk, TyKind::Prim(Prim::Char)) && matches!(tk, TyKind::Prim(Prim::Int)) {
            self.casts
                .push((e.span, src_ty, target, CastKind::CharToInt));
            return Ok(target);
        }
        if matches!(tk, TyKind::Prim(Prim::Char)) {
            let src_is_int = match &sk {
                TyKind::Prim(Prim::Int) | TyKind::Error | TyKind::Never => true,
                TyKind::Var(_) => {
                    let int_ = self.lo.table.prim(Prim::Int);
                    unify(&mut self.lo.table, &mut self.vars, src_ty, int_).is_ok()
                }
                _ => false,
            };
            if src_is_int {
                self.casts
                    .push((e.span, src_ty, target, CastKind::IntToChar));
                return Ok(target);
            }
        }
        // wolf-lang#229: the byte bridges — the only numeric bridges
        // `byte` has, `char`'s shape. `byte as int` WIDENS (total, a
        // zero-extension); `int as byte` TRUNCATES to the low eight
        // bits and never traps ([type.byte.cast]). Everything else
        // against `byte` falls to E0805 below with the note.
        if matches!(sk, TyKind::Prim(Prim::Byte)) && matches!(tk, TyKind::Prim(Prim::Int)) {
            self.casts
                .push((e.span, src_ty, target, CastKind::ByteToInt));
            return Ok(target);
        }
        if matches!(tk, TyKind::Prim(Prim::Byte)) {
            let src_is_int = match &sk {
                TyKind::Prim(Prim::Int) | TyKind::Error | TyKind::Never => true,
                TyKind::Var(_) => {
                    let int_ = self.lo.table.prim(Prim::Int);
                    unify(&mut self.lo.table, &mut self.vars, src_ty, int_).is_ok()
                }
                _ => false,
            };
            if src_is_int {
                self.casts
                    .push((e.span, src_ty, target, CastKind::IntToByte));
                return Ok(target);
            }
        }
        if numeric(&sk, &self.vars) && numeric(&tk, &self.vars) {
            // A numeric cast: constrain an inference-var source to a
            // number, result is the target.
            if let TyKind::Var(_) = sk {
                let probe = self.fresh(NumKind::Num, e.span);
                let _ = unify(&mut self.lo.table, &mut self.vars, src_ty, probe);
            }
            self.casts.push((e.span, src_ty, target, CastKind::Numeric));
            return Ok(target);
        }
        if src_ty == target {
            self.casts
                .push((e.span, src_ty, target, CastKind::Identity));
            return Ok(target);
        }
        // Adapter casts: between `type X = distinct B` and its
        // base `B`, `as` is free and bidirectional — same layout (the
        // recorded layout-identity fact; a no-op at c05 lowering).
        let src_res = self.shallow(src_ty);
        let tgt_res = self.shallow(target);
        for (adapter, other) in [(src_res, target), (tgt_res, src_ty)] {
            if let Some(bb) = self.distinct_base(adapter) {
                let snap = self.vars.snapshot();
                if unify(&mut self.lo.table, &mut self.vars, other, bb).is_ok() {
                    self.casts.push((e.span, src_ty, target, CastKind::Adapter));
                    return Ok(target);
                }
                self.vars.rollback(snap);
            }
        }
        // `de9b737`: trait-object construction — `place as dyn Trait`.
        // Explicit, never a coercion (the coercion table's header rule
        // holds); places only (a temporary has no home in the region
        // story). Dyn-safety was checked where the `dyn` type was
        // WRITTEN (E0508/09/10) — reused here, not re-checked.
        if let TyKind::Dyn { module, name } = tk.clone() {
            let tr = TraitRef {
                module: module as usize,
                name: name.clone(),
            };
            // The coherence-unique impl of the trait for the source's
            // head — the same search dispatch lowers through.
            let head = match self.kind_of(src_res) {
                TyKind::Nominal { name: h, .. } => Some(h),
                _ => None,
            };
            let implemented = head.as_ref().is_some_and(|h| {
                self.sigs.impls.iter().any(|i| {
                    i.trait_ref.as_ref() == Some(&tr)
                        && matches!(
                            self.sigs.table.kind(i.self_ty),
                            TyKind::Nominal { name: n, .. } if n == h
                        )
                })
            });
            if !implemented {
                let shown_s = self.show(src_ty);
                self.diags.push(
                    Diagnostic::error(
                        codes::E0811,
                        e.span,
                        format!("`{shown_s}` does not implement `{name}`"),
                    )
                    .with_label("cannot erase to this trait")
                    .with_note(
                        "a `dyn` cast erases a concrete type behind the                          coherence-unique impl of its trait; without that                          impl there is no vtable to build. Implement the                          trait for the type, or pass the value as itself.",
                    ),
                );
                return Ok(target);
            }
            let place = d.expr().is_some_and(place_shaped);
            if !place {
                self.diags.push(
                    Diagnostic::error(
                        codes::E0810,
                        e.span,
                        "a temporary has no home — bind it first".to_string(),
                    )
                    .with_label("this value would not outlive the cast")
                    .with_note(format!(
                        "the dyn pair's data half points AT the operand, so                          the operand must be a place: a binding, a field, or                          an index. Bind it first — `let home = …` — and cast                          the binding: `home as dyn {name}`.",
                    )),
                );
                return Ok(target);
            }
            self.casts.push((e.span, src_ty, target, CastKind::Unsize));
            return Ok(target);
        }
        // Raw-tier pointer bridges (`[mem.prov.expose]`): typing
        // admits them anywhere — the pointer is inert data — and
        // `wolf_mem` gates the *operation* to `unsafe` blocks (E1301).
        //   *T as *U          free retyping, same tag
        //   int as *T         wildcard/exposed provenance (RFC 3559)
        //   *T as int         exposes the tag, yields the address
        //   region as *T      the region's backing base pointer
        let src_ptr = matches!(sk, TyKind::Ptr(_));
        let tgt_ptr = matches!(tk, TyKind::Ptr(_));
        if src_ptr || tgt_ptr {
            let int_side = |k: &TyKind, vars: &VarStore| match k {
                TyKind::Prim(p) => p.is_integer(),
                TyKind::Var(v) => matches!(
                    vars.kind_of(*v),
                    NumKind::Integer | NumKind::IntFrozen | NumKind::Num | NumKind::Any
                ),
                _ => false,
            };
            let bridged = (src_ptr && tgt_ptr)
                || (src_ptr && int_side(&tk, &self.vars))
                || (tgt_ptr && int_side(&sk, &self.vars))
                || (tgt_ptr && matches!(sk, TyKind::RegionTy));
            if bridged {
                // An integer side that is still an inference var pins
                // to an integer (the address is data, never a float).
                for (side_ptr, side_ty) in [(src_ptr, target), (tgt_ptr, src_ty)] {
                    if !side_ptr {
                        continue;
                    }
                    if let TyKind::Var(_) = self.kind_of(side_ty) {
                        let probe = self.fresh(NumKind::Integer, e.span);
                        let _ = unify(&mut self.lo.table, &mut self.vars, side_ty, probe);
                    }
                }
                self.casts.push((e.span, src_ty, target, CastKind::Raw));
                return Ok(target);
            }
        }
        // E0805 — outside the closed cast set. Typed as the
        // target so one report stands alone.
        let shown_s = self.show(src_ty);
        let shown_t = self.show(target);
        let is_bool = |k: &TyKind| matches!(k, TyKind::Prim(Prim::Bool));
        let is_str = |k: &TyKind| matches!(k, TyKind::Prim(Prim::Str));
        let mut d = Diagnostic::error(
            codes::E0805,
            e.span,
            format!("`{shown_s}` does not cast to `{shown_t}`"),
        )
        .with_label("outside the cast set");
        let is_char = |k: &TyKind| matches!(k, TyKind::Prim(Prim::Char));
        let is_byte = |k: &TyKind| matches!(k, TyKind::Prim(Prim::Byte));
        d = if is_byte(&sk) || is_byte(&tk) {
            d.with_note(
                "the ruled `byte` bridges (D72, [type.byte.cast]) are exactly \
                 `byte as int` (widens) and `int as byte` (keeps the low eight \
                 bits); cast through `int` for any other width or for `char` — \
                 `b as int as char`, `x as int as byte`.",
            )
        } else if is_char(&sk) || is_char(&tk) {
            d.with_note(
                "the ruled `char` bridges (D58) are exactly `char as int` (total) \
                 and `int as char` (traps on a non-scalar value); cast through \
                 `int` for any other width.",
            )
        } else if is_bool(&sk) && numeric(&tk, &self.vars) {
            d.with_note(
                "there is no truthiness bridge: write the value out, e.g. \
                 `if b { 1 } else { 0 }`.",
            )
        } else if numeric(&sk, &self.vars) && is_bool(&tk) {
            d.with_note("compare instead: `x != 0` is the `bool` you meant.")
        } else if is_str(&tk) {
            d.with_note("build strings with interpolation: \"{value}\" formats any primitive.")
        } else if is_str(&sk) && numeric(&tk, &self.vars) {
            d.with_note(
                "parsing is an ordinary function, not a cast — reach for the \
                 conversion the standard library names.",
            )
        } else if self.distinct_base(src_res).is_some()
            && self.distinct_base(src_res) == self.distinct_base(tgt_res)
        {
            d.with_note(
                "the two adapters share a base but not an identity; cast through \
                 the base: `x as Base as Other`.",
            )
        } else {
            d.with_note(
                "`as` converts between numeric types, and between an adapter \
                 (`type X = distinct B`) and its base — nothing else; build the \
                 value with the operation that names it.",
            )
        };
        self.diags.push(d);
        Ok(target)
    }

    /// The recorded base of an adapter type (`type X = distinct B`).
    fn distinct_base(&self, ty: TyId) -> Option<TyId> {
        if let TyKind::Nominal { module, name, .. } = self.lo.table.kind(ty)
            && let Some(ItemSig::Distinct { base, .. }) = self.sigs.get(*module as usize, name)
        {
            return Some(*base);
        }
        None
    }

    fn synth_range(&mut self, e: &GreenNode) -> R<TyId> {
        let d = RangeExpr::cast(e).expect("kind");
        // A slice-position range (`s.get(0..^1)`) resolves by the
        // subscript rule, open ends and `^n` included — the same
        // endpoints `s[0..^1]` takes, which is what `[mem.str.get]`
        // says GET takes too (#164).
        if self.slice_pos_ranges.contains(&e.span) {
            self.check_slice_endpoints(e, "get")?;
            let int_ = self.lo.table.prim(Prim::Int);
            return Ok(self.lo.table.intern(TyKind::Range(int_)));
        }
        let endpoints: Vec<&GreenNode> = d.endpoints().collect();
        if endpoints.len() != 2 || endpoints.iter().any(|n| n.kind == SyntaxKind::FromEndExpr) {
            // #932: `s[i else 0 + 2..]` reaches here as the fallback
            // `0 + 2..` (`[gram.amb.else]`: the default takes a
            // complete expression), so the refusal names the fallback
            // and carries the note `ledger_note` hands the driver.
            let construct = if self.else_fallbacks.contains(&e.span) {
                ELSE_FALLBACK_RANGE
            } else {
                "open-ended or end-relative ranges (slicing)"
            };
            return Err(NotYet {
                construct,
                span: e.span,
            });
        }
        // Ranges iterate integers or chars — the closed builtin
        // family (`[mem.iter.range]`; `range[char]` named by
        // wolf-lang#357's `[type.range.name]`). The FIRST endpoint decides
        // which: a `char` there makes a `range[char]`, and anything
        // else takes the integer-literal variable that has always been
        // the default, so every existing range types exactly as it
        // did.
        let first_span = endpoints[0].span;
        let first_ty = self.synth_expr(endpoints[0])?;
        let elem = if matches!(self.kind_of(first_ty), TyKind::Prim(Prim::Char)) {
            self.lo.table.prim(Prim::Char)
        } else {
            let v = self.fresh(NumKind::Integer, first_span);
            let exp = Expect {
                ty: v,
                reason: Reason::ForRange,
                because: Some(first_span),
            };
            self.expect_unify(first_span, first_ty, &exp);
            v
        };
        for ep in &endpoints[1..] {
            let t = self.synth_expr(ep)?;
            let exp = Expect {
                ty: elem,
                reason: Reason::ForRange,
                because: Some(first_span),
            };
            self.expect_unify(ep.span, t, &exp);
        }
        Ok(self.lo.table.intern(TyKind::Range(elem)))
    }

    // ---------------------------------------------- `?` / `else` --

    /// Postfix `?`: unwrap the ok half, propagate the error into
    /// the enclosing function's row — a width check plus re-tagging by
    /// injection, never a conversion.
    fn synth_try(&mut self, e: &GreenNode) -> R<TyId> {
        let d = wolf_ast::TryExpr::cast(e).expect("kind");
        let Some(operand) = d.expr() else {
            return Ok(self.error_ty());
        };
        let t = self.synth_expr(operand)?;
        match self.kind_of(t) {
            TyKind::ErrUnion(ok, row) => {
                // wolf-lang#509 (wolf-lang#498, `[type.row.defer]`):
                // a `?` inside a `defer`/`errdefer` expression would
                // leave the function while the function is already
                // leaving. Refused before any row is widened; the
                // operand's ok type keeps the check going. A closure
                // boundary clears `in_defer`, so a `?` in a closure
                // defined under the defer is that closure's own.
                if let Some((kw, is_err)) = self.in_defer {
                    self.report_try_under_defer(e.span, kw, is_err);
                    return Ok(ok);
                }
                // A named nested function has its own declared result.
                // Report the try site before closure inference can absorb
                // the tag. Never extend the enclosing function's row.
                if let Some(&(ret, _, Some(name))) = self.closure_rets.last()
                    && !matches!(self.kind_of(ret), TyKind::ErrUnion(..))
                {
                    if self.collect.is_none() {
                        let d = Self::nonfallible_try(e.span, &self.text(name))
                            .with_secondary(name, "the signature declares no error row")
                            .with_note("handle the error inside the nested function with `else`.");
                        self.diags.push(d);
                    }
                    return Ok(ok);
                }
                if self.in_closure {
                    // `8f49989` closure rows: `?` inside a closure raises
                    // into the CLOSURE's own (inferred) row — the
                    // innermost frame collects the tags, and the
                    // closure's return type wraps into `!T` at its
                    // end. The frame is always present when
                    // `in_closure` holds (both closure paths push).
                    let Some(_) = self.closure_rows.last() else {
                        return Err(NotYet {
                            construct: "`?` inside a closure (closure rows)",
                            span: e.span,
                        });
                    };
                    self.trace_points.push(e.span);
                    let resolved = self.resolve_row(row);
                    let TyKind::Row { tags, .. } = self.lo.table.kind(resolved).clone() else {
                        return Err(NotYet {
                            construct: "`?` on an abstract error row inside a closure",
                            span: e.span,
                        });
                    };
                    let frame = self.closure_rows.last_mut().expect("frame present");
                    for (n, p) in tags {
                        if !frame.iter().any(|(m, _)| m == &n) {
                            frame.push((n, p));
                        }
                    }
                    return Ok(ok);
                }
                // Every `?` is an error-trace point ([abi.err.trace];
                // the runtime buffer is s32).
                self.trace_points.push(e.span);
                match self.caller_row() {
                    Some(crow) => {
                        let because = self.ret.as_ref().map(|(_, _, b)| *b);
                        self.require_row_widening(e.span, row, crow, because);
                    }
                    None => self.report_nonfallible_try(e.span, row),
                }
                Ok(ok)
            }
            TyKind::Error | TyKind::Never => Ok(self.error_ty()),
            // A numeric-kinded variable is a number whatever it
            // solves to — infallible for sure. Only a fully unknown
            // type is honestly deferred.
            TyKind::Var(v) if matches!(self.vars.kind_of(v), NumKind::Any) => Err(NotYet {
                construct: "`?` on a value whose type is still being inferred",
                span: operand.span,
            }),
            _ => {
                let shown = self.show(t);
                self.diags.push(
                    Diagnostic::error(
                        codes::E0603,
                        e.span,
                        format!("`?` needs a fallible operand, but this is `{shown}`"),
                    )
                    .with_label(format!("`{shown}` cannot fail"))
                    .with_note(
                        "`?` unwraps a `!T` value, propagating its error; this value \
                         has no error row — delete the `?`, or check the callee's \
                         signature if you expected it to be fallible.",
                    ),
                );
                Ok(t)
            }
        }
    }

    /// E0604 — `?` in a function whose signature admits no errors.
    /// E0611 (wolf-lang#509, `[type.row.defer]`): a `?` inside a `defer` or
    /// `errdefer` expression. Says why (the deferred expression runs
    /// while the function is leaving, so a second error has nowhere to
    /// go) and the fix (an `else` inside the deferred expression, or
    /// the fallible call moved out of it). No mechanical fix-it: the
    /// fallback value is the author's.
    fn report_try_under_defer(&mut self, span: Span, kw: Span, is_err: bool) {
        if self.collect.is_some() {
            return;
        }
        let (what, an) = if is_err {
            ("errdefer", "an")
        } else {
            ("defer", "a")
        };
        let fn_name = self
            .ret
            .as_ref()
            .map(|(_, n, _)| n.clone())
            .unwrap_or_else(|| "this function".to_string());
        let d = Diagnostic::error(
            codes::E0611,
            span,
            format!("`?` inside {an} `{what}` has nowhere to send its error"),
        )
        .with_label(format!(
            "this would leave `{fn_name}` while `{fn_name}` is already leaving"
        ))
        .with_secondary(kw, format!("the `{what}` runs as `{fn_name}` leaves"))
        .with_note(format!(
            "a deferred expression runs while the function is leaving, so a second \
             error has nowhere to go: handle it inside the `{what}` with `else`, or \
             move the fallible call out of the `{what}` into the body.",
        ));
        self.diags.push(d);
    }

    fn nonfallible_try(span: Span, fn_name: &str) -> Diagnostic {
        Diagnostic::error(
            codes::E0604,
            span,
            format!("`?` propagates an error, but `{fn_name}` cannot fail"),
        )
        .with_label("the error would have nowhere to go")
    }

    fn report_nonfallible_try(&mut self, span: Span, callee_row: TyId) {
        if self.collect.is_some() {
            return;
        }
        let fn_name = self
            .ret
            .as_ref()
            .map(|(_, n, _)| n.clone())
            .unwrap_or_else(|| "this function".to_string());
        let mut d = Self::nonfallible_try(span, &fn_name);
        if let Some((_, _, because)) = self.ret.as_ref() {
            d = d.with_secondary(*because, "the signature declares no error row");
        }
        // When the callee's tags are concrete, offer the exact row.
        let row = self.resolve_row(callee_row);
        if let TyKind::Row { tags, tail: None } = self.lo.table.kind(row).clone()
            && !tags.is_empty()
            && let Some(RowFix::AddRow { insert_at }) = self.row_fix
        {
            let rendered: Vec<String> = tags.iter().map(|(n, p)| self.tag_str(n, p)).collect();
            d = d.with_suggestion(Suggestion::new(
                format!("make `{fn_name}` fallible: `! {{{}}}`", rendered.join(", ")),
                vec![(insert_at, format!(" ! {{{}}}", rendered.join(", ")))],
                Applicability::Maybe,
            ));
        }
        d = d.with_note(
            "errors travel in the declared row, never a side channel: make the \
             function fallible (`-> !T`, or an explicit row), or handle the \
             error here with `else`.",
        );
        self.diags.push(d);
    }

    /// Postfix `else`: defaulting (`expr else fallback`) and the
    /// handler form (`expr else |err| body`, the handler binding the
    /// row value). The result is the fallible value's ok type.
    fn synth_else(&mut self, e: &GreenNode, exp: Option<&Expect>) -> R<TyId> {
        let d = wolf_ast::ElseExpr::cast(e).expect("kind");
        let Some(scrut) = d.scrutinized() else {
            return Ok(self.error_ty());
        };
        let t = self.synth_expr(scrut)?;
        match self.kind_of(t) {
            TyKind::ErrUnion(ok, row) => {
                // `else` observation is an error-trace point
                // ([abi.err.trace]).
                self.trace_points.push(e.span);
                self.push_scope();
                if let Some(pat) = d.handler_pattern() {
                    if pat.kind == SyntaxKind::PathPat {
                        // `else |Tag(p)|` (`3d5cee6`, #43): the refutable
                        // handler form. The pattern types against the
                        // row exactly as a match arm would (unknown
                        // tag E0602, payload arity E0808) — and must
                        // cover the row ENTIRE: an `else` handler runs
                        // for every error, so a pattern that leaves a
                        // tag uncovered is E0809 with the
                        // match-over-row shape as the fix.
                        self.open_names(NameFrame::Pattern);
                        let outer = self.binds.origin.replace(Origin::Pattern);
                        let p = self.match_pattern(pat, row);
                        self.binds.origin = outer;
                        let p = p?;
                        self.close_names();
                        let zonked = zonk(&mut self.lo.table, &self.vars, row);
                        if let Some(col) = self.col_ty(zonked, 0) {
                            let tys = [col];
                            let ws = exhaust::witnesses(&[vec![p]], &tys, 3);
                            if !ws.is_empty() {
                                let rendered: Vec<String> = ws
                                    .iter()
                                    .map(|w| format!("`{}`", exhaust::render_pat(w)))
                                    .collect();
                                self.diags.push(
                                    Diagnostic::error(
                                        codes::E0809,
                                        pat.span,
                                        format!(
                                            "this handler pattern does not cover {}",
                                            rendered.join(", ")
                                        ),
                                    )
                                    .with_label("the row carries cases this pattern misses")
                                    .with_note(
                                        "an `else` handler runs for every error its operand \
                                         can carry, so its pattern must cover the whole row: \
                                         bind and branch — `else |e| match e { … }` — or \
                                         handle the one tag the row declares.",
                                    ),
                                );
                            }
                        }
                    } else {
                        // The caught error's type is the row itself.
                        self.open_names(NameFrame::Pattern);
                        let outer = self.binds.origin.replace(Origin::Pattern);
                        let bound = self.bind_pattern(pat, row);
                        self.binds.origin = outer;
                        bound?;
                        self.close_names();
                    }
                }
                if let Some(fb) = d.fallback() {
                    self.else_fallbacks.insert(fb.span);
                    let fexp = Expect {
                        ty: ok,
                        reason: Reason::ElseFallback,
                        because: Some(scrut.span),
                    };
                    self.check_expr(fb, &fexp)?;
                }
                self.pop_scope();
                if let Some(exp) = exp {
                    self.expect_unify(e.span, ok, exp);
                }
                Ok(ok)
            }
            TyKind::Error | TyKind::Never => {
                if let Some(fb) = d.fallback() {
                    self.else_fallbacks.insert(fb.span);
                    self.push_scope();
                    self.synth_expr(fb)?;
                    self.pop_scope();
                }
                Ok(self.error_ty())
            }
            TyKind::Var(v) if matches!(self.vars.kind_of(v), NumKind::Any) => Err(NotYet {
                construct: "`else` on a value whose type is still being inferred",
                span: scrut.span,
            }),
            // An opaque type ([`TyKind::Unsupported`]) MIGHT be
            // fallible — a nested row (#34), a generic instantiation
            // — so claiming "cannot fail" (E0608) would be a guess.
            TyKind::Unsupported(_) => Err(NotYet {
                construct: "`else` on a value whose type the checker holds opaque",
                span: scrut.span,
            }),
            _ => {
                let shown = self.show(t);
                self.diags.push(
                    Diagnostic::error(
                        codes::E0608,
                        e.span,
                        format!(
                            "`else` defaulting needs a fallible operand, but this is `{shown}`"
                        ),
                    )
                    .with_label(format!("`{shown}` cannot fail, so the `else` never fires"))
                    .with_note(
                        "postfix `else` substitutes a fallback for a `!T` value's \
                         error; this value has no error row — delete the `else`, or \
                         attach it to the fallible call itself.",
                    ),
                );
                if let Some(fb) = d.fallback() {
                    self.push_scope();
                    self.synth_expr(fb)?;
                    self.pop_scope();
                }
                if let Some(exp) = exp {
                    self.expect_unify(e.span, t, exp);
                }
                Ok(t)
            }
        }
    }

    // ------------------------------------- the Tier-2 surface ---

    /// `e[…]` — indexing on the builtin containers. `List[T]`
    /// indexes by `int` (OOB is the `bounds` trap, never UB);
    /// `pool[h]` / `pool[mut h]` index by `handle T` and are the
    /// checked slot access of `[mem.shared.handle.3]` (staleness is
    /// the `stale-handle` trap — dynamic by contract, X5). Generic
    /// application in value position (`first[int]`) stays refused.
    fn synth_bracket(&mut self, e: &GreenNode) -> R<TyId> {
        let d = BracketApply::cast(e).expect("kind");
        let Some(recv) = d.callee() else {
            return Ok(self.error_ty());
        };
        let recv_ty = self.synth_expr(recv)?;
        let elem = match self.kind_of(recv_ty) {
            TyKind::List(elem) => {
                // s128 (#171): `cs[a..b]` — and the open/`^n` endpoint
                // forms — SLICE, with the same endpoint surface str
                // slices already have. The value is a fresh List of the
                // same element (lupin's copy semantics, measured).
                let single = d
                    .args()
                    .into_iter()
                    .flat_map(|a| a.args())
                    .filter_map(Arg::value)
                    .collect::<Vec<_>>();
                if let [one] = single.as_slice()
                    && one.kind == SyntaxKind::RangeExpr
                {
                    self.check_slice_endpoints(one, "List slicing")?;
                    return Ok(recv_ty);
                }
                let int_ = self.lo.table.prim(Prim::Int);
                self.check_index_arg(d.args(), int_, "List index")?;
                elem
            }
            TyKind::Pool(elem) => {
                let h = self.lo.table.intern(TyKind::Handle(elem));
                self.check_index_arg(d.args(), h, "pool access")?;
                elem
            }
            // wolf-lang#324 (`[mem.map.absent]`): `m[k]` asks whether `k` is
            // bound, and the answer is a row — `V ! {none}`, never a
            // `V` and never `()`. The key types as `K`; the miss is
            // the payload-free `none` the caller handles with `else`,
            // `?` or a `match`, exactly as `xs.get(i)` is handled.
            TyKind::Map(k, v) => {
                self.check_index_arg(d.args(), k, "Map key")?;
                let row = self
                    .lo
                    .table
                    .row(vec![("none".to_string(), Vec::new())], None);
                self.lo.table.intern(TyKind::ErrUnion(v, row))
            }
            // Raw-pointer indexing `p[i]`: C-shaped element
            // access, no bounds, no validity ([mem.unsafe.raw.1]).
            // Typing admits it; wolf_mem gates the access to `unsafe`
            // blocks (E1301).
            TyKind::Ptr(elem) => {
                let int_ = self.lo.table.prim(Prim::Int);
                self.check_index_arg(d.args(), int_, "raw pointer index")?;
                elem
            }
            // `01ab40c` — `s[a..b]` byte-offset checked slicing.
            TyKind::Prim(Prim::Str) => return self.str_bracket(e, d.args()),
            TyKind::Error | TyKind::Never => self.error_ty(),
            _ => {
                return Err(NotYet {
                    construct: "indexing / generic application",
                    span: e.span,
                });
            }
        };
        Ok(elem)
    }

    /// `s[a..b]` — zero-copy byte-offset slicing, checked: the
    /// endpoints type as `int`, `^n` counts from the end, open ends
    /// default to the string's edges. **No `s[i]`** — a single index
    /// cannot honestly name "a character", so E0411 refuses with the
    /// real alternatives (slice / `bytes()` / `find` offsets), and
    /// the Python reflex `s[-1]` gets a fix-it to `s[^1]`.
    fn str_bracket(&mut self, e: &GreenNode, args: Option<ArgList<'_>>) -> R<TyId> {
        let str_ = self.lo.table.prim(Prim::Str);
        let int_ = self.lo.table.prim(Prim::Int);
        let arg_nodes: Vec<&GreenNode> = args
            .into_iter()
            .flat_map(|a| a.args())
            .filter_map(Arg::value)
            .collect();
        let [one] = arg_nodes.as_slice() else {
            return Err(NotYet {
                construct: "this `str` index shape (one range argument)",
                span: e.span,
            });
        };
        if one.kind == SyntaxKind::RangeExpr {
            self.check_slice_endpoints(one, "str slicing")?;
            return Ok(str_);
        }
        // `s[^n]` — a single end-relative position is still character
        // indexing; the slice forms are the honest spelling.
        if one.kind == SyntaxKind::FromEndExpr {
            if let Some(inner) = FromEndExpr::cast(one).and_then(|f| f.expr()) {
                let exp = Expect {
                    ty: int_,
                    reason: Reason::ArgOfCall {
                        callee: "str slicing".to_string(),
                        index: 0,
                    },
                    because: None,
                };
                self.check_expr(inner, &exp)?;
            }
            let digits = self.text(one.span);
            self.diags.push(
                Diagnostic::error(
                    codes::E0411,
                    e.span,
                    "`str` has no character indexing".to_string(),
                )
                .with_label(format!("no `s[{digits}]` on `str`"))
                .with_note(
                    "a single position cannot honestly name a character (D25); \
                     the end-relative slices are `s[^n..]` (last `n` bytes) and \
                     `s[..^n]` (all but the last `n`).",
                ),
            );
            return Ok(self.error_ty());
        }
        // `s[i]` — no character indexing exists, by decision.
        self.synth_expr(one)?;
        self.diags.push(
            Diagnostic::error(
                codes::E0411,
                e.span,
                "`str` has no character indexing".to_string(),
            )
            .with_label("no `s[i]` on `str`")
            .with_note(
                "byte offsets are the honest currency (D25): slice with \
                 `s[a..b]` (or the recoverable `s.get(a..b)`), read bytes via \
                 `s.bytes()`, or use `find` — it returns byte offsets.",
            ),
        );
        Ok(self.error_ty())
    }

    /// Every endpoint of a subscript-position range types as `int`;
    /// `^n` checks its inner expression; open ends check nothing —
    /// the byte-offset slice surface, shared by `str` and `List`
    /// (s128, #171).
    fn check_slice_endpoints(&mut self, rn: &GreenNode, what: &str) -> R<()> {
        let int_ = self.lo.table.prim(Prim::Int);
        let d = RangeExpr::cast(rn).expect("kind");
        for ep in d.endpoints() {
            let inner = if ep.kind == SyntaxKind::FromEndExpr {
                FromEndExpr::cast(ep).and_then(|f| f.expr())
            } else {
                Some(ep)
            };
            if let Some(x) = inner {
                let exp = Expect {
                    ty: int_,
                    reason: Reason::ArgOfCall {
                        callee: what.to_string(),
                        index: 0,
                    },
                    because: None,
                };
                self.check_expr(x, &exp)?;
            }
        }
        Ok(())
    }

    /// The single index argument of a container `e[…]`, checked
    /// against the expected index type. The X1 `mut` marker
    /// (`pool[mut h]`) is legal surface; the exclusivity behind it is
    /// wolf_mem's. Type-only arguments (`channel[region]` shapes) are
    /// not indexing and refuse.
    fn check_index_arg(&mut self, args: Option<ArgList<'_>>, want: TyId, what: &str) -> R<()> {
        let arg_nodes: Vec<_> = args.into_iter().flat_map(|a| a.args()).collect();
        for (i, a) in arg_nodes.iter().enumerate() {
            let Some(v) = Arg::value(*a) else { continue };
            if is_type_kind(v.kind) {
                return Err(NotYet {
                    construct: "type arguments in bracket position",
                    span: v.span,
                });
            }
            if i == 0 && arg_nodes.len() == 1 {
                let exp = Expect {
                    ty: want,
                    reason: Reason::ArgOfCall {
                        callee: what.to_string(),
                        index: 0,
                    },
                    because: None,
                };
                self.check_expr(v, &exp)?;
            } else {
                self.synth_expr(v)?;
            }
        }
        Ok(())
    }

    /// `List[int]()` / `Pool[Node]()` — the container constructors.
    /// Zero value arguments; the bracket carries one type
    /// argument. Recorded as a ctor call so the memory checker sites
    /// the container's allocation ([mem.region.create.3]).
    fn call_container_ctor(
        &mut self,
        name: &str,
        b: BracketApply<'_>,
        e: &GreenNode,
        args: Option<ArgList<'_>>,
    ) -> R<TyId> {
        let ty_nodes: Vec<_> = b
            .args()
            .into_iter()
            .flat_map(|a| a.args())
            .filter_map(Arg::value)
            .collect();
        // wolf-lang#324 (`[type.map]`): `Map[K, V]()` carries two type
        // arguments; the key is checked where it is spelled (E0418).
        let mut map_key: Option<(TyId, Span)> = None;
        let elem = match (name, ty_nodes.as_slice()) {
            ("Map", [k, v]) => {
                let kt = self.container_type_arg(k, name)?;
                let vt = self.container_type_arg(v, name)?;
                if matches!(self.kind_of(kt), TyKind::Error)
                    || matches!(self.kind_of(vt), TyKind::Error)
                {
                    if let Some(a) = args {
                        self.synth_args_loosely(a)?;
                    }
                    return Ok(self.error_ty());
                }
                map_key = Some((kt, k.span));
                vt
            }
            (_, [one]) if name != "Map" => {
                let t = self.container_type_arg(one, name)?;
                if matches!(self.kind_of(t), TyKind::Error) {
                    if let Some(a) = args {
                        self.synth_args_loosely(a)?;
                    }
                    return Ok(self.error_ty());
                }
                t
            }
            _ => {
                return Err(NotYet {
                    construct: "a prelude container with this type-argument count",
                    span: e.span,
                });
            }
        };
        if let Some((kt, kspan)) = map_key
            && !crate::types::map_key_admitted(&self.kind_of(kt))
        {
            let shown = self.show(kt);
            let nominal = matches!(self.kind_of(kt), TyKind::Nominal { .. });
            let d = crate::sig::map_key_refusal(&shown, nominal, kspan);
            self.diags.push(d);
        }
        let arg_nodes: Vec<_> = args.into_iter().flat_map(|a| a.args()).collect();
        if !arg_nodes.is_empty() {
            self.wrong_arg_count(name, e.span, None, 0, arg_nodes.len());
            if let Some(a) = args {
                self.synth_args_loosely(a)?;
            }
        }
        self.calls.push((
            e.span,
            CallSig {
                callee: name.to_string(),
                decl_span: None,
                has_self: false,
                ctor: true,
                params: Vec::new(),
                c_call: false,
                variadic: false,
            },
        ));
        Ok(match name {
            "List" => self.lo.table.intern(TyKind::List(elem)),
            "Map" => {
                let (kt, _) = map_key.expect("a Map ctor carries its key");
                self.lo.table.intern(TyKind::Map(kt, elem))
            }
            _ => self.lo.table.intern(TyKind::Pool(elem)),
        })
    }

    /// A bracket argument read as a *type* (`e[…]` is one
    /// postfix shape, so `Pool[Node]`'s element parses as an
    /// expression — sema decides). Type-kind nodes lower directly
    /// (`List[handle Node]`); a bare path resolves as a type head
    /// (prims, generics, named items). Anything else: not a type.
    fn type_from_bracket_arg(&mut self, node: &GreenNode) -> Option<TyId> {
        self.bracket_type_arg(node).ok()
    }

    /// Only container constructors claim E0301 here; other consumers keep
    /// their existing diagnostics/refusals for bracket expressions.
    fn container_type_arg(&mut self, node: &GreenNode, container: &str) -> R<TyId> {
        match self.bracket_type_arg(node) {
            Ok(t) => Ok(t),
            Err(BracketTypeError::Declined(nyc)) => Err(nyc),
            Err(BracketTypeError::Unresolved { name, span }) => {
                self.diags.push(
                    Diagnostic::error(codes::E0301, span, format!("nothing named `{name}` is in scope"))
                        .with_label("not found")
                        .with_note(format!("`{container}[…]` is generic application here; each argument must name a type — import and qualify the type you mean")),
                );
                Ok(self.error_ty())
            }
        }
    }

    /// A type-head miss is not a scope miss when the name denotes a
    /// value, an unloaded std stub, or a builtin whose type form is not
    /// admitted here. Keep those genuine declines out of E0301.
    fn bracket_type_name_known(&self, name: &str) -> bool {
        prelude::in_prelude(name)
            || prelude::is_builtin_type(name)
            || self.generics.iter().any(|g| g == name)
            || bindings_for(self.pkg(), self.module, self.file)
                .iter()
                .any(|b| b.name == name)
            || self.pkg().tables[self.module].get(name).is_some()
    }

    fn bracket_type_arg(&mut self, node: &GreenNode) -> Result<TyId, BracketTypeError> {
        let decline = |construct| {
            BracketTypeError::Declined(NotYet {
                construct,
                span: node.span,
            })
        };
        let ambiguous = || decline("an ambiguous expression in a type-argument bracket");
        if is_type_kind(node.kind) {
            return Ok(self.lower_ty(node));
        }
        // Brackets are expression-shaped: `*u8` parses as a prefix
        // expression here, but at a generic type argument it names a
        // raw-pointer type. Resolve the pointee as a type, never a value.
        if let Some(prefix) = PrefixExpr::cast(node)
            && prefix.op().is_some_and(|op| op.kind == SyntaxKind::Star)
        {
            let pointee = prefix.operand().ok_or_else(ambiguous)?;
            let pointee = self.bracket_type_arg(pointee)?;
            return Ok(self.lo.table.intern(TyKind::Ptr(pointee)));
        }
        // A nested builtin instantiation (`channel[List[int]]`): the
        // element spells as an expression, so the bracket shape
        // recurses here.
        if node.kind == SyntaxKind::BracketApply {
            let b = BracketApply::cast(node).ok_or_else(ambiguous)?;
            let head = b.callee().ok_or_else(ambiguous)?;
            let t = PathExpr::cast(head)
                .ok_or_else(ambiguous)?
                .ident()
                .ok_or_else(ambiguous)?;
            let name = self.text(t.span);
            if self.lookup_local(&name).is_some() {
                return Err(decline("a value-bound head in a type-argument bracket"));
            }
            if !self.bracket_type_name_known(&name)
                && matches!(
                    self.lo
                        .resolve_type_head(self.module, self.file, &[(name.clone(), t.span)]),
                    crate::sig::TypeHead::Unknown
                )
            {
                return Err(BracketTypeError::Unresolved { name, span: t.span });
            }
            let inner: Vec<_> = b
                .args()
                .into_iter()
                .flat_map(|a| a.args())
                .filter_map(Arg::value)
                .collect();
            if name == "Map"
                && let [k, v] = inner.as_slice()
            {
                let kt = self.bracket_type_arg(k)?;
                let vt = self.bracket_type_arg(v)?;
                if !crate::types::map_key_admitted(&self.kind_of(kt)) {
                    let shown = self.show(kt);
                    let nominal = matches!(self.kind_of(kt), TyKind::Nominal { .. });
                    let d = crate::sig::map_key_refusal(&shown, nominal, k.span);
                    self.diags.push(d);
                }
                return Ok(self.lo.table.intern(TyKind::Map(kt, vt)));
            }
            let [one] = inner.as_slice() else {
                return Err(decline(
                    "a nested type application with this argument count",
                ));
            };
            let elem = self.bracket_type_arg(one)?;
            return match name.as_str() {
                "List" => Ok(self.lo.table.intern(TyKind::List(elem))),
                "Pool" => Ok(self.lo.table.intern(TyKind::Pool(elem))),
                "channel" => Ok(self.lo.table.intern(TyKind::Chan(elem))),
                // `wrapping[uN]` in element position (#132): the one
                // builtin type constructor, validated exactly as the
                // type-position lowering validates it (integer prims
                // only) — `List[wrapping[u64]]` is `List` of a fixed
                // 8-byte scalar, no generic-data machinery involved.
                "wrapping"
                    if matches!(
                        self.lo.table.kind(elem),
                        TyKind::Prim(p) if p.is_integer()
                    ) =>
                {
                    Ok(self.lo.table.intern(TyKind::Wrapping(elem)))
                }
                _ => Err(decline(
                    "a nested type application outside the builtin type constructors",
                )),
            };
        }
        // A qualified element (`List[geo.Point]`, #140): an imported
        // nominal in element position spells as a member expression
        // (brackets hold expressions), so read the `mod.Type`
        // shape as the two-segment type head it is. An imported struct
        // has the same layout as a local one; the container must not
        // care where its element type was declared.
        if node.kind == SyntaxKind::MemberExpr {
            let m = MemberExpr::cast(node).ok_or_else(ambiguous)?;
            let bt = PathExpr::cast(m.base().ok_or_else(ambiguous)?)
                .ok_or_else(ambiguous)?
                .ident()
                .ok_or_else(ambiguous)?;
            let bname = self.text(bt.span);
            if self.lookup_local(&bname).is_some() {
                return Err(decline("a value-bound head in a qualified type argument"));
            }
            let mt = m.member().ok_or_else(ambiguous)?;
            let mname = self.text(mt.span);
            return match self.lo.resolve_type_head(
                self.module,
                self.file,
                &[(bname.clone(), bt.span), (mname.clone(), mt.span)],
            ) {
                crate::sig::TypeHead::Item { module, name } => {
                    if self.pkg().tables[module].get(&name).is_none() {
                        return Err(BracketTypeError::Unresolved {
                            name: format!("{bname}.{mname}"),
                            span: node.span,
                        });
                    }
                    Ok(self.lo.named_item_type(module, &name, self.file, node))
                }
                crate::sig::TypeHead::Poisoned => Ok(self.error_ty()),
                crate::sig::TypeHead::Unknown if self.bracket_type_name_known(&bname) => Err(
                    decline("a qualified type argument without a loaded type definition"),
                ),
                crate::sig::TypeHead::Unknown => Err(BracketTypeError::Unresolved {
                    name: format!("{bname}.{mname}"),
                    span: node.span,
                }),
            };
        }
        // A tuple element (`List[(str, int)]()`, wolf-lang#349): brackets
        // hold expressions, so the element type `(str, int)` parses
        // as a tuple EXPRESSION of type heads. Each element reads as a
        // bracket argument in its own right; a parenthesized single head
        // is that head.
        if node.kind == SyntaxKind::ParenExpr {
            let inner = ParenExpr::cast(node)
                .ok_or_else(ambiguous)?
                .expr()
                .ok_or_else(ambiguous)?;
            return self.bracket_type_arg(inner);
        }
        if node.kind == SyntaxKind::TupleExpr {
            let elems: Vec<&GreenNode> = TupleExpr::cast(node)
                .ok_or_else(ambiguous)?
                .elems()
                .collect();
            let mut tys = Vec::with_capacity(elems.len());
            for el in elems {
                tys.push(self.bracket_type_arg(el)?);
            }
            return Ok(self.lo.table.intern(TyKind::Tuple(tys)));
        }
        if node.kind != SyntaxKind::PathExpr {
            return Err(decline("a non-type expression in a type-argument bracket"));
        }
        let t = PathExpr::cast(node)
            .ok_or_else(ambiguous)?
            .ident()
            .ok_or_else(ambiguous)?;
        let name = self.text(t.span);
        if self.lookup_local(&name).is_some() {
            return Err(decline("a value-bound name in a type-argument bracket"));
        }
        if let Some(p) = Prim::from_name(&name) {
            return Ok(self.lo.table.prim(p));
        }
        if self.generics.contains(&name) {
            return Ok(self.lo.table.intern(TyKind::Rigid(name)));
        }
        match self
            .lo
            .resolve_type_head(self.module, self.file, &[(name.clone(), t.span)])
        {
            crate::sig::TypeHead::Item { module, name } => {
                Ok(self.lo.named_item_type(module, &name, self.file, node))
            }
            crate::sig::TypeHead::Poisoned => Ok(self.error_ty()),
            crate::sig::TypeHead::Unknown if name == "VaList" => {
                if let Some(d) = crate::attrs::variadic_target_diagnostic(
                    &crate::attrs::build_target(),
                    node.span,
                ) {
                    self.diags.push(d);
                }
                Ok(self.lo.table.intern(TyKind::VaList))
            }
            crate::sig::TypeHead::Unknown if self.bracket_type_name_known(&name) => Err(decline(
                "a known name without an admitted type-argument form",
            )),
            crate::sig::TypeHead::Unknown => {
                Err(BracketTypeError::Unresolved { name, span: t.span })
            }
        }
    }

    /// Methods on the Tier-2 builtins: `shared`/`weak` cells
    /// ([mem.shared.rc]) and the prelude containers. Typed stubs —
    /// exactly the surface the memory corpus rests on; the real std
    /// API (capacity, iteration adapters) is `01ab40c`'s. Receivers carry
    /// their honest X1 modes (#6): the mutators (`push`, `reserve`,
    /// `init`, `remove`) take `mut self`, so call sites spell
    /// `(mut xs).push(v)`; the readers stay bare.
    #[allow(clippy::too_many_arguments)]
    fn tier2_method_call(
        &mut self,
        base: &GreenNode,
        recv_ty: TyId,
        recv_mode: Option<wolf_ast::ParamMode>,
        member_span: Span,
        mname: &str,
        e: &GreenNode,
        args: Option<ArgList<'_>>,
    ) -> R<TyId> {
        let p = |name: &str, ty: TyId| ParamSig {
            name: name.to_string(),
            ty,
            span: member_span,
            mode: None,
            view: None,
            store: false,
        };
        // `mut self` — the mutating receivers.
        let pm = |name: &str, ty: TyId| ParamSig {
            name: name.to_string(),
            ty,
            span: member_span,
            mode: Some(wolf_ast::ParamMode::Mut),
            view: None,
            store: false,
        };
        // wolf-lang#385, ruled option 3: a builtin container STORE
        // keeps its argument inside the receiver. The parameter stays
        // `read` — a plain element is COPIED in, so the caller keeps
        // its value ([mem.region.edge.elem]) — and the call site may
        // additionally spell `take` to move the element instead. The
        // `store` flag is what makes that `take` legal rather than
        // E1007; `copy` needs no flag, it is an ordinary read.
        let ps = |name: &str, ty: TyId| ParamSig {
            name: name.to_string(),
            ty,
            span: member_span,
            mode: None,
            view: None,
            store: true,
        };
        // wolf-lang#409 — `[conc.task.par]`: the one builtin combinator.
        if mname == "par"
            && let TyKind::List(elem) = self.kind_of(recv_ty)
        {
            return self.list_par_call(base, recv_ty, elem, recv_mode, member_span, e, args);
        }
        let (params, ret) = match (self.kind_of(recv_ty), mname) {
            // `[mem.shared.rc.1]` clones share ownership — the dup site.
            (TyKind::Shared(t), "clone") => {
                let r = self.lo.table.intern(TyKind::Shared(t));
                (vec![p("self", recv_ty)], r)
            }
            (TyKind::Shared(t), "downgrade") => {
                let r = self.lo.table.intern(TyKind::Weak(t));
                (vec![p("self", recv_ty)], r)
            }
            // `[mem.shared.rc.3]` upgrade is option-shaped: `T ! {gone}`
            // — the caller must handle the miss (`else`, `?`, `match`).
            (TyKind::Weak(t), "upgrade") => {
                let row = self
                    .lo
                    .table
                    .row(vec![("gone".to_string(), Vec::new())], None);
                let r = self.lo.table.intern(TyKind::ErrUnion(t, row));
                (vec![p("self", recv_ty)], r)
            }
            (TyKind::List(t), "push") => {
                let u = self.lo.table.unit();
                (vec![pm("self", recv_ty), ps("value", t)], u)
            }
            // `01ab40c` — List method depth: the recoverable element reads
            // (`{none}` rows — absence is a row, not
            // a sentinel or a trap), the emptiness probe, and the
            // drain/clear mutators.
            (TyKind::List(t), "pop") => {
                let row = self
                    .lo
                    .table
                    .row(vec![("none".to_string(), Vec::new())], None);
                let r = self.lo.table.intern(TyKind::ErrUnion(t, row));
                (vec![pm("self", recv_ty)], r)
            }
            (TyKind::List(t), "get") => {
                // W0317 (a kindness): `.get` is origin-free, so a
                // literal index fed to it inside a 1-origin scope is
                // usually a subscript habit carried over, off by one.
                if self.sigs.origins.origin_at(e.span) == 1
                    && let Some(arg) = args
                        .into_iter()
                        .flat_map(|l| l.args())
                        .find_map(wolf_ast::Arg::value)
                    && arg.kind == SyntaxKind::LiteralExpr
                    && arg.child_token(SyntaxKind::Int).is_some()
                {
                    self.diags.push(
                        Diagnostic::warning(
                            codes::W0317,
                            arg.span,
                            "`.get` counts from 0, even inside this `index(1)` scope",
                        )
                        .with_label("a 0-based index")
                        .with_note(
                            "the origin marker shifts subscripts (`xs[i]`) but never \
                             method arguments — `xs[1]` and `xs.get(1)` name different \
                             elements here. Use the subscript form, or spell the \
                             0-based index deliberately.",
                        ),
                    );
                }
                let int_ = self.lo.table.prim(Prim::Int);
                let row = self
                    .lo
                    .table
                    .row(vec![("none".to_string(), Vec::new())], None);
                let r = self.lo.table.intern(TyKind::ErrUnion(t, row));
                (vec![p("self", recv_ty), p("index", int_)], r)
            }
            (TyKind::List(t), "first" | "last") => {
                let row = self
                    .lo
                    .table
                    .row(vec![("none".to_string(), Vec::new())], None);
                let r = self.lo.table.intern(TyKind::ErrUnion(t, row));
                (vec![p("self", recv_ty)], r)
            }
            (TyKind::List(_), "is_empty") => {
                let b = self.lo.table.prim(Prim::Bool);
                (vec![p("self", recv_ty)], b)
            }
            (TyKind::List(_), "count") => {
                let int_ = self.lo.table.prim(Prim::Int);
                (vec![p("self", recv_ty)], int_)
            }
            (TyKind::List(_), "clear") => {
                let u = self.lo.table.unit();
                (vec![pm("self", recv_ty)], u)
            }
            // wolf-lang#859 (wolf-lang#844, #821; `[type.list.reserve]`,
            // `[type.list.reset]`): the capacity hint and the emptying
            // that keeps the buffer — both on a `mut` receiver, both
            // unit-valued.
            (TyKind::List(_), "reserve") => {
                let u = self.lo.table.unit();
                let int_ = self.lo.table.prim(Prim::Int);
                (vec![pm("self", recv_ty), p("n", int_)], u)
            }
            (TyKind::List(_), "reset") => {
                let u = self.lo.table.unit();
                (vec![pm("self", recv_ty)], u)
            }
            // wolf-lang#1377 (`[mem.list.copy-within]`): the range copy
            // inside one list — a `mut` receiver, a `range[int]` source
            // and an `int` destination, unit-valued. The element class
            // (reaches no storage) is wolf_mem's E1017.
            (TyKind::List(_), crate::prelude::LIST_COPY_WITHIN) => {
                let u = self.lo.table.unit();
                let int_ = self.lo.table.prim(Prim::Int);
                let src = self.lo.table.intern(TyKind::Range(int_));
                (vec![pm("self", recv_ty), p("src", src), p("to", int_)], u)
            }
            // wolf-lang#324 — the `Map` surface (`[type.map]`): the entry
            // count, the emptiness probe, the drain, and `pairs()` —
            // every entry as a `(K, V)` tuple in the map's iteration
            // order (insertion order on both machines, unspecified by
            // the clause), the one door std's key functions walk
            // through. `has`/`get`/`get_or`/`tally` are std.map's,
            // written over `pairs()` and the index; `remove` is a
            // builtin since wolf-lang#401 (#344).
            (TyKind::Map(..), "len" | "count") => {
                let int_ = self.lo.table.prim(Prim::Int);
                (vec![p("self", recv_ty)], int_)
            }
            (TyKind::Map(..), "is_empty") => {
                let b = self.lo.table.prim(Prim::Bool);
                (vec![p("self", recv_ty)], b)
            }
            (TyKind::Map(..), "clear") => {
                let u = self.lo.table.unit();
                (vec![pm("self", recv_ty)], u)
            }
            // wolf-lang#401 (#344): the key erase — `V ! {none}`, the shape
            // `[mem.map.absent]` gives the read: the erased value, or the
            // row when the key was absent (the map unchanged).
            (TyKind::Map(k, v), "remove") => {
                let row = self
                    .lo
                    .table
                    .row(vec![("none".to_string(), Vec::new())], None);
                let r = self.lo.table.intern(TyKind::ErrUnion(v, row));
                (vec![pm("self", recv_ty), p("key", k)], r)
            }
            (TyKind::Map(k, v), "pairs") => {
                let pair = self.lo.table.intern(TyKind::Tuple(vec![k, v]));
                let r = self.lo.table.intern(TyKind::List(pair));
                (vec![p("self", recv_ty)], r)
            }
            // `01ab40c` — Pool observability (the wolf-lang#11 gap: no
            // length, no liveness probe): `len`/`is_empty` count live
            // slots; `alive` is the non-trapping handle probe.
            (TyKind::Pool(_), "len") => {
                let int_ = self.lo.table.prim(Prim::Int);
                (vec![p("self", recv_ty)], int_)
            }
            (TyKind::Pool(_), "is_empty") => {
                let b = self.lo.table.prim(Prim::Bool);
                (vec![p("self", recv_ty)], b)
            }
            (TyKind::Pool(t), "alive") => {
                let h = self.lo.table.intern(TyKind::Handle(t));
                let b = self.lo.table.prim(Prim::Bool);
                (vec![p("self", recv_ty), p("handle", h)], b)
            }
            // `[mem.shared.handle.1]` two-phase: reserve yields the
            // handle, init fills the slot. No null handles exist.
            (TyKind::Pool(t), "reserve") => {
                let r = self.lo.table.intern(TyKind::Handle(t));
                (vec![pm("self", recv_ty)], r)
            }
            (TyKind::Pool(t), "init") => {
                let h = self.lo.table.intern(TyKind::Handle(t));
                let u = self.lo.table.unit();
                (vec![pm("self", recv_ty), p("handle", h), ps("value", t)], u)
            }
            (TyKind::Pool(t), "remove") => {
                let h = self.lo.table.intern(TyKind::Handle(t));
                let u = self.lo.table.unit();
                (vec![pm("self", recv_ty), p("handle", h)], u)
            }
            // wolf-lang#442 (the accessor set on wolf-lang#11): `has` is
            // `alive` under the name every other container uses for
            // the same question, and `clear` empties the pool —
            // bumping every generation, so every handle it ever
            // issued is stale afterwards.
            //
            // The pool's `capacity` and its iteration are NOT here. A
            // `capacity` a program can read is a promise about a
            // growth policy, and the two lanes would have to agree on
            // one; the report carries that as a proposal rather than
            // a silent coupling between the interpreter and the
            // runtime.
            (TyKind::Pool(t), "has") => {
                let h = self.lo.table.intern(TyKind::Handle(t));
                let b = self.lo.table.prim(Prim::Bool);
                (vec![p("self", recv_ty), p("handle", h)], b)
            }
            (TyKind::Pool(_), "clear") => {
                let u = self.lo.table.unit();
                (vec![pm("self", recv_ty)], u)
            }
            _ => {
                // `[type.method.resolve]` step (2): the home module.
                if let Some(r) =
                    self.home_method_call(base, recv_ty, recv_mode, member_span, mname, e, args)
                {
                    return r;
                }
                if matches!(self.kind_of(recv_ty), TyKind::List(_) | TyKind::Map(..)) {
                    return self.home_miss(recv_ty, member_span, mname, args);
                }
                // `Shared`/`Weak`/`Pool` have no home module: a method
                // outside their builtin set is the unknown method it is.
                self.report_unknown_method(recv_ty, member_span, mname);
                if let Some(a) = args {
                    self.synth_args_loosely(a)?;
                }
                return Ok(self.error_ty());
            }
        };
        self.dispatch.push((
            e.span,
            Dispatch::Inherent {
                ty: self.show(recv_ty),
                method: mname.to_string(),
            },
        ));
        let sig = FnSig {
            params,
            ret,
            name_span: member_span,
            ret_span: None,
            row_span: None,
            generics: Vec::new(),
            comptime: false,
            trusted: None,
            consttime: None,
            membrane: None,
            variadic: false,
        };
        self.dispatch_method(
            mname,
            &sig,
            BTreeMap::new(),
            member_span,
            base,
            recv_ty,
            recv_mode,
            e,
            args,
        )
    }

    /// `xs.par(f)` (wolf-lang#409, `[conc.task.par]`): `f` is `fn(T) -> U` checked
    /// as a spawned closure's body — the spawn context is open while it
    /// checks, so a write to captured enclosing state is E1101 with the
    /// `par` as the spawn site (`[conc.task.par.capture]`). The value is
    /// `List[U]`, or `List[U] ! E` when `f` raises: the failure re-raises
    /// at the `par` as a row the caller handles (`[conc.task.par.fail]`),
    /// never into the enclosing function's row behind its back.
    #[allow(clippy::too_many_arguments)]
    fn list_par_call(
        &mut self,
        base: &GreenNode,
        recv_ty: TyId,
        elem: TyId,
        recv_mode: Option<wolf_ast::ParamMode>,
        member_span: Span,
        e: &GreenNode,
        args: Option<ArgList<'_>>,
    ) -> R<TyId> {
        let u = self.fresh(NumKind::Any, e.span);
        let fty = self.lo.table.intern(TyKind::Fn(vec![elem], u));
        let ret = self.lo.table.intern(TyKind::List(u));
        let param = |name: &str, ty: TyId| ParamSig {
            name: name.to_string(),
            ty,
            span: member_span,
            mode: None,
            view: None,
            // Neither the receiver nor `f` is stored into a container
            // (wolf-lang#410's store flag): `par` reads both.
            store: false,
        };
        let sig = FnSig {
            params: vec![param("self", recv_ty), param("f", fty)],
            ret,
            name_span: member_span,
            ret_span: None,
            row_span: None,
            generics: Vec::new(),
            comptime: false,
            trusted: None,
            consttime: None,
            membrane: None,
            variadic: false,
        };
        self.dispatch.push((
            e.span,
            Dispatch::Inherent {
                ty: self.show(recv_ty),
                method: "par".to_string(),
            },
        ));
        let saved = self.spawn_ctx;
        self.spawn_ctx = Some((self.scopes.len(), e.span));
        self.last_closure_row.clear();
        let out = self.dispatch_method(
            "par",
            &sig,
            BTreeMap::new(),
            member_span,
            base,
            recv_ty,
            recv_mode,
            e,
            args,
        );
        self.spawn_ctx = saved;
        let raised = std::mem::take(&mut self.last_closure_row);
        out?;
        let got = self.normalize(u);
        let (ok, row) = match self.kind_of(got) {
            TyKind::ErrUnion(ok, row) => (ok, Some(row)),
            _ if !raised.is_empty() => (got, Some(self.lo.table.row(raised, None))),
            _ => (got, None),
        };
        let list = self.lo.table.intern(TyKind::List(ok));
        Ok(match row {
            Some(r) => self.lo.table.intern(TyKind::ErrUnion(list, r)),
            None => list,
        })
    }

    /// Methods on the conc builtins (spec 03): the channel operations
    /// and the scope handle's `spawn`. Typed stubs exactly like the
    /// Tier-2 containers'. `send` and `recv` are both row-shaped over
    /// `{closed, cancelled}` ([conc.chan.close]; `send` since wolf-lang#288,
    /// wolf-lang#275 — it was `()` while the clause said otherwise,
    /// and the fix waited on `[type.unit]`). `Mutex` deliberately
    /// carries no methods: acquisition is the `when` construct
    /// ([conc.when.order]).
    #[allow(clippy::too_many_arguments)]
    fn conc_method_call(
        &mut self,
        base: &GreenNode,
        recv_ty: TyId,
        recv_mode: Option<wolf_ast::ParamMode>,
        member_span: Span,
        mname: &str,
        e: &GreenNode,
        args: Option<ArgList<'_>>,
    ) -> R<TyId> {
        let p = |name: &str, ty: TyId| ParamSig {
            name: name.to_string(),
            ty,
            span: member_span,
            mode: None,
            view: None,
            store: false,
        };
        let (params, ret) = match (self.kind_of(recv_ty), mname) {
            // `[conc.mm.hb.chan]` — the k-th send pairs the k-th
            // receive; sends block on a full buffer ([conc.chan.buf]).
            // `[conc.chan.close]` — a send after close returns the
            // `closed` error value, and a send blocked on a full
            // buffer is a blocking point, so cancellation surfaces
            // there too ([conc.cancel.points]): `() ! {closed,
            // cancelled}`, the receive row over a unit payload. In a
            // unit context the value is `[type.unit.discard]`'s warned
            // discard (W0601), never a mismatch.
            (TyKind::Chan(t), "send") => {
                let u = self.lo.table.unit();
                let row = self.lo.table.row(
                    vec![
                        ("closed".to_string(), Vec::new()),
                        ("cancelled".to_string(), Vec::new()),
                    ],
                    None,
                );
                let r = self.lo.table.intern(TyKind::ErrUnion(u, row));
                (vec![p("self", recv_ty), p("value", t)], r)
            }
            // `[conc.chan.close]` — receives on a drained-closed
            // channel return the closed error value, so `recv` is
            // row-shaped: handle it with `else`, `?`, or `match`.
            // `cancelled` joined the row in `8f49989` ([conc.cancel.points]:
            // cancellation surfaces as an error VALUE at blocking
            // points — recv is one).
            (TyKind::Chan(t), "recv") => {
                let row = self.lo.table.row(
                    vec![
                        ("closed".to_string(), Vec::new()),
                        ("cancelled".to_string(), Vec::new()),
                    ],
                    None,
                );
                let r = self.lo.table.intern(TyKind::ErrUnion(t, row));
                (vec![p("self", recv_ty)], r)
            }
            (TyKind::Chan(_), "close") => {
                let u = self.lo.table.unit();
                (vec![p("self", recv_ty)], u)
            }
            // `[conc.task.spawn]` — the task closure takes no
            // parameters (values arrive through captures or
            // channels) and its result flows through the join.
            (TyKind::TaskScope, "spawn") => {
                let ret_v = self.fresh(NumKind::Any, e.span);
                let task = self.lo.table.intern(TyKind::Fn(Vec::new(), ret_v));
                let u = self.lo.table.unit();
                (vec![p("self", recv_ty), p("task", task)], u)
            }
            // ---- the proc surface (`8f49989`; [conc.proc.model]) ----
            // `monitor` delivers exit REASONS over an ordinary channel
            // ([conc.proc.2]); `kill`/`cancel` are the two teardown
            // verbs (the signature distinction); `link` couples
            // fates per pair ([conc.proc.link.pair]).
            (TyKind::Proc(_), "monitor") => {
                let reason = self.lo.table.intern(TyKind::ExitReason);
                let ch = self.lo.table.intern(TyKind::Chan(reason));
                (vec![p("self", recv_ty)], ch)
            }
            (TyKind::Proc(_), "kill" | "cancel") => {
                let u = self.lo.table.unit();
                (vec![p("self", recv_ty)], u)
            }
            // wolf-lang#430, wolf-lang#110 as BACKLOG B21 ruled it: the proc
            // TALKS BACK by a typed result the supervisor collects at
            // the join. `p.join()` blocks until the proc exits and
            // answers `T ! {error, killed, cancelled, fault}` — the ok
            // half is `[conc.proc.exit]`'s `normal(value)` read as a
            // value, the row is the four abnormal classes read as
            // tags. Before this a proc could report only its exit
            // CLASS and its stdout, which is why `corpus/procs.lu`
            // spawned every proc arg-less.
            //
            // The row is payload-free at v0, exactly as `recv`'s is:
            // `error(tag)`'s tag rides the monitor channel's reason
            // word, and a row payload here would be the only place in
            // the conc surface that carries one (`dae8ea0`'s work). A
            // caller that needs the tag still has `monitor`.
            (TyKind::Proc(val), "join") => {
                let row = self.lo.table.row(
                    vec![
                        ("error".to_string(), Vec::new()),
                        ("killed".to_string(), Vec::new()),
                        ("cancelled".to_string(), Vec::new()),
                        ("fault".to_string(), Vec::new()),
                    ],
                    None,
                );
                let r = self.lo.table.intern(TyKind::ErrUnion(val, row));
                (vec![p("self", recv_ty)], r)
            }
            // Two spellings, one clause: `a.link(b)` names the
            // partner, and `w.link()` is `w.link(<the calling task's
            // proc>)` — `[conc.proc.link.pair]`'s own words, which
            // `[conc.proc.root]` then reads for `main` (the root
            // domain). `wolf_rt::task::proc::link` has always taken
            // the one-arg form (partner id 0); sema learns it here
            // (#153, the book's ch15 row).
            (TyKind::Proc(_), "link") => {
                let u = self.lo.table.unit();
                let n = args.into_iter().flat_map(|l| l.args()).count();
                if n == 0 {
                    (vec![p("self", recv_ty)], u)
                } else {
                    // A link couples FATES, not results: the partner
                    // may complete any type, so the parameter is
                    // `Proc[_]` over a fresh variable rather than a
                    // second `Proc[T]` that would force both procs to
                    // agree on a completion type they never share.
                    let any = self.fresh(NumKind::Any, e.span);
                    let other = self.lo.table.intern(TyKind::Proc(any));
                    (vec![p("self", recv_ty), p("other", other)], u)
                }
            }
            // `[conc.proc.exit]`'s closed set, observed as class
            // predicates on the reason value (values, never
            // unwinding). `is_fault()` reads the contained-trap class
            // (wolf-lang#204) and `is_alloc_contract()` its one named
            // kind — the region-cap breach the join matches on
            // (`[mem.region.cap.3]`, #187's budget discriminator).
            (
                TyKind::ExitReason,
                "is_normal" | "is_error" | "is_killed" | "is_cancelled" | "is_fault"
                | "is_alloc_contract",
            ) => {
                let b = self.lo.table.prim(Prim::Bool);
                (vec![p("self", recv_ty)], b)
            }
            _ => {
                return Err(NotYet {
                    construct: "this method on the conc surface (the std sync API)",
                    span: e.span,
                });
            }
        };
        self.dispatch.push((
            e.span,
            Dispatch::Inherent {
                ty: self.show(recv_ty),
                method: mname.to_string(),
            },
        ));
        let sig = FnSig {
            params,
            ret,
            name_span: member_span,
            ret_span: None,
            row_span: None,
            generics: Vec::new(),
            comptime: false,
            trusted: None,
            consttime: None,
            membrane: None,
            variadic: false,
        };
        // E1101 rides on `spawn`'s argument: while the task closure
        // checks, assignments to bindings below this depth are
        // capture writes ([conc.task.spawn]).
        let is_spawn = mname == "spawn" && matches!(self.kind_of(recv_ty), TyKind::TaskScope);
        let saved = self.spawn_ctx;
        if is_spawn {
            self.spawn_ctx = Some((self.scopes.len(), e.span));
            // `8f49989` handoff: collect what the task closure captures
            // while its body resolves (note_capture records every
            // local resolving below this depth).
            self.capture_frames.push(CaptureFrame {
                limit: self.scopes.len(),
                caps: Vec::new(),
            });
            self.last_closure_row.clear();
        }
        let out = self.dispatch_method(
            mname,
            &sig,
            BTreeMap::new(),
            member_span,
            base,
            recv_ty,
            recv_mode,
            e,
            args,
        );
        if is_spawn {
            self.spawn_ctx = saved;
            let frame = self.capture_frames.pop().expect("spawn capture frame");
            let caps = frame
                .caps
                .into_iter()
                .map(|(name, ty)| TaskCapture { name, ty })
                .collect();
            self.task_captures.push((e.span, caps));
            // The scope re-raise ([conc.task.fail]): a fallible task
            // closure's row propagates into the enclosing function's
            // row at the spawn — the same width check as `?`, because
            // the failure re-raises at the scope exit, after the join.
            let raised = std::mem::take(&mut self.last_closure_row);
            if !raised.is_empty() && out.is_ok() {
                let row = self.lo.table.row(raised, None);
                match self.caller_row() {
                    Some(crow) => {
                        let because = self.ret.as_ref().map(|(_, _, b)| *b);
                        self.require_row_widening(e.span, row, crow, because);
                    }
                    None => self.report_nonfallible_try(e.span, row),
                }
            }
        }
        out
    }

    /// `01ab40c` — the builtin `str` method surface. Typed stubs
    /// like the Tier-2 containers': `str` is an immutable two-word
    /// UTF-8 slice, so every receiver is a plain read and every
    /// offset is a *byte* offset (the one honest currency).
    /// The load-bearing entry is `get`: `s.get(a..b) -> str ! {none}`
    /// — the recoverable slice, the boundary primitive wolf-std's
    /// filings named (wolf-lang#17): the row-shaped twin of the
    /// checked `s[a..b]` fault, and the one primitive a library
    /// cannot write for itself (writing it needs itself). Misses —
    /// out-of-range or split-code-point offsets, absent needles —
    /// are `{none}` rows, never traps. The views (`bytes`, `split`,
    /// `words`, `lines`) type as materialized `List`s at v0; the
    /// zero-copy iterator views arrive with the trait protocol's
    /// builtin adoption (tracked in the `01ab40c` ledger). `chars()`
    /// (#17; typed `a900b8c`) yields the code points as
    /// `List[char]` — the scalar tier, one element per code point;
    /// `bytes()` stays the byte tier (`List[int]`), and a scalar's
    /// UTF-8 byte extent is still a function of its value, so the
    /// width walk survives the typing verbatim.
    #[allow(clippy::too_many_arguments)]
    fn str_method_call(
        &mut self,
        base: &GreenNode,
        recv_ty: TyId,
        recv_mode: Option<wolf_ast::ParamMode>,
        member_span: Span,
        mname: &str,
        e: &GreenNode,
        args: Option<ArgList<'_>>,
    ) -> R<TyId> {
        let p = |name: &str, ty: TyId| ParamSig {
            name: name.to_string(),
            ty,
            span: member_span,
            mode: None,
            view: None,
            store: false,
        };
        let str_ = self.lo.table.prim(Prim::Str);
        let int_ = self.lo.table.prim(Prim::Int);
        let bool_ = self.lo.table.prim(Prim::Bool);
        let none_of = |zelf: &mut Self, ok: TyId| {
            let row = zelf
                .lo
                .table
                .row(vec![("none".to_string(), Vec::new())], None);
            zelf.lo.table.intern(TyKind::ErrUnion(ok, row))
        };
        let (params, ret) = match mname {
            "is_empty" => (vec![p("self", recv_ty)], bool_),
            // The boundary primitive (the anti-landmine form).
            // Its range is a SLICE-position range: `^n` and open ends
            // resolve exactly as in `s[a..b]`, before the domain
            // question ([mem.str.get], #164).
            "get" => {
                for a in args.into_iter().flat_map(|l| l.args()) {
                    if let Some(v) = Arg::value(a)
                        && v.kind == SyntaxKind::RangeExpr
                    {
                        self.slice_pos_ranges.insert(v.span);
                    }
                }
                let r = self.lo.table.intern(TyKind::Range(int_));
                let ret = none_of(self, str_);
                (vec![p("self", recv_ty), p("range", r)], ret)
            }
            // The byte view (byte indexing is licensed on `bytes`;
            // `b[i]` rides List indexing). `List[byte]` since wolf-lang#236
            // (wolf-lang#231, the byte type's producer half): each element is
            // the octet itself, so a walk binds a `byte` and the
            // materialized list strides by 1.
            "bytes" => {
                let byte_ = self.lo.table.prim(Prim::Byte);
                let ret = self.lo.table.intern(TyKind::List(byte_));
                (vec![p("self", recv_ty)], ret)
            }
            // Code-point iteration ([mem.str.chars]; typed `a900b8c`):
            // `List[char]` — each element is the `char` primitive,
            // and its UTF-8 byte extent is a function of the
            // scalar value (1/2/3/4 by range), so the width walk
            // survives the typing unchanged (`c as int` names the
            // scalar when the arithmetic needs it).
            "chars" => {
                let char_ = self.lo.table.prim(Prim::Char);
                let ret = self.lo.table.intern(TyKind::List(char_));
                (vec![p("self", recv_ty)], ret)
            }
            "starts_with" | "ends_with" | "contains" => {
                (vec![p("self", recv_ty), p("needle", str_)], bool_)
            }
            // Byte offsets out; absence is a row, not a sentinel.
            "find" | "rfind" => {
                let ret = none_of(self, int_);
                (vec![p("self", recv_ty), p("needle", str_)], ret)
            }
            "count" => (vec![p("self", recv_ty), p("needle", str_)], int_),
            "split" => {
                let ret = self.lo.table.intern(TyKind::List(str_));
                (vec![p("self", recv_ty), p("sep", str_)], ret)
            }
            "words" | "lines" => {
                let ret = self.lo.table.intern(TyKind::List(str_));
                (vec![p("self", recv_ty)], ret)
            }
            "trim" | "trim_start" | "trim_end" | "lower" | "upper" => {
                (vec![p("self", recv_ty)], str_)
            }
            "strip_prefix" | "strip_suffix" => {
                let ret = none_of(self, str_);
                (vec![p("self", recv_ty), p("needle", str_)], ret)
            }
            "repeat" => (vec![p("self", recv_ty), p("count", int_)], str_),
            "replace" => (
                vec![p("self", recv_ty), p("from", str_), p("to", str_)],
                str_,
            ),
            // wolf-lang#269 (wolf-lang#263): `to_int() -> int ! {parse}` — the
            // parse the book's chapter 1 reaches for first
            // (`row.to_int() else 0`). Ruled by `[mem.str.to_int]`
            // (wolf-lang#272, #265): the surrounding `[mem.str.ws]` whitespace
            // is ignored, a sign is accepted, and anything else that
            // is not an optionally signed run of ASCII digits in
            // `int`'s range is the row, never a trap. The row is the
            // lowercase mark `parse` — `[mem.str.parse]` retired wolf-lang#269's
            // `NotAnInt`, the one CapCase payload-free mark on the
            // builtin surface (W0603's pact; the json family's `parse`
            // is the same condition) — and `to_int` is the family's
            // one method. Parsing is a method and not a cast (E0805).
            "to_int" => {
                let row = self
                    .lo
                    .table
                    .row(vec![("parse".to_string(), Vec::new())], None);
                let ret = self.lo.table.intern(TyKind::ErrUnion(int_, row));
                (vec![p("self", recv_ty)], ret)
            }
            _ => {
                // `[type.method.resolve]` step (2): `std.str`. Before
                // wolf-lang#409 this was a NotYet naming the method (#263); a
                // method outside the builtin set is std's now.
                if let Some(r) =
                    self.home_method_call(base, recv_ty, recv_mode, member_span, mname, e, args)
                {
                    return r;
                }
                return self.home_miss(recv_ty, member_span, mname, args);
            }
        };
        self.dispatch.push((
            e.span,
            Dispatch::Inherent {
                ty: self.show(recv_ty),
                method: mname.to_string(),
            },
        ));
        let sig = FnSig {
            params,
            ret,
            name_span: member_span,
            ret_span: None,
            row_span: None,
            generics: Vec::new(),
            comptime: false,
            trusted: None,
            consttime: None,
            membrane: None,
            variadic: false,
        };
        self.dispatch_method(
            mname,
            &sig,
            BTreeMap::new(),
            member_span,
            base,
            recv_ty,
            recv_mode,
            e,
            args,
        )
    }

    /// `[mem.unsafe.volatile.1]`: the pointees a volatile access may
    /// name — the eight fixed-width integers and `byte`, each exactly
    /// one machine access. `int`/`uint` (the platform's integer, not a
    /// width), `bool` (a restricted value set, T1), floats and
    /// aggregates are E1307.
    fn volatile_pointee(&self, t: TyId) -> bool {
        matches!(
            self.kind_of(t),
            TyKind::Prim(
                Prim::I8
                    | Prim::I16
                    | Prim::I32
                    | Prim::I64
                    | Prim::U8
                    | Prim::U16
                    | Prim::U32
                    | Prim::U64
                    | Prim::Byte
            )
        )
    }

    /// `[conc.mm.atomic.raw.1]`: the pointees an atomic operation may
    /// name — the eight fixed-width integers, each one indivisible
    /// machine operation with integer arithmetic. `int`/`uint` (the
    /// platform's integer, not a width), `byte` (no arithmetic),
    /// `bool` (T1), floats and aggregates are E1308.
    fn atomic_pointee(&self, t: TyId) -> bool {
        self.volatile_pointee(t) && !matches!(self.kind_of(t), TyKind::Prim(Prim::Byte))
    }

    /// wolf-lang#593 (`[conc.mm.atomic.order]`): read one order operand. The
    /// operand is a MARK, not an expression — `Order.<mark>` whatever
    /// else `Order` names here — so it is never synthesized; anything
    /// else in the slot is E1309. `None` after a reported error.
    fn order_operand(&mut self, v: &GreenNode, what: &str) -> Option<wolf_ast::atomic::Order> {
        use wolf_ast::atomic::{OrderOperand, order_operand};
        let marks = "`Order.relaxed`, `Order.acquire`, `Order.release`, `Order.acq_rel` \
                     or `Order.seq_cst`";
        match order_operand(v, |s| self.text(s)) {
            OrderOperand::Mark(o) => Some(o),
            OrderOperand::UnknownMark(sp) => {
                let got = self.text(sp);
                self.diags.push(
                    Diagnostic::error(codes::E1309, sp, format!("`Order` has no mark `{got}`"))
                        .with_label("not one of the five marks")
                        .with_note(format!("{what} is one of {marks} ([conc.mm.atomic.order])")),
                );
                None
            }
            OrderOperand::NotAMark => {
                self.diags.push(
                    Diagnostic::error(
                        codes::E1309,
                        v.span,
                        format!("{what} must be written as an `Order` mark at the call"),
                    )
                    .with_label("not an `Order.<mark>`")
                    .with_note(format!(
                        "the order chooses the instruction, so it is known where the \
                         operation is compiled: write {marks} here — an order is not a \
                         value that can come from a variable ([conc.mm.atomic.order])"
                    )),
                );
                None
            }
        }
    }

    /// E1309 for an order the operation does not admit.
    fn order_refused(&mut self, span: Span, msg: String, note: &str) {
        self.diags.push(
            Diagnostic::error(codes::E1309, span, msg)
                .with_label("not admitted here")
                .with_note(note.to_string()),
        );
    }

    /// wolf-lang#593 (K5 = A, `[conc.mm.atomic.raw]`): `p.atomic_load(o)`,
    /// `p.atomic_store(v, o)`, `p.atomic_swap/add/sub/and/or/xor(v, o)`
    /// (the old value) and `p.atomic_cas(expected, new, success,
    /// failure) -> (T, bool)`. The value operands check against the
    /// pointee; the order operands are marks (E1309), each one the
    /// operation admits (`[conc.mm.atomic.raw.2]`); the pointee is a
    /// fixed-width integer (E1308). wolf_mem rings the call (E1301).
    #[allow(clippy::too_many_arguments)]
    fn atomic_method_call(
        &mut self,
        op: wolf_ast::atomic::AtomicOp,
        base: &GreenNode,
        recv_ty: TyId,
        recv_mode: Option<wolf_ast::ParamMode>,
        member_span: Span,
        e: &GreenNode,
        args: Option<ArgList<'_>>,
    ) -> R<TyId> {
        use wolf_ast::atomic::{AtomicOp, Order, cas_failure_admitted};
        let mname = op.method();
        let TyKind::Ptr(pointee) = self.kind_of(recv_ty) else {
            unreachable!("atomic_method_call on a non-pointer receiver")
        };
        if !self.atomic_pointee(pointee) {
            let shown = self.show(pointee);
            self.diags.push(
                Diagnostic::error(
                    codes::E1308,
                    member_span,
                    format!(
                        "`{mname}` needs a fixed-width integer pointee, and this pointer's \
                         is `{shown}`"
                    ),
                )
                .with_label(format!("a `*{shown}` here"))
                .with_note(
                    "an atomic operation is one indivisible machine operation on the \
                     pointee ([conc.mm.atomic.raw.1]): u8, u16, u32, u64, i8, i16, i32 or \
                     i64 — cast the pointer to the width the shared word is (`p as *u64`)",
                ),
            );
        }
        let p = |name: &str, ty: TyId| ParamSig {
            name: name.to_string(),
            ty,
            span: member_span,
            mode: None,
            view: None,
            store: false,
        };
        let unit = self.lo.table.unit();
        let bool_ = self.lo.table.prim(Prim::Bool);
        let mut params = vec![p("self", recv_ty)];
        let value_names: &[&str] = match op {
            AtomicOp::Load => &[],
            AtomicOp::Cas => &["expected", "new"],
            _ => &["value"],
        };
        for n in value_names {
            params.push(p(n, pointee));
        }
        let order_names: &[&str] = if op == AtomicOp::Cas {
            &["success", "failure"]
        } else {
            &["order"]
        };
        for n in order_names {
            params.push(p(n, unit));
        }
        let ret = match op {
            AtomicOp::Store => unit,
            AtomicOp::Cas => self.lo.table.intern(TyKind::Tuple(vec![pointee, bool_])),
            _ => pointee,
        };
        self.dispatch.push((
            e.span,
            Dispatch::Inherent {
                ty: self.show(recv_ty),
                method: mname.to_string(),
            },
        ));
        self.calls.push((
            e.span,
            CallSig {
                callee: mname.to_string(),
                decl_span: Some(member_span),
                has_self: true,
                ctor: false,
                params: params.clone(),
                c_call: false,
                variadic: false,
            },
        ));
        self.receiver_mode_law(base, recv_mode, None, mname, member_span);
        let arg_nodes: Vec<_> = args.into_iter().flat_map(|a| a.args()).collect();
        let wants = params.len() - 1;
        if arg_nodes.len() != wants {
            self.wrong_arg_count(mname, e.span, Some(member_span), wants, arg_nodes.len());
        }
        let mut orders: Vec<(Option<Order>, Span)> = Vec::new();
        for (i, arg) in arg_nodes.iter().enumerate() {
            let Some(v) = Arg::value(*arg) else { continue };
            if i < op.value_args() {
                let exp = Expect {
                    ty: pointee,
                    reason: Reason::ArgOfCall {
                        callee: mname.to_string(),
                        index: i,
                    },
                    because: Some(member_span),
                };
                self.check_expr(v, &exp)?;
            } else if op.order_slots().contains(&i) {
                let what = if op == AtomicOp::Cas {
                    if i == 2 {
                        "a compare-and-swap's success order"
                    } else {
                        "a compare-and-swap's failure order"
                    }
                } else {
                    "an atomic operation's order"
                };
                let o = self.order_operand(v, what);
                orders.push((o, v.span));
            } else {
                self.synth_expr(v)?;
            }
        }
        // `[conc.mm.atomic.raw.2]`: the orders each operation admits.
        if let Some(&(Some(o), sp)) = orders.first()
            && !op.admits(o)
        {
            let why = if op == AtomicOp::Load {
                "a load has no release half: its orders are `Order.relaxed`, \
                 `Order.acquire` and `Order.seq_cst` ([conc.mm.atomic.raw.2])"
            } else {
                "a store has no acquire half: its orders are `Order.relaxed`, \
                 `Order.release` and `Order.seq_cst` ([conc.mm.atomic.raw.2])"
            };
            self.order_refused(
                sp,
                format!("`{mname}` does not admit `Order.{}`", o.mark()),
                why,
            );
        }
        if op == AtomicOp::Cas
            && let [(Some(succ), _), (Some(fail), fsp)] = orders[..]
            && !cas_failure_admitted(succ, fail)
        {
            let msg = if matches!(fail, Order::Release | Order::AcqRel) {
                format!(
                    "a compare-and-swap's failure order cannot be `Order.{}`",
                    fail.mark()
                )
            } else {
                format!(
                    "the failure order `Order.{}` is stronger than the success order \
                     `Order.{}`",
                    fail.mark(),
                    succ.mark()
                )
            };
            self.order_refused(
                fsp,
                msg,
                "a failed compare-and-swap is a load, so its order is `Order.relaxed`, \
                 `Order.acquire` or `Order.seq_cst`, and no stronger than the success \
                 order's load half ([conc.mm.atomic.raw.2])",
            );
        }
        Ok(self.normalize(ret))
    }

    /// wolf-lang#593 (`[conc.mm.fence]`): `fence(o)` — a builtin, unit-typed;
    /// every order but `relaxed` (E1309). wolf_mem rings every order
    /// but `seq_cst` (E1301).
    /// `[type.min]` (wolf-lang#1090, wolf-lang#708): `min(a, b)` takes two values of
    /// one integer type and answers the smaller, as that type. The arity is
    /// E0402; an operand outside the integers is E0401 at that operand; the
    /// second operand is checked against the first's type, so a second
    /// integer type is E0401 there and a literal that does not fit is E0415.
    fn call_min(&mut self, e: &GreenNode, args: Option<ArgList<'_>>) -> R<TyId> {
        let arg_nodes: Vec<_> = args.into_iter().flat_map(|a| a.args()).collect();
        let values: Vec<&GreenNode> = arg_nodes.iter().filter_map(|a| Arg::value(*a)).collect();
        if arg_nodes.len() != 2 || values.len() != 2 {
            self.wrong_arg_count("min", e.span, None, 2, arg_nodes.len());
            for v in values {
                self.synth_expr(v)?;
            }
            return Ok(self.error_ty());
        }
        let (a, b) = (values[0], values[1]);
        let at = self.synth_expr(a)?;
        let probe = self.fresh(NumKind::Integer, a.span);
        if unify(&mut self.lo.table, &mut self.vars, at, probe).is_err() {
            self.report_min_operand(a.span, at);
            self.synth_expr(b)?;
            return Ok(self.error_ty());
        }
        let exp = Expect {
            ty: at,
            reason: Reason::ArgOfCall {
                callee: "min".to_string(),
                index: 1,
            },
            because: Some(a.span),
        };
        self.check_expr(b, &exp)?;
        Ok(at)
    }

    /// E0401, `[type.min]`: an operand of `min` outside the integer family.
    fn report_min_operand(&mut self, span: Span, found: TyId) {
        let f = self.show(found);
        self.diags.push(
            Diagnostic::error(
                codes::E0401,
                span,
                format!("`min` takes integers, and this is `{f}`"),
            )
            .with_label(format!("this is `{f}`"))
            .with_note(
                "`min(a, b)` answers the smaller of two values of one integer type \
                 ([type.min]); for any other ordered type, compare with `<` and pick one \
                 with `if`.",
            ),
        );
    }

    fn call_fence(&mut self, e: &GreenNode, args: Option<ArgList<'_>>) -> R<TyId> {
        let unit = self.lo.table.unit();
        let arg_nodes: Vec<_> = args.into_iter().flat_map(|a| a.args()).collect();
        if arg_nodes.len() != 1 {
            self.wrong_arg_count("fence", e.span, None, 1, arg_nodes.len());
            return Ok(unit);
        }
        if let Some(v) = Arg::value(arg_nodes[0])
            && let Some(o) = self.order_operand(v, "a fence's order")
            && !wolf_ast::atomic::fence_admits(o)
        {
            self.order_refused(
                v.span,
                "`fence` does not admit `Order.relaxed`".to_string(),
                "a relaxed fence orders nothing: a fence is `Order.acquire`, \
                 `Order.release`, `Order.acq_rel` or `Order.seq_cst` ([conc.mm.fence])",
            );
        }
        Ok(unit)
    }

    /// The builtin method surface of `*T` ([mem.unsafe.raw],
    /// spec/02 §6). The strict-provenance ops exist so unsafe code can
    /// be written *without* wildcard provenance (RFC 3559's shape):
    /// `addr`/`with_addr` never expose; `expose`/`with_exposed` are
    /// the documented int-round-trip escape ([mem.prov.expose], same
    /// semantics as the `as` casts). `is_null` is a plain comparison.
    /// Typing admits them anywhere; wolf_mem gates the provenance ops
    /// to `unsafe` blocks (E1301).
    #[allow(clippy::too_many_arguments)]
    fn ptr_method_call(
        &mut self,
        base: &GreenNode,
        recv_ty: TyId,
        recv_mode: Option<wolf_ast::ParamMode>,
        member_span: Span,
        mname: &str,
        e: &GreenNode,
        args: Option<ArgList<'_>>,
    ) -> R<TyId> {
        let p = |name: &str, ty: TyId| ParamSig {
            name: name.to_string(),
            ty,
            span: member_span,
            mode: None,
            view: None,
            store: false,
        };
        let uint_ = self.lo.table.prim(Prim::Uint);
        let bool_ = self.lo.table.prim(Prim::Bool);
        let (params, ret) = match mname {
            "is_null" => (vec![p("self", recv_ty)], bool_),
            // p.addr() — the address, provenance *not* exposed.
            "addr" => (vec![p("self", recv_ty)], uint_),
            // p.with_addr(a) — new address, same provenance.
            "with_addr" => (vec![p("self", recv_ty), p("addr", uint_)], recv_ty),
            // p.expose() / p.with_exposed(a) — the exposed round-trip.
            "expose" => (vec![p("self", recv_ty)], uint_),
            "with_exposed" => (vec![p("self", recv_ty), p("addr", uint_)], recv_ty),
            // wolf-lang#564 (K3 = B, `[mem.unsafe.volatile]`): one access of the
            // pointee's width per call, never elided, split, merged or
            // reordered against another. The pointee must BE one access
            // (`[mem.unsafe.volatile.1]`, E1307); wolf_mem rings both
            // (E1301).
            "read_volatile" | "write_volatile" => {
                let TyKind::Ptr(pointee) = self.kind_of(recv_ty) else {
                    unreachable!("ptr_method_call on a non-pointer receiver")
                };
                if !self.volatile_pointee(pointee) {
                    let shown = self.show(pointee);
                    self.diags.push(
                        Diagnostic::error(
                            codes::E1307,
                            member_span,
                            format!(
                                "`{mname}` needs a fixed-width integer or `byte` pointee, \
                                 and this pointer's is `{shown}`"
                            ),
                        )
                        .with_label(format!("a `*{shown}` here"))
                        .with_note(
                            "a volatile access is exactly one machine access of the \
                             pointee's width ([mem.unsafe.volatile.1]): u8, u16, u32, u64, \
                             i8, i16, i32, i64 or byte — cast the pointer to the width the \
                             hardware defines (`p as *u32`)",
                        ),
                    );
                }
                if mname == "read_volatile" {
                    (vec![p("self", recv_ty)], pointee)
                } else {
                    let unit = self.lo.table.unit();
                    (vec![p("self", recv_ty), p("value", pointee)], unit)
                }
            }
            // wolf-lang#593 (K5 = A, `[conc.mm.atomic.raw]`): the nine atomic
            // operations, each with its order operand(s).
            m if wolf_ast::atomic::AtomicOp::from_method(m).is_some() => {
                let op = wolf_ast::atomic::AtomicOp::from_method(m).expect("matched");
                return self.atomic_method_call(op, base, recv_ty, recv_mode, member_span, e, args);
            }
            _ => {
                return Err(NotYet {
                    construct: "this raw-pointer operation (the surface is \
                                is_null/addr/with_addr/expose/with_exposed/read_volatile/\
                                write_volatile/atomic_*)",
                    span: e.span,
                });
            }
        };
        self.dispatch.push((
            e.span,
            Dispatch::Inherent {
                ty: self.show(recv_ty),
                method: mname.to_string(),
            },
        ));
        let sig = FnSig {
            params,
            ret,
            name_span: member_span,
            ret_span: None,
            row_span: None,
            generics: Vec::new(),
            comptime: false,
            trusted: None,
            consttime: None,
            membrane: None,
            variadic: false,
        };
        self.dispatch_method(
            mname,
            &sig,
            BTreeMap::new(),
            member_span,
            base,
            recv_ty,
            recv_mode,
            e,
            args,
        )
    }

    // ---------------------------------------------------------- calls --

    fn synth_args_loosely(&mut self, args: ArgList<'_>) -> R<()> {
        for a in args.args() {
            if let Some(v) = Arg::value(a) {
                self.synth_expr(v)?;
            }
        }
        Ok(())
    }

    fn synth_call(&mut self, e: &GreenNode) -> R<TyId> {
        let d = CallExpr::cast(e).expect("kind");
        // E1101's lend half (`810973c`, #71) — every call expression funnels
        // through here, so one hook covers named calls, method calls,
        // ctors and calls-by-type alike.
        self.check_task_capture_lends(d);
        let Some(callee) = d.callee() else {
            return Ok(self.error_ty());
        };
        // Named-function calls: path or namespace-qualified path.
        if callee.kind == SyntaxKind::PathExpr {
            let t = PathExpr::cast(callee).and_then(|p| p.ident());
            if let Some(t) = t {
                let name = self.text(t.span);
                if let Some(id) = self.lookup_moded_nested_fn(&name) {
                    return self.call_moded_nested_fn(id, callee, e, d.args());
                }
                if self.lookup_local(&name).is_none() {
                    // The comptime intrinsics allowlist.
                    // These come FIRST and are the only ambient names
                    // a declaration cannot shadow: `[conf.trap.assert]`
                    // — "it is not a library function and is never
                    // shadowed by one".
                    if let Some(i) = crate::ctfe::intrinsics::intrinsic(&name) {
                        return self.call_intrinsic(&name, i, e, d.args());
                    }
                    // Everything else ambient loses to a declaration
                    // (`[conf.resolve.ambient]`, s157/wolf-lang#44):
                    // an item import or a module-local item is what
                    // the bare name means, and a call site reads the
                    // name the same way every other reference does.
                    // This order is the resolver's own
                    // (`resolve::Resolver::resolve_name`); until this
                    // pin the call path re-derived dispatch by string
                    // match and typed a shadowed `read_line()` against
                    // the AMBIENT signature while every non-call
                    // reference to the same name resolved locally —
                    // the silent-divergence class F-0047 named, inside
                    // one implementation.
                    if let Some((module, item)) = self.named_fn_target(&name) {
                        return self.call_named(&item, module, callee.span, e, d.args());
                    }
                    if matches!(name.as_str(), "va_start" | "va_arg" | "va_copy" | "va_end") {
                        return self.call_va_builtin(&name, None, e, d.args());
                    }
                    // wolf-lang#593 (`[conc.mm.fence]`): the fence builtin.
                    if name == "fence" {
                        return self.call_fence(e, d.args());
                    }
                    // print/print_raw builtin signature; the stderr
                    // writers type identically (`5be3dd2` io v0).
                    if matches!(
                        name.as_str(),
                        "print" | "print_raw" | "eprint" | "eprint_raw"
                    ) {
                        return self.call_print(&name, e, d.args());
                    }
                    // `[type.min]` (wolf-lang#1090, wolf-lang#708): two operands of one
                    // integer type, the smaller one answered.
                    if name == "min" {
                        return self.call_min(e, d.args());
                    }
                    // `[type.float.bits]` (wolf-std#103): an `f64`'s encoding
                    // as a `u64`, and back.
                    if matches!(name.as_str(), "f64_bits" | "f64_from_bits") {
                        let f64_ = self.lo.table.prim(Prim::F64);
                        let u64_ = self.lo.table.prim(Prim::U64);
                        let (param, ret) = if name == "f64_bits" {
                            (f64_, u64_)
                        } else {
                            (u64_, f64_)
                        };
                        return self.call_fixed(&name, &[param], ret, e, d.args());
                    }
                    // `[type.wrap.wide]` (wolf-lang#1666): both halves of a
                    // product, the low one first.
                    if name == "u64_mul_wide" {
                        let u64_ = self.lo.table.prim(Prim::U64);
                        let word = self.lo.table.intern(TyKind::Wrapping(u64_));
                        let pair = self.lo.table.intern(TyKind::Tuple(vec![word, word]));
                        return self.call_fixed(&name, &[word, word], pair, e, d.args());
                    }
                    // Ambient host surfaces (s16): typed here, callable
                    // at runtime, categorically refused at comptime by
                    // the comptime sandbox. The pure builtins (`73ea338` json)
                    // type through the same table but carry no sandbox
                    // category — no capability, no ambient reach.
                    if crate::ctfe::intrinsics::host_stub(&name).is_some()
                        || crate::ctfe::intrinsics::pure_builtin(&name)
                    {
                        return self.call_host_stub(&name, e, d.args());
                    }
                    // `Mutex(v)` — the sync-cell ctor (spec 03).
                    if name == "Mutex" {
                        return self.call_mutex_ctor(e, d.args());
                    }
                    // A prelude type called bare (the census, wolf-lang#708):
                    // E0406 naming the type and how its values are made.
                    if let Some(how) = prelude_type_call_note(&name) {
                        self.diags.push(
                            Diagnostic::error(
                                codes::E0406,
                                t.span,
                                format!(
                                    "`{name}` is a type, not a function, so it cannot be called"
                                ),
                            )
                            .with_label("called here")
                            .with_note(how),
                        );
                        if let Some(a) = d.args() {
                            self.synth_args_loosely(a)?;
                        }
                        return Ok(self.error_ty());
                    }
                    if self.deferred_tag(callee, None).is_some() {
                        let at_raise = self.raise_operand == Some(e.span);
                        if self.bare_variant_value(t.span, &name)
                            || self.tag_without_row(t.span, &name, at_raise)
                        {
                            for a in d.args().into_iter().flat_map(|a| a.args()) {
                                if let Some(v) = Arg::value(a) {
                                    self.synth_expr(v)?;
                                }
                            }
                            return Ok(self.error_ty());
                        }
                        return Err(NotYet {
                            construct: "an error-row tag outside `!T` context",
                            span: callee.span,
                        });
                    }
                }
            }
        }
        if callee.kind == SyntaxKind::MemberExpr
            && let Some(m) = MemberExpr::cast(callee)
        {
            // `Trait.method(args)` / `ns.Trait.method(args)` — the
            // qualified call (always available; the disambiguation
            // E0803 points at).
            if let Some((tr, member_span, mname)) = self.qualified_trait_method(m) {
                return self.call_trait_method(&tr, callee.span, &mname, member_span, e, d.args());
            }
            // `c.malloc(…)` — a call through the `import c` namespace:
            // the modelled intrinsic set types here; the full
            // header importer is c10's.
            if let Some((mname, member_span)) = self.c_namespace_member(m) {
                return self.c_call(&mname, member_span, e, d.args());
            }
            if let Some((module, item)) = self.namespace_member(m) {
                return self.call_named(&item, module, callee.span, e, d.args());
            }
            // `Type.Variant(args)` / `Type.assoc(args)` — enum
            // construction and inherent statics.
            if let Some(res) = self.type_member_call(m, e, d.args())? {
                return Ok(res);
            }
            // `recv.method(args)` — the receiver call.
            return self.method_call(m, e, d.args());
        }
        // `List[int]()` / `Pool[Node]()` — the container ctors:
        // a bracket-applied prelude head in call position.
        if callee.kind == SyntaxKind::BracketApply
            && let Some(b) = BracketApply::cast(callee)
            && let Some(head) = b.callee()
            && head.kind == SyntaxKind::PathExpr
            && let Some(t) = PathExpr::cast(head).and_then(|pp| pp.ident())
        {
            let name = self.text(t.span);
            if self.lookup_local(&name).is_none()
                && matches!(name.as_str(), "List" | "Pool" | "Map")
            {
                return self.call_container_ctor(&name, b, e, d.args());
            }
            // `channel[T](n)` — the conc surface's ctor (spec 03).
            if self.lookup_local(&name).is_none() && name == "channel" {
                return self.call_channel_ctor(b, e, d.args());
            }
            if name == "va_arg"
                && self.lookup_local(&name).is_none()
                && self.named_fn_target(&name).is_none()
            {
                let nodes: Vec<_> = b
                    .args()
                    .into_iter()
                    .flat_map(|a| a.args())
                    .filter_map(Arg::value)
                    .collect();
                let ty = if let [one] = nodes.as_slice() {
                    self.type_from_bracket_arg(one)
                } else {
                    None
                };
                return self.call_va_builtin(&name, ty, e, d.args());
            }
            // #111: explicit generic application — `pick[int](xs, 0)`.
            // The bracket args are TYPES, one per generic parameter in
            // declaration order; they seed the same instantiation the
            // arguments would have solved, so this is a spelling, not
            // a second call mechanism. `[]` stays indexing for every
            // head that is a value — this arm fires only for a name
            // that resolves to a generic fn item and is not a local.
            if self.lookup_local(&name).is_none()
                && let Some((fmodule, fname)) = self.named_fn_target(&name)
                && let Some(ItemSig::Fn(sig)) = self.sigs.get(fmodule, &fname).cloned()
                && !sig.generics.is_empty()
            {
                let arg_nodes: Vec<&GreenNode> = b
                    .args()
                    .into_iter()
                    .flat_map(|a| a.args())
                    .filter_map(Arg::value)
                    .collect();
                if arg_nodes.len() != sig.generics.len() {
                    self.diags.push(
                        Diagnostic::error(
                            codes::E0812,
                            callee.span,
                            format!(
                                "`{fname}` takes {} type argument(s), not {}",
                                sig.generics.len(),
                                arg_nodes.len()
                            ),
                        )
                        .with_label("in this explicit application")
                        .with_secondary(sig.name_span, "the generics are declared here"),
                    );
                    return Ok(self.error_ty());
                }
                let mut tys = Vec::with_capacity(arg_nodes.len());
                for (i, node) in arg_nodes.iter().enumerate() {
                    let Some(t) = self.type_from_bracket_arg(node) else {
                        self.diags.push(
                            Diagnostic::error(
                                codes::E0812,
                                node.span,
                                format!(
                                    "the argument for `{}` must be a type",
                                    sig.generics[i].name
                                ),
                            )
                            .with_label("not a type"),
                        );
                        return Ok(self.error_ty());
                    };
                    tys.push(t);
                }
                return self.call_by_sig(&fname, &sig, e, d.args(), Some(&tys));
            }
        }
        // Otherwise: call through the callee's type (closures, fn-typed
        // locals/fields, higher-order parameters).
        let callee_ty = self.synth_expr(callee)?;
        self.call_by_type(callee_ty, callee, e, d.args())
    }

    /// Raw C cursor builtins: only starting a cursor depends on the
    /// surrounding variadic frame. Consumers may take a live list.
    fn call_va_builtin(
        &mut self,
        name: &str,
        type_arg: Option<TyId>,
        e: &GreenNode,
        args: Option<ArgList<'_>>,
    ) -> R<TyId> {
        if let Some(d) =
            crate::attrs::variadic_target_diagnostic(&crate::attrs::build_target(), e.span)
        {
            self.diags.push(d);
        }
        let list = self.lo.table.intern(TyKind::VaList);
        let unit = self.lo.table.unit();
        let ret = match name {
            "va_start" => {
                if !self.in_variadic || self.in_closure {
                    self.diags.push(Diagnostic::error(
                        codes::E0824,
                        e.span,
                        "`va_start` needs the current function's C variadic frame",
                    ).with_note("Move `va_start()` into the function with `...`, or pass a live `VaList` into this consumer."));
                } else if let Some(first) = self.va_start_seen {
                    self.diags.push(Diagnostic::error(codes::E0825, e.span,
                        "`va_start` is already spelled in this function — use `va_copy` for another cursor")
                        .with_secondary(first, "the first start is here")
                        .with_note("Keep one `va_start()` and make another cursor with `va_copy(ap)`; end each cursor before returning."));
                } else {
                    self.va_start_seen = Some(e.span);
                }
                list
            }
            "va_copy" => list,
            "va_end" => unit,
            "va_arg" => {
                let Some(ty) = type_arg else {
                    self.diags.push(Diagnostic::error(
                        codes::E0812,
                        e.span,
                        "`va_arg` needs one promoted C type, as in `va_arg[i32](mut ap)`",
                    ));
                    return Ok(self.error_ty());
                };
                if matches!(
                    self.lo.table.kind(ty),
                    TyKind::Prim(
                        Prim::I8
                            | Prim::I16
                            | Prim::U8
                            | Prim::U16
                            | Prim::Byte
                            | Prim::Bool
                            | Prim::F32
                    )
                ) {
                    self.diags.push(Diagnostic::error(codes::E0401, e.span,
                        "`va_arg` reads the promoted type — use `i32` for narrow integers or `f64` for `f32`"));
                } else if !crate::layout::c_value_compatible(self.sigs, &self.lo.table, ty, 0) {
                    self.diags.push(Diagnostic::error(
                        codes::E0401,
                        e.span,
                        "`va_arg` needs a C-compatible argument type",
                    ));
                }
                ty
            }
            _ => unreachable!("closed cursor builtin set"),
        };
        let params = if name == "va_start" {
            vec![]
        } else {
            vec![ParamSig {
                name: "ap".into(),
                ty: list,
                span: e.span,
                mode: (name != "va_copy").then_some(wolf_ast::ParamMode::Mut),
                view: None,
                store: false,
            }]
        };
        let nodes: Vec<_> = args.into_iter().flat_map(|a| a.args()).collect();
        if nodes.len() != params.len() {
            self.wrong_arg_count(name, e.span, None, params.len(), nodes.len());
        }
        for (i, arg) in nodes.iter().enumerate() {
            if let Some(value) = Arg::value(*arg) {
                if i < params.len() {
                    self.check_expr(
                        value,
                        &Expect {
                            ty: list,
                            reason: Reason::ArgOfCall {
                                callee: name.into(),
                                index: i,
                            },
                            because: None,
                        },
                    )?;
                } else {
                    self.synth_expr(value)?;
                }
            }
        }
        self.calls.push((
            e.span,
            CallSig {
                callee: name.into(),
                decl_span: None,
                has_self: false,
                ctor: false,
                params,
                c_call: true,
                variadic: false,
            },
        ));
        Ok(ret)
    }

    /// A bare name that resolves to a function item (module item or
    /// item import), if any.
    fn named_fn_target(&self, name: &str) -> Option<(usize, String)> {
        for b in bindings_for(self.pkg(), self.module, self.file) {
            if b.name == name {
                if let BindTarget::Item { module, name } = &b.target {
                    return Some((*module, name.clone()));
                }
                return None;
            }
        }
        if self.pkg().tables[self.module].get(name).is_some() {
            return Some((self.module, name.to_string()));
        }
        None
    }

    /// The trait a bare name resolves to (module item or item
    /// import), if it names one.
    fn trait_target(&self, name: &str) -> Option<TraitRef> {
        if self.lookup_local(name).is_some() {
            return None;
        }
        for b in bindings_for(self.pkg(), self.module, self.file) {
            if b.name == name {
                if let BindTarget::Item { module, name } = &b.target {
                    let tr = TraitRef {
                        module: *module,
                        name: name.clone(),
                    };
                    if self.sigs.traits.contains_key(&tr) {
                        return Some(tr);
                    }
                }
                return None;
            }
        }
        let tr = TraitRef {
            module: self.module,
            name: name.to_string(),
        };
        if self.sigs.traits.contains_key(&tr) {
            return Some(tr);
        }
        None
    }

    /// The operator trait `tname` REACHABLE from this file without
    /// being bound to a bare name (`[type.trait.op]`, wolf-lang#350,
    /// wolf-lang#336).
    ///
    /// The lookup used to be bare-name only, which made every user type
    /// a library publishes a type whose operators cannot dispatch from
    /// any file that imports it: `use std.cmp` binds the name `cmp`, so
    /// the trait is `cmp.Eq` and never `Eq`, and importing the type was
    /// the very thing that qualified its trait's name. Inside
    /// `std/cmp/*.lu` `==` on an `Ordering` worked; one `use` away it
    /// was E0301, with a help whose first half ("bring `Eq` into
    /// scope") named no spelling that reaches it and whose second
    /// ("write `impl Eq for Ordering`") asked for a duplicate of an
    /// impl `std.cmp` already ships — the NAME was what failed.
    ///
    /// Two places are consulted, in order. The operand type's own
    /// module first: coherence already implies it (`Ordering`'s
    /// operators are `std.cmp`'s), it needs no import, and it can never
    /// be ambiguous. Then the modules this file imports, which is what
    /// a reader of the old help expected `use std.cmp` to have done.
    /// Two imports declaring the same operator trait is no answer at
    /// all, and keeps the E0301.
    fn op_trait_reachable(&self, tname: &str, lt: TyId) -> Option<TraitRef> {
        // The operand type's home module.
        if let TyKind::Nominal { module, .. } = self.kind_of(lt) {
            let tr = TraitRef {
                module: module as usize,
                name: tname.to_string(),
            };
            if self.sigs.traits.contains_key(&tr) {
                return Some(tr);
            }
        }
        let mut found: Option<TraitRef> = None;
        for b in bindings_for(self.pkg(), self.module, self.file) {
            let module = match &b.target {
                BindTarget::PkgModule(m) => *m,
                _ => continue,
            };
            let tr = TraitRef {
                module,
                name: tname.to_string(),
            };
            if !self.sigs.traits.contains_key(&tr) {
                continue;
            }
            if found.as_ref().is_some_and(|f| f.module != tr.module) {
                // Two imports declare one — the operator cannot choose.
                return None;
            }
            found = Some(tr);
        }
        found
    }

    /// A callee of the shape `Trait.method` or `ns.Trait.method`:
    /// (trait, method-name span, method name).
    fn qualified_trait_method(&self, m: MemberExpr<'_>) -> Option<(TraitRef, Span, String)> {
        let member = m.member()?;
        let base = m.base()?;
        let tr = if base.kind == SyntaxKind::PathExpr {
            let t = PathExpr::cast(base)?.ident()?;
            self.trait_target(&self.text(t.span))?
        } else if base.kind == SyntaxKind::MemberExpr {
            let inner = MemberExpr::cast(base)?;
            let (module, name) = self.namespace_member(inner)?;
            let tr = TraitRef { module, name };
            if !self.sigs.traits.contains_key(&tr) {
                return None;
            }
            tr
        } else {
            return None;
        };
        Some((tr, member.span, self.text(member.span)))
    }

    /// The qualified trait-method call: instantiate `Self` (and
    /// the method's own generics) as fresh existentials, let the
    /// *arguments* solve them (inputs select the impl; outputs never
    /// drive inference), and record the bound obligation.
    fn call_trait_method(
        &mut self,
        tr: &TraitRef,
        callee_span: Span,
        mname: &str,
        member_span: Span,
        e: &GreenNode,
        args: Option<ArgList<'_>>,
    ) -> R<TyId> {
        let Some(td) = self.sigs.traits.get(tr) else {
            return Ok(self.error_ty());
        };
        if !td.params.is_empty() {
            return Err(NotYet {
                construct: "qualified calls on parameterized traits (bracket-argument surface)",
                span: callee_span,
            });
        }
        let Some(method) = td.method(mname).cloned() else {
            let names: Vec<&str> = td.methods.iter().map(|m| m.name.as_str()).collect();
            let mut d = Diagnostic::error(
                codes::E0403,
                member_span,
                format!("`{}` has no method named `{mname}`", tr.name),
            )
            .with_label("unknown trait method")
            .with_secondary(td.name_span, format!("`{}` is declared here", tr.name));
            if let Some(hit) = wolf_diag::suggest::best_match(mname, &names) {
                d = d.with_suggestion(Suggestion::new(
                    format!("did you mean `{hit}`?"),
                    vec![(member_span, hit.to_string())],
                    Applicability::Maybe,
                ));
            }
            self.diags.push(d);
            if let Some(a) = args {
                self.synth_args_loosely(a)?;
            }
            return Ok(self.error_ty());
        };
        let full_name = format!("{}.{mname}", tr.name);
        let mut map: BTreeMap<String, TyId> = BTreeMap::new();
        let self_var = self.fresh(NumKind::Any, callee_span);
        map.insert("Self".to_string(), self_var);
        for g in &method.sig.generics {
            let v = self.fresh(NumKind::Any, e.span);
            map.insert(g.name.clone(), v);
            for b in &g.bounds {
                self.obligate(
                    v,
                    TraitRef {
                        module: b.module,
                        name: b.name.clone(),
                    },
                    e.span,
                    Some(b.span),
                    OblOrigin::Instantiation {
                        callee: full_name.clone(),
                        param: g.name.clone(),
                    },
                );
            }
        }
        let arg_nodes: Vec<_> = args.into_iter().flat_map(|a| a.args()).collect();
        if arg_nodes.len() != method.sig.params.len() {
            self.wrong_arg_count(
                &full_name,
                e.span,
                Some(method.name_span),
                method.sig.params.len(),
                arg_nodes.len(),
            );
        }
        self.calls.push((
            e.span,
            CallSig {
                callee: full_name.clone(),
                decl_span: Some(method.name_span),
                has_self: false, // qualified: the receiver is argument 0
                ctor: false,
                params: method.sig.params.clone(),
                c_call: false,
                variadic: false,
            },
        ));
        // Blame span for the Self obligation: the argument that pins
        // `Self` (call-site errors point at the argument).
        let mut self_blame = callee_span;
        for (i, arg) in arg_nodes.iter().enumerate() {
            let Some(v) = Arg::value(*arg) else { continue };
            match method.sig.params.get(i) {
                Some(p) => {
                    if self_blame == callee_span
                        && traits::mentions_rigid(&self.lo.table, p.ty, "Self")
                    {
                        self_blame = v.span;
                    }
                    let pty = subst(&mut self.lo.table, p.ty, &map);
                    let exp = Expect {
                        ty: pty,
                        reason: Reason::ArgOfCall {
                            callee: full_name.clone(),
                            index: i,
                        },
                        because: Some(p.span),
                    };
                    self.check_expr(v, &exp)?;
                }
                None => {
                    self.synth_expr(v)?;
                }
            }
        }
        self.obligate(
            self_var,
            tr.clone(),
            self_blame,
            Some(td.name_span),
            OblOrigin::Qualified {
                method: mname.to_string(),
            },
        );
        // `635ef63`: the dispatch record — the same record method-call sites
        // get, so lowering reads the trait identity instead of
        // re-deriving it from the callee string (the mode rule). Pushed
        // AFTER the arguments check (`4727bfb`): `Self` has solved by now,
        // and a `Self` that landed on a trait object makes this a dyn
        // call — the record must say so, or lowering would hunt a
        // static impl for a type that erased it. At an archetype site
        // `Self` stays rigid and the INSTANCE's argument types name
        // the impl, as before.
        let solved_self = self.shallow(self_var);
        let dyn_call = matches!(self.lo.table.kind(solved_self), TyKind::Dyn { .. });
        self.dispatch.push((
            e.span,
            Dispatch::Trait {
                module: tr.module,
                name: tr.name.clone(),
                method: mname.to_string(),
                dyn_call,
            },
        ));
        // The default body is only one candidate: the impl `Self`
        // selects decides which body this call instantiates.
        self.note_instantiation(
            Callee::Trait {
                trait_ref: tr.clone(),
                method: mname.to_string(),
            },
            e.span,
            &map,
        );
        let ret = subst(&mut self.lo.table, method.sig.ret, &map);
        Ok(self.normalize(ret))
    }

    /// Normalize concrete projections (outputs) — after inputs are
    /// solved, never before.
    fn normalize(&mut self, ty: TyId) -> TyId {
        traits::normalize_projections(self.sigs, &mut self.lo.table, &mut self.vars, ty)
    }

    /// `ns.member` where `ns` is a file binding to a package module.
    fn namespace_member(&self, m: MemberExpr<'_>) -> Option<(usize, String)> {
        let base = m.base()?;
        let t = PathExpr::cast(base)?.ident()?;
        let name = self.text(t.span);
        if self.lookup_local(&name).is_some() {
            return None;
        }
        let b = bindings_for(self.pkg(), self.module, self.file)
            .iter()
            .find(|b| b.name == name)?;
        let BindTarget::PkgModule(module) = b.target else {
            return None;
        };
        let member = m.member()?;
        Some((module, self.text(member.span)))
    }

    /// `c.name` where `c` is the contextual namespace an `import c`
    /// declaration binds (header contents are c10's).
    fn c_namespace_member(&self, m: MemberExpr<'_>) -> Option<(String, Span)> {
        let base = m.base()?;
        let t = PathExpr::cast(base)?.ident()?;
        let name = self.text(t.span);
        if self.lookup_local(&name).is_some() {
            return None;
        }
        let b = bindings_for(self.pkg(), self.module, self.file)
            .iter()
            .find(|b| b.name == name)?;
        if b.target != BindTarget::CNamespace {
            return None;
        }
        let member = m.member()?;
        Some((self.text(member.span), member.span))
    }

    /// A call through the `c` namespace. The typed set is
    /// exactly the five allocator/memory intrinsics the reference oracle
    /// models (`c.malloc`, `c.calloc`, `c.free`, `c.memset`,
    /// `c.memcpy` — its approximation contract §8); every other
    /// imported name waits for the c10 header importer, honestly.
    /// Results and pointer parameters are `*u8` — C's `void*`/`char*`
    /// floor — retyped by `as` where needed ([mem.unsafe.raw.1]).
    /// The `unsafe`-ring requirement is wolf_mem's E1301.
    fn c_call(
        &mut self,
        mname: &str,
        member_span: Span,
        e: &GreenNode,
        args: Option<ArgList<'_>>,
    ) -> R<TyId> {
        let uint_ = self.lo.table.prim(Prim::Uint);
        let int_ = self.lo.table.prim(Prim::Int);
        let u8p = {
            let u8_ = self.lo.table.prim(Prim::U8);
            self.lo.table.intern(TyKind::Ptr(u8_))
        };
        let unit = self.lo.table.unit();
        let (param_tys, ret): (Vec<TyId>, TyId) = match mname {
            "malloc" => (vec![uint_], u8p),
            "calloc" => (vec![uint_, uint_], u8p),
            "free" => (vec![u8p], unit),
            "memset" => (vec![u8p, int_, uint_], u8p),
            "memcpy" => (vec![u8p, u8p, uint_], u8p),
            _ => {
                // `71817eb` built the importer interface (`wolf c-import`,
                // `wolf_cimport`) and the artifact these shapes will
                // come from; what is still hardcoded here is *which*
                // artifact the `c` namespace resolves against, which is
                // the plumbing `71817eb` hands to its successor. Until that
                // lands the refusal stays honest rather than guessing a
                // signature — an imported C call typed by hope is a
                // miscompile, not a nicety.
                return Err(NotYet {
                    construct: "imported C beyond the modelled intrinsic set (run \
                                `wolf c-import --dump` to see what the importer \
                                makes of the header)",
                    span: e.span,
                });
            }
        };
        let label = format!("c.{mname}");
        let params: Vec<ParamSig> = param_tys
            .iter()
            .enumerate()
            .map(|(i, &ty)| ParamSig {
                name: format!("a{i}"),
                ty,
                span: member_span,
                mode: None,
                view: None,
                store: false,
            })
            .collect();
        self.calls.push((
            e.span,
            CallSig {
                callee: label.clone(),
                decl_span: None,
                has_self: false,
                ctor: false,
                params,
                c_call: true,
                variadic: false,
            },
        ));
        self.call_fixed(&label, &param_tys, ret, e, args)
    }

    fn call_print(&mut self, name: &str, e: &GreenNode, args: Option<ArgList<'_>>) -> R<TyId> {
        let arg_nodes: Vec<_> = args.into_iter().flat_map(|a| a.args()).collect();
        if arg_nodes.len() != 1 {
            self.wrong_arg_count(name, e.span, None, 1, arg_nodes.len());
            if let Some(a) = args {
                self.synth_args_loosely(a)?;
            }
            return Ok(self.lo.table.unit());
        }
        if let Some(v) = Arg::value(arg_nodes[0]) {
            let str_ = self.lo.table.prim(Prim::Str);
            let exp = Expect {
                ty: str_,
                reason: Reason::ArgOfCall {
                    callee: name.to_string(),
                    index: 0,
                },
                because: None,
            };
            self.check_expr(v, &exp)?;
        }
        Ok(self.lo.table.unit())
    }

    /// Register a root comptime call site (s16). Sites inside a
    /// `comptime fn` body are the evaluator's to walk, and the
    /// row-collection pass never evaluates.
    fn note_comptime_call(&mut self, span: Span) {
        if !self.in_comptime_fn && self.collect.is_none() {
            self.comptime_calls.push(span);
        }
    }

    /// An ambient host stub's builtin signature (s16/s38). These type
    /// like `print`: real signatures so runtime code checks, with the
    /// comptime sandbox refusing every one of them by category.
    ///
    /// The `5be3dd2` io/fs tier speaks the error model: errors are payload rows, never
    /// sentinels or traps — `not_found`/`denied`/`io` for the
    /// filesystem family, `utf8` where text decoding can fail, `eof`
    /// where an end is an outcome. (`eof`/`utf8` are exactly the tags
    /// wolf-std's taxonomy reserved for the io tier.) Payload-carrying
    /// forms (`NotFound{path}`) are the recorded stdc02 retrofit.
    fn call_host_stub(&mut self, name: &str, e: &GreenNode, args: Option<ArgList<'_>>) -> R<TyId> {
        let (params, ret) = match host_builtin_sig(&mut self.lo.table, name) {
            Some(sig) => sig,
            None => (Vec::new(), self.error_ty()),
        };
        self.call_fixed(name, &params, ret, e, args)
    }

    /// `List[byte]` — the type every byte producer returns and every
    /// byte consumer takes (wolf-lang#236, wolf-lang#231): `str.bytes()`,
    /// `str_from_utf8`, the four `fs_*` byte calls and the two `net_*`
    /// byte calls. One spelling, so the eight signatures cannot drift.
    /// A comptime intrinsic call (the comptime allowlist): `typeinfo` /
    /// `reflect`, `typebuild`, `implements`, `size_of`, `assert`.
    fn call_intrinsic(
        &mut self,
        name: &str,
        i: crate::ctfe::intrinsics::Intrinsic,
        e: &GreenNode,
        args: Option<ArgList<'_>>,
    ) -> R<TyId> {
        use crate::ctfe::intrinsics::Intrinsic as I;
        let type_ty = self.lo.table.intern(TyKind::TypeTy);
        let bool_ = self.lo.table.prim(Prim::Bool);
        let int_ = self.lo.table.prim(Prim::Int);
        let unit = self.lo.table.unit();
        match i {
            I::Assert => {
                // Runtime asserts stay runtime ([conf.trap.map]); the
                // evaluator owns comptime failures (E0710). One or two
                // arguments: the condition, and an optional `str`
                // message carried into the failure report (#9).
                let str_ = self.lo.table.prim(Prim::Str);
                let arg_nodes: Vec<_> = args.into_iter().flat_map(|a| a.args()).collect();
                if arg_nodes.is_empty() || arg_nodes.len() > 2 {
                    self.diags.push(
                        Diagnostic::error(
                            codes::E0402,
                            e.span,
                            format!(
                                "`{name}` takes 1 or 2 arguments, but this call passes {}",
                                arg_nodes.len()
                            ),
                        )
                        .with_label(format!(
                            "{} argument{} here",
                            arg_nodes.len(),
                            if arg_nodes.len() == 1 { "" } else { "s" }
                        ))
                        .with_note(
                            "`assert(condition)` checks the condition; \
                             `assert(condition, message)` adds a `str` shown on failure.",
                        ),
                    );
                }
                for (i, arg) in arg_nodes.iter().enumerate() {
                    let Some(v) = Arg::value(*arg) else { continue };
                    match i {
                        0 | 1 => {
                            let exp = Expect {
                                ty: if i == 0 { bool_ } else { str_ },
                                reason: Reason::ArgOfCall {
                                    callee: name.to_string(),
                                    index: i,
                                },
                                because: None,
                            };
                            self.check_expr(v, &exp)?;
                        }
                        _ => {
                            self.synth_expr(v)?;
                        }
                    }
                }
                // `assert(false)` — the spelled-out literal, not a
                // computed condition — cannot return, so it types as
                // `!` (bottom) and inhabits whatever the position
                // expects: a generic handler's trap-and-never-return
                // tail (`v else |_| { …; assert(false) }`) checks
                // against `T` exactly as a `return`-diverging one
                // already did (#35, narrowed). SCOPE, deliberate:
                // only the literal diverges — `assert(cond)` with a
                // runtime-false condition stays `()`, and no
                // `never`-returning FUNCTION type exists; whether
                // `testing.fail`-shaped calls earn a bottom type is
                // the surface question that stays open on #35.
                let diverges = arg_nodes
                    .first()
                    .and_then(|a| Arg::value(*a))
                    .is_some_and(|v| {
                        v.tokens()
                            .next()
                            .is_some_and(|t| t.kind == SyntaxKind::FalseKw)
                    });
                if diverges {
                    return Ok(self.lo.table.never());
                }
                Ok(unit)
            }
            I::TypeInfo => {
                self.note_comptime_call(e.span);
                let meta = self.lo.table.intern(TyKind::Meta(MetaTy::TypeInfo));
                self.call_fixed(name, &[type_ty], meta, e, args)
            }
            I::SizeOf | I::AlignOf => {
                self.note_comptime_call(e.span);
                self.call_fixed(name, &[type_ty], int_, e, args)
            }
            I::OffsetOf => {
                // wolf-lang#573 (`[abi.layout.query]`): `offset_of(T, field)` —
                // a type value, then a field NAME (never an
                // expression; the resolver leaves it alone). Whether
                // `T` has the field is the evaluator's question (E0403
                // there), since `T` is a comptime value.
                self.note_comptime_call(e.span);
                let arg_nodes: Vec<_> = args.into_iter().flat_map(|a| a.args()).collect();
                if arg_nodes.len() != 2 {
                    self.wrong_arg_count(name, e.span, None, 2, arg_nodes.len());
                    return Ok(int_);
                }
                if let Some(v) = Arg::value(arg_nodes[0]) {
                    let exp = Expect {
                        ty: type_ty,
                        reason: Reason::ArgOfCall {
                            callee: name.to_string(),
                            index: 0,
                        },
                        because: None,
                    };
                    self.check_expr(v, &exp)?;
                }
                let named = Arg::value(arg_nodes[1])
                    .filter(|v| v.kind == SyntaxKind::PathExpr)
                    .and_then(|v| PathExpr::cast(v).and_then(|p| p.ident()))
                    .is_some()
                    && arg_nodes[1].mode().is_none();
                if !named {
                    self.diags.push(
                        Diagnostic::error(
                            codes::E0403,
                            arg_nodes[1].syntax().span,
                            "`offset_of` takes a field name as its second argument".to_string(),
                        )
                        .with_label("not a field name")
                        .with_note(
                            "write the field as it is declared: `offset_of(Gdtr, base)` \
                             ([abi.layout.query]).",
                        ),
                    );
                }
                Ok(int_)
            }
            I::TypeBuild => {
                // The descriptor is a comptime aggregate; its shape is
                // the evaluator's contract, not a surface type.
                self.note_comptime_call(e.span);
                if let Some(a) = args {
                    self.synth_args_loosely(a)?;
                }
                Ok(type_ty)
            }
            I::Implements => {
                self.note_comptime_call(e.span);
                let arg_nodes: Vec<_> = args.into_iter().flat_map(|a| a.args()).collect();
                if arg_nodes.len() != 2 {
                    self.wrong_arg_count(name, e.span, None, 2, arg_nodes.len());
                    for a in &arg_nodes {
                        if let Some(v) = Arg::value(*a) {
                            self.synth_expr(v)?;
                        }
                    }
                    return Ok(bool_);
                }
                if let Some(v) = Arg::value(arg_nodes[0]) {
                    let exp = Expect {
                        ty: type_ty,
                        reason: Reason::ArgOfCall {
                            callee: name.to_string(),
                            index: 0,
                        },
                        because: None,
                    };
                    self.check_expr(v, &exp)?;
                }
                // The second argument names a trait — semantic value,
                // never syntax (an amendment to the bracket rule).
                let trait_ok = Arg::value(arg_nodes[1])
                    .filter(|v| v.kind == SyntaxKind::PathExpr)
                    .and_then(|v| PathExpr::cast(v).and_then(|p| p.ident()))
                    .map(|t| self.text(t.span))
                    .is_some_and(|n| self.trait_target(&n).is_some());
                if !trait_ok {
                    return Err(NotYet {
                        construct: "an `implements` argument that does not name a trait",
                        span: arg_nodes[1].syntax().span,
                    });
                }
                Ok(bool_)
            }
        }
    }

    /// Check a call against a fixed (non-generic) builtin signature.
    fn call_fixed(
        &mut self,
        name: &str,
        params: &[TyId],
        ret: TyId,
        e: &GreenNode,
        args: Option<ArgList<'_>>,
    ) -> R<TyId> {
        let arg_nodes: Vec<_> = args.into_iter().flat_map(|a| a.args()).collect();
        if arg_nodes.len() != params.len() {
            self.wrong_arg_count(name, e.span, None, params.len(), arg_nodes.len());
        }
        for (i, arg) in arg_nodes.iter().enumerate() {
            let Some(v) = Arg::value(*arg) else { continue };
            match params.get(i) {
                Some(&p) => {
                    let exp = Expect {
                        ty: p,
                        reason: Reason::ArgOfCall {
                            callee: name.to_string(),
                            index: i,
                        },
                        because: None,
                    };
                    self.check_expr(v, &exp)?;
                }
                None => {
                    self.synth_expr(v)?;
                }
            }
        }
        Ok(ret)
    }

    fn call_named(
        &mut self,
        name: &str,
        module: usize,
        callee_span: Span,
        e: &GreenNode,
        args: Option<ArgList<'_>>,
    ) -> R<TyId> {
        match self.sigs.get(module, name).cloned() {
            Some(ItemSig::Fn(sig)) => self.call_by_sig(name, &sig, e, args, None),
            Some(
                ItemSig::Struct(_)
                | ItemSig::Enum { .. }
                | ItemSig::Alias { .. }
                | ItemSig::Distinct { .. },
            ) => {
                self.not_callable(callee_span, &format!("the type `{name}`"));
                if let Some(a) = args {
                    self.synth_args_loosely(a)?;
                }
                Ok(self.error_ty())
            }
            Some(ItemSig::Global(g)) => {
                let ty = match g.ty {
                    Some(t) => t,
                    None => {
                        return Err(NotYet {
                            construct: "an item without a declared type (E0407 upstream)",
                            span: callee_span,
                        });
                    }
                };
                let callee = e
                    .nodes()
                    .find(|n| is_expr_kind(n.kind))
                    .expect("callee exists");
                self.call_by_type(ty, callee, e, args)
            }
            Some(ItemSig::Trait) => {
                self.not_callable(callee_span, &format!("the trait `{name}`"));
                if let Some(a) = args {
                    self.synth_args_loosely(a)?;
                }
                Ok(self.error_ty())
            }
            Some(ItemSig::ErrorSet { .. }) => {
                self.not_callable(callee_span, &format!("the error set `{name}`"));
                if let Some(a) = args {
                    self.synth_args_loosely(a)?;
                }
                Ok(self.error_ty())
            }
            None => {
                if let Some(a) = args {
                    self.synth_args_loosely(a)?;
                }
                Ok(self.error_ty())
            }
        }
    }

    fn note_instantiation(
        &mut self,
        callee: Callee,
        span: Span,
        arguments: &BTreeMap<String, TyId>,
    ) {
        if !arguments.is_empty() {
            self.instantiations.push(Instantiation {
                callee,
                span,
                arguments: arguments.clone(),
            });
        }
    }

    fn call_by_sig(
        &mut self,
        name: &str,
        sig: &FnSig,
        e: &GreenNode,
        args: Option<ArgList<'_>>,
        explicit: Option<&[TyId]>,
    ) -> R<TyId> {
        // A call to a `comptime fn` from runtime code is a root
        // comptime site: the ctfe pass evaluates it (s16).
        if sig.comptime {
            self.note_comptime_call(e.span);
        }
        let call_index = self.calls.len();
        self.calls.push((
            e.span,
            CallSig {
                callee: name.to_string(),
                decl_span: Some(sig.name_span),
                has_self: false,
                ctor: false,
                params: sig.params.clone(),
                // wolf-lang#549 (`[abi.c.import]`): a call into a bodyless
                // `extern "c" fn` is a call into imported C — the same
                // raw-tier operation as `c.malloc` (E1301).
                c_call: sig.membrane == Some(crate::sig::Membrane::Import),
                variadic: sig.variadic,
            },
        ));
        // Instantiation: each generic parameter becomes a fresh
        // existential; the *arguments* solve them, and the solutions
        // are checked against the bounds only (never the callee's
        // body — the golden rule made that impossible to need).
        let mut map: BTreeMap<String, TyId> = BTreeMap::new();
        for (i, g) in sig.generics.iter().enumerate() {
            let v = self.fresh(NumKind::Any, e.span);
            // #111: an explicit application (`pick[int](…)`) SEEDS the
            // existential with the written type, in declaration order.
            // The arguments then check against the pinned solution and
            // the bounds see it exactly as an inferred one — a
            // spelling for the same instantiation, never a second
            // mechanism.
            if let Some(tys) = explicit
                && let Some(&t) = tys.get(i)
            {
                let _ = unify(&mut self.lo.table, &mut self.vars, v, t);
            }
            map.insert(g.name.clone(), v);
        }
        let arg_nodes: Vec<_> = args.into_iter().flat_map(|a| a.args()).collect();
        if arg_nodes.len() < sig.params.len()
            || (!sig.variadic && arg_nodes.len() != sig.params.len())
        {
            self.wrong_arg_count(
                name,
                e.span,
                Some(sig.name_span),
                sig.params.len(),
                arg_nodes.len(),
            );
        }
        // Call-site blame spans: the first argument whose declared
        // parameter mentions the generic parameter.
        let mut blames: BTreeMap<String, Span> = BTreeMap::new();
        for (i, arg) in arg_nodes.iter().enumerate() {
            let Some(v) = Arg::value(*arg) else { continue };
            match sig.params.get(i) {
                Some(p) => {
                    for g in &sig.generics {
                        if !blames.contains_key(&g.name)
                            && traits::mentions_rigid(&self.lo.table, p.ty, &g.name)
                        {
                            blames.insert(g.name.clone(), v.span);
                        }
                    }
                    let pty = if map.is_empty() {
                        p.ty
                    } else {
                        subst(&mut self.lo.table, p.ty, &map)
                    };
                    let exp = Expect {
                        ty: pty,
                        reason: Reason::ArgOfCall {
                            callee: name.to_string(),
                            index: i,
                        },
                        because: Some(p.span),
                    };
                    self.check_expr(v, &exp)?;
                }
                None => {
                    let ty = self.synth_expr(v)?;
                    if sig.variadic {
                        let resolved = self.shallow(ty);
                        if !matches!(self.lo.table.kind(resolved), TyKind::Var(_))
                            && !crate::layout::c_value_compatible(
                                self.sigs,
                                &self.lo.table,
                                resolved,
                                0,
                            )
                        {
                            self.diags.push(Diagnostic::error(
                                codes::E0401,
                                v.span,
                                "an unnamed C argument must have a C-compatible value type",
                            ));
                        }
                        // The memory checker must see tail arguments too:
                        // they are read values, never hidden moded places.
                        self.calls[call_index].1.params.push(ParamSig {
                            name: format!("unnamed argument {}", i - sig.params.len() + 1),
                            ty,
                            span: v.span,
                            mode: None,
                            view: None,
                            store: false,
                        });
                    }
                }
            }
        }
        for g in &sig.generics {
            let v = map[&g.name];
            let blame = blames.get(&g.name).copied().unwrap_or(e.span);
            for b in &g.bounds {
                self.obligate(
                    v,
                    TraitRef {
                        module: b.module,
                        name: b.name.clone(),
                    },
                    blame,
                    Some(b.span),
                    OblOrigin::Instantiation {
                        callee: name.to_string(),
                        param: g.name.clone(),
                    },
                );
            }
        }
        self.note_instantiation(Callee::Declared(sig.name_span), e.span, &map);
        if map.is_empty() {
            Ok(sig.ret)
        } else {
            let ret = subst(&mut self.lo.table, sig.ret, &map);
            Ok(self.normalize(ret))
        }
    }

    fn call_by_type(
        &mut self,
        callee_ty: TyId,
        callee: &GreenNode,
        e: &GreenNode,
        args: Option<ArgList<'_>>,
    ) -> R<TyId> {
        let arg_nodes: Vec<_> = args.into_iter().flat_map(|a| a.args()).collect();
        match self.kind_of(callee_ty) {
            TyKind::Fn(params, ret) => {
                if arg_nodes.len() != params.len() {
                    let name = self.text(callee.span);
                    self.wrong_arg_count(&name, e.span, None, params.len(), arg_nodes.len());
                }
                let callee_name = self.text(callee.span);
                self.calls.push((
                    e.span,
                    CallSig {
                        callee: callee_name.clone(),
                        decl_span: None,
                        has_self: false,
                        ctor: false,
                        // A `fn` type cannot declare modes: every
                        // parameter is `read` (the checker rejects call-site
                        // `mut`/`take` against these).
                        params: params
                            .iter()
                            .map(|&ty| crate::sig::ParamSig {
                                name: String::new(),
                                ty,
                                span: callee.span,
                                mode: None,
                                view: None,
                                store: false,
                            })
                            .collect(),
                        c_call: false,
                        variadic: false,
                    },
                ));
                for (i, arg) in arg_nodes.iter().enumerate() {
                    let Some(v) = Arg::value(*arg) else { continue };
                    match params.get(i) {
                        Some(&p) => {
                            let exp = Expect {
                                ty: p,
                                reason: Reason::ArgOfCall {
                                    callee: callee_name.clone(),
                                    index: i,
                                },
                                because: Some(callee.span),
                            };
                            self.check_expr(v, &exp)?;
                        }
                        None => {
                            self.synth_expr(v)?;
                        }
                    }
                }
                Ok(ret)
            }
            TyKind::Var(_) => {
                // DK-style: calling an unsolved existential shapes it
                // into a function type (closure params from context).
                // Arguments unify into the parameter slots *first*, so
                // the occurs check runs on the find-resolved form —
                // `g(g)` fails here with the cycle rendered (E0404).
                let mut params = Vec::new();
                for arg in &arg_nodes {
                    let Some(v) = Arg::value(*arg) else { continue };
                    let t = self.synth_expr(v)?;
                    let p = self.fresh(NumKind::Any, v.span);
                    let _ = unify(&mut self.lo.table, &mut self.vars, t, p);
                    params.push(p);
                }
                let ret = self.fresh(NumKind::Any, e.span);
                let fnty = self.lo.table.intern(TyKind::Fn(params.clone(), ret));
                if let Err(err) = unify(&mut self.lo.table, &mut self.vars, callee_ty, fnty) {
                    let exp = Expect {
                        ty: fnty,
                        reason: Reason::OpOperands("call".to_string()),
                        because: None,
                    };
                    self.report_unify_err(callee.span, callee_ty, &exp, err);
                    return Ok(self.error_ty());
                }
                // The unify above SOLVED the callee: the site is a
                // call through a fn value whose type this expression
                // just shaped, so it belongs to the resolved surface
                // exactly as the `TyKind::Fn` arm's does (#311 — an
                // unannotated closure parameter used to record none,
                // and lowering refused it by the generic name). The
                // parameter slots are inference variables here; the
                // body's finish zonks every recorded call.
                self.calls.push((
                    e.span,
                    CallSig {
                        callee: self.text(callee.span),
                        decl_span: None,
                        has_self: false,
                        ctor: false,
                        // A `fn` type cannot declare modes: every
                        // parameter is `read`, as above.
                        params: params
                            .iter()
                            .map(|&ty| crate::sig::ParamSig {
                                name: String::new(),
                                ty,
                                span: callee.span,
                                mode: None,
                                view: None,
                                store: false,
                            })
                            .collect(),
                        c_call: false,
                        variadic: false,
                    },
                ));
                Ok(ret)
            }
            TyKind::Error | TyKind::Never => {
                if let Some(a) = args {
                    self.synth_args_loosely(a)?;
                }
                Ok(self.error_ty())
            }
            TyKind::Rigid(n) => {
                // Golden rule: calling an archetype value needs a
                // capability no bound can grant yet.
                self.golden_rule_missing(callee.span, &n, "a callable interface", None);
                if let Some(a) = args {
                    self.synth_args_loosely(a)?;
                }
                Ok(self.error_ty())
            }
            _ => {
                let shown = self.show(callee_ty);
                self.not_callable(callee.span, &format!("`{shown}`"));
                if let Some(a) = args {
                    self.synth_args_loosely(a)?;
                }
                Ok(self.error_ty())
            }
        }
    }

    /// E0402.
    fn wrong_arg_count(
        &mut self,
        name: &str,
        span: Span,
        decl: Option<Span>,
        wants: usize,
        got: usize,
    ) {
        let mut d = Diagnostic::error(
            codes::E0402,
            span,
            format!(
                "`{name}` takes {wants} argument{}, but this call passes {got}",
                if wants == 1 { "" } else { "s" }
            ),
        )
        .with_label(format!(
            "{got} argument{} here",
            if got == 1 { "" } else { "s" }
        ));
        if let Some(decl) = decl {
            d = d.with_secondary(decl, format!("`{name}` is defined here"));
        }
        if got > wants {
            d = d.with_note("remove the extra arguments, or check the argument order.");
        } else {
            d = d.with_note("add the missing arguments — every parameter is required.");
        }
        self.diags.push(d);
    }

    /// E0406.
    fn not_callable(&mut self, span: Span, what: &str) {
        self.diags.push(
            Diagnostic::error(
                codes::E0406,
                span,
                format!("{what} is not a function, so it cannot be called"),
            )
            .with_label("called here")
            .with_note(
                "only functions and closures accept `(…)`; construct a struct \
                 with `Name { field: value }` braces instead.",
            ),
        );
    }

    // ---------------------------------------------- method calls --

    /// `Type.Member(args)`: enum-variant construction (`Color.Rgb(…)`)
    /// or an inherent associated function. `Ok(None)` ⇒ the callee is
    /// not a type member; fall through to receiver resolution.
    fn type_member_call(
        &mut self,
        m: MemberExpr<'_>,
        e: &GreenNode,
        args: Option<ArgList<'_>>,
    ) -> R<Option<TyId>> {
        let Some((module, tyname)) = self.type_target(m) else {
            return Ok(None);
        };
        let Some(member) = m.member() else {
            return Ok(None);
        };
        let mname = self.text(member.span);
        match self.sigs.get(module, &tyname).cloned() {
            Some(ItemSig::Enum {
                generic,
                variants,
                name_span,
                ..
            }) => {
                if generic {
                    return Err(NotYet {
                        construct: "a generic enum's variants (generic data)",
                        span: e.span,
                    });
                }
                let Some(v) = variants.iter().find(|v| v.name == mname) else {
                    let names: Vec<&str> = variants.iter().map(|v| v.name.as_str()).collect();
                    let mut d = Diagnostic::error(
                        codes::E0403,
                        member.span,
                        format!("`{tyname}` has no variant named `{mname}`"),
                    )
                    .with_label("unknown variant")
                    .with_secondary(name_span, format!("`{tyname}` is defined here"));
                    if let Some(hit) = wolf_diag::suggest::best_match(&mname, &names) {
                        d = d.with_suggestion(Suggestion::new(
                            format!("did you mean `{hit}`?"),
                            vec![(member.span, hit.to_string())],
                            Applicability::Maybe,
                        ));
                    } else if !names.is_empty() {
                        d = d.with_note(format!("the variants are: {}", names.join(", ")));
                    }
                    self.diags.push(d);
                    if let Some(a) = args {
                        self.synth_args_loosely(a)?;
                    }
                    return Ok(Some(self.error_ty()));
                };
                let label = format!("{tyname}.{mname}");
                let payload = v.payload.clone();
                let v_span = v.span;
                self.member_refs.push((member.span, v_span));
                let arg_nodes: Vec<_> = args.into_iter().flat_map(|a| a.args()).collect();
                if arg_nodes.len() != payload.len() {
                    self.wrong_arg_count(
                        &label,
                        e.span,
                        Some(v_span),
                        payload.len(),
                        arg_nodes.len(),
                    );
                }
                self.calls.push((
                    e.span,
                    CallSig {
                        callee: label.clone(),
                        decl_span: Some(v_span),
                        has_self: false,
                        ctor: true, // payloads move in; no call-site modes
                        params: payload
                            .iter()
                            .map(|&ty| crate::sig::ParamSig {
                                name: String::new(),
                                ty,
                                span: v_span,
                                mode: None,
                                view: None,
                                store: false,
                            })
                            .collect(),
                        c_call: false,
                        variadic: false,
                    },
                ));
                for (i, arg) in arg_nodes.iter().enumerate() {
                    let Some(val) = Arg::value(*arg) else {
                        continue;
                    };
                    match payload.get(i) {
                        Some(&p) => {
                            let exp = Expect {
                                ty: p,
                                reason: Reason::ArgOfCall {
                                    callee: label.clone(),
                                    index: i,
                                },
                                because: Some(v_span),
                            };
                            self.check_expr(val, &exp)?;
                        }
                        None => {
                            self.synth_expr(val)?;
                        }
                    }
                }
                Ok(Some(self.lo.table.intern(TyKind::Nominal {
                    module: module as u32,
                    name: tyname,
                    args: Vec::new(),
                })))
            }
            Some(ItemSig::Struct(_) | ItemSig::Distinct { .. }) => {
                let self_ty = self.lo.table.intern(TyKind::Nominal {
                    module: module as u32,
                    name: tyname.clone(),
                    args: Vec::new(),
                });
                // An inherent associated function (no `self`).
                if let Some(idx) = self.find_inherent_impl(self_ty, &mname, false) {
                    let imp = &self.sigs.impls[idx];
                    if !imp.generics.is_empty() {
                        return Err(NotYet {
                            construct: "associated functions of a generic impl (generic data)",
                            span: e.span,
                        });
                    }
                    let method = imp
                        .methods
                        .iter()
                        .find(|mm| mm.name == mname && !mm.has_self)
                        .cloned()
                        .expect("found above");
                    self.member_refs.push((member.span, method.name_span));
                    let label = format!("{tyname}.{mname}");
                    return Ok(Some(self.call_by_sig(
                        &label,
                        &method.sig,
                        e,
                        args,
                        None,
                    )?));
                }
                if self.find_inherent_impl(self_ty, &mname, true).is_some() {
                    self.diags.push(
                        Diagnostic::error(
                            codes::E0403,
                            member.span,
                            format!("`{mname}` is a method, so it is called on a value"),
                        )
                        .with_label("called on the type itself")
                        .with_note(format!(
                            "make a `{tyname}` first, then call `value.{mname}(…)` on it."
                        )),
                    );
                    if let Some(a) = args {
                        self.synth_args_loosely(a)?;
                    }
                    return Ok(Some(self.error_ty()));
                }
                Ok(None)
            }
            _ => Ok(None),
        }
    }

    /// The type item a member-expression base names, if any: a bare
    /// type name or `ns.Type`.
    fn type_target(&self, m: MemberExpr<'_>) -> Option<(usize, String)> {
        let base = m.base()?;
        let target = if base.kind == SyntaxKind::PathExpr {
            let t = PathExpr::cast(base)?.ident()?;
            let name = self.text(t.span);
            if self.lookup_local(&name).is_some() {
                return None;
            }
            self.named_struct_target(&name)?
        } else if base.kind == SyntaxKind::MemberExpr {
            self.namespace_member(MemberExpr::cast(base)?)?
        } else {
            return None;
        };
        match self.sigs.get(target.0, &target.1) {
            Some(ItemSig::Enum { .. } | ItemSig::Struct(_) | ItemSig::Distinct { .. }) => {
                Some(target)
            }
            _ => None,
        }
    }
    // A selected function is a value, not a second module (#1618). Look up
    // the actual declaration: the spelling may be an alias, or a local may
    // have hidden the import. Do not intercept successful trait dispatch.
    fn function_method_error(&self, base: &GreenNode, member: Span) -> Option<Diagnostic> {
        let bound = self.text(PathExpr::cast(base)?.ident()?.span);
        if self.lookup_local(&bound).is_some() {
            return None;
        }
        let (module, item) = self.named_fn_target(&bound)?;
        let ItemSig::Fn(_) = self.sigs.get(module, &item)? else {
            return None;
        };
        let declaration = self.pkg().tables[module].get(&item)?.name_span;
        let owner = &self.pkg().modules[module];
        let (what, hint) = if module == self.module {
            (
                "a function".to_string(),
                format!("Call `{bound}(…)` directly."),
            )
        } else {
            let path = owner.dotted();
            let leaf = owner.path.last()?;
            (
                format!("a function of `{path}`"),
                format!(
                    "Call `{bound}(…)` directly, or write `use {path}` and call `{leaf}.{item}(…)`."
                ),
            )
        };
        Some(
            Diagnostic::error(
                codes::E0403,
                member,
                format!("`{bound}` is {what}, not a module"),
            )
            .with_label(format!("no method named `{}`", self.text(member)))
            .with_secondary(declaration, format!("`{item}` is declared here"))
            .with_note(hint),
        )
    }

    /// `recv.method(args)` — the fixed resolution order:
    /// (1) inherent methods of the receiver's type; (2) trait methods
    /// from traits *in scope*, coherence making the impl unique per
    /// trait; ambiguity across traits is E0803 (qualify), a method on
    /// an out-of-scope trait is E0807 (import). No fallback chains, no
    /// receiver auto-transform — the receiver is a place and its mode
    /// is explicit (X1/E0804).
    fn method_call(
        &mut self,
        m: MemberExpr<'_>,
        e: &GreenNode,
        args: Option<ArgList<'_>>,
    ) -> R<TyId> {
        let (Some(base), Some(member)) = (m.base(), m.member()) else {
            if let Some(a) = args {
                self.synth_args_loosely(a)?;
            }
            return Ok(self.error_ty());
        };
        let mname = self.text(member.span);
        let recv_mode = if base.kind == SyntaxKind::ParenExpr {
            ParenExpr::cast(base).and_then(|p| p.mode())
        } else {
            None
        };
        let recv_ty = match self.synth_expr(base) {
            Ok(ty) => ty,
            // A generic or moded function cannot be used as a value, so
            // these names never reach the concrete receiver lookup below.
            Err(stop) => {
                let Some(diag) = self.function_method_error(base, member.span) else {
                    return Err(stop);
                };
                self.diags.push(diag);
                if let Some(a) = args {
                    self.synth_args_loosely(a)?;
                }
                return Ok(self.error_ty());
            }
        };
        match self.kind_of(recv_ty) {
            TyKind::Error | TyKind::Never => {
                if let Some(a) = args {
                    self.synth_args_loosely(a)?;
                }
                Ok(self.error_ty())
            }
            TyKind::Var(_) => Err(NotYet {
                construct: "a method call on a value whose type is still being inferred",
                span: e.span,
            }),
            // An opaque type (`Buf[2 + 2]`, a spelling the table has no
            // home for) carries no method surface the checker can read.
            // Not std data — wolf-lang#409 moved that surface to the home modules.
            TyKind::Unsupported(_) => Err(NotYet {
                construct: "a method on a value whose type this checker cannot spell yet",
                span: e.span,
            }),
            // The Tier-2 builtins: shared/weak cells and the
            // prelude containers carry their typed stub methods.
            TyKind::Shared(_)
            | TyKind::Weak(_)
            | TyKind::List(_)
            | TyKind::Pool(_)
            | TyKind::Map(..) => {
                self.tier2_method_call(base, recv_ty, recv_mode, member.span, &mname, e, args)
            }
            // The conc builtins (spec 03): channel ops, the scope's
            // `spawn`, and (`8f49989`) the proc verbs + exit-reason
            // predicates. `Mutex` has no methods by design —
            // acquisition is the `when` construct.
            TyKind::Chan(_)
            | TyKind::TaskScope
            | TyKind::Mutex(_)
            | TyKind::Proc(_)
            | TyKind::ExitReason => {
                self.conc_method_call(base, recv_ty, recv_mode, member.span, &mname, e, args)
            }
            // `01ab40c` — the builtin `str` surface.
            TyKind::Prim(Prim::Str) => {
                self.str_method_call(base, recv_ty, recv_mode, member.span, &mname, e, args)
            }
            // The raw tier's builtin pointer methods (strict
            // provenance ops + the null probe).
            TyKind::Ptr(_) => {
                self.ptr_method_call(base, recv_ty, recv_mode, member.span, &mname, e, args)
            }
            TyKind::Rigid(param) => self.archetype_method_call(
                &param,
                base,
                recv_ty,
                recv_mode,
                member.span,
                &mname,
                e,
                args,
            ),
            TyKind::Dyn { module, name } => self.dyn_method_call(
                TraitRef {
                    module: module as usize,
                    name,
                },
                base,
                recv_ty,
                recv_mode,
                member.span,
                &mname,
                e,
                args,
            ),
            _ => self.concrete_method_call(base, recv_ty, recv_mode, member.span, &mname, e, args),
        }
    }

    /// Is `tr` in scope here — defined in this module, or imported?
    fn trait_in_scope(&self, tr: &TraitRef) -> bool {
        if tr.module == self.module {
            return true;
        }
        bindings_for(self.pkg(), self.module, self.file)
            .iter()
            .any(|b| {
                matches!(&b.target, BindTarget::Item { module, name }
                if *module == tr.module && *name == tr.name)
            })
    }

    /// The first inherent impl of `recv` carrying `mname` (with or
    /// without `self` per `want_self`). Trial-unified, rolled back.
    fn find_inherent_impl(&mut self, recv: TyId, mname: &str, want_self: bool) -> Option<usize> {
        for (i, imp) in self.sigs.impls.iter().enumerate() {
            if imp.trait_ref.is_some() {
                continue;
            }
            if !imp
                .methods
                .iter()
                .any(|mm| mm.name == mname && mm.has_self == want_self)
            {
                continue;
            }
            let snap = self.vars.snapshot();
            let ok =
                traits::impl_self_matches(self.sigs, &mut self.lo.table, &mut self.vars, i, recv);
            self.vars.rollback(snap);
            if ok {
                return Some(i);
            }
        }
        None
    }

    /// Commit an impl instantiation against the receiver: fresh vars
    /// for the impl's generics (bounds become obligations), self type
    /// unified with the receiver.
    fn instantiate_impl(&mut self, idx: usize, recv: TyId, span: Span) -> BTreeMap<String, TyId> {
        let generics = self.sigs.impls[idx].generics.clone();
        let self_ty = self.sigs.impls[idx].self_ty;
        let mut map = BTreeMap::new();
        for g in &generics {
            let v = self.fresh(NumKind::Any, span);
            map.insert(g.name.clone(), v);
            for b in &g.bounds {
                self.obligate(
                    v,
                    TraitRef {
                        module: b.module,
                        name: b.name.clone(),
                    },
                    span,
                    Some(b.span),
                    OblOrigin::Instantiation {
                        callee: "this impl".to_string(),
                        param: g.name.clone(),
                    },
                );
            }
        }
        let self_inst = subst(&mut self.lo.table, self_ty, &map);
        let _ = unify(&mut self.lo.table, &mut self.vars, self_inst, recv);
        map
    }

    /// Resolution step 2 for a concrete receiver.
    /// `[type.method.resolve]` step (2) (wolf-lang#409, wolf-lang#390): a method
    /// the builtin surface does not answer on a std data type resolves
    /// to its home module's `pub fn` of that name (`[type.method.home]`),
    /// and the call IS that free call — the receiver checked against the
    /// first parameter with the function's generics fresh, the arguments
    /// against the rest. `None`: the receiver has no home module, or the
    /// module has no `pub fn` so named (the caller's next step decides).
    #[allow(clippy::too_many_arguments)]
    fn home_method_call(
        &mut self,
        base: &GreenNode,
        recv_ty: TyId,
        recv_mode: Option<wolf_ast::ParamMode>,
        member_span: Span,
        mname: &str,
        e: &GreenNode,
        args: Option<ArgList<'_>>,
    ) -> Option<R<TyId>> {
        let home = home_of(&self.kind_of(recv_ty))?;
        let pkg = self.pkg();
        let module = pkg
            .modules
            .iter()
            .position(|m| m.path.len() == 2 && m.path[0] == "std" && m.path[1] == home)?;
        let item = pkg.tables[module].get(mname)?;
        if item.kind != ItemKind::Fn || item.vis != Vis::Pub {
            return None;
        }
        let Some(ItemSig::Fn(sig)) = self.sigs.get(module, mname).cloned() else {
            return None;
        };
        // A candidate's first parameter is spelled with the receiver's
        // type constructor; a `pub fn` over something else is not a
        // method of this type at all.
        let p0 = sig.params.first()?.ty;
        if home_of(&self.kind_of(p0)) != Some(home) {
            return None;
        }
        // Trial: does the receiver fit the first parameter? A name that
        // exists and does not fit is E0403 naming what it takes.
        let snap = self.vars.snapshot();
        let mut map = BTreeMap::new();
        for g in &sig.generics {
            let v = self.vars.fresh(&mut self.lo.table, 0, NumKind::Any, e.span);
            map.insert(g.name.clone(), v);
        }
        let want = subst(&mut self.lo.table, p0, &map);
        let fits = unify(&mut self.lo.table, &mut self.vars, want, recv_ty).is_ok();
        self.vars.rollback(snap);
        if !fits {
            let shown = self.show(recv_ty);
            let takes = self.show(p0);
            self.diags.push(
                Diagnostic::error(
                    codes::E0403,
                    member_span,
                    format!("`{shown}` has no method named `{mname}`"),
                )
                .with_label("no method for this receiver")
                .with_secondary(
                    sig.name_span,
                    format!("`std.{home}.{mname}` is declared here"),
                )
                .with_note(format!(
                    "`std.{home}.{mname}` takes `{takes}` as its first parameter, and a \
                     `{shown}` receiver does not fit it ([type.method.resolve])."
                )),
            );
            if let Some(a) = args {
                return Some(self.synth_args_loosely(a).map(|_| self.error_ty()));
            }
            return Some(Ok(self.error_ty()));
        }
        self.dispatch.push((
            e.span,
            Dispatch::Home {
                module,
                name: mname.to_string(),
            },
        ));
        self.member_refs.push((member_span, sig.name_span));
        Some(self.dispatch_method(
            mname,
            &sig,
            BTreeMap::new(),
            sig.name_span,
            base,
            recv_ty,
            recv_mode,
            e,
            args,
        ))
    }

    /// No step found `mname` on a std data type: E0301 when no std is
    /// configured (`[type.method.root]` — the home module is where the
    /// method would come from), E0403 otherwise, and `take` names the
    /// slices (`[type.method.take]`).
    fn home_miss(
        &mut self,
        recv_ty: TyId,
        member_span: Span,
        mname: &str,
        args: Option<ArgList<'_>>,
    ) -> R<TyId> {
        let shown = self.show(recv_ty);
        let home = home_of(&self.kind_of(recv_ty)).unwrap_or("list");
        if mname == "take" {
            self.diags.push(
                Diagnostic::error(
                    codes::E0403,
                    member_span,
                    format!("`{shown}` has no method named `take`"),
                )
                .with_label("`take` is the ownership verb, never a method")
                .with_note(
                    "the first `n` elements are the slice `xs[..n]`, which faults \
                     `bounds` past the end, and `xs[..min(n, xs.len)]` stops at it; \
                     the rest after them is `xs[n..]` ([type.method.take]).",
                ),
            );
        } else if !self.pkg().has_std_root {
            self.diags.push(
                Diagnostic::error(
                    codes::E0301,
                    member_span,
                    format!("`{mname}` is not a builtin method of `{shown}`"),
                )
                .with_label(format!(
                    "a `{shown}` method outside the builtins comes from `std.{home}`"
                ))
                .with_note(format!(
                    "no standard library is configured, so `std.{home}` cannot answer this \
                     call ([type.method.root]). Point wolf at a wolf-std checkout with \
                     `--std-root <dir>`, the `WOLF_STD` environment variable, or a `std` \
                     path dependency in `wolf.pkg`."
                )),
            );
        } else {
            self.diags.push(
                Diagnostic::error(
                    codes::E0403,
                    member_span,
                    format!("`{shown}` has no method named `{mname}`"),
                )
                .with_label("unknown method")
                .with_note(format!(
                    "neither the builtin methods of `{shown}` nor a `pub fn {mname}` of \
                     `std.{home}` taking it first answer this call ([type.method.resolve])."
                )),
            );
        }
        if let Some(a) = args {
            self.synth_args_loosely(a)?;
        }
        Ok(self.error_ty())
    }

    #[allow(clippy::too_many_arguments)]
    fn concrete_method_call(
        &mut self,
        base: &GreenNode,
        recv_ty: TyId,
        recv_mode: Option<wolf_ast::ParamMode>,
        member_span: Span,
        mname: &str,
        e: &GreenNode,
        args: Option<ArgList<'_>>,
    ) -> R<TyId> {
        // o1 (wolf-lang#879, `[type.row.operand]`): a method call reads
        // its receiver as a member read does, so `rest.starts_with("4")`
        // on a `str ! {none}` is E0409 at the receiver — never the
        // "methods on builtin types" refusal at the foot of this
        // function, and ahead of every resolution step, so no impl (a
        // blanket one included) reads a row the clause says nothing
        // reads. The arguments are typed loosely, as every refusal
        // here types them, so an error inside one is still reported.
        if matches!(self.kind_of(recv_ty), TyKind::ErrUnion(..)) {
            self.report_row_member(base.span, recv_ty, &format!(".{mname}(…)"));
            if let Some(a) = args {
                self.synth_args_loosely(a)?;
            }
            return Ok(self.error_ty());
        }
        // (1) Inherent methods win — the type's own impl blocks.
        if let Some(idx) = self.find_inherent_impl(recv_ty, mname, true) {
            let map = self.instantiate_impl(idx, recv_ty, base.span);
            let method = self.sigs.impls[idx]
                .methods
                .iter()
                .find(|mm| mm.name == mname && mm.has_self)
                .cloned()
                .expect("found above");
            // `2c6980a`: the dispatch record carries the type's HEAD name —
            // `Pair`, not `Pair[int, str]` — because the record is the
            // lowering's impl-lookup key and the instance's arguments
            // travel through the recorded expression types instead.
            // Non-nominal receivers keep their rendering (builtins
            // never reach a user impl).
            let head = match self.kind_of(recv_ty) {
                TyKind::Nominal { name, .. } => name,
                _ => self.show(recv_ty),
            };
            self.dispatch.push((
                e.span,
                Dispatch::Inherent {
                    ty: head,
                    method: mname.to_string(),
                },
            ));
            self.member_refs.push((member_span, method.name_span));
            return self.dispatch_method(
                mname,
                &method.sig,
                map,
                method.name_span,
                base,
                recv_ty,
                recv_mode,
                e,
                args,
            );
        }
        // wolf-lang#409 — a range's home module (`std.range`) answers before
        // the traits, `[type.method.resolve]`'s order.
        if let Some(r) =
            self.home_method_call(base, recv_ty, recv_mode, member_span, mname, e, args)
        {
            return r;
        }
        // (2) Trait methods from impls whose trait the receiver's type
        // implements; scope decides visibility, coherence uniqueness.
        let mut hits: Vec<TraitRef> = Vec::new();
        let mut out_of_scope: Vec<TraitRef> = Vec::new();
        for i in 0..self.sigs.impls.len() {
            let Some(tr) = self.sigs.impls[i].trait_ref.clone() else {
                continue;
            };
            let Some(td) = self.sigs.traits.get(&tr) else {
                continue;
            };
            if !td.params.is_empty() {
                continue; // parameterized traits dispatch qualified (bracket surface)
            }
            if !td.method(mname).is_some_and(|mm| mm.has_self) {
                continue;
            }
            let snap = self.vars.snapshot();
            let ok = traits::impl_self_matches(
                self.sigs,
                &mut self.lo.table,
                &mut self.vars,
                i,
                recv_ty,
            );
            self.vars.rollback(snap);
            if !ok {
                continue;
            }
            let bucket = if self.trait_in_scope(&tr) {
                &mut hits
            } else {
                &mut out_of_scope
            };
            if !bucket.contains(&tr) {
                bucket.push(tr);
            }
        }
        match hits.len() {
            1 => {
                let tr = hits.remove(0);
                let method = self
                    .sigs
                    .traits
                    .get(&tr)
                    .and_then(|td| td.method(mname))
                    .cloned()
                    .expect("candidate has the method");
                let mut map = BTreeMap::new();
                map.insert("Self".to_string(), recv_ty);
                self.dispatch.push((
                    e.span,
                    Dispatch::Trait {
                        module: tr.module,
                        name: tr.name.clone(),
                        method: mname.to_string(),
                        dyn_call: false,
                    },
                ));
                self.member_refs.push((member_span, method.name_span));
                self.dispatch_method(
                    mname,
                    &method.sig,
                    map,
                    method.name_span,
                    base,
                    recv_ty,
                    recv_mode,
                    e,
                    args,
                )
            }
            0 => {
                if !out_of_scope.is_empty() {
                    self.report_out_of_scope_trait(member_span, mname, &out_of_scope);
                    if let Some(a) = args {
                        self.synth_args_loosely(a)?;
                    }
                    return Ok(self.error_ty());
                }
                // A callable field? `p.f(x)` calls through the field's
                // type — fields and methods share no namespace magic,
                // but the classic typo deserves the right answer.
                if let TyKind::Nominal { module, name, .. } = self.kind_of(recv_ty)
                    && let Some(ItemSig::Struct(s)) = self.sigs.get(module as usize, &name).cloned()
                    && let Some(f) = s.fields.iter().find(|f| f.name == mname)
                {
                    let m_node = e
                        .nodes()
                        .find(|n| n.kind == SyntaxKind::MemberExpr)
                        .unwrap_or(e);
                    return self.call_by_type(f.ty, m_node, e, args);
                }
                if matches!(self.kind_of(recv_ty), TyKind::Range(_)) {
                    return self.home_miss(recv_ty, member_span, mname, args);
                }
                if matches!(self.kind_of(recv_ty), TyKind::Fn(..))
                    && let Some(diag) = self.function_method_error(base, member_span)
                {
                    self.diags.push(diag);
                    if let Some(a) = args {
                        self.synth_args_loosely(a)?;
                    }
                    return Ok(self.error_ty());
                }
                // Builtin receivers (int, …) grow their methods with the
                // standard library — an honest refusal, not a typo
                // report, for now.
                if !matches!(self.kind_of(recv_ty), TyKind::Nominal { .. }) {
                    return Err(NotYet {
                        construct: "methods on builtin types (the std surface)",
                        span: e.span,
                    });
                }
                self.report_unknown_method(recv_ty, member_span, mname);
                if let Some(a) = args {
                    self.synth_args_loosely(a)?;
                }
                Ok(self.error_ty())
            }
            _ => {
                self.report_method_ambiguity(base, member_span, mname, &hits, e, args)?;
                Ok(self.error_ty())
            }
        }
    }

    /// A method call on an archetype receiver: the bounds are the
    /// whole story (the golden rule).
    #[allow(clippy::too_many_arguments)]
    fn archetype_method_call(
        &mut self,
        param: &str,
        base: &GreenNode,
        recv_ty: TyId,
        recv_mode: Option<wolf_ast::ParamMode>,
        member_span: Span,
        mname: &str,
        e: &GreenNode,
        args: Option<ArgList<'_>>,
    ) -> R<TyId> {
        let bs = self.bounds.get(param).cloned().unwrap_or_default();
        let mut hits: Vec<TraitRef> = Vec::new();
        for b in &bs {
            let tr = TraitRef {
                module: b.module,
                name: b.name.clone(),
            };
            if let Some(td) = self.sigs.traits.get(&tr)
                && td.params.is_empty()
                && td.method(mname).is_some_and(|mm| mm.has_self)
                && !hits.contains(&tr)
            {
                hits.push(tr);
            }
        }
        match hits.len() {
            1 => {
                let tr = hits.remove(0);
                let method = self
                    .sigs
                    .traits
                    .get(&tr)
                    .and_then(|td| td.method(mname))
                    .cloned()
                    .expect("candidate has the method");
                let mut map = BTreeMap::new();
                map.insert("Self".to_string(), recv_ty);
                self.dispatch.push((
                    e.span,
                    Dispatch::Trait {
                        module: tr.module,
                        name: tr.name.clone(),
                        method: mname.to_string(),
                        dyn_call: false,
                    },
                ));
                self.member_refs.push((member_span, method.name_span));
                self.dispatch_method(
                    mname,
                    &method.sig,
                    map,
                    method.name_span,
                    base,
                    recv_ty,
                    recv_mode,
                    e,
                    args,
                )
            }
            0 => {
                let provider = {
                    let mut ps = self
                        .sigs
                        .traits
                        .values()
                        .filter(|td| td.method(mname).is_some_and(|mm| mm.has_self))
                        .map(|td| td.name.clone());
                    let first = ps.next();
                    match (first, ps.next()) {
                        (Some(f), None) => Some(f),
                        _ => None,
                    }
                };
                self.golden_rule_missing(
                    member_span,
                    param,
                    &format!("a method `{mname}`"),
                    provider,
                );
                if let Some(a) = args {
                    self.synth_args_loosely(a)?;
                }
                Ok(self.error_ty())
            }
            _ => {
                self.report_method_ambiguity(base, member_span, mname, &hits, e, args)?;
                Ok(self.error_ty())
            }
        }
    }

    /// A `dyn Trait` receiver dispatches through its own trait's
    /// method set — resolution is identical to the static path (the
    /// strategy is invisible here; witness layout is c05's).
    #[allow(clippy::too_many_arguments)]
    fn dyn_method_call(
        &mut self,
        tr: TraitRef,
        base: &GreenNode,
        recv_ty: TyId,
        recv_mode: Option<wolf_ast::ParamMode>,
        member_span: Span,
        mname: &str,
        e: &GreenNode,
        args: Option<ArgList<'_>>,
    ) -> R<TyId> {
        let Some(td) = self.sigs.traits.get(&tr) else {
            if let Some(a) = args {
                self.synth_args_loosely(a)?;
            }
            return Ok(self.error_ty());
        };
        let Some(method) = td.method(mname).filter(|mm| mm.has_self).cloned() else {
            let names: Vec<&str> = td
                .methods
                .iter()
                .filter(|mm| mm.has_self)
                .map(|mm| mm.name.as_str())
                .collect();
            let mut d = Diagnostic::error(
                codes::E0403,
                member_span,
                format!("`dyn {}` has no method named `{mname}`", tr.name),
            )
            .with_label("unknown method")
            .with_secondary(td.name_span, format!("`{}` is declared here", tr.name));
            if let Some(hit) = wolf_diag::suggest::best_match(mname, &names) {
                d = d.with_suggestion(Suggestion::new(
                    format!("did you mean `{hit}`?"),
                    vec![(member_span, hit.to_string())],
                    Applicability::Maybe,
                ));
            }
            self.diags.push(d);
            if let Some(a) = args {
                self.synth_args_loosely(a)?;
            }
            return Ok(self.error_ty());
        };
        let mut map = BTreeMap::new();
        map.insert("Self".to_string(), recv_ty);
        self.dispatch.push((
            e.span,
            Dispatch::Trait {
                module: tr.module,
                name: tr.name.clone(),
                method: mname.to_string(),
                dyn_call: true,
            },
        ));
        self.member_refs.push((member_span, method.name_span));
        self.dispatch_method(
            mname,
            &method.sig,
            map,
            method.name_span,
            base,
            recv_ty,
            recv_mode,
            e,
            args,
        )
    }

    /// The shared tail of every dispatch: the X1 receiver-mode law,
    /// the receiver against the `self` parameter, arguments against
    /// the rest, generics instantiated argument-first.
    #[allow(clippy::too_many_arguments)]
    fn dispatch_method(
        &mut self,
        label: &str,
        sig: &FnSig,
        mut map: BTreeMap<String, TyId>,
        decl_span: Span,
        recv: &GreenNode,
        recv_ty: TyId,
        recv_mode: Option<wolf_ast::ParamMode>,
        e: &GreenNode,
        args: Option<ArgList<'_>>,
    ) -> R<TyId> {
        // Every trait route writes its dispatch record at this call's
        // span before arriving here; read it before the arguments add
        // records of their own.
        let callee = match self.dispatch.last() {
            Some((
                at,
                Dispatch::Trait {
                    module,
                    name,
                    method,
                    ..
                },
            )) if *at == e.span => Callee::Trait {
                trait_ref: TraitRef {
                    module: *module,
                    name: name.clone(),
                },
                method: method.clone(),
            },
            _ => Callee::Declared(decl_span),
        };
        for g in &sig.generics {
            if map.contains_key(&g.name) {
                continue;
            }
            let v = self.fresh(NumKind::Any, e.span);
            map.insert(g.name.clone(), v);
            for b in &g.bounds {
                self.obligate(
                    v,
                    TraitRef {
                        module: b.module,
                        name: b.name.clone(),
                    },
                    e.span,
                    Some(b.span),
                    OblOrigin::Instantiation {
                        callee: label.to_string(),
                        param: g.name.clone(),
                    },
                );
            }
        }
        let Some(selfp) = sig.params.first().cloned() else {
            if let Some(a) = args {
                self.synth_args_loosely(a)?;
            }
            return Ok(self.error_ty());
        };
        self.calls.push((
            e.span,
            CallSig {
                callee: label.to_string(),
                decl_span: Some(decl_span),
                has_self: true,
                ctor: false,
                params: sig.params.clone(),
                c_call: false,
                variadic: false,
            },
        ));
        self.receiver_mode_law(recv, recv_mode, selfp.mode, label, decl_span);
        let pty = subst(&mut self.lo.table, selfp.ty, &map);
        let exp = Expect {
            ty: pty,
            reason: Reason::Receiver(label.to_string()),
            because: Some(decl_span),
        };
        self.expect_unify(recv.span, recv_ty, &exp);
        let arg_nodes: Vec<_> = args.into_iter().flat_map(|a| a.args()).collect();
        let wants = sig.params.len().saturating_sub(1);
        if arg_nodes.len() != wants {
            self.wrong_arg_count(label, e.span, Some(decl_span), wants, arg_nodes.len());
        }
        for (i, arg) in arg_nodes.iter().enumerate() {
            let Some(v) = Arg::value(*arg) else { continue };
            match sig.params.get(i + 1) {
                Some(p) => {
                    let pty = subst(&mut self.lo.table, p.ty, &map);
                    let exp = Expect {
                        ty: pty,
                        reason: Reason::ArgOfCall {
                            callee: label.to_string(),
                            index: i,
                        },
                        because: Some(p.span),
                    };
                    self.check_expr(v, &exp)?;
                }
                None => {
                    self.synth_expr(v)?;
                }
            }
        }
        self.note_instantiation(callee, e.span, &map);
        let ret = subst(&mut self.lo.table, sig.ret, &map);
        Ok(self.normalize(ret))
    }

    /// The bare binding a place expression names, if it is one
    /// (`x`, `(x)`) — #325's subject key, so a mode refusal and the
    /// `mut`-parameter lint can be told to be about the same name.
    fn bare_place_name(&self, n: &GreenNode) -> Option<String> {
        let mut root = n;
        while root.kind == SyntaxKind::ParenExpr {
            root = root.nodes().next()?;
        }
        if root.kind != SyntaxKind::PathExpr {
            return None;
        }
        let idents: Vec<_> = root
            .tokens()
            .filter(|t| t.kind == SyntaxKind::Ident)
            .collect();
        let [one] = idents[..] else { return None };
        Some(self.text(one.span))
    }

    /// E0804 — the X1 receiver-mode law: the call site spells exactly
    /// the mode the method declares (`(mut p).norm()`), and no mode
    /// for `read self`. Syntax only; exclusivity itself is c04.
    fn receiver_mode_law(
        &mut self,
        recv: &GreenNode,
        given: Option<wolf_ast::ParamMode>,
        declared: Option<wolf_ast::ParamMode>,
        method: &str,
        decl_span: Span,
    ) {
        use wolf_ast::ParamMode;
        if given == declared {
            return;
        }
        let word = |m: ParamMode| match m {
            ParamMode::Mut => "mut",
            ParamMode::Take => "take",
        };
        match (declared, given) {
            (Some(dm), None) => {
                let kw = word(dm);
                let lo = Span::new(recv.span.file, recv.span.lo, recv.span.lo);
                let hi = Span::new(recv.span.file, recv.span.hi, recv.span.hi);
                let subject = self.bare_place_name(recv);
                self.diags.push(
                    Diagnostic::error(
                        codes::E0804,
                        recv.span,
                        format!(
                            "`{method}` takes its receiver `{kw}`, but the call site does not say so"
                        ),
                    )
                    .with_label(format!("write the mode here: `({kw} …)`"))
                    .with_secondary(decl_span, format!("`{method}` declares `{kw} self` here"))
                    .with_note(
                        "the receiver mirrors argument modes: exclusive or \
                         consuming access is spelled where the reader can see it.",
                    )
                    .with_suggestion(Suggestion::new(
                        format!("spell the receiver mode: `({kw} …)`"),
                        vec![(lo, format!("({kw} ")), (hi, ")".to_string())],
                        Applicability::MachineApplicable,
                    ))
                    // #325: the receiver this refusal names. W1002 on
                    // the same parameter is standing down on it — the
                    // unspelled write IS a write, and the two fix-its
                    // point opposite ways.
                    .about_opt(subject, recv.span),
                );
            }
            (None, Some(gm)) => {
                let kw = word(gm);
                let inner = ParenExpr::cast(recv)
                    .and_then(|p| p.expr())
                    .map(|n| self.text(n.span))
                    .unwrap_or_default();
                let mut d = Diagnostic::error(
                    codes::E0804,
                    recv.span,
                    format!("`{method}` reads its receiver, so the call site writes no mode"),
                )
                .with_label(format!("`{kw}` marks nothing here"))
                .with_secondary(decl_span, format!("`{method}` is declared here"))
                .with_note(
                    "a bare receiver is the `read` mode — absence is the syntax \
                     ([mem.tier0.mode]).",
                );
                if !inner.is_empty() {
                    d = d.with_suggestion(Suggestion::new(
                        "drop the mode".to_string(),
                        vec![(recv.span, inner)],
                        Applicability::MachineApplicable,
                    ));
                }
                self.diags.push(d);
            }
            (Some(dm), Some(_)) => {
                let dkw = word(dm);
                let mode_tok = recv
                    .tokens()
                    .find(|t| matches!(t.kind, SyntaxKind::MutKw | SyntaxKind::TakeKw))
                    .map(|t| t.span)
                    .unwrap_or(recv.span);
                self.diags.push(
                    Diagnostic::error(
                        codes::E0804,
                        mode_tok,
                        format!(
                            "`{method}` takes its receiver `{dkw}`, but the call site says otherwise"
                        ),
                    )
                    .with_label("the modes disagree")
                    .with_secondary(decl_span, format!("`{method}` declares `{dkw} self` here"))
                    .with_suggestion(Suggestion::new(
                        format!("match the declaration: `{dkw}`"),
                        vec![(mode_tok, dkw.to_string())],
                        Applicability::MachineApplicable,
                    )),
                );
            }
            (None, None) => unreachable!("given == declared was handled"),
        }
    }

    /// E0803 — two or more in-scope traits provide the method for
    /// this receiver: no precedence exists; qualify.
    fn report_method_ambiguity(
        &mut self,
        base: &GreenNode,
        member_span: Span,
        mname: &str,
        hits: &[TraitRef],
        e: &GreenNode,
        args: Option<ArgList<'_>>,
    ) -> R<()> {
        let names: Vec<String> = hits.iter().map(|t| t.name.clone()).collect();
        let listed = names
            .iter()
            .map(|n| format!("`{n}`"))
            .collect::<Vec<_>>()
            .join(" and ");
        let recv_text = self.text(base.span);
        let args_text = e
            .nodes()
            .find_map(ArgList::cast)
            .map(|a| {
                a.args()
                    .filter_map(Arg::value)
                    .map(|v| self.text(v.span))
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default();
        let mut d = Diagnostic::error(
            codes::E0803,
            member_span,
            format!("both {listed} provide a `{mname}` for this receiver — say which you mean"),
        )
        .with_label("ambiguous method");
        for n in names.iter().take(2) {
            let qualified = if args_text.is_empty() {
                format!("{n}.{mname}({recv_text})")
            } else {
                format!("{n}.{mname}({recv_text}, {args_text})")
            };
            d = d.with_suggestion(Suggestion::new(
                format!("qualify through `{n}`"),
                vec![(e.span, qualified)],
                Applicability::Maybe,
            ));
        }
        d = d.with_note(
            "trait namespaces are isolated (D28): a silent winner would change \
             meaning when imports change, so the qualified form is the answer.",
        );
        self.diags.push(d);
        if let Some(a) = args {
            self.synth_args_loosely(a)?;
        }
        Ok(())
    }

    /// E0807 — the method exists, but only on traits never imported.
    fn report_out_of_scope_trait(&mut self, member_span: Span, mname: &str, hits: &[TraitRef]) {
        if let [tr] = hits {
            let module_path = self
                .sigs
                .module_names
                .get(tr.module)
                .cloned()
                .unwrap_or_default();
            let use_line = if module_path.is_empty() {
                format!("use {}", tr.name)
            } else {
                format!("use {module_path}.{}", tr.name)
            };
            self.diags.push(
                Diagnostic::error(
                    codes::E0807,
                    member_span,
                    format!(
                        "`{mname}` exists on the trait `{}`, but the trait is not in scope",
                        tr.name
                    ),
                )
                .with_label("resolves through no in-scope trait")
                .with_note(
                    "method calls resolve through the traits in scope, so a new \
                     dependency can never silently change what `.method()` means (D28).",
                )
                .with_suggestion(Suggestion::new(
                    format!("import the trait: `{use_line}`"),
                    vec![(Span::new(member_span.file, 0, 0), format!("{use_line}\n"))],
                    Applicability::Maybe,
                )),
            );
        } else {
            let names = hits
                .iter()
                .map(|t| format!("`{}`", t.name))
                .collect::<Vec<_>>()
                .join(", ");
            self.diags.push(
                Diagnostic::error(
                    codes::E0807,
                    member_span,
                    format!("`{mname}` exists on {names}, but none of them are in scope"),
                )
                .with_label("resolves through no in-scope trait")
                .with_note(format!(
                    "bring the one you mean into scope with `use`, then call it — \
                     qualified (`Trait.{mname}(…)`) or on the receiver."
                )),
            );
        }
    }

    /// E0403 — no method anywhere: typo suggestions over everything
    /// the receiver's type does offer.
    fn report_unknown_method(&mut self, recv_ty: TyId, member_span: Span, mname: &str) {
        let shown = self.show(recv_ty);
        let mut candidates: Vec<String> = Vec::new();
        for imp in &self.sigs.impls {
            // Cheap filter: exact self-type match covers the common case.
            if imp.self_ty == recv_ty || imp.trait_ref.is_some() {
                for mm in &imp.methods {
                    if imp.self_ty == recv_ty && !candidates.contains(&mm.name) {
                        candidates.push(mm.name.clone());
                    }
                }
            }
        }
        if let TyKind::Nominal { module, name, .. } = self.kind_of(recv_ty)
            && let Some(ItemSig::Struct(s)) = self.sigs.get(module as usize, &name)
        {
            for f in &s.fields {
                if !candidates.contains(&f.name) {
                    candidates.push(f.name.clone());
                }
            }
        }
        let refs: Vec<&str> = candidates.iter().map(|s| s.as_str()).collect();
        let mut d = Diagnostic::error(
            codes::E0403,
            member_span,
            format!("`{shown}` has no method named `{mname}`"),
        )
        .with_label("unknown method");
        if let Some(hit) = wolf_diag::suggest::best_match(mname, &refs) {
            d = d.with_suggestion(Suggestion::new(
                format!("did you mean `{hit}`?"),
                vec![(member_span, hit.to_string())],
                Applicability::Maybe,
            ));
        } else if !candidates.is_empty() {
            d = d.with_note(format!("`{shown}` offers: {}", candidates.join(", ")));
        }
        self.diags.push(d);
    }

    // ------------------------------------------------------- members ---

    fn synth_member(&mut self, e: &GreenNode) -> R<TyId> {
        let d = MemberExpr::cast(e).expect("kind");
        if let Some((module, item)) = self.namespace_member(d) {
            return self.item_value_ty(module, &item, e.span);
        }
        // E0004 — `1.e5` parses as member access on an integer; the
        // float the user meant spells its fraction (the c02
        // handoff item).
        if let (Some(base), Some(member)) = (d.base(), d.member())
            && base.kind == SyntaxKind::LiteralExpr
            && base
                .tokens()
                .next()
                .is_some_and(|t| t.kind == SyntaxKind::Int)
        {
            let mtext = self.text(member.span);
            if mtext.len() >= 2
                && mtext.starts_with('e')
                && mtext[1..].chars().all(|c| c.is_ascii_digit())
            {
                let btext = self.text(base.span);
                let fix = format!("{btext}.0{mtext}");
                self.diags.push(
                    Diagnostic::error(
                        codes::E0004,
                        e.span,
                        format!("`{btext}.{mtext}` reads as member access, not a float"),
                    )
                    .with_label(format!("integers have no member `{mtext}`"))
                    .with_note(
                        "a float literal needs digits on both sides of the dot \
                         ([gram.amb.intdot]).",
                    )
                    .with_suggestion(Suggestion::new(
                        format!("write the float out: `{fix}`"),
                        vec![(e.span, fix)],
                        Applicability::MachineApplicable,
                    )),
                );
                return Ok(self.fresh(NumKind::Float, e.span));
            }
        }
        // `8f49989` — duration members on integer literals ([gram.amb.intdot]
        // resolves `1.s` as member access; the member scales into the
        // v0 int nanosecond currency `timeout` consumes —
        // [conc.select.timeout]). Literal bases only: fields named
        // `s`/`ms` on real types stay theirs.
        if let (Some(base), Some(member)) = (d.base(), d.member())
            && base.kind == SyntaxKind::LiteralExpr
            && base
                .tokens()
                .next()
                .is_some_and(|t| t.kind == SyntaxKind::Int)
        {
            let mtext = self.text(member.span);
            if matches!(mtext.as_str(), "s" | "ms" | "us" | "ns") {
                let bt = self.synth_expr(base)?;
                let int_ = self.lo.table.prim(Prim::Int);
                let exp = Expect {
                    ty: int_,
                    reason: Reason::ArgOfCall {
                        callee: "duration".to_string(),
                        index: 0,
                    },
                    because: None,
                };
                self.expect_unify(base.span, bt, &exp);
                return Ok(int_);
            }
        }
        // wolf-lang#593 (`[conc.mm.atomic.order]`): `Order.<mark>` is an order
        // operand's mark, read by the operation that takes it and
        // never synthesized there; anywhere else — where `Order` names
        // nothing in scope — it is E1309 (an `Order` value is not
        // ruled).
        if self.type_target(d).is_none()
            && self.lookup_local("Order").is_none()
            && wolf_ast::atomic::is_order_path(e, |s| self.text(s))
        {
            self.diags.push(
                Diagnostic::error(
                    codes::E1309,
                    e.span,
                    "an `Order` mark is written only as an atomic operation's or a \
                     fence's order operand",
                )
                .with_label("an `Order` used as a value")
                .with_note(
                    "`Order.relaxed` … `Order.seq_cst` choose an instruction where the \
                     operation is compiled; they are not values to store or pass \
                     ([conc.mm.atomic.order])",
                ),
            );
            return Ok(self.error_ty());
        }
        // `Type.Member` in value position: enum variant values.
        if let Some((module, tyname)) = self.type_target(d)
            && let Some(ItemSig::Enum {
                generic,
                variants,
                name_span,
                ..
            }) = self.sigs.get(module, &tyname).cloned()
        {
            let Some(member) = d.member() else {
                return Ok(self.error_ty());
            };
            let mname = self.text(member.span);
            if let Some(v) = variants.iter().find(|v| v.name == mname) {
                self.member_refs.push((member.span, v.span));
            }
            if generic {
                return Err(NotYet {
                    construct: "a generic enum's variants (generic data)",
                    span: e.span,
                });
            }
            return match variants.iter().find(|v| v.name == mname) {
                Some(v) if v.payload.is_empty() => Ok(self.lo.table.intern(TyKind::Nominal {
                    module: module as u32,
                    name: tyname,
                    args: Vec::new(),
                })),
                Some(v) => {
                    self.diags.push(
                        Diagnostic::error(
                            codes::E0402,
                            member.span,
                            format!(
                                "the variant `{mname}` carries {} value{}, but none are given",
                                v.payload.len(),
                                if v.payload.len() == 1 { "" } else { "s" }
                            ),
                        )
                        .with_label("payload-carrying variant")
                        .with_secondary(v.span, format!("`{mname}` is declared here"))
                        .with_note(format!(
                            "construct it with its payload: `{tyname}.{mname}({})`.",
                            vec!["_"; v.payload.len()].join(", ")
                        )),
                    );
                    Ok(self.error_ty())
                }
                None => {
                    let names: Vec<&str> = variants.iter().map(|v| v.name.as_str()).collect();
                    let mut diag = Diagnostic::error(
                        codes::E0403,
                        member.span,
                        format!("`{tyname}` has no variant named `{mname}`"),
                    )
                    .with_label("unknown variant")
                    .with_secondary(name_span, format!("`{tyname}` is defined here"));
                    if let Some(hit) = wolf_diag::suggest::best_match(&mname, &names) {
                        diag = diag.with_suggestion(Suggestion::new(
                            format!("did you mean `{hit}`?"),
                            vec![(member.span, hit.to_string())],
                            Applicability::Maybe,
                        ));
                    } else if !names.is_empty() {
                        diag = diag.with_note(format!("the variants are: {}", names.join(", ")));
                    }
                    self.diags.push(diag);
                    Ok(self.error_ty())
                }
            };
        }
        // Archetype member access (`T.N` — associated consts
        // through the bounds) and trait members outside call position.
        if let Some(base) = d.base()
            && base.kind == SyntaxKind::PathExpr
            && let Some(t) = PathExpr::cast(base).and_then(|p| p.ident())
        {
            let bname = self.text(t.span);
            if self.lookup_local(&bname).is_none() {
                if self.generics.contains(&bname) {
                    let Some(member) = d.member() else {
                        return Ok(self.error_ty());
                    };
                    let mname = self.text(member.span);
                    return self.rigid_member(&bname, member.span, &mname);
                }
                if self.trait_target(&bname).is_some() {
                    return Err(NotYet {
                        construct: "a trait method used as a value",
                        span: e.span,
                    });
                }
            }
        }
        let Some(base) = d.base() else {
            return Ok(self.error_ty());
        };
        let base_ty = self.synth_expr(base)?;
        let Some(member) = d.member() else {
            return Ok(self.error_ty());
        };
        match self.kind_of(base_ty) {
            // o1 (wolf-lang#879, `[type.row.operand]`): a member read is
            // a read, and no read takes a `!T` — `rest.len` on a
            // `str ! {none}` is E0409 at the base, never the std-surface
            // refusal below (and never the payload read through the
            // row, lupin 0.1.55's answer). `<error>` stops the cascade.
            TyKind::ErrUnion(..) => {
                let what = format!(".{}", self.text(member.span));
                self.report_row_member(base.span, base_ty, &what);
                Ok(self.error_ty())
            }
            TyKind::Nominal { module, name, args } => {
                match self.sigs.get(module as usize, &name).cloned() {
                    Some(ItemSig::Struct(s)) => {
                        if s.generic && args.len() != s.generics.len() {
                            // A bare (unapplied) use of a generic
                            // struct — nothing to substitute.
                            return Err(NotYet {
                                construct: "fields of a generic struct (generic data)",
                                span: e.span,
                            });
                        }
                        // `2c6980a`: field types under the receiver's
                        // arguments — `Pair[int, str].a` is `int`.
                        let inst = |me: &mut Self, t: TyId| -> TyId {
                            if s.generics.is_empty() {
                                return t;
                            }
                            let map: std::collections::BTreeMap<String, TyId> = s
                                .generics
                                .iter()
                                .cloned()
                                .zip(args.iter().copied())
                                .collect();
                            crate::types::subst(&mut me.lo.table, t, &map)
                        };
                        let mname = self.text(member.span);
                        match s.fields.iter().find(|f| f.name == mname).cloned() {
                            Some(f) => {
                                self.member_refs.push((member.span, f.span));
                                Ok(inst(self, f.ty))
                            }
                            None => {
                                // The field/method crossover classic:
                                // `p.len` when `len` is a method.
                                if self.find_inherent_impl(base_ty, &mname, true).is_some() {
                                    self.diags.push(
                                        Diagnostic::error(
                                            codes::E0403,
                                            member.span,
                                            format!("`{mname}` is a method, not a field"),
                                        )
                                        .with_label("no `()` call here")
                                        .with_note(
                                            format!(
                                                "call it: `.{mname}(…)` — `p.{mname}` is a \
                                             field access, `p.{mname}()` is a method call."
                                            ),
                                        ),
                                    );
                                    return Ok(self.error_ty());
                                }
                                self.unknown_field(&name, &s, member.span, &mname);
                                Ok(self.error_ty())
                            }
                        }
                    }
                    Some(ItemSig::Enum { .. }) => Err(NotYet {
                        construct: "a method or variant used as a value",
                        span: e.span,
                    }),
                    _ => Err(NotYet {
                        construct: "member access on this type (the std surface)",
                        span: e.span,
                    }),
                }
            }
            TyKind::Tuple(ts) => {
                let mname = self.text(member.span);
                match mname.parse::<usize>() {
                    Ok(i) if i < ts.len() => Ok(ts[i]),
                    Ok(i) => {
                        let shown = self.show(base_ty);
                        self.diags.push(
                            Diagnostic::error(
                                codes::E0403,
                                member.span,
                                format!("`{shown}` has no element {i}"),
                            )
                            .with_label(format!(
                                "the tuple has {} element{}",
                                ts.len(),
                                if ts.len() == 1 { "" } else { "s" }
                            )),
                        );
                        Ok(self.error_ty())
                    }
                    Err(_) => Err(NotYet {
                        construct: "a method used as a value",
                        span: e.span,
                    }),
                }
            }
            TyKind::Error | TyKind::Never => Ok(self.error_ty()),
            // `xs.len` — the one field-shaped member the List
            // stub carries (`b.data.len`, `xs.push(xs.len)` shapes).
            TyKind::List(_) => {
                let mname = self.text(member.span);
                if mname == "len" {
                    Ok(self.lo.table.prim(Prim::Int))
                } else {
                    Err(NotYet {
                        construct: "members on generic std data (the std surface)",
                        span: e.span,
                    })
                }
            }
            // wolf-lang#357 (`[type.range.accessor]`, wolf-lang#24): `r.start`
            // and `r.end` — the two field-shaped members a range
            // carries, spelled without parentheses the way `xs.len`
            // is. `end` is EXCLUSIVE, always: `a..=b` normalized to
            // `b + 1` where it was built, which is what makes
            // `r.end - r.start` the count and `contains` writable at
            // all (the wolf-std F-0030 gap).
            TyKind::Range(t) => {
                let mname = self.text(member.span);
                if mname == "start" || mname == "end" {
                    Ok(t)
                } else {
                    let mut d = Diagnostic::error(
                        codes::E0403,
                        member.span,
                        format!("a range has no member named `{mname}`"),
                    )
                    .with_label("unknown range member");
                    if let Some(hit) = wolf_diag::suggest::best_match(&mname, &["start", "end"]) {
                        d = d.with_suggestion(Suggestion::new(
                            format!("did you mean `{hit}`?"),
                            vec![(member.span, hit.to_string())],
                            Applicability::Maybe,
                        ));
                    } else {
                        d = d.with_note(
                            "a range carries its two endpoints and nothing else: \
                             `start` and `end`, with `end` exclusive \
                             ([type.range.accessor]). The count is `r.end - \
                             r.start`; std.range has the named functions.",
                        );
                    }
                    self.diags.push(d);
                    Ok(self.error_ty())
                }
            }
            // wolf-lang#324: `m.len` — the entry count, the same field-shaped
            // member `List` carries (std.map's `len` reads it).
            TyKind::Map(..) => {
                let mname = self.text(member.span);
                if mname == "len" {
                    Ok(self.lo.table.prim(Prim::Int))
                } else {
                    Err(NotYet {
                        construct: "this `Map` member (the surface is `len` + methods)",
                        span: e.span,
                    })
                }
            }
            // `01ab40c`: `s.len` — byte length, O(1), documented honestly
            // (`"é".len == 2`). The one field-shaped member
            // `str` carries; everything else on `str` is a method.
            TyKind::Prim(Prim::Str) => {
                let mname = self.text(member.span);
                if mname == "len" {
                    Ok(self.lo.table.prim(Prim::Int))
                } else {
                    Err(NotYet {
                        construct: "this `str` member (the surface is `len` + methods)",
                        span: e.span,
                    })
                }
            }
            // A `shared T` cell is referentially transparent for
            // reads — `cfg.limit` reaches the payload's fields
            // ([mem.shared.rc.4]: RC is unobservable; the cell adds no
            // member namespace of its own).
            TyKind::Shared(inner) => match self.kind_of(inner) {
                TyKind::Nominal { module, name, .. } => {
                    match self.sigs.get(module as usize, &name).cloned() {
                        Some(ItemSig::Struct(s)) if !s.generic => {
                            let mname = self.text(member.span);
                            match s.fields.iter().find(|f| f.name == mname) {
                                Some(f) => Ok(f.ty),
                                None => {
                                    self.unknown_field(&name, &s, member.span, &mname);
                                    Ok(self.error_ty())
                                }
                            }
                        }
                        _ => Err(NotYet {
                            construct: "member access on this type (the std surface)",
                            span: e.span,
                        }),
                    }
                }
                _ => Err(NotYet {
                    construct: "member access on this type (the std surface)",
                    span: e.span,
                }),
            },
            // Reflection values (s16): a closed member table per meta
            // kind — semantic values only, no syntax anywhere.
            TyKind::Meta(m) => {
                let mname = self.text(member.span);
                match meta_member_ty(m, &mname) {
                    Some(k) => Ok(self.lo.table.intern(k)),
                    None => {
                        self.unknown_meta_member(m, member.span, &mname);
                        Ok(self.error_ty())
                    }
                }
            }
            TyKind::Var(_) => Err(NotYet {
                construct: "member access on a value whose type is still being inferred",
                span: e.span,
            }),
            _ => Err(NotYet {
                construct: "members on this type (the std surface)",
                span: e.span,
            }),
        }
    }

    /// E0403 for reflection values, with the closed member list.
    fn unknown_meta_member(&mut self, m: MetaTy, span: Span, member: &str) {
        let members = meta_members(m);
        let mut d = Diagnostic::error(
            codes::E0403,
            span,
            format!("`{}` has no member named `{member}`", m.name()),
        )
        .with_label("unknown reflection member");
        if let Some(hit) = wolf_diag::suggest::best_match(member, members) {
            d = d.with_suggestion(Suggestion::new(
                format!("did you mean `{hit}`?"),
                vec![(span, hit.to_string())],
                Applicability::Maybe,
            ));
        } else {
            d = d.with_note(format!("the members are: {}", members.join(", ")));
        }
        self.diags.push(d);
    }

    /// Member access on an archetype (`T.member`): associated consts
    /// resolve through the bounds; anything else is a golden-rule
    /// E0501 at the definition.
    fn rigid_member(&mut self, param: &str, span: Span, mname: &str) -> R<TyId> {
        let bs = self.bounds.get(param).cloned().unwrap_or_default();
        let mut const_hit: Option<TyId> = None;
        let mut const_hits = 0usize;
        let mut assoc_ty = false;
        let mut method = false;
        for b in &bs {
            let tr = TraitRef {
                module: b.module,
                name: b.name.clone(),
            };
            let Some(td) = self.sigs.traits.get(&tr) else {
                continue;
            };
            if let Some(c) = td.assoc_consts.iter().find(|c| c.name == mname) {
                const_hit = Some(c.ty);
                const_hits += 1;
            }
            if td.assoc_types.iter().any(|a| a.name == mname) {
                assoc_ty = true;
            }
            if td.method(mname).is_some() {
                method = true;
            }
        }
        if const_hits > 1 {
            self.diags.push(
                Diagnostic::error(
                    codes::E0501,
                    span,
                    format!(
                        "more than one bound on `{param}` provides a `{mname}` — the use is ambiguous"
                    ),
                )
                .with_label("ambiguous member")
                .with_note(
                    "trait namespaces are isolated, so two bounds may collide on a \
                     name; qualification through the trait is not available yet — for \
                     now, drop one of the colliding bounds here.",
                ),
            );
            return Ok(self.error_ty());
        }
        if let Some(cty) = const_hit {
            let rigid = self.lo.table.intern(TyKind::Rigid(param.to_string()));
            let map: BTreeMap<String, TyId> = [("Self".to_string(), rigid)].into();
            return Ok(subst(&mut self.lo.table, cty, &map));
        }
        if assoc_ty {
            return Err(NotYet {
                construct: "an associated type used as a value (comptime)",
                span,
            });
        }
        if method {
            return Err(NotYet {
                construct: "a trait method used as a value",
                span,
            });
        }
        // No bound provides the member: definition-site E0501, with a
        // bound suggestion when exactly one trait declares it.
        let provider = {
            let mut hits = self
                .sigs
                .traits
                .values()
                .filter(|td| {
                    td.assoc_consts.iter().any(|c| c.name == mname) || td.method(mname).is_some()
                })
                .map(|td| td.name.clone());
            let first = hits.next();
            match (first, hits.next()) {
                (Some(f), None) => Some(f),
                _ => None,
            }
        };
        self.golden_rule_missing(span, param, &format!("a member `{mname}`"), provider);
        Ok(self.error_ty())
    }

    /// E0403 with typo detection against the struct's field names.
    fn unknown_field(&mut self, struct_name: &str, s: &StructSig, span: Span, field: &str) {
        let mut d = Diagnostic::error(
            codes::E0403,
            span,
            format!("`{struct_name}` has no field named `{field}`"),
        )
        .with_label("unknown field")
        .with_secondary(s.name_span, format!("`{struct_name}` is defined here"));
        let names: Vec<&str> = s.fields.iter().map(|f| f.name.as_str()).collect();
        if let Some(hit) = wolf_diag::suggest::best_match(field, &names) {
            d = d.with_suggestion(Suggestion::new(
                format!("did you mean `{hit}`?"),
                vec![(span, hit.to_string())],
                Applicability::Maybe,
            ));
        } else if !names.is_empty() {
            d = d.with_note(format!("the fields are: {}", names.join(", ")));
        }
        self.diags.push(d);
    }

    fn synth_struct_lit(&mut self, e: &GreenNode) -> R<TyId> {
        let d = StructLit::cast(e).expect("kind");
        let Some(path) = d.path() else {
            return Ok(self.error_ty());
        };
        // The struct: a bare name or `ns.Name`.
        let target = if path.kind == SyntaxKind::PathExpr {
            PathExpr::cast(path)
                .and_then(|p| p.ident())
                .map(|t| self.text(t.span))
                .and_then(|name| self.named_struct_target(&name))
        } else if path.kind == SyntaxKind::MemberExpr {
            MemberExpr::cast(path).and_then(|m| self.namespace_member(m))
        } else {
            None
        };
        let Some((module, name)) = target else {
            // Unresolved or non-struct head: resolution reported it, or
            // it is a construct we refuse rather than guess.
            return Err(NotYet {
                construct: "this struct-literal head",
                span: path.span,
            });
        };
        let Some(ItemSig::Struct(sig)) = self.sigs.get(module, &name).cloned() else {
            return Err(NotYet {
                construct: "a literal of a non-struct type",
                span: path.span,
            });
        };
        // `2c6980a`: a generic struct literal instantiates the generic way —
        // one fresh existential per parameter, solved by the field
        // initializers (argument-driven; nothing else drives it). The
        // literal's type carries the solved arguments.
        let inst_map: std::collections::BTreeMap<String, TyId> = sig
            .generics
            .iter()
            .map(|g| (g.clone(), self.fresh(NumKind::Any, e.span)))
            .collect();
        let field_ty = |me: &mut Self, t: TyId| -> TyId {
            if inst_map.is_empty() {
                t
            } else {
                crate::types::subst(&mut me.lo.table, t, &inst_map)
            }
        };
        let mut seen: Vec<String> = Vec::new();
        for init in d.fields() {
            let Some(nt) = FieldInit::name(init) else {
                continue;
            };
            let fname = self.text(nt.span);
            if seen.contains(&fname) {
                self.diags.push(
                    Diagnostic::error(
                        codes::E0408,
                        nt.span,
                        format!("the field `{fname}` is initialized twice"),
                    )
                    .with_label("second initialization")
                    .with_note("each field is written exactly once in a struct literal."),
                );
                continue;
            }
            seen.push(fname.clone());
            let Some(field) = sig.fields.iter().find(|f| f.name == fname).cloned() else {
                self.unknown_field(&name, &sig, nt.span, &fname);
                if let Some(v) = init.value() {
                    self.synth_expr(v)?;
                }
                continue;
            };
            self.member_refs.push((nt.span, field.span));
            let fty = field_ty(self, field.ty);
            // The shorthand `{ x }` carries its own `PathExpr` value
            // since wolf-lang#488 and is checked here like `x: x`; an `x:` with no
            // expression was reported by the parse.
            if let Some(v) = init.value() {
                let exp = Expect {
                    ty: fty,
                    reason: Reason::StructField(fname.clone()),
                    because: Some(field.span),
                };
                self.check_expr(v, &exp)?;
            }
        }
        let missing: Vec<&str> = sig
            .fields
            .iter()
            .filter(|f| !seen.contains(&f.name))
            .map(|f| f.name.as_str())
            .collect();
        if !missing.is_empty() {
            let list = missing
                .iter()
                .map(|m| format!("`{m}`"))
                .collect::<Vec<_>>()
                .join(", ");
            self.diags.push(
                Diagnostic::error(
                    codes::E0408,
                    e.span,
                    format!(
                        "this `{name}` literal is missing the field{} {list}",
                        if missing.len() == 1 { "" } else { "s" }
                    ),
                )
                .with_label("missing fields")
                .with_secondary(sig.name_span, format!("`{name}` is defined here"))
                .with_note("every field is written explicitly — wolf has no defaults yet."),
            );
        }
        let args: Vec<TyId> = sig.generics.iter().map(|g| inst_map[g]).collect();
        Ok(self.lo.table.intern(TyKind::Nominal {
            module: module as u32,
            name,
            args,
        }))
    }

    fn named_struct_target(&self, name: &str) -> Option<(usize, String)> {
        for b in bindings_for(self.pkg(), self.module, self.file) {
            if b.name == name {
                if let BindTarget::Item { module, name } = &b.target {
                    return Some((*module, name.clone()));
                }
                return None;
            }
        }
        if self.pkg().tables[self.module].get(name).is_some() {
            return Some((self.module, name.to_string()));
        }
        None
    }

    // ------------------------------------------------------- control ----

    fn check_cond(&mut self, cond: &GreenNode, reason: Reason) -> R<()> {
        let bool_ = self.lo.table.prim(Prim::Bool);
        let exp = Expect {
            ty: bool_,
            reason,
            because: None,
        };
        self.check_expr(cond, &exp)
    }

    /// wolf-lang#559 (wolf-lang#541 part 2): an `if` with no
    /// `else` (or a chain that ends without one) checked against a
    /// fallible `!()` — the tail of a `-> () ! {…}` function, the operand
    /// of a `return` in one — is still `[type.unit.context]`'s "then-block
    /// of an `if` with no `else`": its blocks are checked against `()`, so
    /// a `!T` tail there is the warned discard (`[type.unit.discard]`),
    /// and the `if`'s own value, `()`, is what the function's `!()` takes
    /// as its ok value. Until wolf-lang#559 the blocks were checked against the
    /// `!()` itself, a raising tail met it, and the raise left the
    /// function with no `?`, no `return` and no W0601 — on all four
    /// machines, and native and release already discarded it in an
    /// else-if chain. The same holds against a still-open result (a
    /// closure body's own variable). Any other expectation keeps the old
    /// path: a plain `()` is the same check, and a non-unit one is the
    /// bare-`if` mismatch either way.
    fn bare_if_at_fallible_unit(&mut self, e: &GreenNode, exp: &Expect) -> Option<Expect> {
        if !chain_is_bare(e) {
            return None;
        }
        let expected = self.shallow(exp.ty);
        match self.lo.table.kind(expected).clone() {
            TyKind::ErrUnion(ok, _) => {
                let ok = self.shallow(ok);
                if !matches!(self.lo.table.kind(ok), TyKind::Unit) {
                    return None;
                }
            }
            // A closure's body checks against its own open result
            // (`check_closure`), so a closure checked against
            // `fn(…) -> () ! {…}` reaches here with that variable, not
            // with the `!()`: the `if`'s value is `()` there too, or the
            // raise would leave the closure where it is discarded in a fn.
            TyKind::Var(v) if matches!(self.vars.kind_of(v), NumKind::Any) => {}
            _ => return None,
        }
        Some(Expect {
            ty: self.lo.table.unit(),
            reason: Reason::BareIf,
            because: Some(e.span),
        })
    }

    fn check_if(&mut self, e: &GreenNode, exp: &Expect) -> R<()> {
        let d = IfExpr::cast(e).expect("kind");
        let Some(header) = d.header() else {
            return self.check_if_inner(e, exp);
        };
        self.push_scope();
        let out = self
            .check_stmt(header)
            .and_then(|()| self.check_if_inner(e, exp));
        self.pop_scope();
        out
    }

    fn check_if_inner(&mut self, e: &GreenNode, exp: &Expect) -> R<()> {
        let d = IfExpr::cast(e).expect("kind");
        if let Some(c) = d.condition() {
            self.check_cond(c, Reason::IfCondition)?;
        }
        if let Some(b) = d.then_block() {
            self.check_block(b, exp)?;
        }
        match d.else_branch() {
            Some(n) if n.kind == SyntaxKind::IfExpr => self.check_if(n, exp)?,
            Some(n) => {
                if let Some(b) = Block::cast(n) {
                    self.check_block(b, exp)?;
                }
            }
            None => {
                let unit = self.lo.table.unit();
                let bare = Expect {
                    ty: exp.ty,
                    reason: Reason::BareIf,
                    because: Some(e.span),
                };
                self.expect_unify(e.span, unit, &bare);
            }
        }
        Ok(())
    }

    /// Synthesis orientation (Candidate A): an `if` synthesizes from
    /// its branches; a mismatch is reported with Elm's honest framing —
    /// neither branch is "expected".
    fn synth_if(&mut self, e: &GreenNode) -> R<TyId> {
        let d = IfExpr::cast(e).expect("kind");
        let Some(header) = d.header() else {
            return self.synth_if_inner(e);
        };
        self.push_scope();
        let out = self
            .check_stmt(header)
            .and_then(|()| self.synth_if_inner(e));
        self.pop_scope();
        out
    }

    fn synth_if_inner(&mut self, e: &GreenNode) -> R<TyId> {
        let d = IfExpr::cast(e).expect("kind");
        if let Some(c) = d.condition() {
            self.check_cond(c, Reason::IfCondition)?;
        }
        let then_ty = match d.then_block() {
            Some(b) => {
                let t = self.synth_block(b)?;
                (t, self.block_value_span(b))
            }
            None => (self.error_ty(), e.span),
        };
        match d.else_branch() {
            None => {
                // `[type.unit.context]`: an `if` with no `else` is a
                // unit context for its block — a `!()` tail is the
                // warned discard, not a mismatch.
                let unit = self.lo.table.unit();
                let exp = Expect {
                    ty: unit,
                    reason: Reason::BareIf,
                    because: Some(e.span),
                };
                if !self.unit_discard(then_ty.1, then_ty.0, &exp)
                    && join(&mut self.lo.table, &mut self.vars, then_ty.0, unit).is_err()
                {
                    self.report_mismatch(then_ty.1, then_ty.0, &exp);
                }
                Ok(unit)
            }
            Some(n) => {
                let (else_ty, else_span) = if n.kind == SyntaxKind::IfExpr {
                    (self.synth_if(n)?, n.span)
                } else if let Some(b) = Block::cast(n) {
                    let t = self.synth_block(b)?;
                    (t, self.block_value_span(b))
                } else {
                    (self.error_ty(), n.span)
                };
                // An `if … else if …` chain that ends without an
                // `else` is a unit context for EVERY block in it
                // (`[type.unit.context]`): the nested `if` already
                // answered `()` for its own, and this block's `!()`
                // tail is the same discard.
                let mut then_t = then_ty.0;
                if n.kind == SyntaxKind::IfExpr && chain_is_bare(n) {
                    let unit = self.lo.table.unit();
                    let exp = Expect {
                        ty: unit,
                        reason: Reason::BareIf,
                        because: Some(e.span),
                    };
                    if self.unit_discard(then_ty.1, then_t, &exp) {
                        then_t = unit;
                    }
                }
                match join(&mut self.lo.table, &mut self.vars, then_t, else_ty) {
                    Ok(t) => Ok(t),
                    Err(err) => {
                        self.branch_disagreement(
                            "if", then_ty.1, then_ty.0, else_span, else_ty, err,
                        );
                        Ok(self.error_ty())
                    }
                }
            }
        }
    }

    /// Elm's honest both-branches framing: neither side is "expected".
    fn branch_disagreement(
        &mut self,
        what: &str,
        first_span: Span,
        first_ty: TyId,
        second_span: Span,
        second_ty: TyId,
        err: UnifyErr,
    ) {
        if let UnifyErr::Occurs { var, ty } = err {
            self.report_occurs(second_span, var, ty);
            return;
        }
        let a = self.show(first_ty);
        let b = self.show(second_ty);
        let (noun, one, article) = if what == "if" {
            ("branches", "branch", "an")
        } else {
            ("arms", "arm", "a")
        };
        self.diags.push(
            Diagnostic::error(
                codes::E0401,
                second_span,
                format!("the {noun} of this `{what}` disagree about its type"),
            )
            .with_label(format!("this {one} is `{b}`"))
            .with_secondary(first_span, format!("but this one is `{a}`"))
            .with_note(format!(
                "{article} `{what}` used as a value produces one type; neither \
                 {one} is more \"right\" — make both `{a}`, or both `{b}`, or \
                 move the `{what}` into statement position."
            )),
        );
    }

    /// `match`: synthesizes from its arms when `exp` is `None`, checks
    /// each arm against `exp` otherwise. Patterns are the full [gram.
    /// pat] grammar; each match is recorded for the body-end
    /// exhaustiveness pass ([`Checker::check_matches`]).
    fn check_match(&mut self, e: &GreenNode, exp: Option<&Expect>) -> R<TyId> {
        let d = MatchExpr::cast(e).expect("kind");
        let scrut_ty = match d.scrutinee() {
            Some(s) => self.synth_expr(s)?,
            None => self.error_ty(),
        };
        // `[type.row.match]` (wolf-lang#510, #497): a `match` over
        // `T ! {row}` has two halves. An arm naming a tag of the row
        // is a row arm (its payload binds as a handler's would); any
        // other pattern is a value pattern over `T`; `_` covers both.
        // The row is consumed here as an `else` consumes it, so the
        // match is an error-trace point ([abi.err.trace]). A row that
        // is not yet a sealed set of tags (a generic row variable) is
        // refused by name, never guessed.
        let fallible: Option<(TyId, TyId, Vec<String>)> = match self.kind_of(scrut_ty) {
            TyKind::ErrUnion(ok, row) => {
                let tags: Vec<String> = match self.kind_of(row) {
                    TyKind::Row { tags, .. } => tags.into_iter().map(|(n, _)| n).collect(),
                    TyKind::Error => Vec::new(),
                    _ => {
                        return Err(NotYet {
                            construct: "`match` over a fallible value whose row is a generic row variable",
                            span: e.span,
                        });
                    }
                };
                if self.fallible_collision(e.span, scrut_ty, ok, &tags) {
                    // One root cause, one report: the arms cannot be
                    // sorted into halves, so they are not typed.
                    return Ok(self.error_ty());
                }
                self.trace_points.push(e.span);
                Some((ok, row, tags))
            }
            _ => None,
        };
        let mut rec = MatchRec {
            span: e.span,
            scrut: scrut_ty,
            arms: Vec::new(),
        };
        let mut joined: Option<(TyId, Span)> = None;
        for arm in d.arms() {
            self.push_scope();
            self.binds
                .arm_tests
                .push((self.scopes.len() - 1, Vec::new()));
            if let Some(p) = arm.pattern() {
                self.open_names(NameFrame::Pattern);
                let outer = self.binds.origin.replace(Origin::Pattern);
                let lowered = match &fallible {
                    Some((ok, row, tags)) => self.fallible_pattern(p, *ok, *row, tags),
                    None => self.match_pattern(p, scrut_ty),
                };
                self.binds.origin = outer;
                let lowered = lowered?;
                self.close_names();
                rec.arms.push((lowered, arm.guard().is_some(), p.span));
            }
            if let Some(g) = arm.guard()
                && let Some(cond) = g.nodes().find(|n| is_expr_kind(n.kind))
            {
                self.check_cond(cond, Reason::MatchGuard)?;
            }
            if let Some(body) = MatchArm::body(arm) {
                match exp {
                    Some(exp) => self.check_expr(body, exp)?,
                    None => {
                        let t = self.synth_expr(body)?;
                        match joined {
                            None => joined = Some((t, body.span)),
                            Some((prev, prev_span)) => {
                                match join(&mut self.lo.table, &mut self.vars, prev, t) {
                                    Ok(j) => joined = Some((j, prev_span)),
                                    Err(err) => {
                                        self.branch_disagreement(
                                            "match", prev_span, prev, body.span, t, err,
                                        );
                                        joined = Some((self.error_ty(), prev_span));
                                    }
                                }
                            }
                        }
                    }
                }
            }
            self.binds.arm_tests.pop();
            self.pop_scope();
        }
        self.match_recs.push(rec);
        match exp {
            Some(exp) => Ok(exp.ty),
            None => Ok(joined
                .map(|(t, _)| t)
                .unwrap_or_else(|| self.lo.table.never())),
        }
    }

    /// One arm pattern over a fallible scrutinee `ok ! row`
    /// (`[type.row.match]`, wolf-lang#510). The half is decided by name
    /// ([`fallible_arm_half`]): a row arm types against the row exactly
    /// as a `match` over a bound row value does (tag by name, payload
    /// arity E0808, unknown tag E0602); a value pattern types against
    /// `ok` exactly as a `match` over `ok` does, and lowers under the
    /// [`exhaust::Ctor::Ok`] constructor so the engine sees the value
    /// half as one case; `_` is the wildcard over both. The shapes the
    /// ruling does not name — an or-pattern mixing the halves, an
    /// `@`-binding at the top of an arm — are refused by name.
    fn fallible_pattern(
        &mut self,
        pat: &GreenNode,
        ok: TyId,
        row: TyId,
        tags: &[String],
    ) -> R<exhaust::Pat> {
        use exhaust::{Ctor, Pat};
        let half = {
            let text = |s: Span| self.text(s);
            let is_tag = |n: &str| tags.iter().any(|t| t == n);
            fallible_arm_half(pat, &text, &is_tag)
        };
        match half {
            Err(construct) => Err(NotYet {
                construct,
                span: pat.span,
            }),
            Ok(FallibleHalf::Both) => Ok(Pat::Wild),
            Ok(FallibleHalf::Row) => self.match_pattern(pat, row),
            Ok(FallibleHalf::Value) => {
                let sub = self.match_pattern(pat, ok)?;
                Ok(Pat::Ctor {
                    ctor: Ctor::Ok,
                    args: vec![sub],
                })
            }
        }
    }

    /// E0816 (`[type.row.match]`): a tag of the row that is also a
    /// variant of the value type. An arm spelling that name could be
    /// either half, and the match never guesses — the whole match is
    /// refused by name, whether or not an arm spells it. `true` when
    /// reported.
    fn fallible_collision(&mut self, span: Span, scrut: TyId, ok: TyId, tags: &[String]) -> bool {
        let Some(vs) = self.scrut_variants(ok) else {
            return false;
        };
        let Some((vname, payload, vspan)) =
            vs.into_iter().find(|(n, ..)| tags.iter().any(|t| t == n))
        else {
            return false;
        };
        let shown_ok = self.show(ok);
        let shown = self.show(scrut);
        let spelled = if payload.is_empty() {
            vname.clone()
        } else {
            format!("{vname}({})", vec!["_"; payload.len()].join(", "))
        };
        self.diags.push(
            Diagnostic::error(
                codes::E0816,
                span,
                format!("the row tag `{vname}` is also a variant of `{shown_ok}`"),
            )
            .with_label(format!(
                "this `match` is over `{shown}`; an arm `{spelled}` could be either half"
            ))
            .with_secondary(vspan, "the variant of the value type")
            .with_note(
                "a `match` over a fallible value sorts its arms by name — a tag of the row \
                 is a row arm, anything else is a value pattern — and it never guesses a \
                 name both halves own. Bind the row first (`else |e| match e { … }`) and \
                 match the value separately, or rename the tag.",
            ),
        );
        true
    }

    /// Type one match pattern against the scrutinee and lower it to
    /// the exhaustiveness IR: wildcards, bindings, literals,
    /// enum variants and error-row tags with payloads, tuples,
    /// or-patterns, `@`-bindings.
    fn match_pattern(&mut self, pat: &GreenNode, scrut: TyId) -> R<exhaust::Pat> {
        use exhaust::{Ctor, Pat};
        match pat.kind {
            SyntaxKind::WildcardPat => Ok(Pat::Wild),
            SyntaxKind::IdentPat => {
                let Some(t) = pat.child_token(SyntaxKind::Ident) else {
                    return Ok(Pat::Wild);
                };
                let name = self.text(t.span);
                // Type-directed (#4): a bare name that spells one of
                // the scrutinee's cases — enum variant or row tag,
                // either letter case — is a test, not a binding
                // (`match err { gone => … }` over `T ! {gone}`). An
                // uppercase non-case still reports (E0403/E0602)
                // rather than silently binding.
                if let Some((cases, open)) = self.scrut_cases(scrut) {
                    if let Some((_, payload)) = cases.iter().find(|(n, _)| *n == name) {
                        if !payload.is_empty() {
                            self.pattern_shape_err(
                                t.span,
                                format!(
                                    "bare `{name}` names a variant that carries {} value{}",
                                    payload.len(),
                                    if payload.len() == 1 { "" } else { "s" }
                                ),
                                format!(
                                    "match its payload too: `{name}({})`",
                                    vec!["_"; payload.len()].join(", ")
                                ),
                            );
                        }
                        let arity = payload.len();
                        // A test binds nothing (`[gram.pat.nullary.scope]`):
                        // the arm's body still sees the outer `name`.
                        let arm_scope = self.scopes.len().wrapping_sub(1);
                        if let Some((at, tests)) = self.binds.arm_tests.last_mut()
                            && *at == arm_scope
                        {
                            tests.push((name.clone(), t.span));
                        }
                        return Ok(Pat::Ctor {
                            ctor: Ctor::Named(name),
                            args: vec![Pat::Wild; arity],
                        });
                    }
                    if name.chars().next().is_some_and(char::is_uppercase) {
                        if open {
                            // An open row admits tags we cannot see.
                            return Ok(Pat::Ctor {
                                ctor: Ctor::Named(name),
                                args: Vec::new(),
                            });
                        }
                        self.unknown_case(scrut, t.span, &name);
                        return Ok(Pat::Wild);
                    }
                } else if name.chars().next().is_some_and(char::is_uppercase) {
                    // W0801 (`955bb58`): the scrutinee has no cases, so a
                    // capitalized bare name BINDS — the arm matches
                    // everything, and it reads as a variant test (the
                    // first-arm-always scar).
                    self.diags.push(
                        Diagnostic::warning(
                            codes::W0801,
                            t.span,
                            format!("`{name}` binds a new name here — it does not match a case"),
                        )
                        .with_label("matches every value")
                        .with_note(
                            "the scrutinee has no variants or tags, so a bare name is a \
                             binding; compare with a guard (`n if n == …`), or use a \
                             lowercase name so it reads as the binding it is."
                                .to_string(),
                        ),
                    );
                }
                self.bind(name, t.span, scrut);
                Ok(Pat::Wild)
            }
            SyntaxKind::BindingPat => {
                if let Some(t) = pat.child_token(SyntaxKind::Ident) {
                    let name = self.text(t.span);
                    self.bind(name, t.span, scrut);
                }
                match pat.nodes().find(|n| wolf_ast::is_pattern_kind(n.kind)) {
                    Some(sub) => self.match_pattern(sub, scrut),
                    None => Ok(Pat::Wild),
                }
            }
            SyntaxKind::OrPat => {
                // Each alternative is one pattern for `[gram.pat.names]`;
                // the or-pattern binds each of its names once in the
                // pattern around it.
                let mut alts = Vec::new();
                let mut bound: Vec<(Span, BoundNames)> = Vec::new();
                for sub in pat.nodes().filter(|n| wolf_ast::is_pattern_kind(n.kind)) {
                    let frame = self.binds.names.last().map_or(NameFrame::Pattern, |f| f.0);
                    self.open_names(frame);
                    let alt = self.match_pattern(sub, scrut);
                    bound.push((sub.span, self.close_names()));
                    alts.push(alt?);
                }
                self.or_pattern_agreement(&bound);
                let mut once: BoundNames = Vec::new();
                for (n, s, t) in bound.into_iter().flat_map(|(_, names)| names) {
                    if !once.iter().any(|(m, ..)| *m == n) {
                        once.push((n, s, t));
                    }
                }
                for (n, s, t) in once {
                    self.note_bound_name(&n, s, t);
                }
                Ok(Pat::Or(alts))
            }
            SyntaxKind::TuplePat => {
                let subs: Vec<&GreenNode> = pat
                    .nodes()
                    .filter(|n| wolf_ast::is_pattern_kind(n.kind))
                    .collect();
                let elem_tys: Vec<TyId> = match self.kind_of(scrut) {
                    TyKind::Tuple(ts) if ts.len() == subs.len() => ts,
                    TyKind::Error => vec![self.error_ty(); subs.len()],
                    TyKind::Var(_) => {
                        let fresh: Vec<TyId> = subs
                            .iter()
                            .map(|s| self.fresh(NumKind::Any, s.span))
                            .collect();
                        let tup = self.lo.table.intern(TyKind::Tuple(fresh.clone()));
                        let exp = Expect {
                            ty: tup,
                            reason: Reason::Pattern,
                            because: Some(pat.span),
                        };
                        self.expect_unify(pat.span, scrut, &exp);
                        fresh
                    }
                    TyKind::Tuple(ts) => {
                        self.pattern_shape_err(
                            pat.span,
                            format!(
                                "this tuple pattern binds {} piece{}, but the value has {}",
                                subs.len(),
                                if subs.len() == 1 { "" } else { "s" },
                                ts.len()
                            ),
                            format!(
                                "write one sub-pattern per element — `_` for the {} you skip",
                                if ts.len() > subs.len() {
                                    "ones"
                                } else {
                                    "none"
                                }
                            ),
                        );
                        vec![self.error_ty(); subs.len()]
                    }
                    _ => {
                        let shown = self.show(scrut);
                        self.pattern_shape_err(
                            pat.span,
                            format!("this pattern unpacks a tuple, but the value is `{shown}`"),
                            "match the value's own shape, or bind it to a name".to_string(),
                        );
                        vec![self.error_ty(); subs.len()]
                    }
                };
                let mut args = Vec::new();
                for (sub, t) in subs.into_iter().zip(elem_tys) {
                    args.push(self.match_pattern(sub, t)?);
                }
                Ok(Pat::Ctor {
                    ctor: Ctor::Tuple,
                    args,
                })
            }
            SyntaxKind::LiteralPat => self.literal_pattern(pat, scrut),
            SyntaxKind::RangePat => self.range_pattern(pat, scrut),
            SyntaxKind::PathPat => self.path_pattern(pat, scrut),
            // `[gram.pat.struct]` (wolf-lang#186, #179): a struct is a
            // single-constructor product — the pattern lowers to the
            // Tuple ctor over the fields in DECLARATION order,
            // `..`/omission as wildcards, so exhaustiveness sees
            // exactly the product it is.
            SyntaxKind::StructPat => match self.struct_pattern_fields(pat, scrut)? {
                Some(cols) => {
                    let mut args = Vec::new();
                    for (sub, fty) in cols {
                        args.push(match sub {
                            Some(sub) => self.match_pattern(sub, fty)?,
                            None => Pat::Wild,
                        });
                    }
                    Ok(Pat::Ctor {
                        ctor: Ctor::Tuple,
                        args,
                    })
                }
                None => Ok(Pat::Wild),
            },
            _ => Ok(Pat::Wild), // broken tree: silence
        }
    }

    /// A literal pattern: types against the scrutinee, lowers to its
    /// constructor.
    fn literal_pattern(&mut self, pat: &GreenNode, scrut: TyId) -> R<exhaust::Pat> {
        use exhaust::{Ctor, Pat};
        // String literals arrive as a StringLit node in pattern
        // position (the parser's raw-episode wrapper); StringExpr is
        // kept for robustness. Treating either as anything but a str
        // constructor made arm one swallow the whole column (#54's
        // false E0802 on every later arm).
        if let Some(s) = pat
            .nodes()
            .find(|n| matches!(n.kind, SyntaxKind::StringExpr | SyntaxKind::StringLit))
        {
            let interpolated = match wolf_ast::StringExpr::cast(s) {
                Some(d) => d.interps().next().is_some(),
                // A raw StringLit episode: interpolation is visible as
                // an InterpOpen token.
                None => s.tokens().any(|t| t.kind == SyntaxKind::InterpOpen),
            };
            if interpolated {
                self.pattern_shape_err(
                    pat.span,
                    "an interpolated string cannot be a pattern".to_string(),
                    "patterns compare against fixed values; match a plain string \
                     literal, or compare with `==` in a guard"
                        .to_string(),
                );
                return Ok(Pat::Wild);
            }
            let str_ = self.lo.table.prim(Prim::Str);
            let exp = Expect {
                ty: scrut,
                reason: Reason::Pattern,
                because: Some(pat.span),
            };
            self.expect_unify(pat.span, str_, &exp);
            return Ok(Pat::Ctor {
                ctor: Ctor::Str(self.text(s.span)),
                args: Vec::new(),
            });
        }
        let tok = pat.tokens().next();
        let (lit_ty, ctor) = match tok.map(|t| t.kind) {
            Some(SyntaxKind::Int) => {
                let text = self.text(tok.expect("token").span);
                let lit_ty = self.fresh(NumKind::Integer, pat.span);
                let ctor = match parse_int_text(&text) {
                    Some(v) => {
                        // `[gram.pat.lit]`: ranged against the
                        // scrutinee's type once types are final.
                        self.lit_pats.push(LitPat {
                            span: pat.span,
                            ty: lit_ty,
                            value: v,
                            exclusive_after: None,
                        });
                        Ctor::Int(v)
                    }
                    // Unparseable spelling: a textual-identity ctor —
                    // never claims wildcard coverage.
                    None => Ctor::Named(text),
                };
                (lit_ty, Some(ctor))
            }
            Some(SyntaxKind::Float) => {
                let text = self.text(tok.expect("token").span);
                (
                    self.fresh(NumKind::Float, pat.span),
                    Some(Ctor::Float(text)),
                )
            }
            Some(SyntaxKind::TrueKw) => (self.lo.table.prim(Prim::Bool), Some(Ctor::Bool(true))),
            Some(SyntaxKind::FalseKw) => (self.lo.table.prim(Prim::Bool), Some(Ctor::Bool(false))),
            // A char literal pattern (`a900b8c`): tests the scalar value —
            // the Int ctor over the cooked code point (see `col_ty`).
            Some(SyntaxKind::Char) => {
                let text = self.text(tok.expect("token").span);
                let ctor = match cook_char_literal(&text) {
                    Some(c) => Ctor::Int(i128::from(u32::from(c))),
                    None => Ctor::Named(text),
                };
                (self.lo.table.prim(Prim::Char), Some(ctor))
            }
            _ => (self.error_ty(), None),
        };
        let exp = Expect {
            ty: scrut,
            reason: Reason::Pattern,
            because: Some(pat.span),
        };
        self.expect_unify(pat.span, lit_ty, &exp);
        Ok(match ctor {
            Some(c) => Pat::Ctor {
                ctor: c,
                args: Vec::new(),
            },
            None => Pat::Wild,
        })
    }

    /// A range pattern `lo..hi` / `lo..=hi` (`[gram.pat.range]`, wolf-lang#294
    /// #287): both endpoints type against the scrutinee — integer
    /// literals as `{integer}` (so `int`, the sized primitives and
    /// `wrapping[T]` take them; `byte` refuses as it refuses a literal),
    /// `char` literals as `char` — and the pattern lowers to one
    /// inclusive [`exhaust::Ctor::IntRange`] over scalars, the
    /// exclusive high end normalized to `hi - 1`. An empty range is
    /// E0815 at the pattern and lowers to a never-matching textual
    /// constructor (it claims no coverage). A range with a missing end
    /// is a parse-reported tree: silence.
    fn range_pattern(&mut self, pat: &GreenNode, scrut: TyId) -> R<exhaust::Pat> {
        use exhaust::{Ctor, Pat};
        let d = wolf_ast::RangePat::cast(pat).expect("kind");
        let (Some(lo), Some(hi)) = (d.lo(), d.hi()) else {
            return Ok(Pat::Wild);
        };
        let lo_v = self.range_endpoint(lo, scrut, None)?;
        // A reported low end (E0808) has said what the range needs;
        // the high end of the same spelling is not a second lesson.
        let hi_v = if lo_v.is_some() {
            let after = (!d.inclusive()).then(|| self.text(lo.span));
            self.range_endpoint(hi, scrut, after)?
        } else {
            None
        };
        let never = Pat::Ctor {
            ctor: Ctor::Named(self.text(pat.span)),
            args: Vec::new(),
        };
        let (Some(lo_v), Some(hi_v)) = (lo_v, hi_v) else {
            // A shape or type error already reported on an endpoint.
            return Ok(never);
        };
        let inclusive = d.inclusive();
        let hi_incl = if inclusive { hi_v } else { hi_v - 1 };
        if lo_v > hi_incl {
            let spelled = self.text(pat.span);
            let mut diag = Diagnostic::error(
                codes::E0815,
                pat.span,
                format!("this range pattern is empty — `{spelled}` matches no value"),
            )
            .with_label("empty range");
            diag = if !inclusive && lo_v == hi_v {
                diag.with_note(
                    "`lo..hi` stops before `hi`, so `lo..lo` is empty; spell the \
                     one-value case as the literal, or as `lo..=lo` ([gram.pat.range]).",
                )
            } else {
                diag.with_note(
                    "the low end must not be above the high end — swap the ends \
                     ([gram.pat.range]).",
                )
            };
            self.diags.push(diag);
            return Ok(never);
        }
        Ok(Pat::Ctor {
            ctor: Ctor::IntRange {
                lo: lo_v,
                hi: hi_incl,
            },
            args: Vec::new(),
        })
    }

    /// One range endpoint (`[gram.pat.range]`): an integer or `char`
    /// literal typed against the scrutinee, answered as its scalar.
    /// `None` when the endpoint was reported (a `str`, float or `bool`
    /// literal — E0808 — or an unparseable spelling). An integer end is a
    /// literal pattern (`[gram.pat.lit]`), recorded so
    /// [`Checker::check_literal_fit`] ranges it; `exclusive_after` is the
    /// low end's text when this is an exclusive high end.
    fn range_endpoint(
        &mut self,
        lit: &GreenNode,
        scrut: TyId,
        exclusive_after: Option<String>,
    ) -> R<Option<i128>> {
        let tok = lit.tokens().next();
        let (lit_ty, value) = match tok.map(|t| t.kind) {
            Some(SyntaxKind::Int) => {
                let text = self.text(tok.expect("token").span);
                let lit_ty = self.fresh(NumKind::Integer, lit.span);
                let value = parse_int_text(&text);
                if let Some(v) = value {
                    self.lit_pats.push(LitPat {
                        span: lit.span,
                        ty: lit_ty,
                        value: v,
                        exclusive_after,
                    });
                }
                (lit_ty, value)
            }
            Some(SyntaxKind::Char) => {
                let text = self.text(tok.expect("token").span);
                (
                    self.lo.table.prim(Prim::Char),
                    cook_char_literal(&text).map(|c| i128::from(u32::from(c))),
                )
            }
            _ => {
                self.pattern_shape_err(
                    lit.span,
                    "a range pattern takes integer or `char` endpoints".to_string(),
                    "`str` has no order and floats compare by equality only — test \
                     those in a guard (`s if s < \"m\"`), and write the range over an \
                     integer or `char` scrutinee ([gram.pat.range])"
                        .to_string(),
                );
                return Ok(None);
            }
        };
        let exp = Expect {
            ty: scrut,
            reason: Reason::Pattern,
            because: Some(lit.span),
        };
        self.expect_unify(lit.span, lit_ty, &exp);
        Ok(value)
    }

    /// A path pattern `Tag(p, …)` / `io.Error(e)` / `Color.Rgb(…)`:
    /// an enum variant or an error-row tag with payload sub-patterns.
    fn path_pattern(&mut self, pat: &GreenNode, scrut: TyId) -> R<exhaust::Pat> {
        use exhaust::{Ctor, Pat};
        let segs: Vec<(String, Span)> = pat
            .nodes()
            .find_map(wolf_ast::Path::cast)
            .map(|p| p.segments().map(|t| (self.text(t.span), t.span)).collect())
            .unwrap_or_default();
        let subs: Vec<&GreenNode> = pat
            .nodes()
            .filter(|n| wolf_ast::is_pattern_kind(n.kind))
            .collect();
        let name_span = segs.last().map(|(_, s)| *s).unwrap_or(pat.span);
        let dotted = segs
            .iter()
            .map(|(n, _)| n.as_str())
            .collect::<Vec<_>>()
            .join(".");
        // Resolve the constructor against the scrutinee's shape.
        let payload: Option<(String, Vec<TyId>)> = match self.kind_of(scrut) {
            TyKind::Row { tags, tail } => match tags.iter().find(|(n, _)| *n == dotted) {
                Some((n, p)) => Some((n.clone(), p.clone())),
                None => {
                    let open = tail.is_some();
                    if open {
                        // An open row admits tags we cannot see;
                        // sub-patterns bind at unknown types.
                        Some((dotted.clone(), vec![self.error_ty(); subs.len()]))
                    } else {
                        self.unknown_case(scrut, name_span, &dotted);
                        None
                    }
                }
            },
            TyKind::Nominal { .. } => match self.scrut_variants(scrut) {
                Some(vs) => {
                    // `Rgb(…)` or `Color.Rgb(…)` — the variant is the
                    // last segment.
                    let vname = segs.last().map(|(n, _)| n.clone()).unwrap_or_default();
                    match vs.iter().find(|v| v.0 == vname) {
                        Some((n, p, vspan)) => {
                            self.member_refs.push((name_span, *vspan));
                            Some((n.clone(), p.clone()))
                        }
                        None => {
                            self.unknown_case(scrut, name_span, &vname);
                            None
                        }
                    }
                }
                None => {
                    let shown = self.show(scrut);
                    self.pattern_shape_err(
                        pat.span,
                        format!("this pattern deconstructs a variant, but the value is `{shown}`"),
                        "only enum variants and error-row tags carry payloads to match".to_string(),
                    );
                    None
                }
            },
            TyKind::Error | TyKind::Never => None,
            _ => {
                let shown = self.show(scrut);
                self.pattern_shape_err(
                    pat.span,
                    format!("this pattern deconstructs a variant, but the value is `{shown}`"),
                    "only enum variants and error-row tags carry payloads to match".to_string(),
                );
                None
            }
        };
        let Some((cname, ptys)) = payload else {
            // Still walk the sub-patterns so their bindings exist.
            for sub in subs {
                let err = self.error_ty();
                self.match_pattern(sub, err)?;
            }
            return Ok(Pat::Wild);
        };
        if subs.len() != ptys.len() {
            self.pattern_shape_err(
                name_span,
                format!(
                    "`{cname}` carries {} value{}, but this pattern binds {}",
                    ptys.len(),
                    if ptys.len() == 1 { "" } else { "s" },
                    subs.len()
                ),
                format!(
                    "match the declared shape: `{cname}({})`",
                    vec!["_"; ptys.len()].join(", ")
                ),
            );
        }
        let mut args = Vec::new();
        for (i, sub) in subs.iter().enumerate() {
            let t = ptys.get(i).copied().unwrap_or_else(|| self.error_ty());
            args.push(self.match_pattern(sub, t)?);
        }
        args.resize(ptys.len(), Pat::Wild);
        Ok(Pat::Ctor {
            ctor: Ctor::Named(cname),
            args,
        })
    }

    /// The scrutinee's named cases — enum variants or row tags — as
    /// `(name, payload types)` plus whether the row is open. `None`
    /// when the type has no case shape at all.
    #[allow(clippy::type_complexity)]
    fn scrut_cases(&self, ty: TyId) -> Option<(Vec<(String, Vec<TyId>)>, bool)> {
        match self.kind_of(ty) {
            TyKind::Row { tags, tail } => Some((tags, tail.is_some())),
            _ => self
                .scrut_variants(ty)
                .map(|vs| (vs.into_iter().map(|(n, p, _)| (n, p)).collect(), false)),
        }
    }

    /// The scrutinee's enum variants, if it is a (non-generic) enum:
    /// (name, payload types, declaration span).
    fn scrut_variants(&self, ty: TyId) -> Option<Vec<(String, Vec<TyId>, Span)>> {
        if let TyKind::Nominal { module, name, .. } = self.kind_of(ty)
            && let Some(ItemSig::Enum {
                variants,
                generic: false,
                ..
            }) = self.sigs.get(module as usize, &name)
        {
            return Some(
                variants
                    .iter()
                    .map(|v| (v.name.clone(), v.payload.clone(), v.span))
                    .collect(),
            );
        }
        None
    }

    /// E0808 — a pattern that cannot fit the value's shape.
    fn pattern_shape_err(&mut self, span: Span, what: String, next: String) {
        self.diags.push(
            Diagnostic::error(codes::E0808, span, what)
                .with_label("this pattern")
                .with_note(format!("{next}.")),
        );
    }

    /// An unknown variant/tag in a pattern: E0403 with suggestions
    /// over the scrutinee's cases (closed rows) — never a row dump.
    fn unknown_case(&mut self, scrut: TyId, span: Span, name: &str) {
        let (what, cases): (String, Vec<String>) = match self.kind_of(scrut) {
            TyKind::Row { tags, .. } => (
                "the value's error row".to_string(),
                tags.iter().map(|(n, _)| n.clone()).collect(),
            ),
            _ => match self.scrut_variants(scrut) {
                Some(vs) => (
                    format!("`{}`", self.show(scrut)),
                    vs.into_iter().map(|(n, _, _)| n).collect(),
                ),
                None => (format!("`{}`", self.show(scrut)), Vec::new()),
            },
        };
        let is_row = matches!(self.kind_of(scrut), TyKind::Row { .. });
        let code = if is_row { codes::E0602 } else { codes::E0403 };
        let mut d = Diagnostic::error(
            code,
            span,
            if is_row {
                format!("this arm matches the tag `{name}`, but {what} does not include it")
            } else {
                format!("{what} has no variant named `{name}`")
            },
        )
        .with_label(if is_row {
            "the arm could never fire"
        } else {
            "unknown variant"
        });
        let refs: Vec<&str> = cases.iter().map(|s| s.as_str()).collect();
        if let Some(hit) = wolf_diag::suggest::best_match(name, &refs) {
            d = d.with_suggestion(Suggestion::new(
                format!("did you mean `{hit}`?"),
                vec![(span, hit.to_string())],
                Applicability::Maybe,
            ));
        } else if !cases.is_empty() {
            d = d.with_note(format!("the cases are: {}", cases.join(", ")));
        }
        self.diags.push(d);
    }

    // ------------------------------------------- exhaustiveness --

    /// The body-end match pass: with types final, run the usefulness
    /// engine over every recorded `match` — non-exhaustive is E0801
    /// with concrete witnesses (≤3), a dead arm is E0802 (warning)
    /// citing the arm(s) that subsume it.
    fn check_matches(&mut self) {
        let recs = std::mem::take(&mut self.match_recs);
        for rec in recs {
            let scrut = zonk(&mut self.lo.table, &self.vars, rec.scrut);
            let Some(col) = self.col_ty(scrut, 0) else {
                // Error/unresolved scrutinee: another diagnostic owns
                // this body — one root cause, one report.
                self.match_facts.push((rec.span, false));
                continue;
            };
            let tys = [col];
            let mut prior: Vec<Vec<exhaust::Pat>> = Vec::new();
            let mut prior_spans: Vec<Span> = Vec::new();
            let mut any_guarded = false;
            for (p, guarded, span) in &rec.arms {
                if !exhaust::is_useful(&prior, std::slice::from_ref(p), &tys) {
                    // Find the minimal covering prefix; cite its last
                    // arm as the subsumer.
                    let mut cite = prior_spans.last().copied();
                    for k in 1..=prior.len() {
                        if !exhaust::is_useful(&prior[..k], std::slice::from_ref(p), &tys) {
                            cite = Some(prior_spans[k - 1]);
                            break;
                        }
                    }
                    let mut d = Diagnostic::warning(
                        codes::E0802,
                        *span,
                        "this arm can never match — the arms above already cover it".to_string(),
                    )
                    .with_label("unreachable arm");
                    if let Some(c) = cite {
                        d = d.with_secondary(c, "this arm already matches those values");
                    }
                    d = d.with_note(
                        "delete the arm, or reorder the arms so the more specific \
                         pattern comes first.",
                    );
                    self.diags.push(d);
                }
                if !*guarded {
                    prior.push(vec![p.clone()]);
                    prior_spans.push(*span);
                } else {
                    any_guarded = true;
                }
            }
            let ws = exhaust::witnesses(&prior, &tys, 3);
            let exhaustive = ws.is_empty();
            self.match_facts.push((rec.span, exhaustive));
            if !exhaustive {
                // `[type.row.match]`: a witness on the value half of a
                // fallible scrutinee says so, naming the value type —
                // "the uncovered value half", never a bare `_`.
                let fallible_ok = match self.lo.table.kind(scrut).clone() {
                    TyKind::ErrUnion(ok, _) => Some(ok),
                    _ => None,
                };
                let rendered: Vec<String> = ws
                    .iter()
                    .map(|w| match (fallible_ok, w) {
                        (
                            Some(ok),
                            exhaust::Pat::Ctor {
                                ctor: exhaust::Ctor::Ok,
                                ..
                            },
                        ) => format!(
                            "`{}` (the value half, `{}`)",
                            exhaust::render_pat(w),
                            self.show(ok)
                        ),
                        _ => format!("`{}`", exhaust::render_pat(w)),
                    })
                    .collect();
                let mut d = Diagnostic::error(
                    codes::E0801,
                    rec.span,
                    format!("this `match` does not cover {}", rendered.join(", ")),
                )
                .with_label("not every value is matched");
                if fallible_ok.is_some() {
                    d = d.with_note(
                        "over a fallible value a row arm covers one tag of the row, a \
                         value pattern covers values of the ok type, and `_` covers \
                         whatever is left on both halves ([type.row.match]).",
                    );
                }
                if any_guarded {
                    d = d.with_note(
                        "arms with `if` guards do not count toward coverage — a \
                         guard can be false.",
                    );
                }
                d = d.with_note(
                    "add arms for the missing cases, or end the `match` with a \
                     `_` arm to catch the rest deliberately.",
                );
                self.diags.push(d);
            }
        }
    }

    /// One column's constructor universe from a zonked type. `None`
    /// silences the pass (error/unresolved scrutinees).
    fn col_ty(&mut self, ty: TyId, depth: u32) -> Option<exhaust::ColTy> {
        use exhaust::ColTy;
        if depth > 8 {
            return Some(ColTy::Opaque);
        }
        let t = zonk(&mut self.lo.table, &self.vars, ty);
        Some(match self.lo.table.kind(t).clone() {
            TyKind::Error | TyKind::Never | TyKind::Var(_) => return None,
            TyKind::Prim(Prim::Bool) => ColTy::Bool,
            TyKind::Prim(Prim::Str) => ColTy::Str,
            TyKind::Prim(p) if p.is_integer() => ColTy::Int,
            // `char` (`a900b8c`): literal patterns test scalar values —
            // the Int column semantics (equality splits; literals
            // never complete the column, a wildcard is required).
            // A missing-case witness may therefore print as a bare
            // scalar number; cosmetic, and noted.
            TyKind::Prim(Prim::Char) => ColTy::Int,
            // `byte` (wolf-lang#229): no literal spells a byte pattern (a
            // literal arm is written over `b as int`), so a byte
            // column is bindings and wildcards — the Int column's
            // "never complete without a wildcard" rule is exact.
            TyKind::Prim(Prim::Byte) => ColTy::Int,
            TyKind::Prim(_) => ColTy::Float,
            TyKind::Wrapping(_) => ColTy::Int,
            TyKind::Tuple(ts) => {
                let mut cols = Vec::new();
                for t in ts {
                    cols.push(self.col_ty(t, depth + 1)?);
                }
                ColTy::Tuple(cols)
            }
            TyKind::Nominal {
                module,
                ref name,
                ref args,
            } => match self.scrut_variants(t) {
                Some(vs) => {
                    let mut out = Vec::new();
                    for (n, payload, _) in vs {
                        let mut cols = Vec::new();
                        for p in payload {
                            cols.push(self.col_ty(p, depth + 1)?);
                        }
                        out.push((n, cols));
                    }
                    ColTy::Enum(out)
                }
                // `[gram.pat.struct]` (wolf-lang#186): a STRUCT is a
                // single-constructor product — its column is the tuple
                // of its field columns (declaration order, arguments
                // substituted), so struct patterns participate in
                // exhaustiveness as the product they are. A field the
                // engine cannot resolve keeps the whole column opaque
                // (a wildcard is then the only cover — never wrong,
                // only conservative). A missing-case witness may print
                // tuple-shaped for a struct scrutinee; cosmetic.
                None => {
                    let struct_cols = (|| {
                        let ItemSig::Struct(sig) = self.sigs.get(module as usize, name)?.clone()
                        else {
                            return None;
                        };
                        if sig.generics.len() != args.len() {
                            return None;
                        }
                        let inst_map: std::collections::BTreeMap<String, TyId> = sig
                            .generics
                            .iter()
                            .cloned()
                            .zip(args.iter().copied())
                            .collect();
                        let mut cols = Vec::new();
                        for f in &sig.fields {
                            let fty = if inst_map.is_empty() {
                                f.ty
                            } else {
                                crate::types::subst(&mut self.lo.table, f.ty, &inst_map)
                            };
                            cols.push(self.col_ty(fty, depth + 1)?);
                        }
                        Some(cols)
                    })();
                    match struct_cols {
                        Some(cols) => ColTy::Tuple(cols),
                        None => ColTy::Opaque,
                    }
                }
            },
            TyKind::Row { tags, tail } => {
                let mut out = Vec::new();
                for (n, payload) in tags {
                    let mut cols = Vec::new();
                    for p in payload {
                        cols.push(self.col_ty(p, depth + 1)?);
                    }
                    out.push((n, cols));
                }
                ColTy::Row {
                    tags: out,
                    open: tail.is_some(),
                }
            }
            // `[type.row.match]` (wolf-lang#510): a fallible scrutinee is the
            // row's tags plus the value half as one more constructor
            // over `T`'s own column. A row that is not a sealed tag
            // set (a row variable) is open: only `_` closes it.
            TyKind::ErrUnion(ok, row) => {
                let okc = self.col_ty(ok, depth + 1)?;
                let rz = zonk(&mut self.lo.table, &self.vars, row);
                let (tags, open) = match self.lo.table.kind(rz).clone() {
                    TyKind::Row { tags, tail } => (tags, tail.is_some()),
                    _ => (Vec::new(), true),
                };
                let mut out = Vec::new();
                for (n, payload) in tags {
                    let mut cols = Vec::new();
                    for p in payload {
                        cols.push(self.col_ty(p, depth + 1)?);
                    }
                    out.push((n, cols));
                }
                ColTy::Fallible {
                    ok: Box::new(okc),
                    tags: out,
                    open,
                }
            }
            _ => ColTy::Opaque,
        })
    }

    fn synth_for(&mut self, e: &GreenNode) -> R<TyId> {
        let d = ForExpr::cast(e).expect("kind");
        let elem = match d.iterable() {
            Some(it) if it.kind == SyntaxKind::RangeExpr => {
                let range_ty = self.synth_expr(it)?;
                match self.kind_of(range_ty) {
                    TyKind::Range(t) => t,
                    _ => self.error_ty(),
                }
            }
            Some(it) => {
                let t = self.synth_expr(it)?;
                match self.kind_of(t) {
                    TyKind::Range(elem) => elem,
                    // `for x in xs` over the builtin List stub —
                    // elements in place order (the corpus region
                    // litmuses iterate lists; the general iteration
                    // protocol stays separate).
                    TyKind::List(elem) => elem,
                    // `8f49989`: `for v in ch` drains a channel to
                    // drained-close ([conc.chan.close]: iteration
                    // ends there; cancellation also ends it —
                    // [conc.cancel.points]).
                    TyKind::Chan(elem) => elem,
                    TyKind::Error | TyKind::Never => self.error_ty(),
                    // wolf-lang#324: a `Map` is walked through `pairs()`
                    // (`[type.map]`); iterating the map value itself
                    // is not ruled — refused by name, not typed.
                    TyKind::Map(..) => {
                        return Err(NotYet {
                            construct: "iterating a `Map` directly (walk `m.pairs()`)",
                            span: it.span,
                        });
                    }
                    _ => {
                        return Err(NotYet {
                            construct: "the iteration protocol (for-trait wiring)",
                            span: it.span,
                        });
                    }
                }
            }
            None => self.error_ty(),
        };
        self.push_scope();
        if let Some(p) = d.pattern() {
            self.open_names(NameFrame::Pattern);
            let outer = self.binds.origin.replace(Origin::Pattern);
            let bound = self.bind_pattern(p, elem);
            self.binds.origin = outer;
            bound?;
            self.close_names();
        }
        if let Some(b) = d.body() {
            let unit = self.lo.table.unit();
            let exp = Expect {
                ty: unit,
                reason: Reason::LoopBody,
                because: None,
            };
            self.check_block(b, &exp)?;
        }
        self.pop_scope();
        Ok(self.lo.table.unit())
    }

    fn synth_while(&mut self, e: &GreenNode) -> R<TyId> {
        let d = WhileExpr::cast(e).expect("kind");
        self.push_scope();
        // The initializer may jump to this loop, just like its body.
        self.loops.push(LoopCtx { saw_break: false });
        let out = (|| {
            if let Some(header) = d.header() {
                self.check_stmt(header)?;
            }
            if let Some(c) = d.condition() {
                self.check_cond(c, Reason::WhileCondition)?;
            }
            if let Some(b) = d.body() {
                let unit = self.lo.table.unit();
                let exp = Expect {
                    ty: unit,
                    reason: Reason::LoopBody,
                    because: None,
                };
                self.check_block(b, &exp)?;
            }
            Ok(self.lo.table.unit())
        })();
        self.loops.pop();
        self.pop_scope();
        out
    }

    fn synth_loop(&mut self, e: &GreenNode) -> R<TyId> {
        let d = wolf_ast::LoopExpr::cast(e).expect("kind");
        self.loops.push(LoopCtx { saw_break: false });
        if let Some(b) = d.body() {
            let unit = self.lo.table.unit();
            let exp = Expect {
                ty: unit,
                reason: Reason::LoopBody,
                because: None,
            };
            self.check_block(b, &exp)?;
        }
        let ctx = self.loops.pop().expect("loop ctx");
        // `loop` without `break` never produces a value.
        Ok(if ctx.saw_break {
            self.lo.table.unit()
        } else {
            self.lo.table.never()
        })
    }

    fn synth_break(&mut self, e: &GreenNode) -> R<TyId> {
        let d = wolf_ast::BreakExpr::cast(e).expect("kind");
        if let Some(v) = d.value() {
            return Err(NotYet {
                construct: "`break` with a value (loop values)",
                span: v.span,
            });
        }
        if let Some(ctx) = self.loops.last_mut() {
            ctx.saw_break = true;
        }
        Ok(self.lo.table.never())
    }

    fn synth_return(&mut self, e: &GreenNode) -> R<TyId> {
        let d = ReturnExpr::cast(e).expect("kind");
        if self.in_closure {
            // #268 (`[type.closure.return]`): a `return` inside a
            // closure returns from the CLOSURE — its operand types
            // against the closure's own result (the frame every
            // closure path pushes), and the enclosing function is
            // out of reach. Both lowering tiers and lupin already
            // run it that way; only the typing was withheld.
            let Some(&(cty, cspan, _)) = self.closure_rets.last() else {
                return Err(NotYet {
                    construct: "`return` inside a closure (control typing)",
                    span: e.span,
                });
            };
            let exp = Expect {
                ty: cty,
                reason: Reason::ClosureReturn,
                because: Some(cspan),
            };
            match d.value() {
                Some(v) => self.check_expr(v, &exp)?,
                None => {
                    let unit = self.lo.table.unit();
                    self.expect_unify(e.span, unit, &exp);
                }
            }
            return Ok(self.lo.table.never());
        }
        let Some((ret, name, because)) = self.ret.clone() else {
            return Ok(self.lo.table.never());
        };
        let exp = Expect {
            ty: ret,
            reason: Reason::ReturnOfFn(name),
            because: Some(because),
        };
        // `bc173bf` (wolf-lang#572, `[type.fn.never]`): a `-> never` fn has
        // no `return` — the value's type (or `()`) is the mismatch.
        if matches!(self.kind_of(ret), TyKind::Never) {
            let t = match d.value() {
                Some(v) => self.synth_expr(v)?,
                None => self.lo.table.unit(),
            };
            if !matches!(self.kind_of(t), TyKind::Error) {
                self.report_mismatch(e.span, t, &exp);
                self.note_never_reaches_end();
            }
            return Ok(self.lo.table.never());
        }
        match d.value() {
            Some(v) => self.check_expr(v, &exp)?,
            None => {
                let unit = self.lo.table.unit();
                self.expect_unify(e.span, unit, &exp);
            }
        }
        Ok(self.lo.table.never())
    }

    // ------------------------------------------------------ closures ---

    /// `[a, b, c]` in SYNTHESIS position (`[type.list.lit.elem]`,
    /// wolf-lang#357 wolf-lang#154): the first element fixes the element type
    /// and every later one is checked against it, so the first element
    /// that does not fit is the error site and the first element is
    /// its "because". An empty literal has nothing to read and nothing
    /// to read it from — E0419 (`[type.list.lit.empty]`).
    fn synth_list(&mut self, e: &GreenNode) -> R<TyId> {
        let d = wolf_ast::ListLit::cast(e).expect("kind");
        let elems: Vec<&GreenNode> = d.elems().collect();
        let Some(first) = elems.first() else {
            self.empty_list_needs_a_type(e);
            return Ok(self.error_ty());
        };
        let elem = self.synth_expr(first)?;
        let first_span = first.span;
        for rest in &elems[1..] {
            let exp = Expect {
                ty: elem,
                reason: Reason::ListElement,
                because: Some(first_span),
            };
            self.check_expr(rest, &exp)?;
        }
        let ty = self.lo.table.intern(TyKind::List(elem));
        self.record(e.span, ty);
        Ok(ty)
    }

    /// `[a, b, c]` in CHECKING position (`[type.list.lit.expect]`):
    /// the expected `List[T]` pushes `T` into every element, which is
    /// what makes `let xs: List[i64] = [1, 2]` need no widening step
    /// and `[]` need no elements. An expected type that is not a
    /// `List` is one E0401 at the literal — the shape is wrong before
    /// the contents are.
    fn check_list(&mut self, e: &GreenNode, exp: &Expect) -> R<()> {
        let d = wolf_ast::ListLit::cast(e).expect("kind");
        if let TyKind::List(elem) = self.kind_of(exp.ty) {
            for item in d.elems() {
                let sub = Expect {
                    ty: elem,
                    reason: Reason::ListElement,
                    because: exp.because.or(Some(e.span)),
                };
                self.check_expr(item, &sub)?;
            }
            self.record(e.span, exp.ty);
            return Ok(());
        }
        if d.elems().next().is_none() {
            // An empty literal against a non-`List` expectation: the
            // annotation is present and says something else. One
            // E0401 at the literal, not an E0419 about an absent
            // annotation that is right there.
            let shown = self.show(exp.ty);
            self.diags.push(
                Diagnostic::error(
                    codes::E0401,
                    e.span,
                    format!(
                        "this is a list literal, but {} `{shown}`",
                        exp.reason.phrase()
                    ),
                )
                .with_label("a `[…]` literal is always a `List[T]`"),
            );
            return Ok(());
        }
        let t = self.synth_expr(e)?;
        self.expect_unify(e.span, t, exp);
        Ok(())
    }

    /// E0419 — `let xs = []` with nothing to read the element type
    /// from (`[type.list.lit.empty]`). The message spells the
    /// annotation for THIS binding when it can name it, because the
    /// fix is one edit and the reader should not have to compose it.
    fn empty_list_needs_a_type(&mut self, e: &GreenNode) {
        let name = self.enclosing_binder_name(e);
        let subject = match &name {
            Some(n) => format!("`{n}`"),
            None => "this binding".to_string(),
        };
        let spelled = match &name {
            Some(n) => format!("`let {n}: List[int] = []`"),
            None => "`let xs: List[int] = []`".to_string(),
        };
        self.diags.push(
            Diagnostic::error(
                codes::E0419,
                e.span,
                format!("`[]` does not say what {subject} holds"),
            )
            .with_label("an empty list literal has no element to read a type from")
            .with_note(format!(
                "annotate the binding and the literal takes its element type \
                 from the annotation — {spelled}, with the element type you \
                 mean. Every other position already supplies one (a call \
                 argument, a field, a declared return), so `[]` is written \
                 bare everywhere except here. A literal with elements needs \
                 nothing: `let xs = [1, 2, 3]`."
            )),
        );
    }

    /// The name of the `let`/`var` binder whose initializer `e` is, for
    /// E0419's spelled-out fix. `None` when the literal is not an
    /// initializer, or the binder is a pattern rather than a name.
    fn enclosing_binder_name(&self, e: &GreenNode) -> Option<String> {
        fn walk(node: &GreenNode, target: Span, out: &mut Option<Span>) {
            if matches!(node.kind, SyntaxKind::LetDecl | SyntaxKind::VarDecl) {
                for b in wolf_ast::binding_binders(node) {
                    if b.init.is_some_and(|i| i.span == target)
                        && let Some(pat) = b.pattern
                        && pat.kind == SyntaxKind::IdentPat
                    {
                        *out = Some(pat.span);
                        return;
                    }
                }
            }
            for child in node.nodes() {
                if child.span.lo <= target.lo && target.hi <= child.span.hi {
                    walk(child, target, out);
                }
            }
        }
        let root = &self.lo.pkg.files[self.file].parse.root;
        let mut out = None;
        walk(root, e.span, &mut out);
        out.map(|s| self.text(s))
    }

    fn check_tuple(&mut self, e: &GreenNode, exp: &Expect) -> R<()> {
        let d = TupleExpr::cast(e).expect("kind");
        let elems: Vec<&GreenNode> = d.elems().collect();
        if let TyKind::Tuple(ts) = self.kind_of(exp.ty)
            && ts.len() == elems.len()
        {
            for (elem, &t) in elems.iter().zip(ts.iter()) {
                let sub = Expect {
                    ty: t,
                    reason: exp.reason.clone(),
                    because: exp.because,
                };
                self.check_expr(elem, &sub)?;
            }
            self.record(e.span, exp.ty);
            return Ok(());
        }
        let t = self.synth_expr(e)?;
        self.expect_unify(e.span, t, exp);
        Ok(())
    }

    /// Closure parameters take their types from checking context (the
    /// Pfenning recipe: closures are intro forms and check).
    fn check_closure(&mut self, e: &GreenNode, exp: &Expect) -> R<()> {
        let expected = self.shallow(exp.ty);
        match self.lo.table.kind(expected).clone() {
            TyKind::Fn(ptys, ret) => {
                let d = ClosureExpr::cast(e).expect("kind");
                let params: Vec<_> = d.params().into_iter().flat_map(|p| p.params()).collect();
                if params.len() != ptys.len() {
                    let shown = self.show(expected);
                    self.diags.push(
                        Diagnostic::error(
                            codes::E0401,
                            e.span,
                            format!(
                                "this closure takes {} parameter{}, but the context needs `{shown}`",
                                params.len(),
                                if params.len() == 1 { "" } else { "s" }
                            ),
                        )
                        .with_label("closure here")
                        .with_note(format!("expected `{shown}`")),
                    );
                    return Ok(());
                }
                // `fc7fdec`: collect this closure's own capture set (the
                // `8f49989` machinery, keyed by the closure's span) — locals
                // resolving below this depth are captures.
                self.capture_frames.push(CaptureFrame {
                    limit: self.scopes.len(),
                    caps: Vec::new(),
                });
                self.push_scope();
                self.level += 1;
                self.open_names(NameFrame::Params);
                for (p, &pty) in params.iter().zip(ptys.iter()) {
                    if let Some(t) = p.ty() {
                        let ann = self.lower_ty(t);
                        let name = p
                            .name()
                            .map(|n| self.text(n.span))
                            .unwrap_or_else(|| "_".to_string());
                        let exp2 = Expect {
                            ty: pty,
                            reason: Reason::LetAnnotation(name),
                            because: Some(t.span),
                        };
                        self.expect_unify(t.span, ann, &exp2);
                    }
                    if let Some(n) = p.name() {
                        let name = self.text(n.span);
                        self.bind(name, n.span, pty);
                    }
                }
                self.close_names();
                let was = self.in_closure;
                self.in_closure = true;
                let was_defer = self.in_defer.take();
                self.closure_rows.push(Vec::new());
                // The body checks against its OWN result var; the
                // context's `ret` unifies afterwards, wrapped in the
                // closure's raised row when its `?`s made it fallible
                // (`8f49989` closure rows). A `return` in the body meets
                // the same var (#268).
                let body_t = self.fresh(NumKind::Any, e.span);
                // `[type.unit.context]`: a closure checked against a
                // `fn(…) -> ()` type has a unit body — fix the result
                // first, so a `!()` tail is the warned discard rather
                // than a mismatch reported at the closure.
                if matches!(self.lo.table.kind(self.shallow(ret)), TyKind::Unit) {
                    let _ = unify(&mut self.lo.table, &mut self.vars, body_t, ret);
                }
                self.closure_rets.push((body_t, e.span, None));
                let r = if let Some(body) = d.body() {
                    let exp2 = Expect {
                        ty: body_t,
                        reason: Reason::ClosureBody,
                        because: Some(e.span),
                    };
                    self.check_expr(body, &exp2)
                } else {
                    Ok(())
                };
                let raised = self.closure_rows.pop().expect("closure row frame");
                self.closure_rets.pop();
                self.in_closure = was;
                self.in_defer = was_defer;
                self.level -= 1;
                self.pop_scope();
                let frame = self.capture_frames.pop().expect("closure capture frame");
                let caps = frame
                    .caps
                    .into_iter()
                    .map(|(name, ty)| TaskCapture { name, ty })
                    .collect();
                self.task_captures.push((e.span, caps));
                r?;
                let final_t = if raised.is_empty() {
                    body_t
                } else {
                    self.wrap_raised(body_t, &raised)
                };
                self.last_closure_row = raised;
                let exp2 = Expect {
                    ty: ret,
                    reason: Reason::ClosureBody,
                    because: Some(e.span),
                };
                self.expect_unify(e.span, final_t, &exp2);
                self.record(e.span, expected);
                Ok(())
            }
            TyKind::ErrUnion(inner, _) => {
                let sub = Expect {
                    ty: inner,
                    reason: exp.reason.clone(),
                    because: exp.because,
                };
                self.check_closure(e, &sub)
            }
            _ => {
                let t = self.synth_closure(e)?;
                self.record(e.span, t);
                self.expect_unify(e.span, t, exp);
                Ok(())
            }
        }
    }

    /// Wrap a closure's result in the row its `?`s raised (`8f49989`) —
    /// flattened when the result is itself fallible (#34: a
    /// nested `(T ! a) ! b` is the one union `T ! {a, b}`). The case
    /// is a task whose tail is `ch.send(v)` and whose body also `?`s
    /// (wolf-lang#288, wolf-lang#275; chapter 10's `answer.send(words_of(t)?)`):
    /// `() ! {closed, cancelled, unknown}`, never
    /// `(() ! {closed, cancelled}) ! {unknown}`, which no tier lowers.
    /// The spawn's re-raise width check keeps reading the `?`-raised
    /// tags only (`last_closure_row`), as it always has — a fallible
    /// TAIL's own row was never width-checked at the spawn, and this
    /// sprint does not widen that.
    fn wrap_raised(&mut self, ty: TyId, raised: &[(String, Vec<TyId>)]) -> TyId {
        let t = self.shallow(ty);
        if let TyKind::ErrUnion(ok, row) = self.lo.table.kind(t).clone()
            && let TyKind::Row { tags, tail } = self.lo.table.kind(row).clone()
        {
            let mut all = tags;
            all.extend(raised.iter().cloned());
            let row = self.lo.table.row(all, tail);
            return self.lo.table.intern(TyKind::ErrUnion(ok, row));
        }
        let row = self.lo.table.row(raised.to_vec(), None);
        self.lo.table.intern(TyKind::ErrUnion(ty, row))
    }

    fn synth_closure(&mut self, e: &GreenNode) -> R<TyId> {
        let d = ClosureExpr::cast(e).expect("kind");
        let params: Vec<_> = d.params().into_iter().flat_map(|p| p.params()).collect();
        // `fc7fdec`: the closure's own capture set (see `check_closure`).
        self.capture_frames.push(CaptureFrame {
            limit: self.scopes.len(),
            caps: Vec::new(),
        });
        self.push_scope();
        self.level += 1;
        let mut ptys = Vec::new();
        self.open_names(NameFrame::Params);
        for p in &params {
            let ty = match p.ty() {
                Some(t) => self.lower_ty(t),
                // Unannotated and uncontexted: a deeper-level
                // existential; if nothing pins it, E0405 at body end.
                None => {
                    let span = p.name().map(|n| n.span).unwrap_or(p.syntax().span);
                    self.fresh(NumKind::Any, span)
                }
            };
            if let Some(n) = p.name() {
                let name = self.text(n.span);
                self.bind(name, n.span, ty);
            }
            ptys.push(ty);
        }
        self.close_names();
        let was = self.in_closure;
        self.in_closure = true;
        let was_defer = self.in_defer.take();
        self.closure_rows.push(Vec::new());
        // A synthesized body has no context result: a fresh var
        // stands for it, so a `return` inside (#268) and the body's
        // tail meet at one type.
        let body_t = self.fresh(NumKind::Any, e.span);
        self.closure_rets.push((body_t, e.span, None));
        let ret = match d.body() {
            Some(body) => self.synth_expr(body),
            None => Ok(self.lo.table.unit()),
        };
        let raised = self.closure_rows.pop().expect("closure row frame");
        self.closure_rets.pop();
        self.in_closure = was;
        self.in_defer = was_defer;
        self.level -= 1;
        self.pop_scope();
        let frame = self.capture_frames.pop().expect("closure capture frame");
        let caps = frame
            .caps
            .into_iter()
            .map(|(name, ty)| TaskCapture { name, ty })
            .collect();
        self.task_captures.push((e.span, caps));
        let ret = ret?;
        let tail_exp = Expect {
            ty: body_t,
            reason: Reason::ClosureReturn,
            because: Some(e.span),
        };
        self.expect_unify(d.body().map(|b| b.span).unwrap_or(e.span), ret, &tail_exp);
        // A closure whose `?`s raised becomes fallible: its return
        // type wraps into `!T` with the collected row (`8f49989`).
        let ret = if raised.is_empty() {
            ret
        } else {
            self.wrap_raised(ret, &raised)
        };
        self.last_closure_row = raised;
        Ok(self.lo.table.intern(TyKind::Fn(ptys, ret)))
    }

    /// #116b — a nested named `fn` in statement position: typed as a
    /// capture-free fn VALUE (the closure recipe with a declared
    /// signature), bound by name like a `let`. The fn type records at
    /// the DECL's span, so lowering's closure machinery (`fc7fdec`) picks
    /// it up unchanged; an empty capture set records there too, which
    /// is also the enforcement point — a nested fn that reaches an
    /// enclosing local refuses by name rather than growing an env.
    fn check_nested_fn(&mut self, s: &GreenNode) -> R<()> {
        let d = wolf_ast::FnDecl::cast(s).expect("kind");
        if d.generics().is_some() {
            return Err(NotYet {
                construct: "a generic nested fn",
                span: s.span,
            });
        }
        let params: Vec<_> = d.params().into_iter().flat_map(|p| p.params()).collect();
        let mut ptys = Vec::new();
        let mut binds = Vec::new();
        // wolf-lang#466: the declared parameters, modes included — the
        // call site must spell each mode (X1, E1007), and `wolf_mem`
        // checks the body under them.
        let mut declared: Vec<ParamSig> = Vec::new();
        for p in &params {
            let Some(t) = p.ty() else {
                return Err(NotYet {
                    construct: "a nested fn parameter without a type",
                    span: p.syntax().span,
                });
            };
            let ty = self.lower_ty(t);
            if let Some(n) = p.name() {
                binds.push((self.text(n.span), n.span, ty));
            }
            declared.push(ParamSig {
                name: p.name().map(|n| self.text(n.span)).unwrap_or_default(),
                ty,
                span: p.name().map(|n| n.span).unwrap_or(p.syntax().span),
                mode: p.mode(),
                view: None,
                store: false,
            });
            ptys.push(ty);
        }
        let ret = match d.ret_ty() {
            Some(r) => {
                if r.error_row().is_some() {
                    return Err(NotYet {
                        construct: "an error row on a nested fn (module items own rows)",
                        span: r.syntax().span,
                    });
                }
                match r.ty() {
                    Some(t) if t.kind == SyntaxKind::ErrorUnionType => {
                        return Err(NotYet {
                            construct: "an error row on a nested fn (module items own rows)",
                            span: t.span,
                        });
                    }
                    Some(t) => self.lower_ty(t),
                    None => self.error_ty(),
                }
            }
            None => self.lo.table.unit(),
        };
        self.capture_frames.push(CaptureFrame {
            limit: self.scopes.len(),
            caps: Vec::new(),
        });
        self.push_scope();
        self.level += 1;
        self.open_names(NameFrame::Params);
        for (name, span, ty) in binds {
            self.bind(name, span, ty);
        }
        self.close_names();
        let was = self.in_closure;
        self.in_closure = true;
        let was_defer = self.in_defer.take();
        self.closure_rows.push(Vec::new());
        // A `return` in the nested fn's body types against its
        // declared return type (#268).
        self.closure_rets
            .push((ret, s.span, d.name().map(|n| n.span)));
        let r = match d.body() {
            Some(body) => {
                let exp = Expect {
                    ty: ret,
                    reason: Reason::ClosureBody,
                    because: Some(s.span),
                };
                self.check_expr(body.syntax(), &exp)
            }
            None => Ok(()),
        };
        let raised = self.closure_rows.pop().expect("closure row frame");
        self.closure_rets.pop();
        self.in_closure = was;
        self.in_defer = was_defer;
        self.level -= 1;
        self.pop_scope();
        let frame = self.capture_frames.pop().expect("closure capture frame");
        r?;
        if !frame.caps.is_empty() {
            return Err(NotYet {
                construct: "a nested fn capturing enclosing locals (bind a closure instead)",
                span: s.span,
            });
        }
        if !raised.is_empty() {
            return Err(NotYet {
                construct: "a raise inside a nested fn (declare rows on module items)",
                span: s.span,
            });
        }
        self.task_captures.push((s.span, Vec::new()));
        let fnty = self.lo.table.intern(TyKind::Fn(ptys, ret));
        self.record(s.span, fnty);
        if let Some(n) = d.name() {
            let name = self.text(n.span);
            self.bind(name, n.span, fnty);
            if declared.iter().any(|p| p.mode.is_some()) {
                let id = self.nested_fns.len() as u32;
                self.nested_fns.push(declared);
                let at = self.scopes.last().map_or(0, |s| s.len().saturating_sub(1));
                if let Some(fs) = self.scope_fns.last_mut() {
                    fs.push((at, id));
                }
            }
        }
        Ok(())
    }

    /// wolf-lang#466 (wolf-lang#485) — a call to a nested fn that declares a
    /// `mut` or `take` parameter, by its name. The call surface
    /// carries the DECLARED parameters, so `wolf_mem` holds the site
    /// to X1 exactly as for a module fn: `f(mut xs)` against `mut xs`
    /// is legal and `f(xs)` is E1007 (before wolf-lang#485 it was the reverse —
    /// the synthesized `read` params of a fn-typed callee). No
    /// `decl_span`: the callee is not an item, and the lowering finds
    /// the body through the binding.
    fn call_moded_nested_fn(
        &mut self,
        id: u32,
        callee: &GreenNode,
        e: &GreenNode,
        args: Option<ArgList<'_>>,
    ) -> R<TyId> {
        self.nested_callee = Some(callee.span);
        let callee_ty = self.synth_expr(callee);
        self.nested_callee = None;
        let callee_ty = callee_ty?;
        let TyKind::Fn(_, ret) = self.kind_of(callee_ty) else {
            return Ok(self.error_ty());
        };
        let params = self.nested_fns[id as usize].clone();
        let arg_nodes: Vec<_> = args.into_iter().flat_map(|a| a.args()).collect();
        let callee_name = self.text(callee.span);
        if arg_nodes.len() != params.len() {
            self.wrong_arg_count(&callee_name, e.span, None, params.len(), arg_nodes.len());
        }
        self.calls.push((
            e.span,
            CallSig {
                callee: callee_name.clone(),
                decl_span: None,
                has_self: false,
                ctor: false,
                params: params.clone(),
                c_call: false,
                variadic: false,
            },
        ));
        for (i, arg) in arg_nodes.iter().enumerate() {
            let Some(v) = Arg::value(*arg) else { continue };
            match params.get(i) {
                Some(p) => {
                    let exp = Expect {
                        ty: p.ty,
                        reason: Reason::ArgOfCall {
                            callee: callee_name.clone(),
                            index: i,
                        },
                        because: Some(p.span),
                    };
                    self.check_expr(v, &exp)?;
                }
                None => {
                    self.synth_expr(v)?;
                }
            }
        }
        Ok(ret)
    }

    // ---------------------------------------------------- defaulting ---

    /// The defaulting *rule* (never a solver): at body end, unresolved
    /// `{integer}` vars become `i32`, `{float}` (and bare `{number}`)
    /// vars become `f64`/`i32`; a fully unconstrained var is E0405.
    fn finish_defaulting(&mut self) {
        // Cannot-infer is reported only in otherwise-clean bodies: when
        // a real error already fired, an unresolved var is almost
        // always its shadow, and one root cause means one diagnostic.
        let clean = self.diags.is_empty();
        for (v, kind, origin) in self.vars.unresolved_roots() {
            let var_ty = self.lo.table.intern(TyKind::Var(v));
            match kind {
                NumKind::Integer | NumKind::IntFrozen | NumKind::Num => {
                    let chosen = self.bound_directed_integer(v);
                    let t = self.lo.table.prim(chosen);
                    let _ = unify(&mut self.lo.table, &mut self.vars, var_ty, t);
                    self.defaulted_ints.insert(v);
                }
                NumKind::Float => {
                    let f64_ = self.lo.table.prim(Prim::F64);
                    let _ = unify(&mut self.lo.table, &mut self.vars, var_ty, f64_);
                }
                NumKind::Any => {
                    if !clean {
                        continue;
                    }
                    self.diags.push(
                        Diagnostic::error(
                            codes::E0405,
                            origin,
                            "wolf cannot infer a type here".to_string(),
                        )
                        .with_label("no use of this pins its type down")
                        .with_note(
                            "closure parameters take their types from context; when \
                             there is no context, annotate: `fn(x: int) …`. Literals \
                             default (`i32`/`f64`) by rule, but nothing else does.",
                        ),
                    );
                }
            }
        }
    }

    /// wolf-lang#347 (`[type.numlit.default]`): the integer type an
    /// unpinned `{integer}` var defaults to. `i32` is the rule — but a
    /// var whose only context is a type parameter under a BOUND is not
    /// "no context": the bound is one. When `i32` does not satisfy
    /// every trait recorded against the var, `int` is tried next (the
    /// language's integer type, the one every `impl … for int` names),
    /// then the one other integer type that does; with none, or more
    /// than one, the rule's `i32` stands and E0502 names the miss.
    fn bound_directed_integer(&mut self, v: u32) -> Prim {
        let bounds: Vec<TraitRef> = self
            .obligations
            .iter()
            .filter_map(|o| {
                let t = zonk(&mut self.lo.table, &self.vars, o.ty);
                match self.lo.table.kind(t) {
                    TyKind::Var(r) if self.vars.root(*r) == v => Some(o.tr.clone()),
                    _ => None,
                }
            })
            .collect();
        if bounds.is_empty() {
            return Prim::I32;
        }
        let fits = |c: &mut Self, p: Prim| {
            let t = c.lo.table.prim(p);
            bounds.iter().all(|tr| c.trait_satisfied(t, tr))
        };
        if fits(self, Prim::I32) {
            return Prim::I32;
        }
        if fits(self, Prim::Int) {
            return Prim::Int;
        }
        let others = [
            Prim::I64,
            Prim::Uint,
            Prim::I8,
            Prim::I16,
            Prim::U8,
            Prim::U16,
            Prim::U32,
            Prim::U64,
        ];
        let hits: Vec<Prim> = others.into_iter().filter(|&p| fits(self, p)).collect();
        match hits.as_slice() {
            [one] => *one,
            _ => {
                self.literal_default_miss.insert(v, hits);
                Prim::I32
            }
        }
    }

    /// E0415 — an integer literal whose VALUE does not fit its final
    /// type (wolf-lang#151's second crash). Runs after
    /// [`Self::finish_defaulting`], so a bare literal's `i32` default
    /// is as final as an annotation. Before this pass the unfitting
    /// constant reached lowering and died on the WIR verifier's
    /// `[const-range]` — an ICE where a diagnostic was owed. The
    /// direct `-<literal>` spelling is checked as the negated value,
    /// so `-2147483648` fits `i32` while a bare `2147483648` does not;
    /// a `wrapping[…]` type wraps its arithmetic, never its literals,
    /// so it is checked at its scalar's width.
    /// E0819 (wolf-lang#573, `[abi.layout.packed]`): a field of a
    /// `#[repr(c, packed)]` struct may be read and written but never
    /// lent. A `mut` argument or receiver hands the callee the field's
    /// address, and so does an aggregate passed or received `read`; in
    /// a packed struct that address need not be aligned for the
    /// field's type. Scalars passed `read` are copies, so they pass.
    /// The place is walked through every member step: a field INSIDE a
    /// packed field is just as misplaced.
    fn check_packed_lends(&mut self, node: &GreenNode) {
        let types_by_span: HashMap<Span, TyId> = self.exprs.iter().copied().collect();
        // (the lent place, a `mut` claim?)
        let mut lends: Vec<(&GreenNode, bool)> = Vec::new();
        for n in crate::wave::descendants(node) {
            if n.kind != SyntaxKind::CallExpr {
                continue;
            }
            let Some(d) = CallExpr::cast(n) else { continue };
            for a in d.args().into_iter().flat_map(|l| l.args()) {
                let Some(v) = Arg::value(a) else { continue };
                match a.mode() {
                    Some(wolf_ast::ParamMode::Mut) => lends.push((v, true)),
                    Some(wolf_ast::ParamMode::Take) => {}
                    None => lends.push((v, false)),
                }
            }
            // A method call's receiver: `(mut d.f).m()` or `d.f.m()`.
            if let Some(callee) = d.callee()
                && callee.kind == SyntaxKind::MemberExpr
                && let Some(recv) = MemberExpr::cast(callee).and_then(|m| m.base())
            {
                match ParenExpr::cast(recv).and_then(|p| p.mode().map(|m| (p, m))) {
                    Some((p, wolf_ast::ParamMode::Mut)) => {
                        if let Some(inner) = p.expr() {
                            lends.push((inner, true));
                        }
                    }
                    Some(_) => {}
                    None => lends.push((recv, false)),
                }
            }
        }
        for (place, claim) in lends {
            // A `read` lend of a scalar is a copy: only aggregates.
            if !claim {
                let Some(&t) = types_by_span.get(&place.span) else {
                    continue;
                };
                let t = zonk(&mut self.lo.table, &self.vars, t);
                if !matches!(
                    self.lo.table.kind(t),
                    TyKind::Nominal { .. } | TyKind::Tuple(_)
                ) {
                    continue;
                }
            }
            let Some((owner, field)) = self.packed_step(place, &types_by_span) else {
                continue;
            };
            let place_text = self.text(place.span);
            let how = if claim {
                "a `mut` claim lends its address"
            } else {
                "a `read` lend of an aggregate passes its address"
            };
            self.diags.push(
                Diagnostic::error(
                    codes::E0819,
                    place.span,
                    format!(
                        "`{place_text}` runs through `{field}`, a field of the packed struct \
                         `{owner}`, so it cannot be lent"
                    ),
                )
                .with_label(how)
                .with_note(format!(
                    "`{owner}` is `#[repr(c, packed)]`: its fields sit at any byte offset, so \
                     a field's address need not be aligned for its type \
                     ([abi.layout.packed]). A packed field may be read and written; to lend \
                     one, copy it into a local, lend the local, and write it back."
                )),
            );
        }
    }

    /// The first member step of `place` whose base is a packed struct:
    /// (the struct's name, the field's name).
    fn packed_step(
        &mut self,
        place: &GreenNode,
        types_by_span: &HashMap<Span, TyId>,
    ) -> Option<(String, String)> {
        let mut cur = place;
        let mut found = None;
        for _ in 0..64 {
            match cur.kind {
                SyntaxKind::MemberExpr => {
                    let d = MemberExpr::cast(cur)?;
                    let base = d.base()?;
                    if let Some(&bt) = types_by_span.get(&base.span) {
                        let bt = zonk(&mut self.lo.table, &self.vars, bt);
                        if let TyKind::Nominal { module, name, .. } = self.lo.table.kind(bt)
                            && let Some(ItemSig::Struct(ss)) = self.sigs.get(*module as usize, name)
                            && ss.packed
                        {
                            let field = d.member().map(|t| self.text(t.span)).unwrap_or_default();
                            found = Some((name.clone(), field));
                        }
                    }
                    cur = base;
                }
                SyntaxKind::ParenExpr => cur = ParenExpr::cast(cur)?.expr()?,
                SyntaxKind::BracketApply => cur = BracketApply::cast(cur)?.callee()?,
                _ => break,
            }
        }
        found
    }

    fn check_literal_fit(&mut self, node: &GreenNode) {
        use std::collections::HashSet;
        let types_by_span: HashMap<Span, TyId> = self.exprs.iter().copied().collect();
        // (report span, type-lookup span, value). The prefix walk runs
        // in preorder, so a `-<literal>`'s inner literal is consumed
        // before the bare pass could double-report it.
        let mut checks: Vec<(Span, Span, i128)> = Vec::new();
        let mut consumed: HashSet<Span> = HashSet::new();
        {
            let src = self.src();
            for n in crate::wave::descendants(node) {
                match n.kind {
                    SyntaxKind::PrefixExpr => {
                        let Some(v) = crate::wave::literal_value(Some(n), src) else {
                            continue;
                        };
                        let Some(inner) = n.nodes().next() else {
                            continue;
                        };
                        consumed.insert(inner.span);
                        // The literal's recorded type is the term's.
                        checks.push((n.span, inner.span, v));
                    }
                    SyntaxKind::LiteralExpr => {
                        if consumed.contains(&n.span) {
                            continue;
                        }
                        if let Some(v) = crate::wave::literal_value(Some(n), src) {
                            checks.push((n.span, n.span, v));
                        }
                    }
                    _ => {}
                }
            }
        }
        for (report, lookup, value) in checks {
            let Some(&t) = types_by_span.get(&lookup) else {
                continue;
            };
            let z = zonk(&mut self.lo.table, &self.vars, t);
            let kind = match self.lo.table.kind(z).clone() {
                TyKind::Wrapping(inner) => self.lo.table.kind(inner).clone(),
                k => k,
            };
            let TyKind::Prim(p) = kind else { continue };
            let Some((lo, hi)) = crate::wave::int_range(p) else {
                continue;
            };
            // wolf-lang#458: a literal an unannotated binding is built
            // from took `i32` at the binding; a later use may decide the
            // binding's VALUE type, never this literal's.
            if (lo <= value && value <= hi)
                && self.binding_lits.contains(&report)
                && let Some((ilo, ihi)) = crate::wave::int_range(Prim::I32)
                && (value < ilo || value > ihi)
            {
                self.diags.push(
                    Diagnostic::error(
                        codes::E0415,
                        report,
                        format!("`{value}` does not fit `i32`"),
                    )
                    .with_label(format!("i32 holds {ilo}..={ihi}"))
                    .with_note(
                        "a literal written as an unannotated binding's value has no \
                         context of its own, so it takes `i32` \
                         ([type.numlit.default]); a later use can decide the \
                         binding's type, never the literal's \
                         ([type.numlit.propagate]) — annotate the binding \
                         (`let n: int = …`)",
                    ),
                );
                continue;
            }
            if value < lo || value > hi {
                self.diags.push(
                    Diagnostic::error(
                        codes::E0415,
                        report,
                        format!("`{value}` does not fit `{}`", p.name()),
                    )
                    .with_label(format!("{} holds {lo}..={hi}", p.name()))
                    .with_note(
                        "an integer literal takes its type from context, and a \
                         binding without one defaults to `i32` \
                         ([type.numlit.default]) — annotate a type that holds \
                         the value (`let n: i64 = …`)",
                    ),
                );
            }
        }
        // wolf-lang#1135: a literal term whose value does not fit `i32`.
        if let Some((ilo, ihi)) = crate::wave::int_range(Prim::I32) {
            for (span, value) in std::mem::take(&mut self.binding_terms) {
                let term = self.text(span);
                self.diags.push(
                    Diagnostic::error(codes::E0415, span, format!("`{term}` does not fit `i32`"))
                        .with_label(format!("this is {value}; i32 holds {ilo}..={ihi}"))
                        .with_note(
                            "a term made only of literals, written as an unannotated \
                             binding's value, has no context of its own, so its value takes \
                             `i32` as its literals do ([type.numlit.value]); a later use can \
                             decide the binding's type, never the term's \
                             ([type.numlit.propagate]) — annotate the binding \
                             (`let n: int = …`)",
                        ),
                );
            }
        }
        self.check_literal_pattern_fit();
    }

    /// wolf-lang#1058 (`[gram.pat.lit]`): a literal pattern and a range end
    /// took their scrutinee's type through unification, and must fit it as
    /// an expression literal must. The native lowering wrapped one that did
    /// not into the scrutinee's width, so `300` over a `u8` tested 44; the
    /// checked machine compared the number and never matched. It is E0415
    /// at the literal, the refusal `v == 300` already has.
    fn check_literal_pattern_fit(&mut self) {
        use std::collections::HashSet;
        let pats = std::mem::take(&mut self.lit_pats);
        let mut seen: HashSet<Span> = HashSet::new();
        for lp in pats {
            if !seen.insert(lp.span) {
                continue;
            }
            let defaulted = match self.lo.table.kind(lp.ty) {
                TyKind::Var(r) => self.defaulted_ints.contains(&self.vars.root(*r)),
                _ => false,
            };
            let z = zonk(&mut self.lo.table, &self.vars, lp.ty);
            let kind = match self.lo.table.kind(z).clone() {
                TyKind::Wrapping(inner) => self.lo.table.kind(inner).clone(),
                k => k,
            };
            let TyKind::Prim(p) = kind else { continue };
            let Some((lo, hi)) = crate::wave::int_range(p) else {
                continue;
            };
            let value = lp.value;
            if lo <= value && value <= hi {
                continue;
            }
            let name = p.name();
            let note = match &lp.exclusive_after {
                _ if defaulted => format!(
                    "nothing but the match decides this literal's type, so it and the \
                     scrutinee share one literal type, which defaults to `{name}` \
                     ([type.numlit.default]), and a literal pattern must fit its \
                     scrutinee's type ([gram.pat.lit]) — annotate the scrutinee with a \
                     type that holds the value (`let v: int = …`)"
                ),
                Some(lo_text) if value == hi + 1 => format!(
                    "a range end is a literal pattern of the scrutinee's type \
                     ([gram.pat.lit]); `..{value}` stops before {value}, which no `{name}` \
                     reaches — spell the range inclusively: `{lo_text}..={hi}`"
                ),
                _ => format!(
                    "a literal pattern takes its scrutinee's type ([gram.pat.lit]), and \
                     no `{name}` is {value}, so this arm could never match — wrapped into \
                     the type's width it would test a different number; match a wider \
                     value (`match v as int {{ … }}`) or remove the arm"
                ),
            };
            self.diags.push(
                Diagnostic::error(
                    codes::E0415,
                    lp.span,
                    format!("`{value}` does not fit `{name}`"),
                )
                .with_label(format!("{name} holds {lo}..={hi}"))
                .with_note(note),
            );
        }
    }
}

/// The single bound name of a simple pattern (for provenance wording).
/// The closed member table of each reflection kind (s16).
fn meta_members(m: MetaTy) -> &'static [&'static str] {
    match m {
        MetaTy::TypeInfo => &["kind", "name", "fields", "variants", "traits"],
        MetaTy::FieldList | MetaTy::VariantList | MetaTy::TraitList => &["len"],
        MetaTy::Field => &["name", "ty"],
    }
}

/// The type of one reflection member, if it exists.
fn meta_member_ty(m: MetaTy, member: &str) -> Option<TyKind> {
    Some(match (m, member) {
        (MetaTy::TypeInfo, "kind" | "name") => TyKind::Prim(Prim::Str),
        (MetaTy::TypeInfo, "fields") => TyKind::Meta(MetaTy::FieldList),
        (MetaTy::TypeInfo, "variants") => TyKind::Meta(MetaTy::VariantList),
        (MetaTy::TypeInfo, "traits") => TyKind::Meta(MetaTy::TraitList),
        (MetaTy::FieldList | MetaTy::VariantList | MetaTy::TraitList, "len") => {
            TyKind::Prim(Prim::Int)
        }
        (MetaTy::Field, "name") => TyKind::Prim(Prim::Str),
        (MetaTy::Field, "ty") => TyKind::TypeTy,
        _ => return None,
    })
}

/// Parse an integer literal's text (underscores, `0x`/`0o`/`0b`) into
/// the exhaustiveness engine's value identity.
fn parse_int_text(text: &str) -> Option<i128> {
    let t: String = text.chars().filter(|c| *c != '_').collect();
    if let Some(h) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        i128::from_str_radix(h, 16).ok()
    } else if let Some(o) = t.strip_prefix("0o").or_else(|| t.strip_prefix("0O")) {
        i128::from_str_radix(o, 8).ok()
    } else if let Some(b) = t.strip_prefix("0b").or_else(|| t.strip_prefix("0B")) {
        i128::from_str_radix(b, 2).ok()
    } else {
        t.parse().ok()
    }
}

/// Cook a `char` literal's source text (`'a'`, `'\n'`, `'\u{1F43A}'`)
/// into its scalar value — THE one decoder (`a900b8c`, `[gram.lex.char]`),
/// shared by sema, the native lowering (`wolf_wir`) and the checked
/// executor (`wolf_mem`) so the three lanes cannot drift. The lexer
/// already refused malformed shapes (E0110), so `None` here means a
/// tree built from un-lexable text; callers refuse, never guess.
///
/// The escape set is the string set plus `\'`:
/// `\n \t \r \\ \' \" \0 \xNN \u{1–6 hex}`.
/// Which half of a `T ! {row}` scrutinee an arm pattern belongs to
/// (`[type.row.match]`, wolf-lang#510). THE one rule, replayed by
/// the checked machine and the WIR lowering so every tier sorts arms
/// the same way: `_` covers both halves; a bare identifier or a path
/// head that names a tag of the row (by its dotted spelling or its
/// last segment) is a row arm; every other pattern is a value pattern
/// over `T`. An or-pattern takes the half its alternatives agree on
/// (`_` agrees with either); one that mixes the halves, and an
/// `@`-binding at the top of an arm, are refused by name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FallibleHalf {
    Row,
    Value,
    Both,
}

impl FallibleHalf {
    /// Does an arm of this half run when the scrutinee is a row
    /// (`row == true`) or a value?
    pub fn admits(self, row: bool) -> bool {
        match self {
            FallibleHalf::Both => true,
            FallibleHalf::Row => row,
            FallibleHalf::Value => !row,
        }
    }
}

/// See [`FallibleHalf`]. `text` reads a span's source; `is_tag` says
/// whether a name is a tag of the scrutinee's row.
pub fn fallible_arm_half(
    pat: &GreenNode,
    text: &dyn Fn(Span) -> String,
    is_tag: &dyn Fn(&str) -> bool,
) -> Result<FallibleHalf, &'static str> {
    match pat.kind {
        SyntaxKind::WildcardPat => Ok(FallibleHalf::Both),
        SyntaxKind::IdentPat => {
            let name = pat
                .child_token(SyntaxKind::Ident)
                .map(|t| text(t.span))
                .unwrap_or_default();
            Ok(if is_tag(&name) {
                FallibleHalf::Row
            } else {
                FallibleHalf::Value
            })
        }
        SyntaxKind::PathPat => {
            let dotted = pat
                .nodes()
                .find(|n| n.kind == SyntaxKind::Path)
                .map(|p| text(p.span))
                .unwrap_or_default();
            let last = dotted.rsplit('.').next().unwrap_or(dotted.as_str());
            Ok(if is_tag(&dotted) || is_tag(last) {
                FallibleHalf::Row
            } else {
                FallibleHalf::Value
            })
        }
        SyntaxKind::OrPat => {
            let mut acc = FallibleHalf::Both;
            for alt in pat.nodes().filter(|n| wolf_ast::is_pattern_kind(n.kind)) {
                let h = fallible_arm_half(alt, text, is_tag)?;
                acc = match (acc, h) {
                    (FallibleHalf::Both, h) | (h, FallibleHalf::Both) => h,
                    (a, h) if a == h => a,
                    _ => {
                        return Err(
                            "an or-pattern mixing a row arm and a value pattern over a fallible value",
                        );
                    }
                };
            }
            Ok(acc)
        }
        SyntaxKind::BindingPat => Err("an `@`-binding at the top of an arm over a fallible value"),
        _ => Ok(FallibleHalf::Value),
    }
}

pub fn cook_char_literal(text: &str) -> Option<char> {
    let inner = text.strip_prefix('\'')?.strip_suffix('\'')?;
    let mut cs = inner.chars();
    let first = cs.next()?;
    let (c, rest) = if first == '\\' {
        match cs.next()? {
            'n' => ('\n', cs.as_str()),
            't' => ('\t', cs.as_str()),
            'r' => ('\r', cs.as_str()),
            '0' => ('\0', cs.as_str()),
            '\\' => ('\\', cs.as_str()),
            '\'' => ('\'', cs.as_str()),
            '"' => ('"', cs.as_str()),
            'x' => {
                let hex = cs.as_str().get(..2)?;
                let v = u32::from_str_radix(hex, 16).ok()?;
                (char::from_u32(v)?, cs.as_str().get(2..)?)
            }
            'u' => {
                let body = cs.as_str().strip_prefix('{')?;
                let close = body.find('}')?;
                let v = u32::from_str_radix(&body[..close], 16).ok()?;
                (char::from_u32(v)?, body.get(close + 1..)?)
            }
            _ => return None,
        }
    } else {
        (first, cs.as_str())
    };
    if !rest.is_empty() {
        return None;
    }
    Some(c)
}

fn single_ident(pat: &GreenNode, src: &[u8]) -> Option<String> {
    if pat.kind == SyntaxKind::IdentPat {
        let t = pat.child_token(SyntaxKind::Ident)?;
        return Some(String::from_utf8_lossy(t.text(src)).into_owned());
    }
    None
}

/// `de9b737` (the storage rule): does this expression SPELL a place — a
/// binding or module global (path), a field of a place, an index into
/// a place, possibly parenthesized? Syntactic on purpose: a path that
/// names a fn item fails the impl check first (E0811 — fn types carry
/// no trait impls), so what reaches this test is value-shaped, and the
/// conservative reading (call results, literals, arithmetic are NOT
/// places) is the ruling's. Deeper place truth — projections through
/// calls, temporaries a future amendment might home — is recorded for
/// a later amendment, never widened silently.
fn place_shaped(e: &GreenNode) -> bool {
    match e.kind {
        SyntaxKind::ParenExpr => ParenExpr::cast(e)
            .and_then(|p| p.expr())
            .is_some_and(place_shaped),
        SyntaxKind::PathExpr => true,
        SyntaxKind::MemberExpr => MemberExpr::cast(e)
            .and_then(|m| m.base())
            .is_some_and(place_shaped),
        SyntaxKind::BracketApply => e.nodes().next().is_some_and(place_shaped),
        _ => false,
    }
}

/// Does this `if … else if …` chain end without a final `else`? Such
/// a chain is a unit context for every block in it
/// (`[type.unit.context]`).
fn chain_is_bare(n: &GreenNode) -> bool {
    let Some(d) = IfExpr::cast(n) else {
        return false;
    };
    match d.else_branch() {
        None => true,
        Some(m) if m.kind == SyntaxKind::IfExpr => chain_is_bare(m),
        Some(_) => false,
    }
}

/// The host builtin table (`[os.host]`, wolf-lang#399 — wolf-lang#181): every
/// prelude function the checker types through `call_host_stub`, as its
/// parameter types and its result, the row included. `None` for any
/// other name. Pure over the type table, so the spec annex's pin test
/// (`tests/host_table_spec.rs`) reads the same table the checker does —
/// the annex cannot describe a signature this function does not return.
/// How a prelude type's values are made, for E0406 when one is called
/// bare (`List()`): the census's answer for the seven prelude types a
/// call can name (`Mutex(v)` is a constructor and `VaList` the variadic
/// cursor's own).
fn prelude_type_call_note(name: &str) -> Option<&'static str> {
    Some(match name {
        "List" => "`List` takes its element type in brackets: `List[int]()` makes an empty list",
        "Map" => {
            "`Map` takes its key and value types in brackets: `Map[str, int]()` makes an empty map"
        }
        "Pool" => "`Pool` takes its element type in brackets: `Pool[Node]()` makes an empty pool",
        "channel" => {
            "`channel` takes its element type in brackets: `channel[int](n)` makes a channel of capacity `n`"
        }
        "Scope" => "a `Scope` is the handle `scope name { … }` binds; it is written only as a type",
        "Proc" => "a `Proc` is what `spawn proc f(…)` returns; it is written only as a type",
        "range" => "`range` is the type of `a..b`; a range value is spelled `a..b`",
        _ => return None,
    })
}

pub fn host_builtin_sig(table: &mut TypeTable, name: &str) -> Option<(Vec<TyId>, TyId)> {
    let str_ = table.prim(Prim::Str);
    let int_ = table.prim(Prim::Int);
    let bool_ = table.prim(Prim::Bool);
    let unit = table.unit();
    let rowed = |t: &mut TypeTable, ok: TyId, tags: &[&str]| {
        let row = t.row(
            tags.iter().map(|g| (g.to_string(), Vec::new())).collect(),
            None,
        );
        t.intern(TyKind::ErrUnion(ok, row))
    };
    let byte_list = |t: &mut TypeTable| {
        let byte_ = t.prim(Prim::Byte);
        t.intern(TyKind::List(byte_))
    };
    let sig: (Vec<TyId>, TyId) = match name {
        "read_text" | "net_fetch" | "env_var" => (vec![str_], str_),
        "clock_ms" | "random_seed" => (Vec::new(), int_),
        "read_line" => (Vec::new(), rowed(table, str_, &["eof", "io", "utf8"])),
        "fs_read_text" => (
            vec![str_],
            rowed(table, str_, &["not_found", "denied", "io", "utf8"]),
        ),
        "fs_write_text" => (
            vec![str_, str_],
            rowed(table, unit, &["not_found", "denied", "io"]),
        ),
        "fs_open" => (
            vec![str_],
            rowed(table, int_, &["not_found", "denied", "io"]),
        ),
        "fs_create" => (vec![str_], rowed(table, int_, &["denied", "io"])),
        "fs_read" => (vec![int_, int_], rowed(table, str_, &["eof", "io", "utf8"])),
        "fs_write" => (vec![int_, str_], rowed(table, unit, &["io"])),
        "fs_close" => (vec![int_], rowed(table, unit, &["io"])),
        "fs_remove" => (
            vec![str_],
            rowed(table, unit, &["not_found", "denied", "io"]),
        ),
        "fs_exists" => (vec![str_], bool_),
        // The `17ba766` fs surface (wolf-lang#51/#52). Four themes, one
        // rule: anything a tier-1 platform cannot promise is a
        // declared ROW, never a doc comment and never a `#[cfg]`.
        //
        // MODES. `fs_open_mode(path, mode)` is the moded open the
        // family never had — 0 read, 1 write (create+truncate),
        // 2 append (create), 3 read-write (create, no truncate),
        // 4 create-new (exclusive), and since wolf-lang#306 (#289,
        // `[os.fs.open]`) 5 read-non-blocking — mode 0 with
        // `O_NONBLOCK` on the hosts that have it, so an open
        // cannot park on a fifo nobody writes and a server can
        // drop the path stat it was paying to find that out. A
        // mode outside that set is `invalid`, decided before the
        // filesystem is touched; mode 4 losing the race is
        // `exists`. `fs_open`/
        // `fs_create` remain the 1-argument spellings of modes 0
        // and 1, so every #40 call site is untouched — and
        // `std.fs.append_text` stops reading the file it appends
        // to (#52's whole complaint).
        "fs_open_mode" => (
            vec![str_, int_],
            rowed(
                table,
                int_,
                &["not_found", "denied", "exists", "invalid", "io"],
            ),
        ),
        // BYTES. `List[byte]` is the byte carrier (wolf-lang#236,
        // wolf-lang#231): the octet type, one ledger byte
        // per payload byte on every tier — before wolf-lang#236 these were
        // `List[int]`, the carrier the `bytes()` and `e794ea7`'s
        // `str_from_utf8` had established, and a 64 KiB read
        // charged 16x its payload. No `utf8` row anywhere here: a
        // file holding a lone `0x80` is data, and refusing to carry
        // it was exactly what made `copy_file`/`move_file` text
        // operations. `invalid` stays declared on the writes (the
        // row vocabulary is stable; a `byte` element is in range by
        // construction, so the row is unreachable from typed code
        // and remains the FFI-caller answer).
        "fs_read_bytes" => {
            let list_byte = byte_list(table);
            (
                vec![str_],
                rowed(table, list_byte, &["not_found", "denied", "io"]),
            )
        }
        "fs_write_bytes" => {
            let list_byte = byte_list(table);
            (
                vec![str_, list_byte],
                rowed(table, unit, &["not_found", "denied", "invalid", "io"]),
            )
        }
        "fs_read_chunk" => {
            let list_byte = byte_list(table);
            (vec![int_, int_], rowed(table, list_byte, &["eof", "io"]))
        }
        "fs_write_chunk" => {
            let list_byte = byte_list(table);
            (
                vec![int_, list_byte],
                rowed(table, unit, &["invalid", "io"]),
            )
        }
        // DIRECTORIES. `fs_read_dir` hands back entry NAMES,
        // SORTED — the decision is `wolf_rt::fs`'s doc and the
        // reason is that filesystem order differs per filesystem,
        // so an unsorted listing makes every test written against
        // it machine-dependent. `utf8` is a name this `str` tier
        // cannot represent: failing the listing beats silently
        // dropping the entry, because a dropped entry makes
        // `read_dir` lie.
        "fs_read_dir" => {
            let list_str = table.intern(TyKind::List(str_));
            (
                vec![str_],
                rowed(table, list_str, &["not_found", "denied", "utf8", "io"]),
            )
        }
        "fs_create_dir" => (
            vec![str_],
            rowed(table, unit, &["exists", "not_found", "denied", "io"]),
        ),
        // The recursive form is idempotent (an existing directory
        // is not an error), which is why it carries no `exists`.
        "fs_create_dir_all" => (vec![str_], rowed(table, unit, &["denied", "io"])),
        // A non-empty directory is `io`: the platforms spell the
        // errno differently and the caller's response is the same
        // either way (taxonomy rule 3).
        "fs_remove_dir" | "fs_remove_dir_all" => (
            vec![str_],
            rowed(table, unit, &["not_found", "denied", "io"]),
        ),
        // RENAME. Named `fs_rename` and NOT `fs_rename_atomic`,
        // deliberately: POSIX replaces a destination atomically
        // and windows does not promise to, so the atomic spelling
        // would be a promise broken on a tier-1 target. What this
        // one claims is the effect — the entry moves, without its
        // bytes being read. `cross_device` is the universal
        // divergence (EXDEV / ERROR_NOT_SAME_DEVICE) and is a row
        // so `std.fs.move_file` can fall back to
        // `read_bytes`+`write_bytes`+`remove`. The atomicity the
        // language DOES promise everywhere is `fs_open_mode`'s
        // mode 4.
        "fs_rename" => (
            vec![str_, str_],
            rowed(
                table,
                unit,
                &["not_found", "denied", "cross_device", "exists", "io"],
            ),
        ),
        // METADATA. The predicates are TOTAL like `fs_exists` (a
        // missing path is not a file and not a directory), so
        // `exists` can finally say WHAT exists. `fs_modified_ms`
        // is the `time_unix_ms` unit — milliseconds from the epoch,
        // negative before it — so the two compare without a
        // conversion. A host that cannot report a time is `io`;
        // there is no `unsupported` tag because there is no
        // different response to it.
        "fs_is_file" | "fs_is_dir" => (vec![str_], bool_),
        "fs_size" | "fs_modified_ms" => (
            vec![str_],
            rowed(table, int_, &["not_found", "denied", "io"]),
        ),
        // wolf-lang#269 (#261, `[os.fs.fstat]`): the stat on an OPEN handle
        // — kind, size and mtime from one `metadata()` on the file
        // the program is about to read anyway (nginx's `fstat`),
        // as `[kind, size, modified_ms]` (kind 0 file, 1 directory,
        // 2 other). The row set is `fs_size`'s; a closed or forged
        // handle is `io`, the family's rule.
        "fs_fstat" => {
            let list_int = table.intern(TyKind::List(int_));
            (
                vec![int_],
                rowed(table, list_int, &["not_found", "denied", "io"]),
            )
        }
        // wolf-lang#637 (#625, #536, `[os.fs.stat]`): the full record by path —
        // 20 words, the first three `fs_fstat`'s — from ONE host call;
        // `fs_stat` follows a final link, `fs_lstat` answers the link
        // itself. The row set is `fs_size`'s.
        "fs_stat" | "fs_lstat" => {
            let list_int = table.intern(TyKind::List(int_));
            (
                vec![str_],
                rowed(table, list_int, &["not_found", "denied", "io"]),
            )
        }
        // wolf-lang#1009 (#686, `[os.fs.statfs]`): the record of the file
        // system that holds a path — twelve words, a `have` word first, from
        // one host call. The row set is `fs_stat`'s.
        "fs_statfs" => {
            let list_int = table.intern(TyKind::List(int_));
            (
                vec![str_],
                rowed(table, list_int, &["not_found", "denied", "io"]),
            )
        }
        // wolf-lang#637 (#625, `[os.fs.readlink]`): the link's target as the
        // host stored it — bytes, because a name need not be UTF-8.
        // `invalid` is a path that is not a link.
        "fs_read_link" => {
            let list_byte = byte_list(table);
            (
                vec![str_],
                rowed(table, list_byte, &["not_found", "denied", "invalid", "io"]),
            )
        }
        // wolf-lang#637 (#626, `[os.fs.readdir]`): the directory in its own
        // order, each entry `[kind] ++ name bytes`; no `utf8` row — a
        // name is data, listed whatever its bytes.
        "fs_read_dir_entries" => {
            let list_byte = byte_list(table);
            let entries = table.intern(TyKind::List(list_byte));
            (
                vec![str_],
                rowed(table, entries, &["not_found", "denied", "io"]),
            )
        }
        // wolf-lang#712 (wolf-lang#346, `[os.fs.mode]`): `chmod` by path — the
        // permission, set-id and sticky bits become exactly `mode`
        // (0..=0o7777, else `invalid`); a final link is followed.
        // `unsupported` is a host with no permission bits (windows).
        "fs_set_mode" => (
            vec![str_, int_],
            rowed(
                table,
                unit,
                &["not_found", "denied", "invalid", "unsupported", "io"],
            ),
        ),
        // wolf-lang#712 (wolf-lang#346, `[os.fs.create.mode]`): `fs_open_mode`
        // and `fs_create_dir` with the permission bits a creation uses
        // (0..=0o777, less the umask), so a file is never wider than
        // asked for even for an instant.
        "fs_open_perm" => (
            vec![str_, int_, int_],
            rowed(
                table,
                int_,
                &[
                    "not_found",
                    "denied",
                    "exists",
                    "invalid",
                    "unsupported",
                    "io",
                ],
            ),
        ),
        "fs_create_dir_mode" => (
            vec![str_, int_],
            rowed(
                table,
                unit,
                &[
                    "not_found",
                    "denied",
                    "exists",
                    "invalid",
                    "unsupported",
                    "io",
                ],
            ),
        ),
        // wolf-lang#712 (wolf-lang#698, `[os.fs.symlink]`): `fs_symlink(target,
        // path)` — the target stored verbatim, as `fs_read_link` reads
        // it back; an empty target is `invalid`.
        "fs_symlink" => (
            vec![str_, str_],
            rowed(
                table,
                unit,
                &[
                    "not_found",
                    "denied",
                    "exists",
                    "invalid",
                    "unsupported",
                    "io",
                ],
            ),
        ),
        // wolf-lang#712 (wolf-lang#699, `[os.fs.link]`): `fs_link(existing,
        // path)` — a second name; it never replaces and never follows a
        // final link in `existing`.
        "fs_link" => (
            vec![str_, str_],
            rowed(
                table,
                unit,
                &["not_found", "denied", "exists", "cross_device", "io"],
            ),
        ),
        // wolf-lang#712 (wolf-lang#700, `[os.fs.times]`): `fs_set_times(path,
        // atime_s, atime_ns, mtime_s, mtime_ns, follow)` — one
        // `utimensat`; a nanosecond word is 0..=999999999, -1 "now" or
        // -2 "leave", anything else `invalid`.
        "fs_set_times" => (
            vec![str_, int_, int_, int_, int_, bool_],
            rowed(table, unit, &["not_found", "denied", "invalid", "io"]),
        ),
        // wolf-lang#712 (wolf-lang#702, `[os.fs.truncate]`): `ftruncate` on a
        // handle; a negative length is `invalid`, every host refusal
        // `io`.
        "fs_truncate" => (vec![int_, int_], rowed(table, unit, &["invalid", "io"])),
        // wolf-lang#747 (wolf-lang#701, `[os.fs.owner]`): `fs_set_owner(path, uid,
        // gid, follow)` — one `fchownat`; an id is -1 ("leave") or
        // 0..=4294967294, anything else `invalid`, as is an id the host
        // has no mapping for. `follow` false changes a link itself.
        // `unsupported` is a host with no owners (windows).
        "fs_set_owner" => (
            vec![str_, int_, int_, bool_],
            rowed(
                table,
                unit,
                &["not_found", "denied", "invalid", "unsupported", "io"],
            ),
        ),
        // wolf-lang#747 (`[os.fs.owner]`): the same change on a handle
        // (`fchown`) — the file the handle holds, whatever its name.
        "fs_set_owner_fd" => (
            vec![int_, int_, int_],
            rowed(table, unit, &["denied", "invalid", "unsupported", "io"]),
        ),
        // wolf-lang#804 (wolf-lang#796, `[os.fs.sync]`): the atomic save's syncs —
        // a handle's bytes on the disk (every refusal `io`), and a
        // directory's entries (`invalid` a name that is no directory;
        // `unsupported` windows, by name).
        "fs_sync" => (vec![int_], rowed(table, unit, &["io"])),
        "fs_sync_dir" => (
            vec![str_],
            rowed(
                table,
                unit,
                &["not_found", "denied", "invalid", "unsupported", "io"],
            ),
        ),
        // wolf-lang#804 (wolf-lang#797, `[os.fs.realpath]`): the canonical path,
        // as realpath(3) resolves it; a missing name (a dangling link
        // too) `not_found`, every other refusal `io`.
        "fs_realpath" => (vec![str_], rowed(table, str_, &["not_found", "io"])),
        // wolf-lang#848 (wolf-lang#820, `[os.fs.access]`): access(2) — the path and
        // the mode bits (0 exists; 4 read, 2 write, 1 execute); `invalid` a
        // mode outside 0..7; `unsupported` windows, by name.
        "fs_access" => (
            vec![str_, int_],
            rowed(
                table,
                unit,
                &["not_found", "denied", "invalid", "unsupported", "io"],
            ),
        ),
        // wolf-lang#848 (#820, `[os.fs.lock]`): the advisory lock on a handle (1
        // shared, 2 exclusive), tried once — `busy` held elsewhere;
        // `unsupported` a host with no lock (PAX); and its release.
        "fs_lock" => (
            vec![int_, int_],
            rowed(table, unit, &["busy", "invalid", "unsupported", "io"]),
        ),
        "fs_unlock" => (vec![int_], rowed(table, unit, &["unsupported", "io"])),
        // wolf-lang#848 (#820, `[os.fs.fstat.record]`): `[os.fs.stat]`'s twenty words
        // from the handle; every refusal `io`.
        "fs_fstat_record" => {
            let list_int = table.intern(TyKind::List(int_));
            (vec![int_], rowed(table, list_int, &["io"]))
        }
        // wolf-lang#848 (#820, `[os.fs.mkfifo]`): a fifo, `fs_create_dir_mode`'s rows.
        "fs_mkfifo" => (
            vec![str_, int_],
            rowed(
                table,
                unit,
                &[
                    "not_found",
                    "denied",
                    "exists",
                    "invalid",
                    "unsupported",
                    "io",
                ],
            ),
        ),
        // wolf-lang#848 (#818, `[os.fs.nonblock]`): the handle's O_NONBLOCK, set or
        // cleared (`invalid` 0..2; `unsupported` windows); and one write,
        // the count taken, `busy` when a non-blocking handle takes nothing.
        "fs_set_nonblock" => (
            vec![int_, bool_],
            rowed(table, unit, &["invalid", "unsupported", "io"]),
        ),
        "fs_write_some" => {
            let list_byte = byte_list(table);
            (
                vec![int_, list_byte],
                rowed(table, int_, &["busy", "invalid", "io"]),
            )
        }
        // wolf-lang#1034 (#707, `[os.fs.at.open]`): `openat` relative to a
        // held directory — `fs_open_perm`'s open word, permission and rows;
        // `invalid` is also a name that is empty or absolute, and the host's
        // ENOTDIR or ELOOP; `unsupported` windows.
        "fs_open_at" => (
            vec![int_, str_, int_, int_],
            rowed(
                table,
                int_,
                &[
                    "not_found",
                    "denied",
                    "exists",
                    "invalid",
                    "unsupported",
                    "io",
                ],
            ),
        ),
        // wolf-lang#1034 (#707, `[os.fs.at.stat]`, `[os.fs.at.lstat]`): the record of
        // a name relative to a held directory, following a final link or
        // not — `fs_stat`'s twenty words and rows, with the family's
        // `invalid` and `unsupported`.
        "fs_stat_at" | "fs_lstat_at" => {
            let list_int = table.intern(TyKind::List(int_));
            (
                vec![int_, str_],
                rowed(
                    table,
                    list_int,
                    &["not_found", "denied", "invalid", "unsupported", "io"],
                ),
            )
        }
        // wolf-lang#1034 (#707, `[os.fs.at.remove]`, `[os.fs.at.remove.dir]`):
        // `unlinkat`, plain and with `AT_REMOVEDIR` — `fs_remove`'s and
        // `fs_remove_dir`'s rows, with the family's two.
        "fs_remove_at" | "fs_remove_dir_at" => (
            vec![int_, str_],
            rowed(
                table,
                unit,
                &["not_found", "denied", "invalid", "unsupported", "io"],
            ),
        ),
        // wolf-lang#1034 (#1029, `[os.fs.at.mkdir]`): `mkdirat` — `fs_create_dir_mode`'s
        // mode and rows.
        "fs_create_dir_at" => (
            vec![int_, str_, int_],
            rowed(
                table,
                unit,
                &[
                    "not_found",
                    "denied",
                    "exists",
                    "invalid",
                    "unsupported",
                    "io",
                ],
            ),
        ),
        // wolf-lang#1034 (#1030, `[os.fs.at.symlink]`): `symlinkat(target, dir, name)`
        // — `fs_symlink`'s verbatim target and rows.
        "fs_symlink_at" => (
            vec![str_, int_, str_],
            rowed(
                table,
                unit,
                &[
                    "not_found",
                    "denied",
                    "exists",
                    "invalid",
                    "unsupported",
                    "io",
                ],
            ),
        ),
        // wolf-lang#1034 (#1031, #910, `[os.fs.at.link]`): `linkat` between two held
        // directories, `follow` the final link's choice — `fs_link`'s rows,
        // with the family's two.
        "fs_link_at" => (
            vec![int_, str_, int_, str_, bool_],
            rowed(
                table,
                unit,
                &[
                    "not_found",
                    "denied",
                    "exists",
                    "cross_device",
                    "invalid",
                    "unsupported",
                    "io",
                ],
            ),
        ),
        // wolf-lang#1034 (#707, `[os.fs.at.readdir]`): the held directory's own
        // entries — `fs_read_dir_entries`' shape and rows, with the
        // family's two.
        "fs_read_dir_entries_at" => {
            let list_byte = byte_list(table);
            let entries = table.intern(TyKind::List(list_byte));
            (
                vec![int_],
                rowed(
                    table,
                    entries,
                    &["not_found", "denied", "invalid", "unsupported", "io"],
                ),
            )
        }
        // wolf-lang#1034 (#1033, `[os.fs.mode.fd]`): `fchmod` — the mode of
        // the file a handle holds; `fs_set_owner_fd`'s rows.
        "fs_dir_stream_open" => (
            vec![str_],
            rowed(
                table,
                int_,
                &["not_found", "denied", "invalid", "unsupported", "io"],
            ),
        ),
        "fs_dir_stream_next" => {
            let bytes = byte_list(table);
            let words = table.intern(TyKind::List(int_));
            let pair = table.intern(TyKind::Tuple(vec![bytes, words]));
            (
                vec![int_],
                rowed(
                    table,
                    pair,
                    &["eof", "not_found", "denied", "invalid", "unsupported", "io"],
                ),
            )
        }
        "fs_dir_stream_close" => (
            vec![int_],
            rowed(table, unit, &["invalid", "unsupported", "io"]),
        ),
        "fs_set_times_fd" => (
            vec![int_; 5],
            rowed(table, unit, &["denied", "invalid", "unsupported", "io"]),
        ),
        "fs_open_regular" => (
            vec![str_, bool_, bool_, bool_, bool_, bool_, bool_, bool_, int_],
            rowed(
                table,
                int_,
                &[
                    "not_found",
                    "denied",
                    "exists",
                    "invalid",
                    "unsupported",
                    "io",
                ],
            ),
        ),
        "fs_rename_noreplace" => (
            vec![str_, str_],
            rowed(
                table,
                unit,
                &[
                    "not_found",
                    "denied",
                    "exists",
                    "cross_device",
                    "invalid",
                    "unsupported",
                    "io",
                ],
            ),
        ),
        "fs_set_mode_fd" => (
            vec![int_, int_],
            rowed(table, unit, &["denied", "invalid", "unsupported", "io"]),
        ),
        // wolf-std#156 (`[os.fs.cursor.open]`): a cursor over a held
        // directory under four limits (entries, name bytes in all, the
        // longest name, records read) — the cursor's number; `budget` the
        // live-cursor ceiling, `invalid` a limit below zero or a handle that
        // is no directory, `unsupported` Windows/FreeBSD.
        "fs_dir_cursor_open" => (
            vec![int_, int_, int_, int_, int_],
            rowed(
                table,
                int_,
                &[
                    "budget",
                    "denied",
                    "invalid",
                    "not_found",
                    "unsupported",
                    "io",
                ],
            ),
        ),
        // wolf-std#156 (`[os.fs.cursor.next]`): the next admitted entry,
        // `[kind] ++ name bytes`; `budget` an entry past a limit (consumed),
        // `eof` the end and only the end.
        "fs_dir_cursor_next" => {
            let list_byte = byte_list(table);
            (
                vec![int_],
                rowed(table, list_byte, &["budget", "eof", "io"]),
            )
        }
        // wolf-std#156 (`[os.fs.cursor.close]`): the stream closed, the
        // number retired; a closed or forged cursor `io`.
        "fs_dir_cursor_close" => (vec![int_], rowed(table, unit, &["io"])),
        // wolf-std#156 (`[os.fs.component.lstat]`): `fs_lstat_at`'s record and
        // rows for ONE component given as bytes; `invalid` also a name that
        // is not exactly one component.
        "fs_lstat_component" => {
            let list_byte = byte_list(table);
            let list_int = table.intern(TyKind::List(int_));
            (
                vec![int_, list_byte],
                rowed(
                    table,
                    list_int,
                    &["not_found", "denied", "invalid", "unsupported", "io"],
                ),
            )
        }
        // wolf-std#156 (`[os.fs.component.open]`): ONE component opened for
        // reading, held to the device and inode the caller expects —
        // `changed` when they differ before or after the open; `invalid` a
        // prechecked special file, an open word
        // that is not a read.
        "fs_open_component" => {
            let list_byte = byte_list(table);
            (
                vec![int_, list_byte, int_, int_, int_],
                rowed(
                    table,
                    int_,
                    &[
                        "changed",
                        "not_found",
                        "denied",
                        "invalid",
                        "unsupported",
                        "io",
                    ],
                ),
            )
        }
        // wolf-std#156 (`[os.fs.component.readlink]`): the target of the link
        // ONE component names, under a maximum — `budget` a longer target,
        // never a shorter one; `changed` a different identity before or
        // after the read.
        "fs_read_link_component" => {
            let list_byte = byte_list(table);
            (
                vec![int_, list_byte, int_, int_, int_],
                rowed(
                    table,
                    list_byte,
                    &[
                        "budget",
                        "changed",
                        "not_found",
                        "denied",
                        "invalid",
                        "unsupported",
                        "io",
                    ],
                ),
            )
        }
        // wolf-lang#512 (#426, `[os.fs.seek]`, `[os.fs.tell]`,
        // `[os.fs.read_at]`): the handle's offset. `unseekable` is a
        // pipe, fifo, socket or terminal (ESPIPE) — its own tag
        // because the response differs from `io`: read forward
        // instead. `invalid` is a whence outside {0, 1, 2} or an
        // offset below zero. 0, 1 and 2 are the standard streams
        // (`[os.fs.std]`, #424).
        "fs_seek" => (
            vec![int_, int_, int_],
            rowed(table, int_, &["invalid", "io", "unseekable"]),
        ),
        "fs_tell" => (vec![int_], rowed(table, int_, &["io", "unseekable"])),
        // wolf-lang#627 (#417, `[os.fs.copy]`): `fs_read_chunk` then
        // `fs_write_chunk` fused — at most `max` bytes from `src`'s
        // offset to `dst`'s, both advancing, the count answered; the
        // host moves them where it can (linux `copy_file_range`,
        // `sendfile`, `splice`), the read/write loop by name elsewhere.
        // The rows are the chunk pair's: `eof` at the end of `src`, `io`
        // otherwise (a closed or forged handle included).
        "fs_copy_chunk" => (vec![int_, int_, int_], rowed(table, int_, &["eof", "io"])),
        "fs_read_at" => {
            let list_byte = byte_list(table);
            (
                vec![int_, int_, int_],
                rowed(table, list_byte, &["eof", "invalid", "io", "unseekable"]),
            )
        }
        // The `dae8ea0` net builtin tier (blocking TCP v0): the row
        // vocabulary is {refused, timeout, closed, io} — `closed`
        // is the peer's finish (the socket `eof`), `timeout` is
        // declared now so the vocabulary is stable when `bcbae98`/`73ea338`
        // deadlines make it routinely reachable. A forged or
        // wrong-kind fd is `io`, never a trap.
        "net_listen" => (vec![str_], rowed(table, int_, &["io"])),
        // wolf-lang#236 (#227, `[os.net.unix]`): the unix-domain family, in
        // the TCP pair's shape. The rows distinguish "this host
        // does not serve the family" (`unsupported` — windows at
        // this pin, by name) from "the path failed" (`exists` for
        // a stale socket file at bind, `not_found` for a missing
        // directory or socket file, `denied` for a permission the
        // caller lacks, `refused` for a file nobody listens on);
        // the accepted/dialed stream is an ordinary net fd.
        "net_listen_unix" => (
            vec![str_],
            rowed(
                table,
                int_,
                &["unsupported", "exists", "not_found", "denied", "io"],
            ),
        ),
        "net_connect_unix" => (
            vec![str_],
            rowed(
                table,
                int_,
                &["unsupported", "refused", "not_found", "denied", "io"],
            ),
        ),
        // wolf-lang#240 (#234, `[os.net.listen.opts]`): `net_listen` with
        // the two listener options a prefork server needs —
        // `reuse_port` (`SO_REUSEPORT` before the bind: N hands
        // share one port; what the kernel does with the group is
        // the host's, named in the clause) and the `listen(2)`
        // backlog hint (`<= 0`: the runtime's default). The rows
        // tell the host from the address: `unsupported` is the host
        // (windows, by name), `exists` an address another socket
        // holds — the "in use" row #234 asked for, in the
        // vocabulary wolf-lang#236 gave the family — `denied` a privileged
        // port. `(addr, false, 0)` is `net_listen(addr)`.
        "net_listen_with" => (
            vec![str_, bool_, int_],
            rowed(table, int_, &["unsupported", "exists", "denied", "io"]),
        ),
        // wolf-lang#240 (#235, `[os.proc.inherit]`): take an OS descriptor
        // this process was HANDED (`os_spawn_with`'s inherit set
        // arrives as 3, 4, … in the child) as a listener. Not a
        // socket, not listening, a foreign family, or a number
        // already adopted: `io`; the host (windows) `unsupported`,
        // by name.
        "net_adopt_listener" => (vec![int_], rowed(table, int_, &["unsupported", "io"])),
        // wolf-lang#847 (wolf-lang#815, `[os.proc.adopt]`; ruling asked R4): an
        // inherited descriptor made an fs handle — 0..2 and a number past
        // i32 `invalid`, one not open or this process's own `io`, windows
        // `unsupported`.
        "fs_adopt" => (
            vec![int_],
            rowed(table, int_, &["unsupported", "invalid", "io"]),
        ),
        // `[os.proc.adopt.stream]`: an inherited connection made a net
        // stream — 1, 2 and a number outside 0..=i32 `invalid`, what is
        // not an inherited, connected stream socket `io`, windows
        // `unsupported`.
        "net_adopt_stream" => (
            vec![int_],
            rowed(table, int_, &["unsupported", "invalid", "io"]),
        ),
        // `[os.net.pair]`: two connected `AF_UNIX` streams; windows
        // `unsupported`.
        "net_pair" => {
            let pair = table.intern(TyKind::Tuple(vec![int_, int_]));
            (vec![], rowed(table, pair, &["unsupported", "io"]))
        }
        // wolf-lang#240 (#127, `[os.net.wait]`): readiness over a SET —
        // which of these handles can be read without blocking.
        // The answer is the subset, in the caller's order; an
        // EMPTY answer is the deadline expiring with nothing
        // ready, which is an answer and not a row. `io` is a
        // forged handle, or a wait that could never end.
        "net_wait" => {
            let list_int = table.intern(TyKind::List(int_));
            (vec![list_int, int_], rowed(table, list_int, &["io"]))
        }
        // wolf-lang#1102 (`[os.net.write.some]`): ONE send, never a park — the count
        // the host took; `busy` nothing taken, `closed` a peer gone,
        // `invalid` a list of the wrong width.
        "net_write_some" => {
            let list_byte = byte_list(table);
            (
                vec![int_, list_byte],
                rowed(table, int_, &["busy", "closed", "invalid", "io"]),
            )
        }
        // wolf-lang#1102 (`[os.net.peer.cred]`): (pid, uid, gid) of a Unix-domain
        // stream's peer; windows `unsupported`.
        "net_peer_cred" => {
            let triple = table.intern(TyKind::Tuple(vec![int_, int_, int_]));
            (vec![int_], rowed(table, triple, &["unsupported", "io"]))
        }
        "net_port" => (vec![int_], rowed(table, int_, &["io"])),
        "net_accept" => (vec![int_], rowed(table, int_, &["timeout", "io"])),
        "net_connect" => (
            vec![str_],
            rowed(table, int_, &["refused", "timeout", "io"]),
        ),
        // wolf-lang#1146 (`[os.net.connect.within]`): one budget, in
        // milliseconds, over every address the name resolves to; zero
        // or less is `invalid`.
        "net_connect_within" => (
            vec![str_, int_],
            rowed(table, int_, &["refused", "timeout", "invalid", "io"]),
        ),
        // `[os.net.resolve]`: a name to its numeric addresses inside one
        // end, `within_ms` from the call or `until_ms` on `time_now_ms`'s
        // clock; the host resolver, at most four lookups in flight.
        "net_resolve" | "net_resolve_until" => {
            let list_str = table.intern(TyKind::List(str_));
            (
                vec![str_, int_],
                rowed(table, list_str, &["invalid", "not_found", "timeout", "io"]),
            )
        }
        // `[os.net.connect.addrs]`: numeric addresses only, one port, one
        // end over every attempt; `unreachable` is a host or network
        // unreachable, `unsupported` every address of a family the host
        // does not have.
        "net_connect_addrs_within" | "net_connect_addrs_until" => {
            let list_str = table.intern(TyKind::List(str_));
            (
                vec![list_str, int_, int_],
                rowed(
                    table,
                    int_,
                    &[
                        "invalid",
                        "refused",
                        "unreachable",
                        "timeout",
                        "unsupported",
                        "io",
                    ],
                ),
            )
        }
        // wolf-lang#835 (`[os.net.connect.start]`): one connect to one
        // numeric address, begun and not waited for: the handle, or what
        // the host said at once.
        "net_connect_start" => (
            vec![str_, int_],
            rowed(
                table,
                int_,
                &["invalid", "refused", "unreachable", "unsupported", "io"],
            ),
        ),
        // Its end, never waited for either: `busy` while it is under way.
        "net_connect_finish" => (
            vec![int_],
            rowed(
                table,
                unit,
                &["busy", "refused", "timeout", "unreachable", "io"],
            ),
        ),
        "net_read" => (
            vec![int_, int_],
            rowed(table, str_, &["closed", "timeout", "utf8", "io"]),
        ),
        "net_write" => (vec![int_, str_], rowed(table, unit, &["closed", "io"])),
        // `64a38f3` (#137): the byte twins. `List[byte]` in/out (wolf-lang#236,
        // #231 — `List[int]` before), no `utf8` row (bytes are
        // bytes — the `fs_read_bytes` posture over the socket); the
        // write keeps `invalid` declared exactly as `fs_write_bytes`
        // does.
        "net_read_bytes" => {
            let list_byte = byte_list(table);
            (
                vec![int_, int_],
                rowed(table, list_byte, &["closed", "timeout", "io"]),
            )
        }
        "net_write_bytes" => {
            let list_byte = byte_list(table);
            (
                vec![int_, list_byte],
                rowed(table, unit, &["closed", "invalid", "io"]),
            )
        }
        // `[os.net.io.until]`: the byte pair against the earlier of an
        // absolute end on `time_now_ms`'s clock and the armed budget; a
        // fired end is `timeout` on the write too.
        "net_read_bytes_until" => {
            let list_byte = byte_list(table);
            (
                vec![int_, int_, int_],
                rowed(table, list_byte, &["closed", "timeout", "io"]),
            )
        }
        "net_write_bytes_until" => {
            let list_byte = byte_list(table);
            (
                vec![int_, list_byte, int_],
                rowed(table, unit, &["closed", "invalid", "timeout", "io"]),
            )
        }
        // wolf-lang#262 (#254, `[os.net.writev]`): the gathered write — a
        // `List[List[byte]]`, every part in order in one syscall,
        // with `net_write`'s rows exactly: `invalid` is
        // `net_write_bytes`'s FFI-shaped refusal, and a typed
        // nested list has no such row to declare.
        "net_writev" => {
            let list_byte = byte_list(table);
            let parts = table.intern(TyKind::List(list_byte));
            (vec![int_, parts], rowed(table, unit, &["closed", "io"]))
        }
        // wolf-lang#373 (#299, `[os.net.writev.head]`): the gather with a
        // `str` head. A response head IS a `str`, and
        // `[mem.str.view.lend]` materializes a `List[byte]` for it
        // in a `let` or a push — so the one-syscall write cost a
        // full copy of the head to enter the vector. The head's
        // own `{ptr, len}` is what `writev` wants; this hands it
        // over. Rows are `net_writev`'s exactly.
        "net_writev_head" => {
            let list_byte = byte_list(table);
            let parts = table.intern(TyKind::List(list_byte));
            (
                vec![int_, str_, parts],
                rowed(table, unit, &["closed", "io"]),
            )
        }
        // wolf-lang#262 (#254, `[os.net.nodelay]`): Nagle off (`true`, the
        // posture every stream is handed out with) or on for a
        // TCP stream; a listener, a unix stream or a forged
        // handle is `io`.
        "net_nodelay" => (vec![int_, bool_], rowed(table, unit, &["io"])),
        "net_close" => (vec![int_], rowed(table, unit, &["io"])),
        // `7b5897b` (#45's builtin half): arm (`ms > 0`) or clear
        // (`ms <= 0`) a per-socket deadline budget — every
        // subsequent parking call on that socket (`accept`,
        // `read`, `write`) resolves as its row's `timeout` tag
        // when the budget fires first. Arming itself fails only on
        // a forged/closed fd (or a host that cannot hold a
        // deadline): `io`.
        "net_deadline" => (vec![int_, int_], rowed(table, unit, &["io"])),
        // The `73ea338` os/env builtin tier. `env_get`'s absent variable
        // is the `missing` row (an outcome, never a sentinel);
        // `utf8` covers a value the host holds in a non-UTF-8
        // encoding. `env_set` rejects names the platform cannot
        // hold (`=`/NUL, empty) as `invalid`. `env_args`/`env_vars`
        // are `List[str]` — args in order, vars as sorted `K=V`
        // lines (determinism; the std facade owns richer shapes).
        "env_arg0" => (Vec::new(), str_),
        "env_args_bytes" | "env_vars_bytes" => {
            let bytes = byte_list(table);
            let entries = table.intern(TyKind::List(bytes));
            (Vec::new(), entries)
        }
        "env_args" | "env_vars" => {
            let list_str = table.intern(TyKind::List(str_));
            (Vec::new(), list_str)
        }
        "env_get" => (vec![str_], rowed(table, str_, &["missing", "utf8"])),
        "env_set" => (vec![str_, str_], rowed(table, unit, &["invalid"])),
        // wolf-lang#651 (wolf-lang#534, `[os.env.unset]`): remove a variable;
        // absent is not an error (POSIX `unsetenv`), and the names
        // `env_set` refuses are `invalid` here too.
        "env_unset" => (vec![str_], rowed(table, unit, &["invalid"])),
        // `os_exe` (`17ba766`, #69) is `os_cwd`'s shape: a process-context
        // read whose one failure — no path, or one this str tier
        // cannot hold — is `io`. It exists so std.process's rig can
        // spawn ITSELF and finally witness a child's exit code.
        "os_cwd" | "os_exe" => (Vec::new(), rowed(table, str_, &["io"])),
        // wolf-lang#240 (#233, `[os.cpus]`): the count of schedulable
        // cores, `os_cwd`'s shape without the string. Always
        // `>= 1` when it answers; a host that cannot is `io`, so
        // `worker_processes auto` can say it did not learn the
        // number rather than quietly running one worker.
        "os_cpus" => (Vec::new(), rowed(table, int_, &["io"])),
        // `os_exit` types unit and never returns (the checked
        // machine stops with the code; native calls the runtime
        // exit) — a `never` result is the std facade's refinement.
        "os_exit" => (vec![int_], unit),
        // The process trio (I13 `exec`): argv-array only — there
        // is deliberately NO shell-string spawn anywhere. v0 stdio
        // is null-wired (pipes arrive with the std facade over the
        // `5be3dd2` io traits); `signal` is a child that died without an
        // exit code.
        "os_spawn" => {
            let list_str = table.intern(TyKind::List(str_));
            (
                vec![list_str],
                rowed(table, int_, &["not_found", "denied", "io"]),
            )
        }
        // wolf-lang#240 (#235, `[os.proc.inherit]`): `os_spawn` with the
        // program named apart from its arguments and an INHERIT
        // set — this process's net handles, which the child
        // receives as descriptors 3, 4, … in the order given (the
        // number is the contract: the parent never learns a
        // descriptor number, the child adopts by position). The
        // spawn rows plus `unsupported` for a host that hands
        // nothing across (windows, by name); the checked machine
        // refuses a non-empty set by name.
        "os_spawn_with" => {
            let list_str = table.intern(TyKind::List(str_));
            let list_int = table.intern(TyKind::List(int_));
            (
                vec![str_, list_str, list_int],
                rowed(table, int_, &["unsupported", "not_found", "denied", "io"]),
            )
        }
        // `[os.proc.fds]` (pelt's H2): `os_spawn_with`'s shape
        // with a DESCRIPTOR MAP — a flat list of (child fd, source)
        // pairs, the source a handle of this process (0..2 its
        // standard streams, 3 and up a table handle such as a pipe
        // end) or -1 for "closed in the child". `invalid` is a list
        // that is not a map, decided before anything is read;
        // `unsupported` a host that places nothing (windows, by name).
        "os_spawn_fds" => {
            let list_str = table.intern(TyKind::List(str_));
            let list_int = table.intern(TyKind::List(int_));
            (
                vec![str_, list_str, list_int],
                rowed(
                    table,
                    int_,
                    &["unsupported", "invalid", "not_found", "denied", "io"],
                ),
            )
        }
        // `[os.proc.pipe]`: a pipe's (read, write) ends as two
        // fs handles, both close-on-exec.
        "os_pipe" => {
            let pair = table.intern(TyKind::Tuple(vec![int_, int_]));
            (Vec::new(), rowed(table, pair, &["io"]))
        }
        // `[os.fs.chdir]` (wolf-std F-0067's ask): the write
        // twin of `os_cwd`.
        "os_chdir" => (
            vec![str_],
            rowed(table, unit, &["not_found", "denied", "io"]),
        ),
        // wolf-lang#1009 (#921, `[os.proc.chroot]`): `chroot(2)` alone, the
        // working directory left as it is — `os_chdir`'s rows and windows'
        // `unsupported`.
        "os_chroot" => (
            vec![str_],
            rowed(table, unit, &["unsupported", "not_found", "denied", "io"]),
        ),
        // `[os.fs.isatty]`: whether a handle names a terminal;
        // a closed or forged handle is `io`.
        "os_isatty" => (vec![int_], rowed(table, bool_, &["io"])),
        // wolf-lang#712 (wolf-lang#704, `[os.fs.umask]`): set the process's file
        // mode creation mask and answer the one it replaced — POSIX's
        // only form. `invalid` is a mask outside 0..=0o777;
        // `unsupported` a host with no mask (windows).
        "os_umask" => (vec![int_], rowed(table, int_, &["invalid", "unsupported"])),
        // wolf-lang#651 (wolf-lang#534, `[os.proc.exec]`): replace the running
        // program. `os_exec(exe, argv, env, map)` — argv WHOLE (argv[0]
        // included), env the complete environment as `NAME=VALUE`
        // entries, map `os_spawn_fds`'s pairs with an unmapped 0..2 left
        // as this process's own. Unit, as `os_exit` is: it returns only
        // with a row; on success nothing returns.
        "os_exec" => {
            let list_str = table.intern(TyKind::List(str_));
            let list_int = table.intern(TyKind::List(int_));
            (
                vec![str_, list_str, list_str, list_int],
                rowed(
                    table,
                    unit,
                    &["unsupported", "invalid", "not_found", "denied", "io"],
                ),
            )
        }
        "os_wait" => (vec![int_], rowed(table, int_, &["signal", "io"])),
        "os_kill" => (vec![int_], rowed(table, unit, &["io"])),
        // signal RECEPTION (`d99d81a`, #126): the abstraction is by
        // MEANING — the set is a bitmask (reload=1, terminate=2,
        // quit=4, upgrade=8). `listen` registers interest, `wait`
        // parks the task until one of the set arrives and returns
        // which one, `raise` self-delivers (the loopback). The one
        // row is `io` (a bad set, an install failure) — delivery
        // itself is a value, never a trap.
        "os_signal_listen" | "os_signal_raise" => (vec![int_], rowed(table, unit, &["io"])),
        "os_signal_wait" => (vec![int_], rowed(table, int_, &["io"])),
        // wolf-lang#636 (wolf-lang#622, `[os.signal.disp]`, `[os.signal.poll]`):
        // a meaning's disposition set to ignored or to the host default
        // (`unsupported` on windows, by name), and the non-blocking take
        // of a queued meaning (0 = none yet). The set gains INTERRUPT=16,
        // SUSPEND=32, BG_READ=64, BG_WRITE=128, CHILD=256.
        "os_signal_ignore" | "os_signal_default" => {
            (vec![int_], rowed(table, unit, &["unsupported", "io"]))
        }
        // wolf-lang#789 (wolf-lang#783, `[os.signal.disp.one]`): ONE meaning in the
        // sending shape — one bit of the table or `-N` — ignored or back
        // to its default; 0, `KILL`, `STOP` and every other shape refusal
        // `invalid`, windows `unsupported`, the host's refusal `io`.
        "os_signal_ignore_one" | "os_signal_default_one" => (
            vec![int_],
            rowed(table, unit, &["unsupported", "invalid", "io"]),
        ),
        // wolf-lang#789 (wolf-lang#784, `[os.signal.exit]`): this process ended by one
        // meaning's signal (the sending shape); it returns only a shape
        // refusal (`invalid`) or windows' `unsupported`.
        "os_exit_signal" => (vec![int_], rowed(table, unit, &["unsupported", "invalid"])),
        // wolf-lang#847 (wolf-lang#811, `[os.proc.core]`; ruling asked R1): the core
        // limit (soft, hard; -1 unlimited), its set — the shape `invalid`,
        // windows `unsupported`, a raise the host refuses `denied` — and an
        // end that dumps no core.
        "os_core_limit" => {
            let pair = table.intern(TyKind::Tuple(vec![int_, int_]));
            (Vec::new(), rowed(table, pair, &["unsupported"]))
        }
        "os_set_core_limit" => (
            vec![int_, int_],
            rowed(table, unit, &["unsupported", "invalid", "denied"]),
        ),
        "os_core_off" => (Vec::new(), rowed(table, unit, &["unsupported"])),
        // wolf-lang#1009 (#922, `[os.proc.priority]`): the nice value and
        // its change by a delta, `nice(2)`'s shape — a lowering without the
        // privilege `denied` (EPERM or EACCES, told apart by `os_error`),
        // windows `unsupported`.
        "os_getpriority" => (Vec::new(), rowed(table, int_, &["unsupported"])),
        "os_setpriority" => (
            vec![int_],
            rowed(table, unit, &["unsupported", "denied", "io"]),
        ),
        "os_setpriority_pid" => (
            vec![int_, int_],
            rowed(
                table,
                unit,
                &["denied", "invalid", "io", "not_found", "unsupported"],
            ),
        ),
        // wolf-lang#847 (wolf-lang#819, `[os.uname]`; ruling asked R5): the OS and the
        // architecture the program runs on, as the kernel answers; no row.
        "os_name" | "os_arch" => (Vec::new(), str_),
        // wolf-lang#858 (`[os.hostname]`): the kernel's node name, read on
        // every call; `utf8` for a name that is not UTF-8, `unsupported` on
        // windows, `io` when the kernel refuses the read.
        "os_hostname" => (
            Vec::new(),
            rowed(table, str_, &["unsupported", "utf8", "io"]),
        ),
        "os_signal_poll" => (vec![int_], rowed(table, int_, &["io"])),
        // wolf-lang#725 (wolf-lang#719, `[os.signal.wait.fd]`): park until a
        // meaning in the set is delivered (answered) or the descriptor
        // has something to read (0); windows `unsupported`.
        "os_signal_wait_fd" => (vec![int_, int_], rowed(table, int_, &["unsupported", "io"])),
        // wolf-lang#804 (wolf-lang#795, `[os.signal.wait.fds]`): the
        // wait over several descriptors, a set and a deadline — (the lowest
        // ready index or -1, the meaning or 0); a deadline below -1 is
        // `invalid`.
        "os_signal_wait_fds" => {
            let list_int = table.intern(TyKind::List(int_));
            let pair = table.intern(TyKind::Tuple(vec![int_, int_]));
            (
                vec![list_int, int_, int_],
                rowed(table, pair, &["invalid", "unsupported", "io"]),
            )
        }
        // wolf-lang#1102 (`[os.ready.wait]`): the one wait over both tables and a
        // set — ([index, facts, …], the meaning or 0).
        "os_wait_ready" => {
            let list_int = table.intern(TyKind::List(int_));
            let pair = table.intern(TyKind::Tuple(vec![list_int, int_]));
            (
                vec![list_int, int_, int_],
                rowed(table, pair, &["invalid", "unsupported", "io"]),
            )
        }
        // wolf-lang#1102 (`[os.ready.set]`): the set the kernel holds — its handle,
        // an entry added, changed or removed under the caller's key, a wait
        // answering ([key, facts, …], the meaning or 0), its close.
        "os_ready_open" => (Vec::new(), rowed(table, int_, &["unsupported", "io"])),
        "os_ready_set" => (
            vec![int_, int_, int_, int_],
            rowed(table, unit, &["invalid", "unsupported", "io"]),
        ),
        "os_ready_wait" => {
            let list_int = table.intern(TyKind::List(int_));
            let pair = table.intern(TyKind::Tuple(vec![list_int, int_]));
            (
                vec![int_, int_, int_],
                rowed(table, pair, &["invalid", "unsupported", "io"]),
            )
        }
        "os_ready_close" => (vec![int_], rowed(table, unit, &["io"])),
        // wolf-lang#715 (wolf-lang#681, `[os.signal.ignored]`): the listenable
        // meanings ignored now (before the program's first disposition
        // call, the ones it started with); windows `unsupported`.
        "os_signal_ignored" => (Vec::new(), rowed(table, int_, &["unsupported"])),
        // wolf-lang#1009 (#975, `[os.signal.action.one]`): one meaning's
        // action in the sending shape, read and never changed — 0 default,
        // 1 ignored, 2 another handler; the shape `invalid`, windows
        // `unsupported`, the host's refusal of the GET `io` (its number in
        // `os_error`).
        "os_signal_action_one" => (
            vec![int_],
            rowed(table, int_, &["unsupported", "invalid", "io"]),
        ),
        // wolf-lang#715 (wolf-lang#141, `[os.signal.send]`): one meaning (the
        // whole table, KILL and STOP included) to a process id > 0, or 0
        // to ask whether one could be sent.
        "os_signal_send" => (
            vec![int_, int_],
            rowed(
                table,
                unit,
                &["unsupported", "invalid", "not_found", "denied", "io"],
            ),
        ),
        // wolf-lang#715 (`[os.signal.number]`): the host's number for a meaning.
        "os_signal_number" => (vec![int_], rowed(table, int_, &["unsupported", "invalid"])),
        // wolf-lang#768 (wolf-lang#739, `[os.signal.send.group]`,
        // `[os.signal.send.all]`): one meaning (or `-N`, a
        // host number) to every member of a group (> 1), or to every
        // process this one may signal — `os_signal_send`'s rows.
        "os_signal_send_group" => (
            vec![int_, int_],
            rowed(
                table,
                unit,
                &["unsupported", "invalid", "not_found", "denied", "io"],
            ),
        ),
        "os_signal_send_all" => (
            vec![int_],
            rowed(
                table,
                unit,
                &["unsupported", "invalid", "not_found", "denied", "io"],
            ),
        ),
        // wolf-lang#768 (wolf-lang#740, `[os.signal.host]`; #79 R4): the host's last
        // signal number and its C library's real-time range.
        "os_signal_last" => (Vec::new(), rowed(table, int_, &["unsupported"])),
        "os_signal_realtime" => {
            let pair = table.intern(TyKind::Tuple(vec![int_, int_]));
            (Vec::new(), rowed(table, pair, &["unsupported"]))
        }
        // wolf-lang#768 (wolf-lang#741, `[os.signal.text]`; #79 R5): the C library's
        // words for a signal, in the C locale.
        "os_signal_text" => (vec![int_], rowed(table, str_, &["unsupported", "invalid"])),
        // wolf-lang#636 (`[os.proc.job]`): `os_spawn_fds` plus the job-control
        // trio done in the child before exec — a process group (-1
        // stay, 0 lead, > 0 join), the terminal's foreground (a handle
        // or -1) and the meanings set back to default.
        "os_spawn_job" => {
            let list_str = table.intern(TyKind::List(str_));
            let list_int = table.intern(TyKind::List(int_));
            (
                vec![str_, list_str, list_int, int_, int_, int_],
                rowed(
                    table,
                    int_,
                    &["unsupported", "invalid", "not_found", "denied", "io"],
                ),
            )
        }
        // wolf-lang#1089 (`[os.proc.session]`): `os_spawn_job` with the child leading
        // a new session in place of the group and the terminal.
        "os_spawn_session" => {
            let list_str = table.intern(TyKind::List(str_));
            let list_int = table.intern(TyKind::List(int_));
            (
                vec![str_, list_str, list_int, int_],
                rowed(
                    table,
                    int_,
                    &["unsupported", "invalid", "not_found", "denied", "io"],
                ),
            )
        }
        // wolf-lang#863 (`[os.proc.env]`): the program and its arguments, the
        // environment's changes as bytes, `how`, the directory's handle,
        // then `os_spawn_job`'s map, group, terminal and defaults.
        "os_spawn_env" => {
            let list_str = table.intern(TyKind::List(str_));
            let list_byte = byte_list(table);
            let changes = table.intern(TyKind::List(list_byte));
            let list_int = table.intern(TyKind::List(int_));
            (
                vec![
                    str_, list_str, changes, int_, int_, list_int, int_, int_, int_,
                ],
                rowed(
                    table,
                    int_,
                    &["unsupported", "invalid", "not_found", "denied", "io"],
                ),
            )
        }
        // wolf-lang#636 (`[os.proc.status]`): a child's pid, and its status — an
        // exit code, or -N for a death by signal N.
        "os_proc_pid" => (vec![int_], rowed(table, int_, &["io"])),
        "os_wait_status" => (vec![int_], rowed(table, int_, &["io"])),
        // wolf-lang#789 (wolf-lang#785): the same wait, a core the
        // host wrote answered as -(256 + N); `os_wait_status` keeps -N.
        "os_wait_status_core" => (vec![int_], rowed(table, int_, &["io"])),
        // wolf-lang#771 (wolf-lang#680, `[os.proc.poll]`; ruling owed): never
        // blocks — (h, status) for the first child that ended or stopped
        // (256 + N a stop by host signal N), or (-1, n), n still live.
        // wolf-lang#789: `os_wait_poll_core`, the same poll with a
        // core answered as -(256 + N).
        "os_wait_poll" | "os_wait_poll_core" => {
            let pair = table.intern(TyKind::Tuple(vec![int_, int_]));
            (Vec::new(), rowed(table, pair, &["io"]))
        }
        // wolf-lang#1153 (`[os.proc.subreaper]`): the child-subreaper
        // attribute, set (answering the previous value) and read;
        // `unsupported` where the host has none.
        "os_subreaper_set" => (
            vec![bool_],
            rowed(table, bool_, &["unsupported", "denied", "io"]),
        ),
        "os_subreaper" => (Vec::new(), rowed(table, bool_, &["unsupported", "io"])),
        // wolf-lang#1153 (`[os.proc.poll.adopted]`): never waits — (pid,
        // status) for an ended child the table does not hold, (0, 0) for none.
        "os_wait_adopted_poll" => {
            let pair = table.intern(TyKind::Tuple(vec![int_, int_]));
            (Vec::new(), rowed(table, pair, &["unsupported", "io"]))
        }
        // wolf-lang#803 (`[os.proc.fork]`; ruling asked): a child that
        // keeps running wolf code — (pid, h) in the parent, the child's id
        // and its handle in the child table, (0, -1) in the child; `busy`
        // the protocol's rule (a task, or tasks live), `io` the host's
        // refusal, `unsupported` a host with no fork the runtime serves.
        "os_fork" => {
            let pair = table.intern(TyKind::Tuple(vec![int_, int_]));
            (
                Vec::new(),
                rowed(table, pair, &["busy", "io", "unsupported"]),
            )
        }
        // wolf-lang#715 (wolf-lang#141, `[os.proc.self]`): this process's id
        // (every host has one) and its parent's (windows `unsupported`).
        "os_pid" => (Vec::new(), int_),
        "os_ppid" => (Vec::new(), rowed(table, int_, &["unsupported"])),
        // wolf-lang#747 (wolf-lang#633, `[os.proc.ids]`): who this process runs
        // as — the real and effective user and group ids, and the
        // supplementary groups as the host lists them. windows has no
        // such ids: `unsupported`.
        "os_uid" | "os_euid" | "os_gid" | "os_egid" => {
            (Vec::new(), rowed(table, int_, &["unsupported"]))
        }
        "os_groups" => {
            let list_int = table.intern(TyKind::List(int_));
            (Vec::new(), rowed(table, list_int, &["unsupported", "io"]))
        }
        // wolf-lang#747 (wolf-lang#742, `[os.proc.ids.set]`): become user `uid`,
        // group `gid`, with exactly the supplementary groups given —
        // for good, in the one order that works, read back; whole or
        // not at all.
        "os_set_ids" => {
            let list_int = table.intern(TyKind::List(int_));
            (
                vec![int_, int_, list_int],
                rowed(table, unit, &["denied", "invalid", "unsupported", "io"]),
            )
        }
        // wolf-lang#636 (`[os.term]`): this process's group, the terminal's
        // foreground group and its mode (canonical=1, echo=2, signals=4,
        // vmin in bits 8..15, vtime in 16..23). windows: `unsupported`.
        "os_pgid" => (Vec::new(), rowed(table, int_, &["unsupported"])),
        // wolf-lang#768 (wolf-lang#762, `[os.term.group]`; #79 R2): the CALLING
        // process into a group (0 leads a new one of its own).
        "os_set_pgid" => (
            vec![int_],
            rowed(table, unit, &["denied", "invalid", "unsupported", "io"]),
        ),
        // wolf-lang#1089 (`[os.term.session]`): the CALLING process into a session of
        // its own (`setsid`), and its session id (`getsid(0)`).
        "os_setsid" => (
            Vec::new(),
            rowed(table, unit, &["denied", "unsupported", "io"]),
        ),
        "os_sid" => (Vec::new(), rowed(table, int_, &["unsupported"])),
        // wolf-lang#1677 (`[os.term.session.of]`): another process's session id
        // (`getsid(pid)`).
        "os_sid_of" => (
            vec![int_],
            rowed(table, int_, &["denied", "not_found", "unsupported"]),
        ),
        // wolf-lang#1091 (`[os.term.pty]`): a pseudo-terminal's (master, slave), both
        // close-on-exec handles, `os_pipe`'s pair shape; and the slave's
        // name for a master.
        "os_term_open_pty" => {
            let pair = table.intern(TyKind::Tuple(vec![int_, int_]));
            (Vec::new(), rowed(table, pair, &["unsupported", "io"]))
        }
        "os_term_pty_name" => (vec![int_], rowed(table, str_, &["unsupported", "io"])),
        // wolf-lang#1091 (`[os.term.size.set]`): the window's rows, columns and the
        // two pixel sizes, each 0..65535 (`invalid` otherwise).
        "os_term_set_size" => (
            vec![int_, int_, int_, int_, int_],
            rowed(table, unit, &["invalid", "unsupported", "io"]),
        ),
        // wolf-lang#1091 (`[os.term.attr]`): one setting by RFC 4254's opcode, read
        // and set (`invalid` an op outside the vocabulary or a value
        // outside its op's range).
        "os_term_attr" => (
            vec![int_, int_],
            rowed(table, int_, &["invalid", "unsupported", "io"]),
        ),
        "os_term_set_attr" => (
            vec![int_, int_, int_],
            rowed(table, unit, &["invalid", "unsupported", "io"]),
        ),
        "os_term_foreground" | "os_term_mode" => {
            (vec![int_], rowed(table, int_, &["unsupported", "io"]))
        }
        "os_term_set_foreground" => (vec![int_, int_], rowed(table, unit, &["unsupported", "io"])),
        "os_term_set_mode" => (
            vec![int_, int_],
            rowed(table, unit, &["unsupported", "invalid", "io"]),
        ),
        // wolf-lang#804 (wolf-lang#794, `[os.term.restore]`): the
        // restore at every exit the runtime owns — the handle, the mode the
        // set takes, and the bytes to write after it. `invalid` the mode's
        // shape, `io` a handle that is closed, forged or no terminal
        // (ruling asked R1), `unsupported` windows.
        "os_term_restore_at_exit" => {
            let list_byte = byte_list(table);
            (
                vec![int_, int_, list_byte],
                rowed(table, unit, &["invalid", "unsupported", "io"]),
            )
        }
        // wolf-lang#725 (wolf-lang#719, `[os.term.size]`): the window's rows and
        // columns, `os_pipe`'s pair shape.
        "os_term_size" => {
            let pair = table.intern(TyKind::Tuple(vec![int_, int_]));
            (vec![int_], rowed(table, pair, &["unsupported", "io"]))
        }
        // wolf-lang#725 (`[os.term.chars]`): the twelve special characters, -1
        // for one disabled.
        "os_term_chars" => {
            let list_int = table.intern(TyKind::List(int_));
            (vec![int_], rowed(table, list_int, &["unsupported", "io"]))
        }
        // the OS random source (`54857aa`, #143): exactly n OS-provided
        // entropy bytes as a `List[int]` (`64a38f3`'s byte carrier).
        // Deliberately NO error row — the one os-tier surface
        // whose failure TRAPS ([os.random.trap]): a row would
        // invite the `else`-arm fallback to predictable bytes this
        // surface exists to make impossible. `n < 0` is the
        // [mem.str.repeat] caller-contract trap; `n == 0` is the
        // empty list.
        "os_random" => {
            let list_int = table.intern(TyKind::List(int_));
            (vec![int_], list_int)
        }
        // The `73ea338` time builtin tier (X12): ms integers — monotonic
        // from an arbitrary process-local anchor, wall ms since
        // the Unix epoch, and a blocking sleep.
        "time_now_ms" | "time_unix_ms" => (Vec::new(), int_),
        "time_sleep_ms" => (vec![int_], unit),
        // wolf-lang#804 (wolf-lang#798, `[os.clock.ns]`): the monotonic clock in
        // nanoseconds from `time_now_ms`'s anchor; no row, as it.
        "os_clock_ns" => (Vec::new(), int_),
        // wolf-std#207 (`[os.clock.cpu]`): (user, system) in microseconds.
        "os_cpu_self" | "os_cpu_children" | "os_cpu_thread" => {
            let pair = table.intern(TyKind::Tuple(vec![int_, int_]));
            (Vec::new(), rowed(table, pair, &["unsupported"]))
        }
        // The `73ea338` json builtin tier (pure; std.x.json's query
        // kernels). `parse` is any RFC 8259 violation, `missing`
        // a path that addresses nothing, `kind` a node of the
        // wrong kind for the operation. Paths are dotted
        // key/index segments ("users.0.name"; "" is the root).
        "json_valid" => (vec![str_], bool_),
        "json_get" | "json_type" => (vec![str_, str_], rowed(table, str_, &["parse", "missing"])),
        "json_len" => (
            vec![str_, str_],
            rowed(table, int_, &["parse", "missing", "kind"]),
        ),
        // The `e794ea7` str-construction border (#58): `List[byte] -> str
        // ! {utf8}` (wolf-lang#236, #231 — `List[int]` before), pure like the
        // json family. The row is the whole point — the runtime refuses an
        // unchecked bytes-to-str path because that is the forging
        // hole, and this closes the gap the honest way: the
        // primitive VALIDATES (stray continuations, truncations,
        // overlong forms, surrogates, scalars past U+10FFFF), and a
        // rejection is a recoverable `utf8` VALUE, not a trap.
        // wolf-std's `bytes.to_str` is this call plus a name.
        "str_from_utf8" => {
            let list_byte = byte_list(table);
            (vec![list_byte], rowed(table, str_, &["utf8"]))
        }
        // The region accounting queries (wolf-lang#202, wolf-lang#187):
        // pure reads of the ledger `[mem.region.account]` names.
        // No row — the query cannot fail: the argument is a live
        // region binding by construction (the affine value's
        // static discipline), and the process-wide read has no
        // failure mode.
        "region_bytes" => {
            let region_ = table.intern(TyKind::RegionTy);
            (vec![region_], int_)
        }
        "live_region_bytes" => (Vec::new(), int_),
        // wolf-lang#627 (#407, `[os.fs.error]`): the host's number for the task's
        // most recent fallible fs-family call (0 when it succeeded or
        // failed before the host), and the host's text for a number.
        // Beside the row, never on it: a payload on the lowercase `io`
        // breaks W0603's pact and every `io` arm downstream. No row —
        // neither can fail.
        "os_error" => (Vec::new(), int_),
        "os_error_text" => (vec![int_], str_),
        // wolf-lang#627 (#411, `[mem.list.bytes]`): the bulk byte scan, pure.
        // `find` and `count` are `str`'s words for the same questions;
        // a byte list answers them through the runtime's vectorised
        // loops. Absence is `none`, as `xs.get(i)` answers it.
        "bytes_find" => {
            let list_byte = byte_list(table);
            let byte_ = table.prim(Prim::Byte);
            (vec![list_byte, byte_, int_], rowed(table, int_, &["none"]))
        }
        "bytes_count" => {
            let list_byte = byte_list(table);
            let byte_ = table.prim(Prim::Byte);
            (vec![list_byte, byte_], int_)
        }
        _ => return None,
    };
    Some(sig)
}

/// `[type.method.home]` — the home module (`std.<name>`) of a std data
/// type's constructor, or `None` for a type that has none. Public for
/// the editor's member completion (wolf-lang#726), which lists a receiver's
/// home-module methods by this same table.
pub fn home_of(k: &TyKind) -> Option<&'static str> {
    match k {
        TyKind::List(_) => Some("list"),
        TyKind::Map(..) => Some("map"),
        TyKind::Prim(Prim::Str) => Some("str"),
        TyKind::Range(_) => Some("range"),
        _ => None,
    }
}

#[cfg(test)]
mod char_literal_tests {
    use super::cook_char_literal;

    /// `[gram.lex.char]`: THE shared decoder — every spelling
    /// of a scalar cooks to the scalar, malformed text to `None`.
    #[test]
    fn cook_covers_the_ruled_escape_set() {
        for (text, want) in [
            ("'a'", 'a'),
            ("'é'", 'é'),
            ("'中'", '中'),
            ("'🐺'", '🐺'),
            ("'\\n'", '\n'),
            ("'\\t'", '\t'),
            ("'\\r'", '\r'),
            ("'\\0'", '\0'),
            ("'\\\\'", '\\'),
            ("'\\''", '\''),
            ("'\\\"'", '"'),
            ("'\\x61'", 'a'),
            ("'\\x7f'", '\u{7f}'),
            ("'\\u{A}'", '\n'),
            ("'\\u{E9}'", 'é'),
            ("'\\u{1F43A}'", '🐺'),
            ("'\\u{10FFFF}'", '\u{10FFFF}'),
        ] {
            assert_eq!(cook_char_literal(text), Some(want), "{text}");
        }
    }

    #[test]
    fn cook_refuses_malformed_text() {
        for text in [
            "''",            // empty
            "'ab'",          // two scalars
            "'a",            // unterminated
            "a'",            // no opener
            "'\\q'",         // unknown escape
            "'\\x6'",        // short hex
            "'\\u{}'",       // no digits
            "'\\u{D800}'",   // surrogate: not a scalar
            "'\\u{110000}'", // beyond the last scalar
            "'e\\u{301}'",   // combining pair: two scalars
        ] {
            assert_eq!(cook_char_literal(text), None, "{text}");
        }
    }
}
