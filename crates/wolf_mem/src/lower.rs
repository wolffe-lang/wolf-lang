//! Typed-body → check-CFG lowering (s18).
//!
//! The walker consumes sema's typed HIR surface — the AST plus
//! [`TypedBody`]'s side tables (`locals` for binding types, `calls`
//! for every resolved call's declared mode surface) — and produces the
//! effect CFG of [`crate::cfg`]. Everything it cannot lower soundly
//! refuses with an honest [`NotYet`], never a guess: regions are
//! s19–s20, `shared`/`handle` are s21, the unsafe tier is s22,
//! closures/concurrency are c05.
//!
//! Context-free rules are checked *during* lowering, because they need
//! no dataflow: call-site mode agreement (E1007, the c03 handoff
//! decided here — one diagnostic, one place), `mut`-needs-a-place
//! (E1009), and the callee-side view-set footprint (E1008,
//! `[mem.tier0.excl.3]`). Path-sensitive rules (E1001, E1002) run as
//! separate passes over the finished CFG.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use wolf_ast::FreezeExpr;

use wolf_ast::{
    Arg, AssignStmt, Block as AstBlock, CallExpr, CastExpr, DeferStmt, ElseExpr, ExprStmt,
    FieldInit, ForExpr, GreenNode, IfExpr, InBlock, MatchExpr, MemberExpr, ParamMode, ParenExpr,
    PathExpr, PrefixExpr, RangeExpr, RegionBlock, RegionValue, ReturnExpr, StringExpr, StructLit,
    SyntaxKind, TupleExpr, WhileExpr, is_pattern_kind,
};
use wolf_diag::{Applicability, Diagnostic, Suggestion, codes};
use wolf_span::Span;

use wolf_sema::check::{CallSig, CastKind};
use wolf_sema::sig::{ItemSig, ParamSig, SigTables};
use wolf_sema::types::{Prim, TyId, TyKind, TypeTable, render};
use wolf_sema::{NotYet, Package, TypedBody};

use crate::cfg::{
    AllocSite, Block, BlockId, CallSurface, Cfg, Local, LocalId, Region, RegionId, RegionKind,
    SiteId, SiteKind, Stmt, Strategy,
};
use crate::place::{Base, Key, Place, PlaceId, Proj};
use crate::regions::{Binding, RegionSummary, RegionTable, Unify};

type R<T> = Result<T, NotYet>;

/// A value's region provenance, threaded through evaluation (s19):
/// which allocation sites the value may contain (a may-set — never
/// strong-updated, so joins are unions and the analysis stays sound
/// over branches), and which first-class region it denotes, when one
/// is statically known.
#[derive(Debug, Clone, Default)]
pub(crate) struct Val {
    /// Sorted, deduped site ids.
    sites: Vec<SiteId>,
    /// s227 (wolf-lang#660): sites this value only SHARES BYTES with —
    /// a `str` a callee may have kept in it, the strings an aggregate
    /// `copy` still names. The value is not placed there and embeds
    /// nothing placed there, so no store demands co-location with one
    /// (`[mem.region.edge]` rules where a value is PLACED) and no
    /// write, freeze or promotion fact reads it; but the value must
    /// not outlive such a site's region, so every escape rule
    /// (`[mem.region.escape]`) reads these beside `sites`. Sorted,
    /// deduped.
    views: Vec<SiteId>,
    /// `Some(r)`: this expression denotes region `r` (X4 value flow).
    region: Option<RegionId>,
    /// The span that produced the first site (diagnostic anchor).
    origin: Option<Span>,
    /// s20: fields of this value that hold a region value with known
    /// identity (`Holder { child: move c }` records `("child", c)`),
    /// so `in h.child { }` can resolve the iso edge it opens through.
    region_fields: Vec<(String, RegionId)>,
    /// s98 (D47): this value BORROWS the named places. A dyn pair's
    /// data half borrows its cast operand's place (one entry); a
    /// capturing closure's env borrows every captured place (s105 —
    /// the same design, plural). Set only on the producing
    /// expression's own value; the borrow is claimed where the value
    /// lands — a binding grows shared loans, a call argument joins
    /// the read surface, anything else refuses by name at body end.
    borrowed: Vec<PlaceId>,
    /// s165 (wolf-lang#366, `[mem.tier0.mode.read]`): this value IS a
    /// `read` parameter's value, reached by a move rather than a copy —
    /// `(parameter local, the move's span)`, one entry per parameter.
    /// The caller still holds it, so it is a second live path to the
    /// caller's value; where it may go is [`Lower::refuse_lent_escape`].
    lent: Vec<(u32, Span)>,
    /// s229 (wolf-lang#665): this value is, or holds, a closure that
    /// CAPTURED a channel able to carry bytes — the captured binding's
    /// name. A fn value's type says nothing of its captures, so the
    /// fact rides the value: into a binding ([`Lowerer::senders`]), a
    /// copy of it, an aggregate built around it. Calling it is a call
    /// that may send; handing it to a callee, returning it or sending
    /// it is refused where it would become a fn value nobody can ask.
    sends: Option<String>,
    /// wolf-lang#1115 (`[mem.region.escape]`): where the ERROR PAYLOAD
    /// this row value may carry lives — never the ok value's sites,
    /// which `sites` keeps as before. A callee builds its error where
    /// its caller allocates (D12, `[mem.region.create.3]`), so a call
    /// whose row carries a payload with bytes records the region ambient
    /// at the call; a payload may also share an argument's bytes, or (in
    /// the body that raises it) a payload expression's own. Read only
    /// where a payload leaves the frame: the `?` edge, a `return`, the
    /// tail. Nothing else reads it, so no placement, promotion or other
    /// escape fact moves. Deduped.
    payload: Vec<PayloadFrom>,
    /// wolf-lang#1092: storage this value reads and does not hold — what a
    /// closure captured, the text `s.bytes()` reads in place. Read only to
    /// tell a use after the region ended; no placement, escape or loan
    /// follows from it. Sorted.
    reaches: Vec<SiteId>,
    /// `[type.fn.value]`: the places the closures in this value captured,
    /// where the value is not the closure expression itself (`borrowed`).
    /// Whatever keeps the value keeps them lent.
    captures: Vec<PlaceId>,
}

/// One provenance of an error payload (see [`Val::payload`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PayloadFrom {
    /// Built by the callee of the call at `call`, in `region`: the
    /// region that was ambient there.
    Built { region: RegionId, call: Span },
    /// The payload may share this site's bytes.
    Site(SiteId),
}

/// wolf-lang#1115: what a fn's error payloads may name when they leave
/// it — by `return`, by its tail or by a `?` — read off its own lowering
/// and handed to its callers' lowering (callees first, as the
/// `mut`-clean table is). Neither flag set: every payload is static (a
/// literal), names no bytes, or never leaves.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct PayloadOut {
    /// A payload may name bytes built in the fn's caller's region.
    pub(crate) built: bool,
    /// A payload may share bytes of the fn's own arguments.
    pub(crate) views: bool,
}

/// The fn name span (a `CallSig::decl_span`) to its [`PayloadOut`].
pub(crate) type PayloadTable = HashMap<Span, PayloadOut>;

/// wolf-lang#1505 (`[mem.region.escape]`): which of a fn's region
/// parameters hold data that leaves it, by which door — read off its own
/// lowering and handed to its callers' (callees first, as [`PayloadOut`]
/// is). A callee builds in its caller's current region by default, and the
/// call's own site says so; data built `in r { }` for a region parameter
/// `r` lives in the caller's ARGUMENT instead, which this names. Parameters
/// are declared indices.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct RegionOut {
    /// In the fn's result.
    result: BTreeSet<u32>,
    /// In an error's payload.
    payload: BTreeSet<u32>,
    /// In a `mut` parameter: `(that parameter, the region parameter)`.
    kept: BTreeSet<(u32, u32)>,
    /// On a channel (wolf-lang#1092): a send answers to no scope, so the
    /// region it was built in must be no region of the caller's frame.
    sent: BTreeSet<u32>,
    /// On a channel a type parameter or an unseen callee may hold: as
    /// `sent`, where the call hands over a channel at all.
    may_send: BTreeSet<u32>,
    /// Nothing is known of the body: every region parameter, by every door.
    unknown: bool,
}

impl RegionOut {
    pub(crate) fn unknown() -> RegionOut {
        RegionOut {
            unknown: true,
            ..RegionOut::default()
        }
    }
}

/// The fn name span (a `CallSig::decl_span`) to its [`RegionOut`].
pub(crate) type RegionOutTable = HashMap<Span, RegionOut>;

/// A region argument of one call: the callee's declared parameter index,
/// the region the argument names — `None` for a temporary, which no binding
/// holds past the call — and the argument's span.
struct RegionArg {
    param: u32,
    region: Option<RegionId>,
    span: Span,
}

/// wolf-lang#1519 (`[conc.task.join]`): a scope this body can spawn into,
/// and the storage its tasks may read until it joins them.
struct Tasks {
    /// The scope handle, as the program names it.
    handle: String,
    /// `locals.len()` where the scope opened: a region opened later closes
    /// before the join.
    mark: usize,
    /// The local that borrows what the tasks captured, until the join.
    holder: Option<LocalId>,
    /// Each site, and how a task came to read it.
    reads: BTreeMap<SiteId, TaskRead>,
}

/// How a task came to read a site.
#[derive(Clone)]
struct TaskRead {
    /// The captured name, or the argument or call that hands the site over.
    span: Span,
    text: String,
    /// The function that was handed the scope, when it is not this body
    /// that spawns.
    callee: Option<String>,
}

/// wolf-lang#1092: an operand that was evaluated and not used yet.
#[derive(Clone)]
struct Waiting {
    /// The sites its value may name.
    sites: Vec<SiteId>,
    span: Span,
    /// How many region ends the walk had seen when it was evaluated.
    seen: usize,
}

impl Val {
    fn none() -> Val {
        Val::default()
    }

    fn site(id: SiteId, span: Span) -> Val {
        Val {
            sites: vec![id],
            views: Vec::new(),
            region: None,
            origin: Some(span),
            region_fields: Vec::new(),
            borrowed: Vec::new(),
            lent: Vec::new(),
            sends: None,
            payload: Vec::new(),
            reaches: Vec::new(),
            captures: Vec::new(),
        }
    }

    fn add_payload(&mut self, p: PayloadFrom) {
        if !self.payload.contains(&p) {
            self.payload.push(p);
        }
    }

    fn reach(&mut self, more: impl IntoIterator<Item = SiteId>) {
        for s in more {
            if let Err(i) = self.reaches.binary_search(&s) {
                self.reaches.insert(i, s);
            }
        }
    }

    /// Every site this value would be read from.
    fn reads(&self) -> Vec<SiteId> {
        let parts = [&self.sites, &self.views, &self.reaches];
        parts.into_iter().flatten().copied().collect()
    }

    fn merge(&mut self, other: Val) {
        if self.sends.is_none() {
            self.sends = other.sends;
        }
        for p in other.payload {
            self.add_payload(p);
        }
        for (p, sp) in other.lent {
            if !self.lent.iter().any(|&(q, _)| q == p) {
                self.lent.push((p, sp));
            }
        }
        for s in other.sites {
            if let Err(i) = self.sites.binary_search(&s) {
                self.sites.insert(i, s);
            }
        }
        for s in other.views {
            if let Err(i) = self.views.binary_search(&s) {
                self.views.insert(i, s);
            }
        }
        self.reach(other.reaches);
        if self.origin.is_none() {
            self.origin = other.origin;
        }
        // Two different region values merging (branch arms) lose
        // static identity.
        self.region = match (self.region, other.region) {
            (Some(a), Some(b)) if a == b => Some(a),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            _ => None,
        };
        self.region_fields.extend(other.region_fields);
    }
}

/// Does this signature-table type mention a generic parameter
/// anywhere (s94)? Fields that do — beyond the bare-parameter case —
/// need substitution this module's immutable view cannot intern, so
/// their struct answers opaquely and the walk refuses by name.
fn mentions_rigid(table: &TypeTable, ty: TyId) -> bool {
    match table.kind(ty) {
        TyKind::Rigid(_) => true,
        TyKind::Wrapping(t)
        | TyKind::Range(t)
        | TyKind::Ptr(t)
        | TyKind::Shared(t)
        | TyKind::Handle(t)
        | TyKind::Weak(t)
        | TyKind::Distinct(t)
        | TyKind::List(t)
        | TyKind::Pool(t)
        | TyKind::Chan(t)
        | TyKind::Mutex(t) => mentions_rigid(table, *t),
        TyKind::Map(k, v) => mentions_rigid(table, *k) || mentions_rigid(table, *v),
        TyKind::Tuple(ts) => ts.iter().any(|t| mentions_rigid(table, *t)),
        TyKind::Fn(ps, r) => {
            ps.iter().any(|t| mentions_rigid(table, *t)) || mentions_rigid(table, *r)
        }
        TyKind::ErrUnion(a, b) => mentions_rigid(table, *a) || mentions_rigid(table, *b),
        TyKind::Row { tags, tail } => {
            tags.iter()
                .any(|(_, ps)| ps.iter().any(|t| mentions_rigid(table, *t)))
                || tail.is_some_and(|t| mentions_rigid(table, t))
        }
        TyKind::Nominal { args, .. } => args.iter().any(|t| mentions_rigid(table, *t)),
        TyKind::Proj(t, _) => mentions_rigid(table, *t),
        _ => false,
    }
}

/// A type reference that knows its interner: sema keeps signature
/// types in [`SigTables::table`] and body types in the body's own
/// table, and place typing crosses between them at `Nominal` fields.
#[derive(Clone, Copy)]
pub(crate) struct Ty<'a> {
    table: &'a TypeTable,
    id: TyId,
}

impl<'a> Ty<'a> {
    fn kind(&self) -> &'a TyKind {
        self.table.kind(self.id)
    }
}

/// Is the type `Copy` — implicit copy on what would otherwise move
/// (`[mem.tier0.move.3]`, POD-shaped only)? The set mirrors the
/// reference interpreter's dynamic judgement exactly: scalars, `str`
/// (immutable views, D25), ranges, fn values, `handle`, raw pointers.
/// Aggregates — structs, enums, tuples, rows — are not. s252
/// (wolf-lang#813): a nominal adapter (`type ByteOff = distinct int`)
/// is `Copy` when its base is a `Copy` scalar ([`copy_scalar`]); `sigs`
/// resolves the adapter's recorded base.
fn is_copy(sigs: &SigTables, t: Ty<'_>, depth: u32) -> bool {
    if depth > 32 {
        return false;
    }
    match t.kind() {
        TyKind::Error | TyKind::Never | TyKind::Unit | TyKind::Prim(_) => true,
        TyKind::Wrapping(_)
        | TyKind::Fn(..)
        | TyKind::Range(_)
        | TyKind::Handle(_)
        | TyKind::Ptr(_)
        | TyKind::TypeTy => true,
        // s73 — the conc capability handles: a channel/scope/sync
        // value copied to another task crosses as a new reference to
        // the SHARED runtime object (the interior is runtime-
        // synchronized); proc ids and exit reasons are plain words
        // ([conc.proc.1], [conc.proc.exit]).
        TyKind::Chan(_)
        | TyKind::Mutex(_)
        | TyKind::TaskScope
        | TyKind::Proc(_)
        | TyKind::ExitReason => true,
        TyKind::Distinct(inner) => is_copy(
            sigs,
            Ty {
                table: t.table,
                id: *inner,
            },
            depth + 1,
        ),
        TyKind::Nominal { .. } => copy_scalar(sigs, t, depth),
        _ => false,
    }
}

/// s252 (wolf-lang#813, `[mem.tier0.move.3]`): is the type a `Copy`
/// SCALAR — an integer type, `wrapping[T]`, a float, `bool`, `char`,
/// `byte`, or an adapter of one (inline `distinct T` or a nominal
/// `type X = distinct T`, resolved through its recorded base)? This is
/// what makes an adapter `Copy`: layout identity (D28) carries the
/// base's copy semantics. A `str` is `Copy` but is no scalar here: a
/// `str` read carries its bytes' sites only where the place is typed
/// `str` (`is_str_expr`), so an adapter of `str` keeps moving rather
/// than becoming a site-free copy of region bytes; an adapter of a
/// container or a struct moves as its base does.
fn copy_scalar(sigs: &SigTables, t: Ty<'_>, depth: u32) -> bool {
    if depth > 32 {
        return false;
    }
    match t.kind() {
        TyKind::Prim(p) => !matches!(p, Prim::Str),
        TyKind::Wrapping(_) => true,
        TyKind::Distinct(inner) => copy_scalar(
            sigs,
            Ty {
                table: t.table,
                id: *inner,
            },
            depth + 1,
        ),
        TyKind::Nominal { module, name, .. } => match sigs.get(*module as usize, name) {
            Some(ItemSig::Distinct { base, .. }) => copy_scalar(
                sigs,
                Ty {
                    table: &sigs.table,
                    id: *base,
                },
                depth + 1,
            ),
            _ => false,
        },
        _ => false,
    }
}

/// Is a CALL RESULT allocation-free — is there nothing the callee hands
/// back that needs a home in this frame's ambient region?
///
/// [`is_copy`] answers that for a plain type. An error union needs its
/// ROW read too (#192). `-> () ! {bad}` hands back unit on the ok edge
/// and a payload-free tag on the error edge, so neither edge allocates
/// — but `is_copy` saw only a non-`Copy` aggregate and said "heap".
/// That phantom site made every raising call an ambient allocation,
/// and a unit-typed raising call in a region block's TAIL position then
/// read as the block's value outliving the region: E1010 pointing at a
/// value that does not exist. A row tag WITH a payload really does
/// allocate, so it keeps its site; an unresolved row or an open tail is
/// unknown and conservatively keeps one too. This mirrors `ret_region`
/// at the call site below, which already reads the ok half through the
/// row for exactly the same reason.
fn result_is_copy(sigs: &SigTables, t: Ty<'_>) -> bool {
    if is_copy(sigs, t, 0) {
        return true;
    }
    let TyKind::ErrUnion(ok, row) = t.kind() else {
        return false;
    };
    let at = |id| Ty { table: t.table, id };
    let TyKind::Row { tags, tail } = t.table.kind(*row) else {
        return false;
    };
    is_copy(sigs, at(*ok), 0)
        && tail.is_none()
        && tags
            .iter()
            .all(|(_, payload)| payload.iter().all(|&p| is_copy(sigs, at(p), 0)))
}

/// s207 (wolf-lang#540): may a value of this type name bytes some
/// allocation owns — the question a `for` binding's sites answer. A
/// scalar names none (an `int` drawn from a region pins nothing, the
/// rule that keeps a `Copy` field read site-free); a `str` names its
/// view's bytes; anything else is answered conservatively, yes.
fn may_name_bytes(t: Ty<'_>) -> bool {
    match t.kind() {
        TyKind::Unit | TyKind::Never | TyKind::Error | TyKind::Range(_) | TyKind::Wrapping(_) => {
            false
        }
        TyKind::Prim(p) => matches!(p, Prim::Str),
        TyKind::Distinct(inner) => may_name_bytes(Ty {
            table: t.table,
            id: *inner,
        }),
        TyKind::Tuple(items) => items
            .iter()
            .any(|&id| may_name_bytes(Ty { table: t.table, id })),
        _ => true,
    }
}

/// One lowered body: the CFG, the context-free diagnostics found on
/// the way, and the region inference record (s19).
pub struct Lowered {
    pub cfg: Cfg,
    pub diags: Vec<Diagnostic>,
    pub regions: RegionSummary,
    /// s21 — `shared`/`weak` cell allocation sites with the static
    /// atomicity bit (true = a freeze/transfer point reaches the
    /// cell; every other cell is provably thread-exclusive).
    pub rc_cells: Vec<(SiteId, bool)>,
    /// s233 (wolf-lang#678): the must-join check's record of this body.
    pub(crate) procs: crate::procjoin::BodyProcs,
    /// s255 (wolf-lang#839, #856, `[mem.region.outer-write]`): each
    /// `mut` parameter of this body, by declared index (the receiver is
    /// 0), with its AMBIENT-CLEAN verdict — `Ok(())` when nothing the
    /// callee builds in its caller's region can be reached from the
    /// parameter after the call, `Err(span)` naming the first store (or
    /// move) that keeps such a value. Read by [`check_package`]'s
    /// fixpoint into the [`MutClean`] table the callers consult.
    pub(crate) mut_clean: Vec<(u32, Result<(), Span>)>,
    /// wolf-lang#1115: what this body's error payloads may name when
    /// they leave it (see [`PayloadOut`]).
    pub(crate) payload_out: PayloadOut,
    /// wolf-lang#1505: which region parameters' data leaves this body.
    pub(crate) region_out: RegionOut,
    /// wolf-lang#1194, wolf-lang#1203: this body's closure copy facts
    /// (see [`crate::ClosureCopies`]).
    pub(crate) closure_copies: crate::ClosureCopies,
    /// wolf-lang#1092: this body's region moves (see [`crate::RegionMoves`]).
    pub(crate) region_moves: Vec<(Span, Span)>,
}

/// wolf-lang#1194, wolf-lang#1203 (`[type.fn.value]`): one capturing
/// closure being walked — what it captured and what its answers carry.
struct ClosureCtx {
    /// The sites the captured locals hold: a value carrying one of them is, or
    /// holds, a piece of a capture.
    captured_sites: std::collections::BTreeSet<SiteId>,
    /// The `read` parameters whose lend a capture carries.
    captured_lent: std::collections::BTreeSet<u32>,
    /// Whether an answer (the tail or a `return`) may be a piece of a
    /// capture. A fallible closure's answer is its row value, and the
    /// machines copy its ok value only (wolf-lang#1344).
    answer_copy: bool,
}

/// s255 (`[mem.region.outer-write]`): the package's ambient-clean
/// table — `(the callee's name span, the parameter's declared index)`
/// → `Ok(())` clean, `Err(span)` the callee's first keeping store. A
/// pair absent from the table is not clean (a callee outside the
/// build, a fn value, a trait method, a body that did not lower).
pub(crate) type MutClean = HashMap<(Span, u32), Result<(), Span>>;

/// s255: what a call site records about a `mut` argument it had to
/// pin because the callee's parameter is not ambient-clean — read at
/// the region's close so E1010 names the callee's own store.
#[derive(Clone)]
struct UncleanCall {
    callee: String,
    param: String,
    at: Span,
}

/// s227 (wolf-lang#660, `[mem.region.escape]`): one argument of a
/// call (the receiver included), as the kept-argument rule reads it.
struct ArgFlow<'t> {
    /// The argument expression.
    span: Span,
    /// The sites its value may name.
    sites: Vec<SiteId>,
    /// Declared `take` or `mut`, or a `take` spelled on a builtin
    /// store: the callee may move heap values out of it.
    owned: bool,
    /// Its type can name bytes a region owns that a READ can share: a
    /// `str`, a fn value, a type parameter, or an aggregate reaching
    /// one ([`Lowerer::may_lend_bytes`]).
    lends: bool,
    /// A builtin container store's value parameter (`push`'s).
    store: bool,
    /// Typed exactly `str` (the fix-it's condition).
    is_str: bool,
    /// The receiver.
    is_recv: bool,
    /// The `mut` places this argument lends, each with its type.
    muts: Vec<(PlaceId, Option<Ty<'t>>)>,
    /// s229 (wolf-lang#665): the callee can SEND through this argument
    /// — its type reaches a channel whose payload can name bytes a
    /// region owns ([`Lowerer::reaches_byte_channel`]).
    sink: bool,
    /// s229: the argument IS such a channel (the diagnostic's wording).
    sink_direct: bool,
    /// s229: it is a closure (or a `dyn` pair) whose CAPTURES reach
    /// such a channel; the text is the first such capture's name.
    sink_capture: Option<String>,
}

/// s227 (#660): why a binding holds a site — an argument the callee
/// may have kept in a `mut` argument. What E1010 names at the close.
#[derive(Clone)]
struct KeptFlow {
    callee: String,
    /// The argument whose sites flow, and its source text.
    arg: Span,
    arg_text: String,
    /// The `mut` argument that gains them, and its source text.
    target: Span,
    target_text: String,
    /// The argument is a `str` place and the call's ambient region is
    /// not the one its bytes live in: `"{arg}"` at the call builds the
    /// bytes where the callee allocates.
    rebuild: bool,
}

/// s229 (wolf-lang#665): the way a callee may SEND what it is handed —
/// the argument (or receiver) that reaches a channel, or the capture
/// of the closure being called. What E1010 names beside the payload.
#[derive(Clone)]
struct SentFlow {
    /// The argument, the receiver or the called closure.
    span: Span,
    /// What to call the channel: the argument's source text, or the
    /// captured binding's name.
    text: String,
    /// It is a closure (or the callee itself) and `text` is a capture.
    captured: bool,
    /// The argument IS a channel (not a value that holds one).
    direct: bool,
}

impl SentFlow {
    /// The secondary label: `argument` when the report is about
    /// another argument's bytes, not about what the callee builds.
    fn label(&self, argument: bool) -> String {
        let may = if argument {
            "the callee may send any other argument on it"
        } else {
            "the callee may send on it"
        };
        if self.captured {
            format!(
                "this closure captured `{}`, which reaches a channel that carries bytes: the call \
                 may send through it",
                self.text
            )
        } else if self.direct {
            format!("`{}` is a channel that carries bytes: {may}", self.text)
        } else {
            format!(
                "`{}` reaches a channel that carries bytes: {may}",
                self.text
            )
        }
    }
}

struct Scope<'t> {
    names: Vec<(String, LocalId)>,
    /// Scope-exit obligations in declaration order: `defer`s and s21
    /// RC drops interleave in ONE LIFO sequence ([mem.shared.drop.1]
    /// — a destructor-carrying value has an implicit use at scope
    /// exit, LIFO with `defer`/`errdefer`).
    cleanup: Vec<Cleanup<'t>>,
    /// `locals.len()` at scope entry: locals below this mark outlive
    /// the scope (the region-close escape sweep's boundary).
    locals_mark: usize,
}

/// One scope-exit cleanup obligation.
#[derive(Clone, Copy)]
enum Cleanup<'t> {
    /// `defer` / `errdefer` (bool = errdefer).
    Defer(&'t GreenNode, bool),
    /// s21: a `shared`/`weak`-typed local's recorded RC drop
    /// (drop-if-live; the c05 lowering owns the real decrement).
    DropLocal(LocalId),
    /// The join of a scope: the last read of what its tasks captured.
    Join(LocalId),
}

struct LoopFrame {
    break_to: BlockId,
    continue_to: BlockId,
    scope_depth: usize,
}

pub(crate) struct Lowerer<'t> {
    /// s216 (wolf-lang#618): the NAME spans of the declared fns whose
    /// `str` result is only ever static bytes (`crate::strres`): a call
    /// to one mints no ambient site.
    static_strs: Option<&'t std::collections::HashSet<Span>>,
    pkg: &'t Package,
    sigs: &'t SigTables,
    tb: &'t TypedBody,
    module: usize,
    file: usize,
    src: &'t [u8],
    /// span → CallSig, from [`TypedBody::calls`].
    calls: HashMap<Span, &'t CallSig>,
    /// binding-ident span → body-table type, from [`TypedBody::locals`].
    local_tys: HashMap<Span, TyId>,
    /// span → body-table type, from [`TypedBody::exprs`] (checked-op
    /// classification only).
    expr_tys: HashMap<Span, TyId>,

    blocks: Vec<Block>,
    locals: Vec<Local>,
    /// Per-local type (walker-side; the CFG keeps only a rendering).
    tys: Vec<Option<Ty<'t>>>,
    places: crate::place::PlaceTable,
    cur: BlockId,
    exit: BlockId,
    /// The scope index a `return` unwinds to (#268,
    /// `[type.closure.return]`): 0 in a function body; inside a
    /// closure or nested fn, the index of that body's own scope, so
    /// the `return` runs the closure's defers and joins the closure's
    /// exit — never the enclosing function's.
    ret_depth: usize,
    scopes: Vec<Scope<'t>>,
    loops: Vec<LoopFrame>,
    /// Callee-side view-set context: (`self` local, viewed fields,
    /// declaration span).
    view: Option<(LocalId, Vec<String>, Span)>,
    /// Re-entrancy guard: while defers are being lowered at an exit,
    /// nested error edges do not re-lower them.
    in_defer: bool,
    diags: Vec<Diagnostic>,

    // ------------------------------------------ region inference ----
    /// Region variables + unification state (s19).
    rt: RegionTable,
    /// The ambient-region stack: `[0]` is the caller (or static, for
    /// item initializers); `region name {` / `in r {` push.
    ambient: Vec<RegionId>,
    /// Allocation sites, walk order.
    sites: Vec<AllocSite>,
    /// Per site: why the value may leave the frame (`None`: in-frame).
    site_escape: Vec<Option<&'static str>>,
    /// May-hold: root local -> the sites its value may contain, each
    /// with the span where it flowed in (diagnostic anchor).
    holds: BTreeMap<u32, BTreeMap<SiteId, Span>>,
    /// s227 (wolf-lang#660): may-share — root local -> the sites its
    /// value shares bytes with and is not placed in (`Val::views`),
    /// each with the span where the bytes flowed in. Read by the
    /// escape rules only.
    shares: BTreeMap<u32, BTreeMap<SiteId, Span>>,
    /// s227 (wolf-lang#660): the value of the index expression of the
    /// container place `as_place` resolved last (its outermost
    /// bracket) — a `Map` store keeps its key.
    last_index: Val,
    /// s227 (wolf-lang#660): `(root local, site)` pairs that entered
    /// `shares` because a callee may have kept another argument there.
    kept: BTreeMap<(u32, SiteId), KeptFlow>,
    /// s229 (wolf-lang#665): root local -> the captured binding's
    /// name, for a binding that is or holds a closure which captured a
    /// channel able to carry bytes (`Val::sends`).
    senders: BTreeMap<u32, String>,
    /// s229: `Val::sends` of the argument `lower_arg` lowered last.
    /// Cleared before each argument.
    arg_sends: Option<String>,
    /// s207 (wolf-lang#540): the LIST a `split`/`words`/`lines` call
    /// allocates. Its pieces are subslices of the receiver, so a piece
    /// bound by a `for` carries the receiver's sites and never this one
    /// ("the LIST is, never the strings inside it").
    view_lists: BTreeSet<SiteId>,
    /// s165 (#366): the non-`Copy` `read` parameters — the values this
    /// frame was lent and the caller kept.
    lent_params: BTreeSet<u32>,
    /// s165 (#366): may-hold for lent values — root local -> the `read`
    /// parameters whose value it may hold, each with the move's span.
    /// Monotone like `holds`: a whole reassignment does not clear it,
    /// so a rebinding that is later replaced and then escapes is a
    /// conservative refusal (`copy` at the move is the fix either way).
    lent_holds: BTreeMap<u32, BTreeMap<u32, Span>>,
    /// wolf-lang#1115: may-hold for error payloads — root local -> where
    /// a row value bound there may carry its payload ([`Val::payload`]).
    /// Monotone like `holds`.
    payload_holds: BTreeMap<u32, Vec<PayloadFrom>>,
    /// wolf-lang#1092: root local -> the storage a closure bound there may
    /// have captured ([`Val::reaches`]). Monotone like `holds`.
    reach_holds: BTreeMap<u32, BTreeSet<SiteId>>,
    /// wolf-lang#1115: what this fn's error payloads may name when they
    /// leave it (its own exits only: a closure's or a nested fn's
    /// `return` leaves that body), exported for its callers.
    payload_out: PayloadOut,
    /// wolf-lang#1194, wolf-lang#1203: the capturing closures being
    /// walked, innermost last, and the copy facts found so far.
    closure_ctx: Vec<ClosureCtx>,
    closure_copies: crate::ClosureCopies,
    /// wolf-lang#1092: the region values moved so far, by binding and use.
    region_moves: Vec<(Span, Span)>,
    /// wolf-lang#1115: the callee summaries computed so far (see
    /// [`PayloadOut`]); a callee it does not know is assumed to build.
    payload_table: Option<&'t PayloadTable>,
    /// wolf-lang#1505: the package's [`RegionOut`] table.
    region_out_table: Option<&'t RegionOutTable>,
    /// wolf-lang#1505: what this body lets out of its region parameters.
    region_out: RegionOut,
    /// This body's region parameters: the region each names, and its
    /// declared index.
    region_params: Vec<(RegionId, u32)>,
    /// wolf-lang#1505: the sites calls let out of a region argument
    /// ([`Self::region_arguments_let_out`]). They ride as shared sites, but
    /// a value holds them whatever its type: a `List[int]` built in the
    /// argument names no text, and its storage is the region's all the same.
    region_arg_sites: BTreeSet<SiteId>,
    /// wolf-lang#1092: the operands evaluated so far of each expression being
    /// walked, innermost last (`None`: an expression whose parts do not wait
    /// for each other, such as a block). See [`Self::use_waiting_operands`].
    operands: Vec<Option<Vec<Waiting>>>,
    /// wolf-lang#1092: every region a [`Stmt::RegionEnd`] named, in order.
    region_ends: Vec<RegionId>,
    /// wolf-lang#1092: locals whose region value moved out of them.
    region_moved_from: BTreeSet<u32>,
    /// wolf-lang#1092: per region, the number of its latest move, until that
    /// move is seen to arrive somewhere ([`Stmt::RegionEnd`]).
    region_handoff: HashMap<u32, u32>,
    handoffs: u32,
    kept_handoffs: BTreeSet<u32>,
    /// The next block walked is the fn's own body, whose value is judged
    /// where it is returned.
    walking_fn_body: bool,
    /// The body's own exit block, to tell its exits from a closure's.
    fn_exit: Option<BlockId>,
    /// s165 (#366): `(parameter, escape span)` pairs already reported.
    lent_escapes: std::collections::HashSet<(u32, Span)>,
    /// Region-typed locals with statically-known identity (`None`:
    /// bound on conflicting paths — `in` on it refuses).
    region_local: HashMap<u32, Option<RegionId>>,
    /// Per region: the region value moved away (returned, sent,
    /// stored) — its free is no longer this frame's.
    moved_region: Vec<bool>,
    /// Per region: an escape/placement error involved it (no
    /// promotion).
    tainted_region: Vec<bool>,
    /// s105: the region's handle was LENT to a callee (passed as an
    /// argument or receiver). A callee may allocate through it (D12's
    /// ambient law), so promotion's "nothing ever lands here and the
    /// handle never leaves the frame" proof no longer holds — the
    /// region keeps its runtime create/free and W1001 stays quiet.
    lent_region: Vec<bool>,
    /// Frame-local clean regions: the promotion fact.
    promoted: Vec<RegionId>,
    /// #192 — regions that were AMBIENT over at least one call. The
    /// callee's own allocations land in its caller's region, which is
    /// this frame's ambient at the call site ([mem.region.create.3],
    /// D12), and none of them is a site this frame can see. Recorded
    /// so W1001 cannot call such a region empty; the promotion fact
    /// itself is untouched, because this says nothing new about the
    /// create/free pair's locality.
    callee_ambient: Vec<RegionId>,
    /// Any placement demand failed (E1004/E1010 fired).
    conflicted: bool,
    /// Move sites that are binding patterns (s128 #173): E1001 skips
    /// the `copy`-at-the-move fix-it there (`copy` is not pattern
    /// grammar).
    pattern_moves: Vec<Span>,
    /// `ρ_static`, once demanded (fn bodies; item initializers use it
    /// as their ambient).
    static_region: Option<RegionId>,
    /// s160 (wolf-lang#355, `[mem.region.proc]`): this body is a
    /// `spawn proc` entry, and this is the region its allocations
    /// land in — the PROC's own root, frame-local to the proc and
    /// bulk-freed by `[conc.proc.kill]` step 3, not the spawner's
    /// caller region. `None` for every ordinary body.
    proc_region: Option<RegionId>,

    // ------------------------------------------ region checker (s20) ----
    /// The open set as a stack of (region, open-site) pairs — every
    /// `region name {` / `in r {` entry, popped at its exit. The
    /// ambient stack minus the caller/static base. Openness is
    /// depth-counted: the same region may appear twice
    /// (`[mem.region.open.1]`).
    open_stack: Vec<(RegionId, Span)>,
    /// The region forest's iso edges: child region -> the region of
    /// the aggregate it was embedded into (`[mem.region.edge.iso]`).
    /// Keyed by raw region index (rigid regions never merge).
    region_parent: HashMap<u32, RegionId>,
    /// Regions consumed by `freeze`: their data is `imm` forever
    /// (`[mem.region.freeze.1]`), keyed by raw index, value = the
    /// freeze site (diagnostic anchor).
    frozen_region: HashMap<u32, Span>,
    /// Allocation sites promoted to `imm` by a freeze: writes through
    /// any path holding one are E1012; stores of one are exempt from
    /// co-location (`[mem.region.edge.imm]`).
    frozen_site: BTreeMap<SiteId, Span>,
    /// Field paths with statically-known region identity:
    /// `(root local, field name) -> region` (`h.child` after
    /// `let h = Holder { child: move c }`).
    region_field: HashMap<(u32, String), RegionId>,

    // ------------------------------------------ the shared tier (s21) ----
    /// Allocation sites owned by a `shared` cell (the cell itself and
    /// the payload it captured): RC frees them, not a region, so every
    /// region demand exempts them exactly like `imm` data — the
    /// `[mem.region.edge]` Tier-2 column's ✅.
    shared_site: BTreeSet<SiteId>,
    /// The cell sites proper (creation + `clone`/`downgrade`
    /// results), in mint order — the fact record's spine.
    rc_cells: Vec<SiteId>,

    // ------------------------------------- iteration claims (s72, D40) ----
    /// The places the enclosing `for` loops iterate, innermost last —
    /// each holds a read claim for its loop's extent
    /// (`[mem.iter.excl]`); mut uses of a conflicting path inside are
    /// E1013 at their emission sites.
    iter_claims: Vec<(PlaceId, Span)>,

    // ------------------------------------------ the unsafe tier (s22) ----
    /// `unsafe { }` nesting depth: the ring the raw-tier operations
    /// demand (E1301 outside; `[mem.unsafe.scope]`).
    unsafe_depth: usize,
    /// kw09: module-`var` sites already reported E1301 (by span), so a
    /// place resolved twice reports once.
    static_sites: std::collections::HashSet<(u32, u32)>,
    /// span → (source ty, target ty, kind), from [`TypedBody::casts`]
    /// — raw pointer bridges gate on the ring and emit expose facts.
    casts: HashMap<Span, (TyId, TyId, CastKind)>,

    // -------------------------------------------- dyn pairs (s98, D47) ----
    /// First-class loans this body created (dyn casts claimed by a
    /// binding); the NLL engine ([`crate::loans`]) scopes them by the
    /// borrower's liveness.
    loans: Vec<crate::cfg::Loan>,
    /// Borrowing expressions (dyn casts, capturing closures) produced
    /// but not yet CLAIMED (bound or passed). One left at body end is
    /// a value in a position the conservative reading does not admit
    /// — refuse by name, never let it flow somewhere the borrow
    /// cannot be seen. The bool: the entry is a closure (it names its
    /// own refusal).
    unclaimed_pairs: Vec<(Span, bool)>,
    /// wolf-lang#466 (s186): each nested fn's exit block and parameter
    /// locals, for the at-return check (`Cfg::nested_exits`).
    nested_exits: Vec<(BlockId, Vec<u32>)>,
    /// s186 (#476): closure bodies being walked. A closure body is
    /// lowered inline, but it does not RUN where it is written, so an
    /// access inside one is not inside a call argument's claim extent
    /// (the capture, which is, is its own `Read` at the closure).
    deferred_depth: u32,
    /// Every statement pushed while `deferred_depth > 0`, as
    /// (block, index) — what [`Self::check_nested_claims_after_lends`]'s
    /// access scan skips.
    deferred_stmts: std::collections::HashSet<(usize, usize)>,
    /// The index in `scopes` of the scope whose `defer`/`errdefer` is
    /// being lowered at an exit, while [`Self::emit_defers`] lowers one.
    cleanup_scope: Option<usize>,
    /// Every statement a scope-exit cleanup pushed, as (block, index) ->
    /// the index of the scope it belongs to: one of a scope around a call
    /// runs on an edge that has left the call
    /// ([`Self::check_nested_claims_after_lends`]).
    cleanup_stmts: HashMap<(usize, usize), usize>,
    /// s192 (wolf-lang#487): the spans of `mut` receivers, which seed a
    /// call's claim list as its first argument — so a report names the
    /// receiver as such.
    receiver_claims: std::collections::HashSet<Span>,
    /// EG3's R2 (eg03): `for` indices over literal bounds that their
    /// body never writes (`Cfg::induction`).
    induction: HashMap<u32, (u128, u128)>,

    // ---------------------------------------- the must-join check (s233) --
    /// s233 (wolf-lang#678): what this body tells [`crate::procjoin`] —
    /// its spawns, the handle events, its calls of declared fns.
    procs: crate::procjoin::BodyProcs,
    /// s233: a parameter's pseudo-site -> the parameter's declared
    /// index (the receiver is 0), for both kinds.
    param_index: HashMap<SiteId, u32>,
    /// s233: each non-`Copy` parameter's generalized region, with the
    /// parameter's declared index.
    param_regions: Vec<(RegionId, u32)>,
    /// s255: a fn value stored through a `mut` parameter, by its root
    /// local — a closure borrows its captures and names bytes this
    /// frame cannot see, so the store keeps the parameter unclean
    /// whatever its sites say (`region_kept_arg_closure.lu`).
    param_fn_store: BTreeMap<u32, Span>,
    /// s233: the obligation the last `spawn proc` lowered raised.
    last_spawn: Option<u32>,

    // ------------------------------ the outer write (s255) ----
    /// s255 (`[mem.region.outer-write]`): per local, `ambient.len()` at
    /// its declaration — the region that was ambient where the binding
    /// was declared is `ambient[depth - 1]`, and a store into the local
    /// from a deeper ambient (a `region` or `in` block opened since) is
    /// a write into an OUTER value.
    local_depth: Vec<usize>,
    /// s255: the region the next `copy e` evaluated lands in, when the
    /// copy is written at a store into an outer value (a materializing
    /// copy into the outer value's region). Set by the store around its
    /// right-hand side (and around a `Map` store's key), taken by
    /// `eval_prefix`'s `copy` arm, cleared after.
    copy_target: Option<RegionId>,
    /// s255: the package's ambient-clean table (`[`MutClean`]`).
    mut_clean: Option<&'t MutClean>,
    /// s255: the `mut` parameters of this body — `(local, declared
    /// index)` — whose verdict `finish` computes. A move out of such a
    /// parameter (`take`, `move`, a binding that moves a field out)
    /// needs no rule of its own: the move checker's exit rule (s184,
    /// `[mem.tier0.mode.mut]`) makes every moved-out part re-initialized
    /// before the return, and that store carries whatever the alias
    /// gathered meanwhile.
    param_locals: Vec<(u32, u32)>,
    /// s255: the call sites whose `mut` argument gained the call's
    /// site because the callee's parameter is not ambient-clean —
    /// keyed by that site, for E1010 at the region's close.
    call_unclean: HashMap<SiteId, UncleanCall>,
    /// Host string producers with an escape diagnostic that names the call.
    host_text_origins: HashMap<SiteId, &'static str>,
    /// wolf-lang#1519: the scopes of this body; the first is every scope it
    /// did not open itself.
    tasks: Vec<Tasks>,
    /// Channels: no region owns one, so no region's end frees it.
    channel_sites: BTreeSet<SiteId>,
    /// A scope handle's local to its scope in `tasks`.
    task_scopes: HashMap<u32, usize>,
}

/// What E1010 says at the place where a host text is stored outside its
/// region. The parentheses are part of the cure: `copy f() else x` copies
/// the call's answer alone, and the whole is refused again.
const HOST_TEXT_STORED: &str =
    "the text is stored outside its region here: write `copy (...)` around it to keep it";

/// How a host text that escapes its region can be kept, by where it goes
/// ([`Lowerer::with_escape_origin`]).
#[derive(Clone, Copy)]
enum HostTextCure {
    /// Stored in a value declared outside the block: `copy` at the store
    /// (`[mem.region.outer-write]`).
    Store,
    /// The block's own value: `copy region` (`[mem.region.copyout]`).
    Value,
    /// Returned or sent from inside the block, where neither form can stand.
    Leave,
    /// The diagnostic's other notes say it, or there is none.
    Unnamed,
}

/// Where the statement stream stood before one call argument lowered
/// — the bound on that argument's claim extent (s168, s178/#449).
///
/// `block`/`stmt` is the cursor itself; `blocks` is how many blocks
/// existed, which is the only way to tell a block the argument minted
/// from one that merely sorts above the cursor. Block ids are handed
/// out in allocation order, not program order, and an `if`'s else arm
/// and every `match` arm are allocated AFTER the join they flow into.
#[derive(Clone, Copy)]
struct Mark {
    block: usize,
    stmt: usize,
    blocks: usize,
}

impl<'t> Lowerer<'t> {
    fn text(&self, span: Span) -> String {
        String::from_utf8_lossy(&self.src[span.lo as usize..span.hi as usize]).into_owned()
    }

    // ---------------------------------------------------- blocks ----

    fn new_block(&mut self) -> BlockId {
        let id = BlockId(self.blocks.len() as u32);
        self.blocks.push(Block::default());
        id
    }

    fn goto(&mut self, from: BlockId, to: BlockId) {
        let b = &mut self.blocks[from.0 as usize];
        if !b.succs.contains(&to) {
            b.succs.push(to);
        }
    }

    fn push(&mut self, s: Stmt) {
        let block = &mut self.blocks[self.cur.0 as usize].stmts;
        if self.deferred_depth > 0 {
            self.deferred_stmts
                .insert((self.cur.0 as usize, block.len()));
        }
        if let Some(scope) = self.cleanup_scope {
            self.cleanup_stmts
                .insert((self.cur.0 as usize, block.len()), scope);
        }
        block.push(s);
    }

    // ---------------------------------------------------- locals ----

    fn declare(&mut self, name: &str, span: Span, ty: Option<Ty<'t>>) -> LocalId {
        let id = LocalId(self.locals.len() as u32);
        let rendered = ty
            .map(|t| render(t.table, t.id, &|_| Err("_")))
            .unwrap_or_else(|| "?".to_string());
        self.locals.push(Local {
            name: name.to_string(),
            span,
            ty: rendered,
            is_copy: ty.map(|t| is_copy(self.sigs, t, 0)).unwrap_or(false),
            param_mode: None,
        });
        self.tys.push(ty);
        // s255: the ambient depth at the declaration — the region that
        // was ambient here is the binding's own ([mem.region.outer-write]).
        self.local_depth.push(self.ambient.len());
        if let Some(scope) = self.scopes.last_mut() {
            scope.names.push((name.to_string(), id));
        }
        id
    }

    fn lookup(&self, name: &str) -> Option<LocalId> {
        for scope in self.scopes.iter().rev() {
            for (n, id) in scope.names.iter().rev() {
                if n == name {
                    return Some(*id);
                }
            }
        }
        None
    }

    fn push_scope(&mut self) {
        let mark = self.locals.len();
        self.scopes.push(Scope {
            names: Vec::new(),
            cleanup: Vec::new(),
            locals_mark: mark,
        });
    }

    // --------------------------------------------------- regions ----

    fn new_region(
        &mut self,
        name: &str,
        kind: RegionKind,
        strategy: Strategy,
        span: Span,
    ) -> RegionId {
        let id = self.rt.new_region(Region {
            name: name.to_string(),
            kind,
            strategy,
            span,
        });
        self.moved_region.push(false);
        self.tainted_region.push(false);
        self.lent_region.push(false);
        id
    }

    /// The current ambient region (`[mem.region.create.3]`).
    fn ambient(&self) -> RegionId {
        *self.ambient.last().expect("ambient stack never empty")
    }

    /// Record an allocation at the ambient region and emit its CFG
    /// statement — the no-hidden-allocations law: every allocation is
    /// attributable in the dump.
    fn alloc_site(&mut self, ty: String, kind: SiteKind, span: Span) -> SiteId {
        let region = self.ambient();
        self.alloc_site_in(ty, kind, span, region)
    }

    /// s255 (`[mem.region.outer-write]`): an allocation attributed to a
    /// NAMED region rather than the ambient one — a container's growth
    /// (the region its header remembers) and the materializing copy a
    /// store into an outer value makes (the outer value's region).
    fn alloc_site_in(
        &mut self,
        ty: String,
        kind: SiteKind,
        span: Span,
        region: RegionId,
    ) -> SiteId {
        let id = SiteId(self.sites.len() as u32);
        self.sites.push(AllocSite {
            span,
            ty,
            region,
            kind,
        });
        self.site_escape.push(None);
        if kind != SiteKind::Param {
            self.push(Stmt::Alloc { site: id, span });
        }
        id
    }

    // ---------------------------------- the outer write (s255) ----

    /// s255: the root local of a place expression, read off the syntax
    /// alone (a path, a member chain, an index chain, parentheses) —
    /// before the place is interned, so a store can aim its right-hand
    /// side's `copy` without evaluating the place first.
    fn root_local_of(&self, e: &'t GreenNode) -> Option<u32> {
        let mut cur = e;
        loop {
            match cur.kind {
                SyntaxKind::PathExpr => return self.path_local(cur),
                SyntaxKind::MemberExpr => cur = MemberExpr::cast(cur)?.base()?,
                SyntaxKind::BracketApply => cur = wolf_ast::BracketApply::cast(cur)?.callee()?,
                SyntaxKind::ParenExpr => cur = ParenExpr::cast(cur)?.expr()?,
                _ => return None,
            }
        }
    }

    /// s255: is this local a `mut` parameter of the body?
    fn is_mut_param(&self, l: u32) -> bool {
        self.locals[l as usize].param_mode == Some(Some(ParamMode::Mut))
    }

    /// s255 (`[mem.region.outer-write]`): is a store into a place rooted
    /// at `l` a write into an OUTER value — a `mut` parameter's place
    /// (the caller's, whatever block is open), or a binding declared
    /// before a `region`/`in` block that is open now?
    fn is_outer_write(&self, l: u32) -> bool {
        self.is_mut_param(l) || self.ambient.len() > self.local_depth[l as usize]
    }

    /// s255: does a value of this type have a container's own region —
    /// a `List` or a `Map` (an adapter of one included), whose header
    /// remembers where its storage lives?
    fn is_container_ty(&self, t: Ty<'t>, depth: u32) -> bool {
        if depth > 16 {
            return false;
        }
        match t.kind() {
            TyKind::List(_) | TyKind::Map(..) => true,
            TyKind::Distinct(i) => self.is_container_ty(
                Ty {
                    table: t.table,
                    id: *i,
                },
                depth + 1,
            ),
            TyKind::Nominal { module, name, .. } => match self.sigs.get(*module as usize, name) {
                Some(ItemSig::Distinct { base, .. }) => self.is_container_ty(
                    Ty {
                        table: &self.sigs.table,
                        id: *base,
                    },
                    depth + 1,
                ),
                _ => false,
            },
            _ => false,
        }
    }

    /// s255 (`[mem.region.outer-write]`): the OUTER value's region for a
    /// store into a place rooted at `l`. A container store — a `push`,
    /// an index or `Map` store, a `List`/`Map` field or binding replaced
    /// (`container` true) — lands in the container's own region: the
    /// region of the storage the root already holds (a `mut`
    /// parameter's generalized region; a local's first allocation).
    /// Any other store lands in the region that was ambient where the
    /// binding was declared (a parameter's: the function's entry
    /// ambient, the caller's region — which the caller's own call site
    /// keeps longer-lived than the argument).
    fn outer_target(&self, l: u32, container: bool) -> RegionId {
        if container
            && let Some(m) = self.holds.get(&l)
            && let Some((&s, _)) = m.iter().next()
        {
            return self.sites[s.0 as usize].region;
        }
        let depth = self.local_depth[l as usize].max(1);
        self.ambient[depth - 1]
    }

    /// s255: aim the next `copy e` the right-hand side of a store into
    /// an outer value evaluates — `None` when the store is not an outer
    /// write, or the value is written without `copy` (today's rules).
    /// s255: is this expression `copy e` (and not `copy region { }`)?
    fn is_copy_prefix(&self, v: &'t GreenNode) -> bool {
        v.kind == SyntaxKind::PrefixExpr
            && PrefixExpr::cast(v).is_some_and(|p| {
                p.op().map(|t| t.kind) == Some(SyntaxKind::CopyKw)
                    && p.operand()
                        .is_some_and(|o| o.kind != SyntaxKind::RegionBlock)
            })
    }

    fn aim_copy(&mut self, place_expr: &'t GreenNode, value: Option<&'t GreenNode>) {
        self.copy_target = None;
        let Some(v) = value else { return };
        if !self.is_copy_prefix(v) {
            return;
        }
        let Some(l) = self.root_local_of(place_expr) else {
            return;
        };
        if !self.is_outer_write(l) {
            return;
        }
        // A `List`/`Map` replaced by the copy: the old header's region.
        let container = self
            .expr_ty(v.span)
            .is_some_and(|t| self.is_container_ty(t, 0))
            || place_expr.kind == SyntaxKind::BracketApply;
        self.copy_target = Some(self.outer_target(l, container));
    }

    fn mark_escape(&mut self, site: SiteId, why: &'static str) {
        let slot = &mut self.site_escape[site.0 as usize];
        if slot.is_none() {
            *slot = Some(why);
        }
    }

    /// s105: a region binding's handle crossing a call boundary — see
    /// `lent_region`.
    fn mark_region_lent(&mut self, place: PlaceId) {
        let pl = self.places.get(place);
        if !pl.proj.is_empty() {
            return;
        }
        let Base::Local(l) = pl.base else { return };
        if let Some(Some(rid)) = self.region_local.get(&l).copied() {
            self.lent_region[rid.0 as usize] = true;
        }
    }

    fn mark_val_escape(&mut self, val: &Val, why: &'static str) {
        for &s in &val.sites {
            self.mark_escape(s, why);
        }
    }

    /// Sites a place's value may contain (keyed by the root local; a
    /// field projection conservatively shares the whole value's set).
    fn sites_of_place(&self, place: PlaceId) -> Vec<(SiteId, Span)> {
        match self.places.get(place).base {
            Base::Local(l) => self
                .holds
                .get(&l)
                .map(|m| m.iter().map(|(&s, &sp)| (s, sp)).collect())
                .unwrap_or_default(),
            Base::Global(..) => Vec::new(),
        }
    }

    /// s227 (#660): the sites a place's value only shares bytes with
    /// (keyed by the root local, as `sites_of_place` is).
    fn views_of_place(&self, place: PlaceId) -> Vec<SiteId> {
        match self.places.get(place).base {
            Base::Local(l) => self
                .shares
                .get(&l)
                .map(|m| m.keys().copied().collect())
                .unwrap_or_default(),
            Base::Global(..) => Vec::new(),
        }
    }

    fn val_of_place(&self, place: PlaceId, span: Span) -> Val {
        let mut sites: Vec<SiteId> = self
            .sites_of_place(place)
            .into_iter()
            .map(|(s, _)| s)
            .collect();
        sites.sort_unstable();
        sites.dedup();
        let region = match self.places.get(place).base {
            Base::Local(l) if self.places.get(place).proj.is_empty() => {
                self.region_local.get(&l).copied().flatten()
            }
            _ => None,
        };
        let mut views: Vec<SiteId> = self.views_of_place(place);
        views.sort_unstable();
        views.dedup();
        let sends = match self.places.get(place).base {
            Base::Local(l) => self.senders.get(&l).cloned(),
            Base::Global(..) => None,
        };
        Val {
            sites,
            views,
            region,
            origin: Some(span),
            region_fields: Vec::new(),
            borrowed: Vec::new(),
            lent: Vec::new(),
            sends,
            payload: self.payload_of_place(place),
            reaches: self.reaches_of_place(place),
            captures: self.captures_of_place(place),
        }
    }

    /// The places the closures bound at a place's root captured.
    fn captures_of_place(&self, place: PlaceId) -> Vec<PlaceId> {
        match self.places.get(place).base {
            Base::Local(l) if self.tys[l as usize].is_none_or(|t| self.reaches_fn(t, 0)) => self
                .loans
                .iter()
                .filter(|n| n.borrower.0 == l && n.hold == crate::cfg::Hold::Name)
                .map(|n| n.place)
                .collect(),
            _ => Vec::new(),
        }
    }

    /// Lend `place` to `borrower` until what `hold` names.
    fn lend(&mut self, place: PlaceId, borrower: LocalId, origin: Span, hold: crate::cfg::Hold) {
        if matches!(self.places.get(place).base, Base::Local(l) if l == borrower.0) {
            return;
        }
        let loan = crate::cfg::LoanId(self.loans.len() as u32);
        self.loans.push(crate::cfg::Loan {
            place,
            kind: crate::cfg::LoanKind::Shared,
            borrower,
            origin,
            two_phase: false,
            hold,
        });
        self.push(Stmt::Borrow { loan, span: origin });
    }

    /// A local no program can name, which stands for the tasks of a scope
    /// or for a reader this frame cannot see.
    fn holder(&mut self, name: &str, span: Span) -> LocalId {
        let id = LocalId(self.locals.len() as u32);
        self.locals.push(Local {
            name: name.to_string(),
            span,
            ty: "?".to_string(),
            is_copy: true,
            param_mode: None,
        });
        self.tys.push(None);
        self.local_depth.push(self.ambient.len());
        id
    }

    /// The holder of what leaves for a reader this frame cannot see: what it
    /// holds stays lent until the frame ends.
    fn frame(&mut self, span: Span) -> LocalId {
        if let Some(h) = self.tasks[0].holder {
            return h;
        }
        let h = self.holder("", span);
        self.tasks[0].holder = Some(h);
        h
    }

    /// Who reads what a task of `scope` captured, and until when.
    fn task_holder(&mut self, scope: usize, span: Span) -> (LocalId, crate::cfg::Hold) {
        match self.tasks[scope].holder {
            Some(h) if scope != 0 => (h, crate::cfg::Hold::Task),
            _ => (self.frame(span), crate::cfg::Hold::Frame),
        }
    }

    /// The places the closures in an argument captured: a closure written
    /// there, or the one a name holds.
    fn argument_captures(&mut self, v: &'t GreenNode) -> Vec<PlaceId> {
        if let Some(l) = self.root_local_of(v) {
            return self
                .loans
                .iter()
                .filter(|n| n.borrower.0 == l && n.hold == crate::cfg::Hold::Name)
                .map(|n| n.place)
                .collect();
        }
        if v.kind != SyntaxKind::ClosureExpr {
            return Vec::new();
        }
        let names: Vec<String> = self
            .tb
            .task_captures
            .iter()
            .find(|(sp, _)| *sp == v.span)
            .map(|(_, caps)| caps.iter().map(|c| c.name.clone()).collect())
            .unwrap_or_default();
        names.iter().filter_map(|n| self.capture_place(n)).collect()
    }

    /// The place a captured name stands for; `None` for module state.
    fn capture_place(&mut self, name: &str) -> Option<PlaceId> {
        let local = self.lookup(name)?;
        let copy = self.locals[local.0 as usize].is_copy;
        Some(self.places.intern(
            Place {
                base: Base::Local(local.0),
                proj: Vec::new(),
            },
            copy,
        ))
    }

    /// `[type.fn.value]`: a closure an argument carries may be what the call
    /// answers, or what it sends, and its captures stay lent with it.
    fn closures_past_call(
        &mut self,
        recv: Option<&'t GreenNode>,
        args: &[Arg<'t>],
        chan_send: bool,
        call: Span,
        out: &mut Val,
    ) {
        let values: Vec<&'t GreenNode> = args
            .iter()
            .filter_map(|a| Arg::value(*a))
            .chain(recv)
            .collect();
        let mut captured: Vec<(PlaceId, Span)> = Vec::new();
        for v in &values {
            for p in self.argument_captures(v) {
                captured.push((p, v.span));
            }
        }
        if captured.is_empty() {
            return;
        }
        let sends = chan_send
            || values.iter().any(|v| {
                self.value_ty(v).is_some_and(|t| match t.kind() {
                    TyKind::Chan(i) => self.reaches_fn(
                        Ty {
                            table: t.table,
                            id: *i,
                        },
                        0,
                    ),
                    _ => false,
                })
            });
        if sends {
            let frame = self.frame(call);
            for &(p, span) in &captured {
                self.lend(p, frame, span, crate::cfg::Hold::Frame);
            }
        }
        if self.expr_ty(call).is_some_and(|t| self.reaches_fn(t, 0)) {
            out.captures.extend(captured.iter().map(|&(p, _)| p));
            out.captures.sort_unstable();
            out.captures.dedup();
        }
    }

    /// wolf-lang#1092: what the closures in a place captured (keyed by the
    /// root local, as `sites_of_place`).
    fn reaches_of_place(&self, place: PlaceId) -> Vec<SiteId> {
        match self.places.get(place).base {
            Base::Local(l) => self
                .reach_holds
                .get(&l)
                .map(|m| m.iter().copied().collect())
                .unwrap_or_default(),
            Base::Global(..) => Vec::new(),
        }
    }

    /// wolf-lang#1115: where a row value read from this place may carry
    /// its error payload (keyed by the root local, as `sites_of_place`).
    fn payload_of_place(&self, place: PlaceId) -> Vec<PayloadFrom> {
        match self.places.get(place).base {
            Base::Local(l) => self.payload_holds.get(&l).cloned().unwrap_or_default(),
            Base::Global(..) => Vec::new(),
        }
    }

    /// s98: claim a produced dyn pair — its cast span leaves the
    /// unclaimed list because the borrow found a home (a binding's
    /// loan or a call's read surface).
    fn claim_dyn(&mut self, val: &Val) {
        if val.borrowed.is_empty() {
            return;
        }
        if let Some(origin) = val.origin
            && let Some(i) = self.unclaimed_pairs.iter().position(|&(s, _)| s == origin)
        {
            self.unclaimed_pairs.remove(i);
        }
    }

    fn hold(&mut self, local: u32, val: &Val, span: Span) {
        // wolf-lang#1115: a row value's payload provenance rides into its
        // binding, so `let res = f(); res?` is judged as `f()?` is.
        if !val.payload.is_empty()
            && self.tys[local as usize]
                .is_none_or(|t| !matches!(t.kind(), TyKind::Prim(_) | TyKind::Unit))
        {
            let entry = self.payload_holds.entry(local).or_default();
            for &p in &val.payload {
                if !entry.contains(&p) {
                    entry.push(p);
                }
            }
        }
        // wolf-lang#1092: a closure takes what it captured with it, under a
        // second name or inside an aggregate.
        if !val.reaches.is_empty() && self.tys[local as usize].is_none_or(|t| self.reaches_fn(t, 0))
        {
            let entry = self.reach_holds.entry(local).or_default();
            entry.extend(val.reaches.iter().copied());
        }
        // And it keeps them lent.
        if !val.captures.is_empty()
            && self.tys[local as usize].is_none_or(|t| self.reaches_fn(t, 0))
        {
            for p in val.captures.clone() {
                self.lend(p, LocalId(local), span, crate::cfg::Hold::Name);
            }
        }
        // A `Copy` local holds a copy, never the lent value itself.
        if !val.lent.is_empty() && !self.locals[local as usize].is_copy {
            let entry = self.lent_holds.entry(local).or_default();
            for &(p, sp) in &val.lent {
                entry.entry(p).or_insert(sp);
            }
        }
        // s229 (#665): a closure that captured a channel is still one
        // under a second name, or inside an aggregate bound here.
        if let Some(name) = &val.sends
            && self.tys[local as usize].is_none_or(|t| self.may_lend_bytes(t, 0))
        {
            self.senders.entry(local).or_insert_with(|| name.clone());
        }
        // s227 (#660): the bytes the value shares ride into the
        // binding beside the sites it holds — unless the binding's
        // type can name no bytes at all (an `int` read out of a list
        // that shares a string's bytes shares nothing).
        // s252 (`[mem.region.scalar]`): a binding of a scalar-only type
        // holds its own words — a `for` binding of a `List[P]` element,
        // a match binding, a `mut` argument's writeback — and nothing of
        // a region.
        if (!val.sites.is_empty() || !val.views.is_empty())
            && self.tys[local as usize].is_some_and(|t| self.scalar_only(t, 0))
        {
            return;
        }
        // wolf-lang#1505: data a call built in a region argument is held by
        // any binding that is not scalar-only (told above).
        let names_bytes = self.tys[local as usize].is_none_or(|t| self.may_lend_bytes(t, 0));
        for &s in &val.views {
            if names_bytes || self.region_arg_sites.contains(&s) {
                self.shares
                    .entry(local)
                    .or_default()
                    .entry(s)
                    .or_insert(span);
            }
        }
        if val.sites.is_empty() {
            return;
        }
        let entry = self.holds.entry(local).or_default();
        for &s in &val.sites {
            entry.entry(s).or_insert(span);
        }
    }

    /// Render a region for diagnostics — introductions, never
    /// internal variable names.
    fn show_region(&mut self, id: RegionId) -> String {
        match self.rt.binding(id) {
            Some(Binding::Caller) => "the caller's region".to_string(),
            Some(Binding::Static) => "the static region (module state)".to_string(),
            Some(Binding::Local(r)) => {
                let r = &self.rt.regions[r.0 as usize];
                format!("region `{}`", r.name)
            }
            None => {
                let r = &self.rt.regions[id.0 as usize];
                format!("`{}`'s region", r.name)
            }
        }
    }

    /// A region's introduction span (for the "created here"
    /// secondary).
    fn region_span(&mut self, id: RegionId) -> Option<(String, Span)> {
        match self.rt.binding(id) {
            Some(Binding::Local(r)) => {
                let r = &self.rt.regions[r.0 as usize];
                Some((r.name.clone(), r.span))
            }
            _ => None,
        }
    }

    /// The checked type of an expression, when sema recorded one.
    fn expr_ty(&self, span: Span) -> Option<Ty<'t>> {
        self.expr_tys.get(&span).map(|&id| Ty {
            table: &self.tb.table,
            id,
        })
    }

    /// The rendered type of a checked expression (dump surface only).
    fn rendered_expr_ty(&self, span: Span) -> String {
        self.expr_tys
            .get(&span)
            .map(|&id| render(&self.tb.table, id, &|_| Err("_")))
            .unwrap_or_else(|| "?".to_string())
    }

    /// The `ρ_static` variable, created on first demand (module state).
    fn static_region(&mut self, span: Span) -> RegionId {
        if let Some(id) = self.static_region {
            return id;
        }
        let id = self.new_region("static", RegionKind::Static, Strategy::Arena, span);
        self.static_region = Some(id);
        id
    }

    /// The shared fix-ladder note (Target 6): allocation-site
    /// vocabulary, never lifetimes or internal variable names.
    /// s160 (`[mem.region.proc]`): is this the proc-entry body's own
    /// root region? The fix ladder differs — a proc has no enclosing
    /// block to widen and no longer-lived region of its own to aim at.
    fn is_proc_region(&mut self, r: RegionId) -> bool {
        match self.proc_region {
            Some(p) => self.rt.same(p, r),
            None => false,
        }
    }

    /// The proc-boundary fix ladder. A proc's region cannot be
    /// widened — its extent IS the proc — so the rungs are: build the
    /// bytes where they must live and hand them in, or change the
    /// ownership so the value outlives every region.
    fn proc_ladder() -> &'static str {
        "a proc's regions die with the proc ([conc.proc.kill] step 3), so the value \
         must be built somewhere that outlives it: build it in the SPAWNER and pass \
         it in as a parameter (a parameter's region is the spawner's, which outlives \
         the proc by [conc.proc.1]), or send a payload that owns no region storage — \
         a literal, an `int`, a `bool`. Two keep-alive alternatives change the \
         ownership instead: `freeze` the value (immutable forever) or make it a \
         `shared` cell (reference-counted, never dangles)."
    }

    fn ladder() -> &'static str {
        "to keep the value, allocate it where it must live: build it outside the \
         region block, or aim the allocation at a longer-lived region explicitly \
         (`let r = region()` … `in r { … }`); widening the region block to cover \
         every use also works. When the block's own value is what must outlive it, \
         `copy region { … }` copies that value into the enclosing region before the \
         free ([mem.region.copyout]). Two keep-alive alternatives change the ownership \
         instead: `freeze` the region (immutable forever) or make the value a \
         `shared` cell (reference-counted, never dangles)."
    }

    /// One report per site: a site whose placement already conflicted
    /// stays quiet in later demands (no cascades off one bug).
    fn already_conflicted(&self, site: SiteId) -> bool {
        self.site_escape[site.0 as usize] == Some("conflicting placement")
    }

    /// An embedding store: moving a value into an aggregate demands
    /// co-location — wolf has no safe cross-region references outside
    /// `iso`/`imm` (which are s20), so the `[mem.region.edge]` table's
    /// ❌ column reports here as E1004.
    /// `lend` is the container-element store (`m[k] = v`, `xs[i] = v`
    /// — `[mem.region.edge]`, s156, wolf-lang#333): the regions still
    /// unify, so the placement is inferred rather than annotation-free
    /// by accident, but two independent PARAMETER regions merging is
    /// not reported. See [`Lower::flow_store`] for why.
    fn demand_store(
        &mut self,
        val: &Val,
        target: RegionId,
        container: Option<Span>,
        span: Span,
        lend: bool,
    ) {
        for &s in &val.sites {
            if self.already_conflicted(s) {
                continue;
            }
            // Frozen (`imm`) data may be referenced from anywhere,
            // forever ([mem.region.edge.imm]): no co-location demand.
            if self.frozen_site.contains_key(&s) {
                continue;
            }
            // Tier-2 `shared` cells are the sanctioned cross-region
            // edge (s21, X5: never dangles) — no co-location demand.
            if self.shared_site.contains(&s) {
                continue;
            }
            let sr = self.sites[s.0 as usize].region;
            // Render both sides before unifying: after a merge they
            // resolve identically.
            let from = self.show_region(sr);
            let into = self.show_region(target);
            match self.rt.unify(target, sr) {
                Unify::Ok => {}
                // The merge stands either way; a lending store simply
                // does not report it.
                Unify::ParamsMerged if lend => {}
                Unify::ParamsMerged => {
                    self.conflicted = true;
                    self.mark_escape(s, "conflicting placement");
                    let alloc = self.sites[s.0 as usize].span;
                    let mut d = Diagnostic::error(
                        codes::E1004,
                        span,
                        format!(
                            "this stores a value from {from} into {into} — \
                             parameter regions are independent by default"
                        ),
                    )
                    .with_label("the store that would tie the two regions together")
                    .with_secondary(alloc, format!("the value arrives here, in {from}"));
                    if let Some(c) = container {
                        d = d.with_secondary(c, format!("the container lives in {into}"));
                    }
                    d = d.with_note(
                        "each parameter's data lives in its own (generalized) region — \
                         the Cyclone default that keeps signatures annotation-free. A \
                         signature surface for declaring two parameters share a region \
                         is planned; today, `copy` the value into its container's \
                         region, or restructure so the allocation happens alongside \
                         the container.",
                    );
                    self.diags.push(d);
                    return;
                }
                Unify::Conflict(a, b) => {
                    self.conflicted = true;
                    self.mark_escape(s, "conflicting placement");
                    for side in [a, b] {
                        if let Binding::Local(r) = side {
                            self.tainted_region[r.0 as usize] = true;
                        }
                    }
                    let alloc = self.sites[s.0 as usize].span;
                    let mut d = Diagnostic::error(
                        codes::E1004,
                        span,
                        format!(
                            "this value is allocated in {from}, but it is being \
                             stored into a value living in {into}"
                        ),
                    )
                    .with_label("the two regions must be one")
                    .with_secondary(alloc, format!("allocated here, into {from}"));
                    if let Some(c) = container {
                        d = d.with_secondary(
                            c,
                            format!("the container is allocated here, into {into}"),
                        );
                    }
                    if let Some((name, intro)) = self.region_span(sr) {
                        d = d.with_secondary(intro, format!("region `{name}` is created here"));
                    }
                    d = d.with_note(Self::ladder());
                    self.diags.push(d);
                    return;
                }
            }
        }
    }

    /// A value leaves the frame (returned, or the function's trailing
    /// value): its region must outlive the caller — `ρ_static` always
    /// does, flexible parameter regions join `ρ_caller` (the default
    /// effect), and a frame-local region is an escape (E1010).
    /// s150 (#300, `[type.fn.value]`): a capturing closure LEAVING its
    /// body — returned from the function, or the tail of an enclosing
    /// closure — is claimed by that exit: its captures were copied
    /// when the record was built and the record lives in the caller's
    /// region, so the borrow of the captured places ends with the
    /// frame. What must outlive the frame is each captured VALUE (a
    /// list handle, a region-interior value): demand it of every
    /// captured place, exactly as if the place itself were returned.
    /// A dyn pair is not this shape (its data half is a spilled place)
    /// and stays unclaimed.
    fn claim_closure_leaving(&mut self, val: &Val, span: Span) {
        if val.borrowed.is_empty() {
            return;
        }
        let Some(origin) = val.origin else { return };
        let Some(i) = self
            .unclaimed_pairs
            .iter()
            .position(|&(s, closure)| s == origin && closure)
        else {
            return;
        };
        self.unclaimed_pairs.remove(i);
        for &place in &val.borrowed {
            let captured = self.val_of_place(place, span);
            self.demand_outlives_frame(&captured, span);
        }
    }

    /// wolf-lang#1505: the declared index of the region parameter `s` was
    /// built in. The site's own region is asked, not what it unified with:
    /// a returned value's region joins the caller's current region, which
    /// is exactly what loses the argument.
    fn region_param_of(&self, s: SiteId) -> Option<u32> {
        let region = self.sites[s.0 as usize].region;
        self.region_params
            .iter()
            .find(|&&(r, _)| r == region)
            .map(|&(_, pi)| pi)
    }

    /// wolf-lang#1505 (`[mem.region.escape]`): what the callee lets out of
    /// the regions it was passed lives in the caller's ARGUMENTS. Each door
    /// gains a site in that region, shared rather than placed: it demands no
    /// co-location, and every escape rule reads it. A callee nobody
    /// summarized (a fn value, a trait's method, a body outside the build)
    /// is taken to use every door. Data out of a temporary has nowhere to
    /// live once the call returns, so it is refused here.
    fn region_arguments_let_out(
        &mut self,
        args: &[RegionArg],
        summary: &RegionOut,
        (callee, call): (&str, Span),
        muts: &[(PlaceId, u32)],
        out: &mut Val,
        (result, payload): (bool, bool),
    ) {
        let ty = self.rendered_expr_ty(call);
        for arg in args {
            let lets = |set: &BTreeSet<u32>| summary.unknown || set.contains(&arg.param);
            let in_result = result && lets(&summary.result);
            let in_payload = payload && lets(&summary.payload);
            let kept: Vec<u32> = muts
                .iter()
                .filter(|&&(p, mi)| {
                    !self.places.is_copy(p)
                        && (summary.unknown || summary.kept.contains(&(mi, arg.param)))
                })
                .filter_map(|&(p, _)| match self.places.get(p).base {
                    Base::Local(l) => Some(l),
                    Base::Global(..) => None,
                })
                .filter(|&l| self.tys[l as usize].is_none_or(|t| !self.scalar_only(t, 0)))
                .collect();
            if !in_result && !in_payload && kept.is_empty() {
                continue;
            }
            let Some(region) = arg.region else {
                self.refuse_data_of_a_temporary(arg.span, callee, call);
                continue;
            };
            let site = self.alloc_site_in(ty.clone(), SiteKind::CallResult, call, region);
            self.region_arg_sites.insert(site);
            if in_result {
                if let Err(i) = out.views.binary_search(&site) {
                    out.views.insert(i, site);
                }
                if out.origin.is_none() {
                    out.origin = Some(call);
                }
            }
            if in_payload {
                out.add_payload(PayloadFrom::Site(site));
            }
            for l in kept {
                self.shares.entry(l).or_default().insert(site, call);
            }
        }
    }

    /// wolf-lang#1092 (`[mem.region.escape]`, `[conc.chan.payload]`): a callee
    /// that sends data it builds in a region it was passed. In this frame's
    /// own region, or one a proc is given (`spawned`: it ends with the proc),
    /// that is E1010, as a `send` of the data here would be; in a region this
    /// body was passed itself, its caller answers for it. A callee nobody
    /// summarized sends only if it is handed a channel (`sends`). A type
    /// parameter may be one, so a generic that hands its own on leaves the
    /// question to its caller, who knows the type (`may_send`).
    fn region_arguments_sent(
        &mut self,
        args: &[RegionArg],
        summary: &RegionOut,
        callee: &str,
        sends: bool,
        spawned: bool,
    ) {
        for arg in args {
            let seen = summary.sent.contains(&arg.param);
            let may = summary.unknown || summary.may_send.contains(&arg.param);
            if !seen && !(may && sends) {
                continue;
            }
            if !spawned
                && let Some(region) = arg.region
                && !matches!(self.rt.binding(region), Some(Binding::Local(_)))
            {
                if let Some(&(_, param)) = self.region_params.iter().find(|&&(r, _)| r == region) {
                    if seen {
                        self.region_out.sent.insert(param);
                    } else {
                        self.region_out.may_send.insert(param);
                    }
                }
                continue;
            }
            self.conflicted = true;
            let end = if spawned {
                "the proc's exit frees this region, and a receiver may read the data after it"
            } else {
                "this region is freed in this frame, and a receiver may read the data after it"
            };
            self.diags.push(
                Diagnostic::error(
                    codes::E1010,
                    arg.span,
                    format!("`{callee}` may send data it builds in this region"),
                )
                .with_label(end)
                .with_note(
                    "a payload is not copied out of its region: a `str` crosses as a view of \
                     its bytes [conc.chan.payload]. Send a number, or `Copy` elements one at a \
                     time over a `channel[byte]`; or build the data before the call, where it \
                     outlives every receiver.",
                ),
            );
        }
    }

    fn refuse_data_of_a_temporary(&mut self, arg: Span, callee: &str, call: Span) {
        self.conflicted = true;
        self.diags.push(
            Diagnostic::error(
                codes::E1010,
                arg,
                format!(
                    "`{callee}` may answer with data it builds in this region, which no \
                     binding keeps past the call"
                ),
            )
            .with_label("this region is freed when the call returns")
            .with_secondary(call, "the call lets the region's data out")
            .with_note(
                "bind the region first (`let r = …`), so that it lives as long as the data \
                 built in it [mem.region.escape].",
            ),
        );
    }

    fn demand_outlives_frame(&mut self, val: &Val, span: Span) {
        self.demand_outlives_frame_how(val, span, "returned");
    }

    /// s150 (`[conc.chan.payload]`): a value SENT through a channel
    /// leaves the frame the way a returned one does — a `str` view
    /// crosses by reference, so its bytes must outlive the sender.
    fn demand_sent_outlives_frame(&mut self, val: &Val, span: Span) {
        self.demand_outlives_frame_how(val, span, "sent");
    }

    fn demand_outlives_frame_how(&mut self, val: &Val, span: Span, how: &'static str) {
        self.demand_payload_outlives_frame(val, span, how);
        self.refuse_lent_escape(val, span, how);
        self.refuse_sending_closure_leaving(val, span, how);
        self.claim_closure_leaving(val, span);
        let reader = if how == "sent" { "receiver" } else { "caller" };
        // s227 (#660): the bytes the value shares must outlive the
        // frame too; only a frame-local region can fail that, and a
        // shared site takes part in no unification or promotion fact.
        let all: Vec<(SiteId, bool)> = val
            .sites
            .iter()
            .map(|&s| (s, false))
            .chain(val.views.iter().map(|&s| (s, true)))
            .collect();
        for (s, shared) in all {
            if self.already_conflicted(s) {
                continue;
            }
            if !self.frozen_site.contains_key(&s)
                && !self.shared_site.contains(&s)
                && let Some(param) = self.region_param_of(s)
            {
                if how == "sent" {
                    self.region_out.sent.insert(param);
                } else {
                    self.region_out.result.insert(param);
                }
            }
            if shared
                && (self.frozen_site.contains_key(&s)
                    || self.shared_site.contains(&s)
                    || !matches!(
                        self.rt.binding(self.sites[s.0 as usize].region),
                        Some(Binding::Local(_))
                    ))
            {
                continue;
            }
            // Frozen data outlives everything ([mem.region.freeze.1]:
            // immutable forever — returning it is always legal).
            if self.frozen_site.contains_key(&s) {
                self.mark_escape(s, how);
                continue;
            }
            // A `shared` cell outlives any frame while a strong count
            // holds it (s21: RC frees it, never a region).
            if self.shared_site.contains(&s) {
                self.mark_escape(s, how);
                continue;
            }
            let sr = self.sites[s.0 as usize].region;
            match self.rt.binding(sr) {
                Some(Binding::Static) | Some(Binding::Caller) => {
                    self.mark_escape(s, how);
                }
                None => {
                    // Fresh parameter region: the default scheme's
                    // "result is in the caller's region" binds it.
                    let caller = self.ambient[0];
                    let _ = self.rt.unify(caller, sr);
                    self.mark_escape(s, how);
                }
                Some(Binding::Local(rid)) => {
                    self.conflicted = true;
                    self.tainted_region[rid.0 as usize] = true;
                    self.mark_escape(s, "outlives its region");
                    let region = self.show_region(sr);
                    let is_proc = self.is_proc_region(sr);
                    let headline = if is_proc {
                        format!(
                            "this value is allocated in {region}, the proc's own \
                             region, which is freed when the proc exits — before \
                             the {reader} could ever use it"
                        )
                    } else {
                        format!(
                            "this value is allocated in {region}, which is freed \
                             before the {reader} could ever use it"
                        )
                    };
                    let mut d =
                        Diagnostic::error(codes::E1010, span, headline).with_label(if is_proc {
                            "the value would outlive the proc that built it"
                        } else {
                            "the value would outlive its region"
                        });
                    let cure = if is_proc {
                        HostTextCure::Unnamed
                    } else {
                        HostTextCure::Leave
                    };
                    d = self.with_escape_origin(d, s, &region, cure);
                    if let Some((name, intro)) = self.region_span(sr) {
                        d = d.with_secondary(
                            intro,
                            if is_proc {
                                format!(
                                    "`{name}` is a `spawn proc` entry: a proc owns its \
                                     regions and they bulk-free at its exit, so nothing \
                                     built here outlives it ([conc.proc.kill])"
                                )
                            } else {
                                format!(
                                    "region `{name}` is created here and freed with its \
                                     scope — everything in it is freed wholesale"
                                )
                            },
                        );
                    }
                    d = d.with_note(if is_proc {
                        Self::proc_ladder()
                    } else {
                        Self::ladder()
                    });
                    self.diags.push(d);
                }
            }
        }
        // A region value leaving the frame is a legal affine move
        // (X4: region values outlive lexical scopes by design); its
        // free is simply no longer ours.
        if let Some(r) = val.region {
            self.moved_region[r.0 as usize] = true;
            if how != "sent" {
                self.region_arrived(r);
                self.refuse_data_left_behind(r, span);
            }
        }
    }

    /// wolf-lang#1092 (`[mem.region.escape]`): the region leaves with the
    /// result, and a `mut` parameter still holds data built in it. The
    /// caller owns the two apart, so nothing ties the data's life to the
    /// region's.
    fn refuse_data_left_behind(&mut self, rid: RegionId, span: Span) {
        for (l, _) in self.param_locals.clone() {
            let held = self.holds.get(&l).into_iter().flat_map(|m| m.keys());
            let shared = self.shares.get(&l).into_iter().flat_map(|m| m.keys());
            let sites: Vec<SiteId> = held.chain(shared).copied().collect();
            let Some(&site) = sites.iter().find(|&&s| {
                !self.shared_site.contains(&s)
                    && !self.frozen_site.contains_key(&s)
                    && !self.already_conflicted(s)
                    && self.sites[s.0 as usize].region == rid
            }) else {
                continue;
            };
            self.conflicted = true;
            self.mark_escape(site, "outlives its region");
            let region = self.show_region(rid);
            let name = self.locals[l as usize].name.clone();
            let decl = self.locals[l as usize].span;
            let alloc = self.sites[site.0 as usize].span;
            self.diags.push(
                Diagnostic::error(
                    codes::E1010,
                    span,
                    format!("{region} is returned here, and `{name}` keeps data allocated in it"),
                )
                .with_label("the caller may free the region and still read the data")
                .with_secondary(alloc, format!("allocated here, into {region}"))
                .with_secondary(
                    decl,
                    format!("`{name}` is `mut`: the caller reads it after the call"),
                )
                .with_note(Self::ladder()),
            );
        }
    }

    /// wolf-lang#1115 (`[mem.region.escape]`): a row value's ERROR
    /// PAYLOAD leaving the frame — by `?` (`how` = "propagated"), a
    /// `return`, the tail, or a send. A payload built in a region this
    /// frame owns would reach the caller after that region is freed:
    /// E1010, once per leaving value. Anything else it names is the
    /// caller's (or static), and on the body's own exits it is recorded
    /// for the callers ([`PayloadOut`]). Only the payload's provenance
    /// is read: the ok value's sites are `sites`, judged where the ok
    /// value goes, so `region r { let v = make()?; use(v) }` with a
    /// literal payload stays legal however `make` builds its list.
    fn demand_payload_outlives_frame(&mut self, val: &Val, span: Span, how: &'static str) {
        if val.payload.is_empty() {
            return;
        }
        let own_exit = how != "sent" && self.fn_exit.is_some_and(|x| x == self.exit);
        let mut refused = false;
        for p in val.payload.clone() {
            let (region, call, alloc, param) = match p {
                PayloadFrom::Built { region, call } => (region, Some(call), None, false),
                PayloadFrom::Site(s) => {
                    // Frozen data and `shared` cells outlive every frame.
                    if self.frozen_site.contains_key(&s) || self.shared_site.contains(&s) {
                        continue;
                    }
                    if how != "sent"
                        && let Some(param) = self.region_param_of(s)
                    {
                        self.region_out.payload.insert(param);
                    }
                    let site = &self.sites[s.0 as usize];
                    (site.region, None, Some(site.span), site.kind.is_param())
                }
            };
            match self.rt.binding(region) {
                Some(Binding::Static) => {}
                Some(Binding::Local(rid)) if !param => {
                    if refused {
                        continue;
                    }
                    refused = true;
                    self.refuse_payload_escape(region, rid, call, alloc, span, how);
                }
                _ => {
                    if own_exit {
                        if param {
                            self.payload_out.views = true;
                        } else {
                            self.payload_out.built = true;
                        }
                    }
                }
            }
        }
    }

    fn refuse_payload_escape(
        &mut self,
        region: RegionId,
        rid: RegionId,
        call: Option<Span>,
        alloc: Option<Span>,
        span: Span,
        how: &'static str,
    ) {
        self.conflicted = true;
        self.tainted_region[rid.0 as usize] = true;
        let shown = self.show_region(region);
        let reader = if how == "sent" { "receiver" } else { "caller" };
        let mut d = Diagnostic::error(
            codes::E1010,
            span,
            format!(
                "this error's payload is allocated in {shown}, which is freed before the \
                 {reader} could ever use it"
            ),
        )
        .with_label(if how == "propagated" {
            format!("`?` hands the payload to the caller after {shown} is freed")
        } else {
            "the error's payload would outlive its region".to_string()
        });
        if let Some(call) = call {
            d = d.with_secondary(
                call,
                format!("this call builds the error, in {shown}: a callee builds where its caller allocates"),
            );
        }
        if let Some(alloc) = alloc {
            d = d.with_secondary(
                alloc,
                format!("the payload's bytes are allocated here, into {shown}"),
            );
        }
        if let Some((name, intro)) = self.region_span(region) {
            d = d.with_secondary(
                intro,
                format!(
                    "region `{name}` is created here and freed with its scope — everything in \
                     it is freed wholesale"
                ),
            );
        }
        d = d.with_note(
            "an error is built in the region its caller allocates in [mem.region.create.3], \
             so it cannot leave the frame that owns that region [mem.region.escape]. Make the \
             call before the block opens, or handle the error inside the block (`else |e| …`) \
             and raise one built outside it.",
        );
        self.diags.push(d);
    }

    /// A store into module state: the target is `ρ_static`.
    fn demand_static(&mut self, val: &Val, span: Span) {
        self.refuse_lent_escape(val, span, "stored into module state");
        self.refuse_sending_closure_leaving(val, span, "stored into module state");
        let all: Vec<(SiteId, bool)> = val
            .sites
            .iter()
            .map(|&s| (s, false))
            .chain(val.views.iter().map(|&s| (s, true)))
            .collect();
        for (s, shared) in all {
            // s227 (#660): shared bytes in a region that does not
            // outlive every call are the same escape; anything else
            // about a shared site is not this store's business.
            if shared
                && (self.frozen_site.contains_key(&s)
                    || self.shared_site.contains(&s)
                    || !matches!(
                        self.rt.binding(self.sites[s.0 as usize].region),
                        Some(Binding::Caller) | Some(Binding::Local(_))
                    ))
            {
                continue;
            }
            // Frozen data may live anywhere, forever
            // ([mem.region.edge.imm]).
            if self.frozen_site.contains_key(&s) {
                self.mark_escape(s, "module state");
                continue;
            }
            // `shared` cells: RC-owned, storable anywhere (s21).
            if self.shared_site.contains(&s) {
                self.mark_escape(s, "module state");
                continue;
            }
            let sr = self.sites[s.0 as usize].region;
            match self.rt.binding(sr) {
                Some(Binding::Static) => {
                    self.mark_escape(s, "module state");
                }
                None => {
                    let st = self.static_region(span);
                    let _ = self.rt.unify(st, sr);
                    self.mark_escape(s, "module state");
                }
                Some(Binding::Caller) | Some(Binding::Local(_)) => {
                    self.conflicted = true;
                    self.mark_escape(s, "module state");
                    let region = self.show_region(sr);
                    if let Some(Binding::Local(rid)) = self.rt.binding(sr) {
                        self.tainted_region[rid.0 as usize] = true;
                    }
                    let alloc = self.sites[s.0 as usize].span;
                    let mut d = Diagnostic::error(
                        codes::E1010,
                        span,
                        format!(
                            "module state outlives every call, but this value is \
                             allocated in {region}, which does not"
                        ),
                    )
                    .with_label("stored into module state here")
                    .with_secondary(alloc, format!("allocated here, into {region}"));
                    d = d.with_note(Self::ladder());
                    self.diags.push(d);
                }
            }
        }
    }

    /// `[mem.region.intra.2]`: the region dies as a unit at its
    /// close. Anything declared outside it (or the closing block's
    /// own value) still holding its data is E1010; a clean,
    /// frame-local, unmoved region is the promotion fact (Target 5).
    fn sweep_region_close(
        &mut self,
        rid: RegionId,
        outer_mark: usize,
        close_span: Span,
        val: &mut Val,
    ) {
        self.sweep_region_value(rid, close_span, val);
        self.sweep_region_bindings(rid, outer_mark, close_span);
    }

    /// The block's own value escaping the dying region.
    fn sweep_region_value(&mut self, rid: RegionId, close_span: Span, val: &mut Val) {
        let mut kept = Vec::new();
        for &s in &val.sites.clone() {
            // s21: shared cells survive their creation region — RC
            // owns them (X5: `shared` never dangles).
            if self.shared_site.contains(&s) {
                kept.push(s);
                continue;
            }
            if self.rt.same(self.sites[s.0 as usize].region, rid) {
                if !self.already_conflicted(s) {
                    self.report_close_escape(
                        rid,
                        s,
                        val.origin.unwrap_or(close_span),
                        close_span,
                        None,
                        None,
                    );
                }
            } else {
                kept.push(s);
            }
        }
        val.sites = kept;
        // s227 (#660): bytes the block's value shares with the dying
        // region are the same escape.
        let mut kept_views = Vec::new();
        for &s in &val.views.clone() {
            if !self.shared_site.contains(&s)
                && !self.frozen_site.contains_key(&s)
                && self.rt.same(self.sites[s.0 as usize].region, rid)
            {
                if !self.already_conflicted(s) {
                    self.report_close_escape(
                        rid,
                        s,
                        val.origin.unwrap_or(close_span),
                        close_span,
                        None,
                        None,
                    );
                }
            } else {
                kept_views.push(s);
            }
        }
        val.views = kept_views;
    }

    /// Bindings that outlive the region.
    fn sweep_region_bindings(&mut self, rid: RegionId, outer_mark: usize, close_span: Span) {
        self.sweep_region_tasks(rid, outer_mark, close_span);
        let entries: Vec<(u32, SiteId, Span)> = self
            .holds
            .iter()
            .filter(|(l, _)| (**l as usize) < outer_mark)
            .flat_map(|(&l, m)| m.iter().map(move |(&s, &sp)| (l, s, sp)))
            .collect();
        // s227: the bindings reported here — one report per binding at
        // one close is enough (the shared-bytes sweep below skips them).
        let mut reported: BTreeSet<u32> = BTreeSet::new();
        for (l, s, sp) in entries {
            if self.shared_site.contains(&s) {
                continue; // s21: RC-owned, outlives the region freely
            }
            if self.rt.same(self.sites[s.0 as usize].region, rid) && !self.already_conflicted(s) {
                let name = self.locals[l as usize].name.clone();
                self.report_close_escape(rid, s, sp, close_span, Some(name), None);
                reported.insert(l);
            }
        }
        // s227 (#660): and bindings that outlive it sharing its bytes —
        // an argument a callee may have kept, a copy's strings.
        let shared: Vec<(u32, SiteId, Span)> = self
            .shares
            .iter()
            .filter(|(l, _)| (**l as usize) < outer_mark)
            .flat_map(|(&l, m)| m.iter().map(move |(&s, &sp)| (l, s, sp)))
            .collect();
        let mut told: BTreeSet<(u32, u32, u32)> = BTreeSet::new();
        for (l, s, sp) in shared {
            if reported.contains(&l)
                || self.shared_site.contains(&s)
                || self.frozen_site.contains_key(&s)
            {
                continue;
            }
            if self.rt.same(self.sites[s.0 as usize].region, rid) && !self.already_conflicted(s) {
                // One report per binding and flow: a value built from
                // two sites in the region is one mistake.
                if !told.insert((l, sp.lo, sp.hi)) {
                    self.mark_escape(s, "outlives its region");
                    continue;
                }
                let name = self.locals[l as usize].name.clone();
                let kept = self.kept.get(&(l, s)).cloned();
                self.report_close_escape(rid, s, sp, close_span, Some(name), kept);
            }
        }
        if !self.tainted_region[rid.0 as usize]
            && !self.moved_region[rid.0 as usize]
            && !self.lent_region[rid.0 as usize]
        {
            self.promoted.push(rid);
        }
    }

    /// wolf-lang#1519 (`[mem.region.escape]`, `[conc.task.join]`): tasks that
    /// may still read the region where it ends. Their scope opened before
    /// `outer_mark`, so it joins them later. A region that was sent away is
    /// its receiver's, and the receiver may be the task: that is no end here.
    fn sweep_region_tasks(&mut self, rid: RegionId, outer_mark: usize, close_span: Span) {
        let reads: Vec<(usize, SiteId, TaskRead)> = self
            .tasks
            .iter()
            .enumerate()
            .filter(|(i, t)| *i == 0 || t.mark < outer_mark)
            .flat_map(|(i, t)| t.reads.iter().map(move |(&s, r)| (i, s, r.clone())))
            .collect();
        let mut told: BTreeSet<(usize, u32, u32)> = BTreeSet::new();
        for (scope, s, read) in reads {
            if self.shared_site.contains(&s)
                || self.frozen_site.contains_key(&s)
                || self.already_conflicted(s)
                || !self.rt.same(self.sites[s.0 as usize].region, rid)
            {
                continue;
            }
            self.conflicted = true;
            self.tainted_region[rid.0 as usize] = true;
            self.mark_escape(s, "outlives its region");
            if told.insert((scope, read.span.lo, read.span.hi)) {
                self.report_task_escape(rid, s, scope, &read, close_span);
            }
        }
    }

    fn report_task_escape(
        &mut self,
        rid: RegionId,
        site: SiteId,
        scope: usize,
        read: &TaskRead,
        close_span: Span,
    ) {
        let region = self.show_region(rid);
        let joins = match self.tasks[scope].handle.as_str() {
            "" => "the scope joins its tasks after this function returns".to_string(),
            name => format!("`{name}` joins its tasks after {region} is freed"),
        };
        let headline = match &read.callee {
            None => format!("a task may read `{}` after {region} is freed", read.text),
            Some(callee) => format!(
                "a task that `{callee}` spawns may read {} after {region} is freed",
                read.text
            ),
        };
        let mut d = Diagnostic::error(codes::E1010, read.span, headline).with_label(joins);
        d = self.with_escape_origin(d, site, &region, HostTextCure::Unnamed);
        if let Some((name, intro)) = self.region_span(rid) {
            d = d.with_secondary(intro, format!("region `{name}` is created here"));
        }
        self.diags.push(
            d.with_secondary(
                close_span,
                "the region is freed here — everything in it is freed wholesale, as one unit",
            )
            .with_note(
                "a task runs until its scope joins it [conc.task.join], so what it reads must \
                 outlive the scope [mem.region.escape]. Open the region around the scope, or \
                 build the value again where it lasts: inside `in outer { }`, a list is rebuilt \
                 by `copy xs` and a string by `\"{s}\"` (a `copy` of a string shares its bytes).",
            ),
        );
    }

    /// The scope in [`Self::tasks`] that `handle` names.
    fn tasks_of(&self, handle: &'t GreenNode) -> usize {
        self.path_local(handle)
            .and_then(|l| self.task_scopes.get(&l).copied())
            .unwrap_or(0)
    }

    fn is_scope_handle(&self, e: &'t GreenNode) -> bool {
        self.value_ty(e)
            .is_some_and(|t| matches!(t.kind(), TyKind::TaskScope))
    }

    /// wolf-lang#1519: what a call lets the tasks of a scope read. A `spawn`
    /// reads what its closure captured. A function that is handed the scope
    /// may spawn with any other argument, or with what it builds in this
    /// frame's current region (`[mem.region.create.3]`); as for a channel
    /// (`[conc.chan.payload]`), its signature decides and not its body.
    fn tasks_read(
        &mut self,
        recv: Option<&'t GreenNode>,
        args: &[Arg<'t>],
        flows: &[ArgFlow<'t>],
        callee: &str,
        call: Span,
    ) {
        let values: Vec<&'t GreenNode> = args.iter().filter_map(|a| Arg::value(*a)).collect();
        if let Some(r) = recv
            && self.is_scope_handle(r)
        {
            let scope = self.tasks_of(r);
            for v in values {
                let captures = self
                    .tb
                    .task_captures
                    .iter()
                    .find(|(sp, _)| *sp == v.span)
                    .map(|(_, c)| c.iter().map(|c| c.name.clone()).collect::<Vec<_>>());
                for name in captures.into_iter().flatten() {
                    let Some(local) = self.lookup(&name) else {
                        continue;
                    };
                    let place = self.places.intern(
                        Place {
                            base: Base::Local(local.0),
                            proj: Vec::new(),
                        },
                        self.locals[local.0 as usize].is_copy,
                    );
                    let sites = self.val_of_place(place, v.span).reads();
                    if !self.places.is_copy(place) {
                        let (holder, hold) = self.task_holder(scope, v.span);
                        self.lend(place, holder, self.use_of(&name, v), hold);
                    }
                    self.task_reads(
                        scope,
                        sites,
                        TaskRead {
                            span: self.use_of(&name, v),
                            text: name,
                            callee: None,
                        },
                    );
                }
                if self.as_place(v).is_some() {
                    for place in self.argument_captures(v) {
                        if !self.places.is_copy(place) {
                            let (holder, hold) = self.task_holder(scope, v.span);
                            self.lend(place, holder, v.span, hold);
                        }
                    }
                    let sites = self.captured_sites(v, None);
                    self.task_reads(
                        scope,
                        sites,
                        TaskRead {
                            span: v.span,
                            text: self.text(v.span),
                            callee: None,
                        },
                    );
                }
            }
            return;
        }
        for h in values.iter().copied().chain(recv) {
            if !self.is_scope_handle(h) {
                continue;
            }
            let scope = self.tasks_of(h);
            for v in values.iter().copied().chain(recv) {
                if !self.is_scope_handle(v)
                    && let Some((place, _)) = self.as_place(v)
                    && !self.places.is_copy(place)
                {
                    let (holder, hold) = self.task_holder(scope, v.span);
                    self.lend(place, holder, v.span, hold);
                }
            }
            for f in flows {
                let arg = self.text(f.span);
                self.task_reads(
                    scope,
                    f.sites.clone(),
                    TaskRead {
                        span: f.span,
                        text: if arg.len() <= 40 && !arg.contains('\n') {
                            format!("`{arg}`")
                        } else {
                            "this argument".to_string()
                        },
                        callee: Some(callee.to_string()),
                    },
                );
            }
            let ambient = self.ambient();
            if matches!(self.rt.binding(ambient), Some(Binding::Local(_))) {
                let built = self.alloc_site("?".to_string(), SiteKind::CallResult, call);
                self.task_reads(
                    scope,
                    vec![built],
                    TaskRead {
                        span: call,
                        text: "what it builds here".to_string(),
                        callee: Some(callee.to_string()),
                    },
                );
            }
        }
    }

    fn task_reads(&mut self, scope: usize, sites: Vec<SiteId>, read: TaskRead) {
        for s in sites {
            if self.channel_sites.contains(&s) {
                continue;
            }
            self.tasks[scope]
                .reads
                .entry(s)
                .or_insert_with(|| read.clone());
        }
    }

    /// The first use of `name` in a closure: where a report points.
    fn use_of(&self, name: &str, closure: &'t GreenNode) -> Span {
        fn find(l: &Lowerer<'_>, name: &str, n: &GreenNode) -> Option<Span> {
            if n.kind == SyntaxKind::PathExpr && l.text(n.span) == name {
                return Some(n.span);
            }
            n.nodes().find_map(|c| find(l, name, c))
        }
        find(self, name, closure).unwrap_or(closure.span)
    }

    /// Name where the escaping value was built. A host text is named by
    /// its call, and `cure` says how to keep it.
    fn with_escape_origin(
        &self,
        diagnostic: Diagnostic,
        site: SiteId,
        region: &str,
        cure: HostTextCure,
    ) -> Diagnostic {
        let span = self.sites[site.0 as usize].span;
        let Some(name) = self.host_text_origins.get(&site) else {
            return diagnostic.with_secondary(span, format!("allocated here, into {region}"));
        };
        let diagnostic =
            diagnostic.with_secondary(span, format!("`{name}` builds this text in {region}"));
        match cure {
            HostTextCure::Store => diagnostic.with_note(format!(
                "To keep the result of `{name}`, copy it where it is stored: \
                 `kept = copy (text)`, or `(mut list).push(copy (text))`. A call with an `else` \
                 goes inside the parentheses as a whole. The copy is made in the region of what \
                 holds it."
            )),
            HostTextCure::Value => diagnostic.with_note(format!(
                "To keep the result of `{name}`, write the block as `copy region {{ ... }}`: its \
                 value is copied out before the region is freed."
            )),
            HostTextCure::Leave => diagnostic.with_note(format!(
                "To keep the result of `{name}`, make it the value of a `copy region {{ ... }}` \
                 block, and hand it on after that block."
            )),
            HostTextCure::Unnamed => diagnostic,
        }
    }

    fn report_close_escape(
        &mut self,
        rid: RegionId,
        site: SiteId,
        escape_span: Span,
        close_span: Span,
        binding: Option<String>,
        kept: Option<KeptFlow>,
    ) {
        self.conflicted = true;
        self.tainted_region[rid.0 as usize] = true;
        self.mark_escape(site, "outlives its region");
        let region = self.show_region(rid);
        // s227 (wolf-lang#660): the site reached the binding through a
        // call that may have kept one argument in another — name both
        // arguments and the callee, at the argument.
        if let (Some(name), Some(k)) = (&binding, &kept) {
            let pushed_host_text = k.callee == "push" && self.host_text_origins.contains_key(&site);
            let mut d = Diagnostic::error(
                codes::E1010,
                k.arg,
                format!(
                    "`{}` may keep `{}` in its `mut` argument `{}`, and `{name}` outlives \
                     {region}, where `{}`'s bytes live",
                    k.callee, k.arg_text, k.target_text, k.arg_text
                ),
            )
            .with_label(if pushed_host_text {
                HOST_TEXT_STORED.to_string()
            } else {
                format!("this argument's bytes are in {region}, which is freed before `{name}` is")
            })
            .with_secondary(
                k.target,
                format!(
                    "`{}` is lent `mut` here: the callee may store any other argument's \
                     bytes in it",
                    k.target_text
                ),
            );
            // For any other callee the notes below say how to build the
            // argument elsewhere: a copy in the argument would not help.
            let cure = if pushed_host_text {
                HostTextCure::Store
            } else {
                HostTextCure::Unnamed
            };
            d = self.with_escape_origin(d, site, &region, cure);
            if let Some((rname, intro)) = self.region_span(rid) {
                d = d.with_secondary(intro, format!("region `{rname}` is created here"));
            }
            d = d
                .with_secondary(
                    close_span,
                    "the region is freed here — everything in it is freed wholesale, as one unit",
                )
                .with_note(
                    "a call may keep what it is handed: a callee can store one argument's \
                     bytes into a `mut` argument (`l.last = copy s` shares a `str`'s bytes, a \
                     `push` lends them), so a `mut` argument is taken to share the bytes of \
                     every other argument that can name bytes a region owns \
                     [mem.region.escape]. `in r { … }` \
                     aims what the callee ALLOCATES at `r`; an argument's bytes stay where \
                     they were built. Build the value where the `mut` argument lives: inside \
                     the `in` block (an interpolation there materializes in `r`), or outside \
                     the region block; or let the block's own value leave with `copy region \
                     { … }` and make the call after it [mem.region.copyout].",
                );
            if k.rebuild {
                d = d.with_suggestion(Suggestion::new(
                    "to hand the callee bytes built where it allocates, materialize the \
                     string at the call"
                        .to_string(),
                    vec![(k.arg, format!("\"{{{}}}\"", k.arg_text))],
                    Applicability::Maybe,
                ));
            }
            // s255 (`[mem.region.outer-write]`): a builtin container
            // store into a value outside the block has a one-word
            // repair — `copy` at the store, materialized in the
            // container's own region.
            if k.callee == "push" {
                // `copy a else b` copies `a` alone.
                let whole = if k.arg_text.contains(char::is_whitespace) {
                    format!("({})", k.arg_text)
                } else {
                    k.arg_text.clone()
                };
                d = d.with_note(format!(
                    "a `push` into a value declared outside the block keeps nothing of the \
                     block when the pushed value names no region or is written `copy`: \
                     `push(copy {whole})` re-makes the bytes in the list's own region, the one \
                     its growth already uses [mem.region.outer-write]."
                ));
            }
            self.diags.push(d);
            return;
        }
        let message = match &binding {
            Some(name) => format!(
                "`{name}` still holds a value allocated in {region} when the \
                 region is freed"
            ),
            None => format!(
                "this value is allocated in {region}, which is freed when the \
                 block ends"
            ),
        };
        let host_text = self.host_text_origins.contains_key(&site);
        let mut d = Diagnostic::error(codes::E1010, escape_span, message).with_label(
            match (&binding, host_text) {
                (Some(_), false) => "the value flows out of the region here",
                (Some(_), true) => HOST_TEXT_STORED,
                (None, false) => "the block's value would outlive the region",
                (None, true) => {
                    "the block's value would outlive the region: write `copy region { ... }` to \
                     keep it"
                }
            },
        );
        let cure = if binding.is_some() {
            HostTextCure::Store
        } else {
            HostTextCure::Value
        };
        d = self.with_escape_origin(d, site, &region, cure);
        if let Some((name, intro)) = self.region_span(rid) {
            d = d.with_secondary(intro, format!("region `{name}` is created here"));
        }
        d = d.with_secondary(
            close_span,
            "the region is freed here — everything in it is freed wholesale, as one unit",
        );
        // s255 (`[mem.region.outer-write]`, R1): the site is a call
        // whose `mut` argument was pinned because the callee's
        // parameter is not ambient-clean — name the callee's own store.
        if let Some(u) = self.call_unclean.get(&site).cloned() {
            d = d
                .with_secondary(
                    u.at,
                    format!(
                        "`{}` keeps a value built in its caller's region in its `mut` \
                         parameter `{}` here — inside the block, that region is the block's",
                        u.callee, u.param
                    ),
                )
                .with_note(format!(
                    "a call inside a `region` block gives a `mut` argument the block's \
                     region unless the callee's parameter is ambient-clean: every write \
                     through it in the callee is a scalar store, a container store of a \
                     scalar or of a `copy` (made in the container's own region), a \
                     container replaced by `copy`, a call handing it to a clean \
                     parameter, or a mutator that stores nothing (`pop`, `clear`, `reset`, \
                     `reserve`). A flat field or whole store of anything else — a `copy` \
                     included, which lands in the callee's entry ambient; another \
                     argument's value, whose region the callee does not own — is what \
                     `{}` does here. Keep that value in storage `{}` already owns (`List[byte]` \
                     pushes, `reset` then pushes), or build it outside the block \
                     [mem.region.outer-write].",
                    u.callee, u.param
                ));
        } else if binding.is_some() {
            d = d.with_note(
                "a store into a value declared outside the block keeps nothing of the \
                 block when the stored value names no region (a scalar, a literal) or is \
                 written `copy e` at the store: that `copy` is a deep copy made in the \
                 outer value's region — the container's own for a `push`, an index or \
                 `Map` store or a `List`/`Map` replaced, the region ambient where the \
                 binding was declared for any other field [mem.region.outer-write].",
            );
        }
        d = d.with_note(Self::ladder());
        self.diags.push(d);
    }

    // ------------------------------------------ region checker (s20) ----

    /// The iso parent of a region, unification-aware (`region_parent`
    /// keys are raw indices; rigid regions never merge, but lookups
    /// resolve through the table to stay honest about `same`).
    fn parent_of(&mut self, r: RegionId) -> Option<RegionId> {
        // Sorted keys (F-0048 class): when several merged regions
        // carry parent edges, the SMALLEST matching index answers —
        // a stable choice, never a hash order's.
        let mut keys: Vec<u32> = self.region_parent.keys().copied().collect();
        keys.sort_unstable();
        for k in keys {
            if self.rt.same(RegionId(k), r) {
                return self.region_parent.get(&k).copied();
            }
        }
        None
    }

    /// Is `anc` an ancestor of `r` in the region forest (owner,
    /// transitively via iso edges — `[mem.region.edge.iso]`)?
    fn is_ancestor(&mut self, anc: RegionId, r: RegionId) -> bool {
        let mut cur = r;
        for _ in 0..64 {
            let Some(p) = self.parent_of(cur) else {
                return false;
            };
            if self.rt.same(p, anc) {
                return true;
            }
            cur = p;
        }
        false
    }

    /// `[mem.region.multiopen]`: the open set must be an antichain in
    /// the region forest. Opening a region while an ancestor or
    /// descendant is open is E1011, naming both open sites.
    /// Re-opening an already-open region is idempotent
    /// (`[mem.region.open.1]`); sibling co-opens are always legal.
    fn check_open_antichain(&mut self, rid: RegionId, span: Span) {
        let opens: Vec<(RegionId, Span)> = self.open_stack.clone();
        for (o, osite) in opens {
            if self.rt.same(o, rid) {
                continue; // depth-counted re-open
            }
            let other_is_ancestor = self.is_ancestor(o, rid);
            let other_is_descendant = self.is_ancestor(rid, o);
            if !other_is_ancestor && !other_is_descendant {
                continue; // siblings: disjoint footprints, co-open away
            }
            self.conflicted = true;
            let this = self.show_region(rid);
            let other = self.show_region(o);
            let relation = if other_is_ancestor {
                format!("{other} owns {this}, so its open window already reaches this data")
            } else {
                format!(
                    "{this} owns {other}, so this open window would reach data that is already open"
                )
            };
            self.diags.push(
                Diagnostic::error(
                    codes::E1011,
                    span,
                    format!("this would open {this} while {other} is still open"),
                )
                .with_label("the second open window starts here")
                .with_secondary(osite, format!("{other} is opened here, and is still open"))
                .with_note(format!(
                    "{relation}. Two regions may be open at once only when neither owns \
                     the other (they are siblings in the region forest) — close the \
                     first block before opening this one, or open the child through \
                     its own scope after the owner's window ends."
                )),
            );
            return;
        }
    }

    /// `[mem.region.freeze.3]` (E1005): a region moves or freezes as a
    /// *closed* subtree only. Fires when the region itself — or an
    /// open region it owns transitively — is in the open set. Returns
    /// whether it reported.
    fn check_transfer_closed(&mut self, rid: RegionId, span: Span) -> bool {
        let opens: Vec<(RegionId, Span)> = self.open_stack.clone();
        for (o, osite) in opens {
            let pinned = self.rt.same(o, rid) || self.is_ancestor(rid, o);
            if !pinned {
                continue;
            }
            self.conflicted = true;
            self.tainted_region[rid.0 as usize] = true;
            let region = self.show_region(rid);
            let (which, why) = if self.rt.same(o, rid) {
                (
                    format!("{region} is open here"),
                    format!("{region} is open, so its handle cannot move or freeze"),
                )
            } else {
                let child = self.show_region(o);
                (
                    format!("{child} — owned by {region} — is open here"),
                    format!(
                        "{region} contains an open child region, so it cannot move \
                         or freeze"
                    ),
                )
            };
            self.diags.push(
                Diagnostic::error(codes::E1005, span, why)
                    .with_label("the transfer happens inside the open window")
                    .with_secondary(osite, format!("{which}, until its block ends"))
                    .with_note(
                        "a region transfers or freezes as a closed subtree only — the \
                         open window pins its handle. End the `region`/`in` block \
                         first, or move the value before opening the region.",
                    ),
            );
            return true;
        }
        false
    }

    /// Mark a region — and everything it owns — frozen: its data is
    /// `imm` forever (`[mem.region.freeze.1]`), never freed (frozen
    /// is its end state, not a leak), referencable from anywhere
    /// (`[mem.region.edge.imm]`), and rejects writes (E1012).
    fn freeze_region(&mut self, rid: RegionId, span: Span) {
        self.frozen_region.entry(rid.0).or_insert(span);
        self.moved_region[rid.0 as usize] = true;
        self.region_arrived(rid);
        let children: Vec<u32> = (0..self.rt.regions.len() as u32)
            .filter(|&i| i != rid.0 && self.is_ancestor(rid, RegionId(i)))
            .collect();
        for c in children {
            self.frozen_region.entry(c).or_insert(span);
            self.moved_region[c as usize] = true;
        }
        for i in 0..self.sites.len() {
            let sr = self.sites[i].region;
            if self.rt.same(sr, rid) || self.is_ancestor(rid, sr) {
                self.frozen_site.entry(SiteId(i as u32)).or_insert(span);
            }
        }
    }

    /// `Some(freeze site)` when a place's value is (or contains)
    /// frozen data, or the place is a frozen region value itself.
    fn frozen_at(&mut self, place: PlaceId) -> Option<Span> {
        for (s, _) in self.sites_of_place(place) {
            if let Some(f) = self.frozen_site.get(&s) {
                return Some(*f);
            }
        }
        if let Base::Local(l) = self.places.get(place).base
            && let Some(Some(rid)) = self.region_local.get(&l)
            && let Some(f) = self.frozen_region.get(&rid.0)
        {
            return Some(*f);
        }
        None
    }

    /// Lending a region value `mut` while its window is open is the
    /// same pin as moving it (`[mem.region.freeze.3]`'s spirit: the
    /// callee could move or freeze the handle we are standing
    /// inside) — E1005 through the shared reporter.
    fn check_region_lend(&mut self, place: PlaceId, span: Span) {
        if self.places.get(place).proj.is_empty()
            && let Base::Local(l) = self.places.get(place).base
            && let Some(Some(rid)) = self.region_local.get(&l).copied()
        {
            self.check_transfer_closed(rid, span);
        }
    }

    /// A write reaching frozen data — E1012 (`[mem.region.freeze.1]`:
    /// deep, forever; every path is checked, because immutability is
    /// a fact about the data, not about one binding).
    fn check_frozen_write(&mut self, place: PlaceId, span: Span, verb: &str) {
        let Some(fspan) = self.frozen_at(place) else {
            return;
        };
        self.conflicted = true;
        let shown = self.show_place_now(place);
        self.diags.push(
            Diagnostic::error(
                codes::E1012,
                span,
                format!("`{shown}` is frozen, so it cannot be {verb}"),
            )
            .with_label("this needs the data to be mutable")
            .with_secondary(
                fspan,
                "the freeze happens here — the promotion to `imm` is deep and permanent",
            )
            .with_note(
                "`freeze` promotes the whole graph to `imm`: shareable from anywhere, \
                 forever, and never writable again. Build the value completely before \
                 freezing it, or keep a mutable copy (`copy`) alongside the frozen one.",
            ),
        );
    }

    /// A write reaching a `read`-mode parameter — E1014 (s72, D39:
    /// `[mem.tier0.mode.read]` — immutable for the whole call, and the
    /// immutability is deep, so projections count and so does lending
    /// the binding `mut` onward). The caller-side half of the mode
    /// rules always held; this is the callee's.
    ///
    /// s157 (#60) added the move-out sibling: spelling `take` on a
    /// `read` parameter at a call site hands the caller's value away,
    /// which is the same immutability the clause spells and a worse
    /// outcome than a write — the value the caller kept is gone.
    /// `label` names which of the two the site is.
    fn check_read_param_write(&mut self, place: PlaceId, span: Span, verb: &str, label: &str) {
        let Base::Local(l) = self.places.get(place).base else {
            return;
        };
        if self.locals[l as usize].param_mode != Some(None) {
            self.check_lent_holder_write(l, place, span, verb, label);
            return;
        }
        let name = self.locals[l as usize].name.clone();
        let decl = self.locals[l as usize].span;
        let shown = self.show_place_now(place);
        self.diags.push(
            Diagnostic::error(
                codes::E1014,
                span,
                format!("`{shown}` is `read` for the whole call, so it cannot be {verb}"),
            )
            .with_label(label)
            .with_secondary(
                decl,
                format!("`{name}` is declared without a mode — that spells `read`, immutable for the call"),
            )
            .with_note(
                "a `read` parameter is the caller's value, lent immutably \
                 [mem.tier0.mode.read]. Declare it `mut` if this function's purpose is \
                 to change it (call sites then spell the mutation), `take` it if the \
                 function consumes it, or mutate this function's own `copy`.",
            )
            // #325: the parameter this refusal names, at the write it
            // found — W1002 for the same name stands down on it.
            .about(name, span),
        );
    }

    /// s165 (wolf-lang#366): the `read` parameters whose value this
    /// place carries when it is used in value position — the parameter
    /// itself, or a binding a lent value was moved into. A `Copy` place
    /// carries none: its use is a copy, an independent value.
    fn lent_of_place(&self, place: PlaceId, span: Span) -> Vec<(u32, Span)> {
        if self.places.is_copy(place) {
            return Vec::new();
        }
        // Only a value that can reach shared storage is an alias when
        // two paths hold it. A struct of scalars, or `int ! {none}`,
        // is inline words on every tier: its "second path" is a copy.
        if let Some(t) = self.expr_ty(span)
            && !self.may_share(t, 0)
        {
            return Vec::new();
        }
        let Base::Local(l) = self.places.get(place).base else {
            return Vec::new();
        };
        if self.lent_params.contains(&l) {
            return vec![(l, span)];
        }
        self.lent_holds
            .get(&l)
            .map(|m| m.iter().map(|(&p, &sp)| (p, sp)).collect())
            .unwrap_or_default()
    }

    /// s165 (wolf-lang#366): can a value of this type reach storage a
    /// second path would share — a `List`, `Map` or `Pool`, directly or
    /// through a field, payload, tuple element or row? An unknown type
    /// (a type parameter, a projection, anything this view cannot
    /// read) answers yes: a generic body is checked once for every
    /// instantiation, and `List[int]` is one of them. `shared`/`weak`
    /// cells are the sanctioned alias and answer no, as do the `Copy`
    /// kinds and `str` (an immutable view: two paths cannot write it).
    fn may_share(&self, t: Ty<'t>, depth: u32) -> bool {
        if depth > 16 {
            return true;
        }
        let sub = |id: TyId| Ty { table: t.table, id };
        match t.kind() {
            TyKind::List(_) | TyKind::Pool(_) | TyKind::Map(..) => true,
            TyKind::Error
            | TyKind::Never
            | TyKind::Unit
            | TyKind::Prim(_)
            | TyKind::Fn(..)
            | TyKind::Range(_)
            | TyKind::Handle(_)
            | TyKind::Ptr(_)
            | TyKind::TypeTy
            | TyKind::Chan(_)
            | TyKind::Mutex(_)
            | TyKind::TaskScope
            | TyKind::Proc(_)
            | TyKind::ExitReason
            | TyKind::Shared(_)
            | TyKind::Weak(_)
            | TyKind::RegionTy
            | TyKind::OpenTail => false,
            TyKind::Wrapping(i) | TyKind::Distinct(i) => self.may_share(sub(*i), depth + 1),
            TyKind::Tuple(es) => es.iter().any(|e| self.may_share(sub(*e), depth + 1)),
            TyKind::ErrUnion(ok, row) => {
                self.may_share(sub(*ok), depth + 1) || self.may_share(sub(*row), depth + 1)
            }
            TyKind::Row { tags, tail } => {
                tags.iter()
                    .flat_map(|(_, ps)| ps.iter())
                    .any(|p| self.may_share(sub(*p), depth + 1))
                    || tail.is_some_and(|tl| self.may_share(sub(tl), depth + 1))
            }
            TyKind::Nominal { module, name, args } => match self.sigs.get(*module as usize, name) {
                Some(ItemSig::Struct(_)) => match self.fields_of(t) {
                    Some(fs) => fs.into_iter().any(|(_, ft)| self.may_share(ft, depth + 1)),
                    None => true,
                },
                Some(ItemSig::Enum {
                    generics, variants, ..
                }) => variants.iter().flat_map(|v| v.payload.iter()).any(|&p| {
                    match self.sigs.table.kind(p) {
                        TyKind::Rigid(r) => match generics.iter().position(|g| g == r) {
                            Some(i) if i < args.len() => self.may_share(sub(args[i]), depth + 1),
                            _ => true,
                        },
                        _ if mentions_rigid(&self.sigs.table, p) => true,
                        _ => self.may_share(
                            Ty {
                                table: &self.sigs.table,
                                id: p,
                            },
                            depth + 1,
                        ),
                    }
                }),
                Some(ItemSig::Distinct { base, .. }) => self.may_share(
                    Ty {
                        table: &self.sigs.table,
                        id: *base,
                    },
                    depth + 1,
                ),
                _ => true,
            },
            _ => true,
        }
    }

    /// s227 (wolf-lang#660, `[mem.region.escape]`): can a value of this
    /// type name bytes a region owns that a callee holding it by ANY
    /// mode can go on naming after the call — bytes a read can share?
    /// A `str` can (its view is `Copy`, and `copy s` shares the bytes,
    /// ruling #35); so can a fn value (a closure's captures) and
    /// anything opaque (a type parameter, a trait object). A container
    /// or an aggregate can exactly when a part of it can. A scalar, a
    /// handle, a raw pointer (the raw tier answers for itself,
    /// `[mem.prov.region]`) and a channel (its payloads are demanded to
    /// outlive the sender's frame at the send, `[conc.chan.payload]`)
    /// cannot: a `List[byte]` read by a callee can only be COPIED, and
    /// the copy is a fresh allocation where the callee allocates.
    fn may_lend_bytes(&self, t: Ty<'t>, depth: u32) -> bool {
        if depth > 16 {
            return true;
        }
        let sub = |id: TyId| Ty { table: t.table, id };
        match t.kind() {
            TyKind::Prim(p) => matches!(p, Prim::Str),
            TyKind::Never
            | TyKind::Unit
            | TyKind::Range(_)
            | TyKind::Handle(_)
            | TyKind::Ptr(_)
            | TyKind::TypeTy
            | TyKind::Chan(_)
            | TyKind::TaskScope
            | TyKind::Proc(_)
            | TyKind::ExitReason
            | TyKind::RegionTy => false,
            TyKind::Wrapping(i) | TyKind::Distinct(i) => self.may_lend_bytes(sub(*i), depth + 1),
            TyKind::List(i)
            | TyKind::Pool(i)
            | TyKind::Mutex(i)
            | TyKind::Shared(i)
            | TyKind::Weak(i) => self.may_lend_bytes(sub(*i), depth + 1),
            TyKind::Map(k, v) => {
                self.may_lend_bytes(sub(*k), depth + 1) || self.may_lend_bytes(sub(*v), depth + 1)
            }
            TyKind::Tuple(es) => es.iter().any(|e| self.may_lend_bytes(sub(*e), depth + 1)),
            TyKind::ErrUnion(ok, row) => {
                self.may_lend_bytes(sub(*ok), depth + 1)
                    || self.may_lend_bytes(sub(*row), depth + 1)
            }
            TyKind::Row { tags, tail } => {
                tags.iter()
                    .flat_map(|(_, ps)| ps.iter())
                    .any(|p| self.may_lend_bytes(sub(*p), depth + 1))
                    || tail.is_some_and(|tl| self.may_lend_bytes(sub(tl), depth + 1))
            }
            TyKind::Nominal { module, name, args } => match self.sigs.get(*module as usize, name) {
                Some(ItemSig::Struct(_)) => match self.fields_of(t) {
                    Some(fs) => fs
                        .into_iter()
                        .any(|(_, ft)| self.may_lend_bytes(ft, depth + 1)),
                    None => true,
                },
                Some(ItemSig::Enum {
                    generics, variants, ..
                }) => variants.iter().flat_map(|v| v.payload.iter()).any(|&p| {
                    match self.sigs.table.kind(p) {
                        TyKind::Rigid(r) => match generics.iter().position(|g| g == r) {
                            Some(i) if i < args.len() => {
                                self.may_lend_bytes(sub(args[i]), depth + 1)
                            }
                            _ => true,
                        },
                        _ if mentions_rigid(&self.sigs.table, p) => true,
                        _ => self.may_lend_bytes(
                            Ty {
                                table: &self.sigs.table,
                                id: p,
                            },
                            depth + 1,
                        ),
                    }
                }),
                Some(ItemSig::Distinct { base, .. }) => self.may_lend_bytes(
                    Ty {
                        table: &self.sigs.table,
                        id: *base,
                    },
                    depth + 1,
                ),
                _ => true,
            },
            // A fn value, a type parameter, a trait object, an
            // unresolved type: unknown, so yes.
            _ => true,
        }
    }

    /// s255 (`[mem.region.outer-write]`): does a value of this type carry
    /// a fn value — a closure, whose captures this frame cannot see (it
    /// borrows them, `[type.fn.value]`), or a named fn read as a value?
    /// Such a value stored through a `mut` parameter keeps the parameter
    /// unclean by type: its pseudo-site does not ride a flat store.
    fn reaches_fn(&self, t: Ty<'t>, depth: u32) -> bool {
        if depth > 16 {
            return true;
        }
        let sub = |id: TyId| Ty { table: t.table, id };
        match t.kind() {
            TyKind::Fn(..) => true,
            TyKind::Wrapping(i)
            | TyKind::Distinct(i)
            | TyKind::List(i)
            | TyKind::Pool(i)
            | TyKind::Mutex(i)
            | TyKind::Shared(i)
            | TyKind::Weak(i) => self.reaches_fn(sub(*i), depth + 1),
            TyKind::Map(k, v) => {
                self.reaches_fn(sub(*k), depth + 1) || self.reaches_fn(sub(*v), depth + 1)
            }
            TyKind::Tuple(es) => es.iter().any(|e| self.reaches_fn(sub(*e), depth + 1)),
            TyKind::ErrUnion(ok, row) => {
                self.reaches_fn(sub(*ok), depth + 1) || self.reaches_fn(sub(*row), depth + 1)
            }
            TyKind::Nominal { .. } => match self.fields_of(t) {
                Some(fs) => fs.into_iter().any(|(_, ft)| self.reaches_fn(ft, depth + 1)),
                // An enum's payloads: as conservative as the bytes rule.
                None => self.may_lend_bytes(t, depth + 1),
            },
            _ => false,
        }
    }

    /// s270b (wolf-lang#948): does a COPY of a value of this type
    /// allocate — does it reach a `List`, a `Map`, a `Pool` or a cell
    /// (or a type this frame cannot see through: a parameter, an
    /// unresolved type)? The mirror of `wolf_wir`'s `copy_reaches_heap`,
    /// the predicate `deep_copy_in` asks before it copies anything: a
    /// scalar, a `str` (its copy shares the bytes, `[mem.tier0.move.3]`)
    /// and an aggregate of those are their own copy, and make none.
    fn copy_reaches_heap(&self, t: Ty<'t>, depth: u32) -> bool {
        if depth > 16 {
            return true;
        }
        let sub = |id: TyId| Ty { table: t.table, id };
        match t.kind() {
            TyKind::List(_)
            | TyKind::Map(..)
            | TyKind::Pool(_)
            | TyKind::Shared(_)
            | TyKind::Weak(_) => true,
            TyKind::Distinct(i) => self.copy_reaches_heap(sub(*i), depth + 1),
            TyKind::Tuple(es) => es
                .iter()
                .any(|e| self.copy_reaches_heap(sub(*e), depth + 1)),
            TyKind::ErrUnion(ok, row) => {
                self.copy_reaches_heap(sub(*ok), depth + 1)
                    || self.copy_reaches_heap(sub(*row), depth + 1)
            }
            TyKind::Row { tags, .. } => tags
                .iter()
                .flat_map(|(_, ps)| ps.iter())
                .any(|p| self.copy_reaches_heap(sub(*p), depth + 1)),
            TyKind::Nominal { module, name, args } => match self.sigs.get(*module as usize, name) {
                Some(ItemSig::Struct(_)) => match self.fields_of(t) {
                    Some(fs) => fs
                        .into_iter()
                        .any(|(_, ft)| self.copy_reaches_heap(ft, depth + 1)),
                    None => true,
                },
                Some(ItemSig::Enum {
                    generics, variants, ..
                }) => variants.iter().flat_map(|v| v.payload.iter()).any(|&p| {
                    match self.sigs.table.kind(p) {
                        TyKind::Rigid(r) => match generics.iter().position(|g| g == r) {
                            Some(i) if i < args.len() => {
                                self.copy_reaches_heap(sub(args[i]), depth + 1)
                            }
                            _ => true,
                        },
                        _ if mentions_rigid(&self.sigs.table, p) => true,
                        _ => self.copy_reaches_heap(
                            Ty {
                                table: &self.sigs.table,
                                id: p,
                            },
                            depth + 1,
                        ),
                    }
                }),
                Some(ItemSig::Distinct { base, .. }) => self.copy_reaches_heap(
                    Ty {
                        table: &self.sigs.table,
                        id: *base,
                    },
                    depth + 1,
                ),
                _ => false,
            },
            TyKind::Rigid(_) | TyKind::Var(_) | TyKind::Proj(..) => true,
            _ => false,
        }
    }

    /// s252 (wolf-lang#816, #801, #822, `[mem.region.scalar]`): does a
    /// value of this type reach no storage at all — a scalar (every
    /// integer type, `wrapping[T]`, the floats, `bool`, `char`, `byte`),
    /// unit, an adapter of one, or a tuple, struct, enum or row all of
    /// whose fields and payloads are such, transitively? Such a value is
    /// its own inline words on every machine: it is no allocation site,
    /// it names no region's storage, and nothing a callee builds can
    /// land in it. A `str`, a container, a fn value, a handle, a type
    /// parameter or anything unresolved answers no.
    fn scalar_only(&self, t: Ty<'t>, depth: u32) -> bool {
        if depth > 16 {
            return false;
        }
        let sub = |id: TyId| Ty { table: t.table, id };
        match t.kind() {
            TyKind::Unit | TyKind::Never | TyKind::Wrapping(_) => true,
            TyKind::Prim(p) => !matches!(p, Prim::Str),
            TyKind::Distinct(i) => self.scalar_only(sub(*i), depth + 1),
            TyKind::Tuple(es) => es.iter().all(|e| self.scalar_only(sub(*e), depth + 1)),
            TyKind::ErrUnion(ok, row) => {
                self.scalar_only(sub(*ok), depth + 1) && self.scalar_only(sub(*row), depth + 1)
            }
            TyKind::Row { tags, tail } => {
                tail.is_none()
                    && tags
                        .iter()
                        .flat_map(|(_, ps)| ps.iter())
                        .all(|p| self.scalar_only(sub(*p), depth + 1))
            }
            TyKind::Nominal { module, name, args } => match self.sigs.get(*module as usize, name) {
                Some(ItemSig::Struct(_)) => self.fields_of(t).is_some_and(|fs| {
                    fs.into_iter()
                        .all(|(_, ft)| self.scalar_only(ft, depth + 1))
                }),
                Some(ItemSig::Enum {
                    generics, variants, ..
                }) => variants.iter().flat_map(|v| v.payload.iter()).all(|&p| {
                    match self.sigs.table.kind(p) {
                        TyKind::Rigid(r) => match generics.iter().position(|g| g == r) {
                            Some(i) if i < args.len() => self.scalar_only(sub(args[i]), depth + 1),
                            _ => false,
                        },
                        _ if mentions_rigid(&self.sigs.table, p) => false,
                        _ => self.scalar_only(
                            Ty {
                                table: &self.sigs.table,
                                id: p,
                            },
                            depth + 1,
                        ),
                    }
                }),
                Some(ItemSig::Distinct { base, .. }) => self.scalar_only(
                    Ty {
                        table: &self.sigs.table,
                        id: *base,
                    },
                    depth + 1,
                ),
                _ => false,
            },
            _ => false,
        }
    }

    /// s252 (`[mem.region.scalar]`): a value of a scalar-only type
    /// carries no site and shares no bytes, whatever its expression
    /// passed through — the one rule behind the struct literal, the
    /// call result, the element read and the `copy` below. Only the
    /// region facts are dropped; a lend (`lent`), a borrow and a
    /// sending closure are not region content and ride as they were.
    fn scalar_strip(&self, ty: Option<Ty<'t>>, mut v: Val) -> Val {
        if (v.sites.is_empty() && v.views.is_empty() && v.reaches.is_empty())
            || !ty.is_some_and(|t| self.scalar_only(t, 0))
        {
            return v;
        }
        v.reaches.clear();
        v.sites.clear();
        v.views.clear();
        v.origin = None;
        v
    }

    /// s227 (wolf-lang#660, `[mem.tier0.move.3]`): a `copy` of a
    /// non-`Copy` value is a fresh allocation in the ambient region,
    /// and "a `str`'s bytes are immutable and the copy shares them" —
    /// at every depth. So the copy of a struct, list or map that
    /// reaches a `str` (or a fn value, or an opaque part) still names
    /// the bytes the original names: it SHARES the original's sites
    /// (`Val::views` — it is placed in the ambient region alone); a
    /// parameter's pseudo-site does not ride (s207).
    /// A value that reaches no shareable bytes — a `List[int]`, a
    /// struct of scalars — is independent, as before. Until this pin
    /// `in st { out = copy d }` handed `out` a `str` field in the
    /// region block `d` was built in: freed bytes on native and
    /// release. The same holds for the copy a plain index store makes
    /// (`xs[i] = d`, `[mem.region.edge.elem]`).
    fn ride_shared_bytes(&self, place: PlaceId, ty: Option<Ty<'t>>, out: &mut Val) {
        if !ty.map(|t| self.may_lend_bytes(t, 0)).unwrap_or(true) {
            return;
        }
        let named: Vec<SiteId> = self
            .sites_of_place(place)
            .into_iter()
            .map(|(s, _)| s)
            .chain(self.views_of_place(place))
            .collect();
        for s in named {
            if self.sites[s.0 as usize].kind.is_param() {
                continue;
            }
            if let Err(i) = out.views.binary_search(&s) {
                out.views.insert(i, s);
            }
        }
    }

    /// s227: the type of an argument expression — sema's record, or the
    /// binding's own type for a bare local (sema types a `mut` place
    /// through `place_type` and records nothing under its span).
    fn value_ty(&self, e: &'t GreenNode) -> Option<Ty<'t>> {
        if let Some(t) = self.expr_ty(e.span) {
            return Some(t);
        }
        match e.kind {
            SyntaxKind::ParenExpr => self.value_ty(ParenExpr::cast(e)?.expr()?),
            SyntaxKind::PathExpr => {
                let t = PathExpr::cast(e)?.ident()?;
                let local = self.lookup(&self.text(t.span))?;
                self.tys[local.0 as usize]
            }
            _ => None,
        }
    }

    /// s227: the sites a closure-holding argument's captures name. A
    /// closure's own value carries no site (its captures are borrowed
    /// places, s105), so a callee that keeps the fn value keeps a path
    /// to every captured place's bytes.
    fn captured_sites(&self, e: &'t GreenNode, val: Option<&Val>) -> Vec<SiteId> {
        let mut out: Vec<SiteId> = Vec::new();
        if let Some(v) = val {
            for &b in &v.borrowed {
                out.extend(self.sites_of_place(b).into_iter().map(|(s, _)| s));
                out.extend(self.views_of_place(b));
            }
        }
        let inner = match ParenExpr::cast(e) {
            Some(p) => p.expr().unwrap_or(e),
            None => e,
        };
        if inner.kind == SyntaxKind::PathExpr
            && let Some(t) = PathExpr::cast(inner).and_then(|p| p.ident())
            && let Some(local) = self.lookup(&self.text(t.span))
        {
            let borrowed: Vec<PlaceId> = self
                .loans
                .iter()
                .filter(|l| l.borrower == local)
                .map(|l| l.place)
                .collect();
            for b in borrowed {
                out.extend(self.sites_of_place(b).into_iter().map(|(s, _)| s));
                out.extend(self.views_of_place(b));
            }
        }
        out
    }

    /// s229 (wolf-lang#665, `[conc.chan.payload]`): can a callee that
    /// holds a value of this type SEND bytes through it — does the type
    /// reach a `channel[T]` whose payload can name bytes a region owns
    /// ([`Self::may_lend_bytes`]: a `str`, or a struct, tuple or enum
    /// reaching one)? A channel handle is a word, so it is reached
    /// through anything that can hold one: a struct or enum field, a
    /// tuple, a container, a `Mutex`, a channel of channels. A type
    /// parameter and a trait object are opaque — a bounded `S: Sink`
    /// may be a struct holding the channel — so they answer yes. A fn
    /// value answers by what it CAPTURED, which its type does not say
    /// (`Val::sends`); the type alone answers
    /// no. A `channel[int]` and every scalar payload answer no: a word
    /// crosses in the word.
    fn reaches_byte_channel(&self, t: Ty<'t>, depth: u32) -> bool {
        self.reaches_byte_channel_in(t, depth, &mut Vec::new())
    }

    /// The walk behind [`Self::reaches_byte_channel`]. `open` is the
    /// stack of nominal types being walked: a recursive type
    /// (`struct Node { kids: List[Node] }`) met again inside itself
    /// adds nothing its first unrolling does not already answer.
    fn reaches_byte_channel_in(
        &self,
        t: Ty<'t>,
        depth: u32,
        open: &mut Vec<(u32, String)>,
    ) -> bool {
        if depth > 16 {
            return true;
        }
        let sub = |id: TyId| Ty { table: t.table, id };
        match t.kind() {
            TyKind::Chan(i) => {
                self.may_lend_bytes(sub(*i), depth + 1)
                    || self.reaches_byte_channel_in(sub(*i), depth + 1, open)
            }
            TyKind::Prim(_)
            | TyKind::Never
            | TyKind::Unit
            | TyKind::Range(_)
            | TyKind::Handle(_)
            | TyKind::Ptr(_)
            | TyKind::TypeTy
            | TyKind::TaskScope
            | TyKind::Proc(_)
            | TyKind::ExitReason
            | TyKind::RegionTy
            | TyKind::Fn(..) => false,
            TyKind::Wrapping(i) | TyKind::Distinct(i) => {
                self.reaches_byte_channel_in(sub(*i), depth + 1, open)
            }
            TyKind::List(i)
            | TyKind::Pool(i)
            | TyKind::Mutex(i)
            | TyKind::Shared(i)
            | TyKind::Weak(i) => self.reaches_byte_channel_in(sub(*i), depth + 1, open),
            TyKind::Map(k, v) => {
                self.reaches_byte_channel_in(sub(*k), depth + 1, open)
                    || self.reaches_byte_channel_in(sub(*v), depth + 1, open)
            }
            TyKind::Tuple(es) => es
                .iter()
                .any(|e| self.reaches_byte_channel_in(sub(*e), depth + 1, open)),
            TyKind::ErrUnion(ok, row) => {
                self.reaches_byte_channel_in(sub(*ok), depth + 1, open)
                    || self.reaches_byte_channel_in(sub(*row), depth + 1, open)
            }
            TyKind::Row { tags, tail } => {
                tags.iter()
                    .flat_map(|(_, ps)| ps.iter())
                    .any(|p| self.reaches_byte_channel_in(sub(*p), depth + 1, open))
                    || tail.is_some_and(|tl| self.reaches_byte_channel_in(sub(tl), depth + 1, open))
            }
            TyKind::Nominal { module, name, args } => {
                let key = (*module, name.clone());
                if open.contains(&key) {
                    return false;
                }
                open.push(key);
                let found = self.nominal_reaches_byte_channel(t, *module, name, args, depth, open);
                open.pop();
                found
            }
            // A type parameter, a trait object, an unresolved type:
            // unknown, so yes.
            _ => true,
        }
    }

    /// A struct's fields, an enum's payloads or a distinct type's base
    /// ([`Self::reaches_byte_channel_in`]'s nominal arm).
    fn nominal_reaches_byte_channel(
        &self,
        t: Ty<'t>,
        module: u32,
        name: &str,
        args: &[TyId],
        depth: u32,
        open: &mut Vec<(u32, String)>,
    ) -> bool {
        let sub = |id: TyId| Ty { table: t.table, id };
        {
            match self.sigs.get(module as usize, name) {
                Some(ItemSig::Struct(_)) => match self.fields_of(t) {
                    Some(fs) => fs
                        .into_iter()
                        .any(|(_, ft)| self.reaches_byte_channel_in(ft, depth + 1, open)),
                    None => true,
                },
                Some(ItemSig::Enum {
                    generics, variants, ..
                }) => variants.iter().flat_map(|v| v.payload.iter()).any(|&p| {
                    match self.sigs.table.kind(p) {
                        TyKind::Rigid(r) => match generics.iter().position(|g| g == r) {
                            Some(i) if i < args.len() => {
                                self.reaches_byte_channel_in(sub(args[i]), depth + 1, open)
                            }
                            _ => true,
                        },
                        _ if mentions_rigid(&self.sigs.table, p) => true,
                        _ => self.reaches_byte_channel_in(
                            Ty {
                                table: &self.sigs.table,
                                id: p,
                            },
                            depth + 1,
                            open,
                        ),
                    }
                }),
                Some(ItemSig::Distinct { base, .. }) => self.reaches_byte_channel_in(
                    Ty {
                        table: &self.sigs.table,
                        id: *base,
                    },
                    depth + 1,
                    open,
                ),
                _ => true,
            }
        }
    }

    /// s229 (#665): does this captured place hand a closure a channel
    /// that can carry bytes — by its own type, or because it is itself
    /// a closure that captured one ([`Self::senders`])? Answers with
    /// the binding's name (what the diagnostic says was captured).
    fn capture_reaches_byte_channel(&self, place: PlaceId) -> Option<String> {
        let Base::Local(l) = self.places.get(place).base else {
            return None;
        };
        if let Some(name) = self.senders.get(&l) {
            return Some(name.clone());
        }
        if self.tys[l as usize].is_none_or(|t| self.reaches_byte_channel(t, 0)) {
            return Some(self.locals[l as usize].name.clone());
        }
        None
    }

    /// s229 (wolf-lang#678, `[conc.proc.arg]`): **a `spawn proc`
    /// argument outlives the spawning frame.** The proc is a domain
    /// that outlives its spawner by design, and a `str` crosses as its
    /// view (it is `Copy`: the "move" shares the bytes), so an argument
    /// that can name bytes a region owns is demanded exactly as a sent
    /// payload is: E1010 when its bytes live in a frame-local region.
    /// Until this pin nothing was asked, and `region pass { let s =
    /// "built {n}"; spawn proc child(s) }` left `child` reading the
    /// chunk the next region reused. A closure that captured a channel
    /// is refused as at any call ([`Self::refuse_sending_closure_handed`]).
    ///
    /// What this does NOT see is the other half of #678: a function
    /// that spawns with its PARAMETER and returns while the proc runs.
    /// A parameter's bytes outlive the frame, so the spawn is legal
    /// here, and whether the caller's region outlives the proc depends
    /// on a join this pass does not track.
    fn demand_spawn_arguments_outlive(&mut self, flows: &[ArgFlow<'t>], callee: &str) {
        if let Some(f) = flows.iter().find(|f| f.sink_capture.is_some()) {
            let sink = SentFlow {
                span: f.span,
                text: f.sink_capture.clone().unwrap_or_default(),
                captured: true,
                direct: false,
            };
            self.refuse_sending_closure_handed(&sink, callee);
            return;
        }
        for a in flows {
            if !a.lends || a.sites.is_empty() {
                continue;
            }
            let mut told = false;
            for &s in &a.sites {
                if self.sites[s.0 as usize].kind.is_param()
                    || self.already_conflicted(s)
                    || self.frozen_site.contains_key(&s)
                    || self.shared_site.contains(&s)
                {
                    continue;
                }
                let sr = self.sites[s.0 as usize].region;
                let Some(Binding::Local(rid)) = self.rt.binding(sr) else {
                    self.mark_escape(s, "passed to a proc");
                    continue;
                };
                self.conflicted = true;
                self.tainted_region[rid.0 as usize] = true;
                self.mark_escape(s, "outlives its region");
                if told {
                    continue;
                }
                told = true;
                let region = self.show_region(sr);
                let alloc = self.sites[s.0 as usize].span;
                let is_proc = self.is_proc_region(sr);
                let arg_text = self.text(a.span);
                let shown = if arg_text.len() <= 40 && !arg_text.contains('\n') {
                    format!("`{arg_text}`")
                } else {
                    "this argument".to_string()
                };
                let dies = if is_proc {
                    "the spawning proc's own region, which is freed when that proc exits"
                } else {
                    "which is freed with its scope"
                };
                let mut d = Diagnostic::error(
                    codes::E1010,
                    a.span,
                    format!(
                        "`{callee}` is spawned as a proc and may outlive this frame, and \
                         {shown}'s bytes live in {region}, {dies} — while the proc may still \
                         be reading them"
                    ),
                )
                .with_label(format!("this argument's bytes are in {region}"))
                .with_secondary(alloc, format!("allocated here, into {region}"));
                if let Some((name, intro)) = self.region_span(sr) {
                    d = d.with_secondary(
                        intro,
                        if is_proc {
                            format!(
                                "`{name}` is a `spawn proc` entry: a proc owns its regions and \
                                 they bulk-free at its exit ([conc.proc.kill])"
                            )
                        } else {
                            format!(
                                "region `{name}` is created here and freed with its scope — \
                                 everything in it is freed wholesale"
                            )
                        },
                    );
                }
                d = d.with_note(
                    "a `spawn proc` argument crosses into a domain that outlives the spawner \
                     [conc.proc.arg], and a `str` crosses as its view: the bytes stay where \
                     they were built, so they must outlive the frame that spawns \
                     [mem.region.escape]. Build the value where it outlives this frame — \
                     outside the region block — or spawn from a function that is handed the \
                     value as a parameter and joins the proc before it returns; a literal or \
                     a scalar argument owns no region storage.",
                );
                self.diags.push(d);
            }
        }
    }

    /// s233 (wolf-lang#678): whose bytes these sites are, as the
    /// must-join check reads them — a parameter's (by its pseudo-site,
    /// or a site placed in its region), the caller's region's, or a
    /// frame-local region's (the first such is the refusal's anchor).
    /// Static, frozen and `shared` data outlive every proc.
    fn proc_marks(
        &mut self,
        sites: &[SiteId],
    ) -> (
        BTreeSet<crate::procjoin::Mark>,
        Option<crate::procjoin::Hit>,
    ) {
        use crate::procjoin::{Hit, Mark};
        let mut marks: BTreeSet<Mark> = BTreeSet::new();
        let mut hit: Option<Hit> = None;
        for &s in sites {
            if let Some(&i) = self.param_index.get(&s) {
                marks.insert(Mark::Param(i));
                continue;
            }
            if self.frozen_site.contains_key(&s) || self.shared_site.contains(&s) {
                continue;
            }
            let sr = self.sites[s.0 as usize].region;
            match self.rt.binding(sr) {
                Some(Binding::Static) => {}
                Some(Binding::Caller) => {
                    marks.insert(Mark::Ambient);
                }
                Some(Binding::Local(_)) => {
                    if hit.is_none() && !self.already_conflicted(s) {
                        let region = self.show_region(sr);
                        let intro = self.region_span(sr);
                        let is_proc = self.is_proc_region(sr);
                        hit = Some(Hit {
                            region,
                            alloc: self.sites[s.0 as usize].span,
                            intro,
                            is_proc,
                        });
                    }
                }
                None => {
                    let pr = self.param_regions.clone();
                    match pr.iter().find(|(r, _)| self.rt.same(*r, sr)) {
                        Some(&(_, i)) => {
                            marks.insert(Mark::Param(i));
                        }
                        None => {
                            marks.insert(Mark::Ambient);
                        }
                    }
                }
            }
        }
        (marks, hit)
    }

    /// s233: the must-join check's record of the call's ambient region
    /// — the caller's (a mark), a frame-local one (a refusal's anchor),
    /// or static (nothing).
    fn proc_ambient(&mut self, at: Span) -> (bool, Option<crate::procjoin::Hit>) {
        let a = self.ambient();
        match self.rt.binding(a) {
            Some(Binding::Caller) => (true, None),
            Some(Binding::Local(_)) => {
                let region = self.show_region(a);
                let intro = self.region_span(a);
                let is_proc = self.is_proc_region(a);
                let alloc = intro.as_ref().map_or(at, |x| x.1);
                (
                    false,
                    Some(crate::procjoin::Hit {
                        region,
                        alloc,
                        intro,
                        is_proc,
                    }),
                )
            }
            _ => (false, None),
        }
    }

    /// s233: the NAME span and the text of the declared fn this path
    /// (`f`, or `m.f` through another module) names, when it names one
    /// and no local shadows it.
    fn fn_item_named(&self, e: &'t GreenNode) -> Option<(Span, String)> {
        match e.kind {
            SyntaxKind::PathExpr => {
                let t = PathExpr::cast(e)?.ident()?;
                let name = self.text(t.span);
                if self.lookup(&name).is_some() {
                    return None;
                }
                match self.sigs.get(self.module, &name)? {
                    ItemSig::Fn(f) => Some((f.name_span, name)),
                    _ => None,
                }
            }
            SyntaxKind::MemberExpr => {
                let m = MemberExpr::cast(e)?;
                let base = m.base()?;
                let member = m.member()?;
                if base.kind != SyntaxKind::PathExpr {
                    return None;
                }
                let bname = self.text(PathExpr::cast(base)?.ident()?.span);
                if self.lookup(&bname).is_some() {
                    return None;
                }
                let target = wolf_sema::module_bindings(self.pkg, self.module, self.file)
                    .into_iter()
                    .find(|(n, _)| *n == bname)
                    .map(|(_, m)| m)?;
                let mname = self.text(member.span);
                match self.sigs.get(target, &mname)? {
                    ItemSig::Fn(f) => Some((f.name_span, format!("{bname}.{mname}"))),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// s233: the parameter pseudo-sites a path names directly. A fn
    /// value read out of its binding is a `Copy` word that carries no
    /// view, so a parameter of fn type handed on is found by name.
    fn param_bytes_named(&self, e: &'t GreenNode) -> Vec<SiteId> {
        let Some(l) = self.path_local(e) else {
            return Vec::new();
        };
        self.shares
            .get(&l)
            .map(|m| {
                m.keys()
                    .copied()
                    .filter(|s| self.sites[s.0 as usize].kind == SiteKind::ParamBytes)
                    .collect()
            })
            .unwrap_or_default()
    }

    /// s233: is this argument a literal (or a scalar) — bytes nothing
    /// can free? Used where no pseudo-site can answer (a closure's
    /// parameters carry none).
    fn is_literal_arg(&self, e: &'t GreenNode) -> bool {
        let inner = match ParenExpr::cast(e) {
            Some(p) => p.expr().unwrap_or(e),
            None => e,
        };
        match inner.kind {
            SyntaxKind::LiteralExpr => true,
            SyntaxKind::StringExpr => {
                StringExpr::cast(inner).is_some_and(|d| d.interps().all(|i| i.expr().is_none()))
            }
            _ => !self
                .value_ty(inner)
                .is_none_or(|t| self.may_lend_bytes(t, 0)),
        }
    }

    /// s233: where an event lands in the statement stream — after
    /// every statement the current block holds so far.
    fn proc_event(&mut self, ev: crate::procjoin::Ev) {
        let b = self.cur.0;
        let i = self.blocks[b as usize].stmts.len() as u32;
        let frame = self.in_inner_frame().then_some(self.exit.0);
        self.procs.events.push((b, i, frame, ev));
    }

    /// s233: the local a path expression names, if any.
    fn path_local(&self, e: &'t GreenNode) -> Option<u32> {
        let inner = match ParenExpr::cast(e) {
            Some(p) => p.expr().unwrap_or(e),
            None => e,
        };
        if inner.kind != SyntaxKind::PathExpr {
            return None;
        }
        let t = PathExpr::cast(inner)?.ident()?;
        self.lookup(&self.text(t.span)).map(|l| l.0)
    }

    /// s233: inside a closure or a nested fn — a frame no summary
    /// names.
    fn in_inner_frame(&self) -> bool {
        self.exit != BlockId(1)
    }

    /// s233: record what a binding or an assignment tells the
    /// must-join check about `local`: it holds a spawned proc's handle,
    /// a copy of another local's handle or monitor, or a literal.
    fn proc_bind(&mut self, local: u32, init: &'t GreenNode, spawned: Option<u32>) {
        use crate::procjoin::Ev;
        let inner = match ParenExpr::cast(init) {
            Some(p) => p.expr().unwrap_or(init),
            None => init,
        };
        if inner.kind == SyntaxKind::SpawnExpr {
            if let Some(ob) = spawned {
                self.proc_event(Ev::Bind(local, ob));
            }
            return;
        }
        if let Some(src) = self.path_local(inner) {
            self.proc_event(Ev::Alias(local, src));
            return;
        }
        // `p.monitor()`: the channel the exit arrives on stands for the
        // proc.
        if inner.kind == SyntaxKind::CallExpr
            && let Some(d) = CallExpr::cast(inner)
            && let Some(callee) = d.callee()
            && callee.kind == SyntaxKind::MemberExpr
            && let Some(m) = MemberExpr::cast(callee)
            && let Some(member) = m.member()
            && self.text(member.span) == "monitor"
            && let Some(base) = m.base()
            && self
                .expr_ty(base.span)
                .is_some_and(|t| matches!(t.kind(), TyKind::Proc(_)))
            && let Some(src) = self.path_local(base)
        {
            self.proc_event(Ev::Alias(local, src));
            return;
        }
        if let Some(v) = self.literal_int(inner) {
            self.proc_event(Ev::Const(local, v));
        }
    }

    /// s233: an integer or `bool` literal's value (`-n` included).
    fn literal_int(&self, e: &'t GreenNode) -> Option<i128> {
        match e.kind {
            SyntaxKind::LiteralExpr => {
                let t = self.text(e.span);
                match t.as_str() {
                    "true" => Some(1),
                    "false" => Some(0),
                    _ => int_literal_value(&t).and_then(|v| i128::try_from(v).ok()),
                }
            }
            SyntaxKind::PrefixExpr => {
                let d = wolf_ast::PrefixExpr::cast(e)?;
                if d.op().map(|t| t.kind) != Some(SyntaxKind::Minus) {
                    return None;
                }
                self.literal_int(d.operand()?).map(|v| -v)
            }
            SyntaxKind::ParenExpr => self.literal_int(ParenExpr::cast(e)?.expr()?),
            _ => None,
        }
    }

    /// s233: an `if` condition the must-join check can read: `x <cmp>
    /// lit`, `lit <cmp> x`, `x` or `!x` for a `bool` local `x`.
    fn branch_cond(&self, e: &'t GreenNode) -> Option<(u32, crate::procjoin::Cmp, i128)> {
        use crate::procjoin::Cmp;
        let e = match ParenExpr::cast(e) {
            Some(p) => p.expr()?,
            None => e,
        };
        match e.kind {
            SyntaxKind::PathExpr => {
                let l = self.path_local(e)?;
                self.expr_ty(e.span)
                    .is_some_and(|t| matches!(t.kind(), TyKind::Prim(Prim::Bool)))
                    .then_some((l, Cmp::Eq, 1))
            }
            SyntaxKind::PrefixExpr => {
                let d = wolf_ast::PrefixExpr::cast(e)?;
                if d.op().map(|t| t.kind) != Some(SyntaxKind::Not) {
                    return None;
                }
                let (l, c, v) = self.branch_cond(d.operand()?)?;
                (c == Cmp::Eq && v == 1).then_some((l, Cmp::Eq, 0))
            }
            SyntaxKind::BinExpr => {
                let d = wolf_ast::BinExpr::cast(e)?;
                let cmp = match d.op().map(|t| t.kind)? {
                    SyntaxKind::EqEq => Cmp::Eq,
                    SyntaxKind::NotEq => Cmp::Ne,
                    SyntaxKind::Lt => Cmp::Lt,
                    SyntaxKind::LtEq => Cmp::Le,
                    SyntaxKind::Gt => Cmp::Gt,
                    SyntaxKind::GtEq => Cmp::Ge,
                    _ => return None,
                };
                let (lhs, rhs) = (d.lhs()?, d.rhs()?);
                if let (Some(l), Some(v)) = (self.path_local(lhs), self.literal_int(rhs)) {
                    return Some((l, cmp, v));
                }
                let flip = match cmp {
                    Cmp::Lt => Cmp::Gt,
                    Cmp::Le => Cmp::Ge,
                    Cmp::Gt => Cmp::Lt,
                    Cmp::Ge => Cmp::Le,
                    c => c,
                };
                let (l, v) = (self.path_local(rhs)?, self.literal_int(lhs)?);
                Some((l, flip, v))
            }
            _ => None,
        }
    }

    /// s229 (#665): find how this call's callee may send — a channel
    /// it is handed, the captures of a closure it is handed, the
    /// captures of the closure being called — and apply the rule
    /// ([`Self::demand_sent_through_call`]). `in_caller_region` is
    /// false for `spawn proc`, whose entry allocates in the proc's own
    /// region and never in the spawner's.
    fn demand_sent_by_callee(
        &mut self,
        flows: &[ArgFlow<'t>],
        callee_sink: Option<&SentFlow>,
        callee: &str,
        call: Span,
        in_caller_region: bool,
    ) {
        let handed = flows.iter().find_map(|f| {
            if let Some(c) = &f.sink_capture {
                Some(SentFlow {
                    span: f.span,
                    text: c.clone(),
                    captured: true,
                    direct: false,
                })
            } else if f.sink {
                Some(SentFlow {
                    span: f.span,
                    text: self.text(f.span),
                    captured: false,
                    direct: f.sink_direct,
                })
            } else {
                None
            }
        });
        match (handed, callee_sink) {
            (Some(h), _) if h.captured => self.refuse_sending_closure_handed(&h, callee),
            (Some(h), _) => {
                self.demand_sent_through_call(flows, &h, callee, call, in_caller_region)
            }
            (None, Some(c)) => {
                self.demand_sent_through_call(flows, c, callee, call, in_caller_region)
            }
            (None, None) => {}
        }
    }

    /// s229 (wolf-lang#665, `[mem.region.escape]`, `[conc.chan.payload]`):
    /// **what a call can send, it is taken to send.** A payload leaves
    /// the sending frame, so it must outlive it ("sent on a channel" is
    /// an arm of `[mem.region.escape]`), and the builtin `send` demands
    /// exactly that. A callee handed the channel sends too, and is
    /// refused nowhere: in the callee the payload is a parameter, whose
    /// bytes outlive the callee's frame, or a value it built in ITS
    /// caller's current region (D12), which the callee cannot name. So
    /// at a call whose callee is handed a channel that can carry bytes
    /// — through an argument, the receiver, or the captures of the
    /// closure being called (`sink`) — every argument that can name
    /// bytes a region owns is demanded as a sent payload is, and so is
    /// the call's own site in the current region (what the callee may
    /// build here and send). Read off the SIGNATURE, as s227's
    /// kept-argument rule is: a fn in another package, a generic and a
    /// trait method answer alike, and a callee that only reads is
    /// refused with one that sends.
    ///
    /// A channel is not a `mut` argument that shares bytes (s227): a
    /// handle is a word that copies anywhere, a channel is never freed
    /// and has no region, so there is no binding whose lifetime bounds
    /// the receiver's. The frame is the only bound there is — the one
    /// `[conc.chan.payload]` already uses.
    ///
    /// Until this pin `region pass { let s = "built {n}"; fwd(ch, s) }`
    /// — `fwd` one line around `ch.send(s)` — was accepted while the
    /// direct send was E1010: native and release handed the receiver
    /// the chunk the next region reused.
    fn demand_sent_through_call(
        &mut self,
        flows: &[ArgFlow<'t>],
        sink: &SentFlow,
        callee: &str,
        call: Span,
        in_caller_region: bool,
    ) {
        let mut reported = false;
        for a in flows {
            if !a.lends || a.sites.is_empty() {
                continue;
            }
            let mut told = false;
            for &s in &a.sites {
                if self.sites[s.0 as usize].kind.is_param()
                    || self.already_conflicted(s)
                    || self.frozen_site.contains_key(&s)
                    || self.shared_site.contains(&s)
                {
                    continue;
                }
                let sr = self.sites[s.0 as usize].region;
                let Some(Binding::Local(rid)) = self.rt.binding(sr) else {
                    // The bytes outlive this frame; the callee may
                    // still send them, so they are not this frame's to
                    // promote.
                    self.mark_escape(s, "sent");
                    continue;
                };
                self.conflicted = true;
                self.tainted_region[rid.0 as usize] = true;
                self.mark_escape(s, "outlives its region");
                if told {
                    continue;
                }
                told = true;
                reported = true;
                self.report_sent_argument(a, s, sr, sink, callee);
            }
        }
        if reported || !in_caller_region {
            return;
        }
        // What the callee builds, it builds in this frame's current
        // region (D12) — and may send. Nothing here names those bytes,
        // so the region itself must outlive the frame.
        let ambient = self.ambient();
        let Some(Binding::Local(rid)) = self.rt.binding(ambient) else {
            return;
        };
        self.conflicted = true;
        self.tainted_region[rid.0 as usize] = true;
        let region = self.show_region(ambient);
        let is_proc = self.is_proc_region(ambient);
        let headline = if is_proc {
            format!(
                "`{callee}` is handed `{}` and may send what it builds here: it would build it in \
                 {region}, the proc's own region, which is freed when the proc exits — before a \
                 receiver could ever use it",
                sink.text
            )
        } else {
            format!(
                "`{callee}` is handed `{}` and may send what it builds here: it would build it in \
                 {region}, which is freed before a receiver could ever use it",
                sink.text
            )
        };
        let mut d = Diagnostic::error(codes::E1010, call, headline)
            .with_label(format!(
                "a callee allocates in its caller's current region — here, {region}"
            ))
            .with_secondary(sink.span, sink.label(false));
        if let Some((name, intro)) = self.region_span(ambient) {
            d = d.with_secondary(
                intro,
                if is_proc {
                    format!(
                        "`{name}` is a `spawn proc` entry: a proc owns its regions and they \
                         bulk-free at its exit, so nothing built here outlives it \
                         ([conc.proc.kill])"
                    )
                } else {
                    format!(
                        "region `{name}` is created here and freed with its scope — everything \
                         in it is freed wholesale"
                    )
                },
            );
        }
        d = d.with_note(Self::sent_through_note(is_proc));
        self.diags.push(d);
    }

    /// s229 (#665): a closure that captured a channel carrying bytes
    /// is handed to a callee. The callee may call it with anything —
    /// bytes it built in a region block of its OWN, which no call site
    /// can see (`fn each(f: fn(str)) { region r { let t = …; f(t) } }`)
    /// — and a fn value's type says nothing of what it captured, so
    /// the callee cannot be asked to refuse. The refusal is here,
    /// where the capture is known: such a closure is called where it
    /// was made, or the channel is handed over by name.
    fn refuse_sending_closure_handed(&mut self, sink: &SentFlow, callee: &str) {
        self.conflicted = true;
        let d = Diagnostic::error(
            codes::E1010,
            sink.span,
            format!(
                "`{callee}` may call this closure with bytes that are freed before a receiver \
                 could ever use them: the closure captured `{}`, and what it is called with it \
                 may send",
                sink.text
            ),
        )
        .with_label(format!(
            "this closure captured `{}`, which reaches a channel that carries bytes",
            sink.text
        ))
        .with_note(
            "a closure that captured a channel sends what it is called with, and a callee handed \
             the closure may call it with bytes built in a region block of its own; a fn value's \
             type does not say what it captured, so the callee cannot be checked for it \
             [conc.chan.payload] [mem.region.escape]. Call the closure where it was made, or hand \
             the callee the channel itself — a channel argument is checked at every call that \
             passes it.",
        );
        self.diags.push(d);
    }

    /// s229 (#665): a closure that captured a channel carrying bytes
    /// leaves the frame that made it — returned, sent, stored into
    /// module state. From there it is a fn value whose type says
    /// nothing of the channel, called by code no check here can see.
    fn refuse_sending_closure_leaving(&mut self, val: &Val, span: Span, how: &'static str) {
        let Some(name) = &val.sends else { return };
        self.conflicted = true;
        let d = Diagnostic::error(
            codes::E1010,
            span,
            format!(
                "this closure captured `{name}`, which reaches a channel that carries bytes, and \
                 it is {how} here: whoever calls it next may hand it bytes that are freed before \
                 a receiver could ever use them"
            ),
        )
        .with_label(format!(
            "a closure that may send on `{name}` leaves its frame"
        ))
        .with_note(
            "a closure that captured a channel sends what it is called with, and a fn value's \
             type does not say what it captured — once it leaves the frame that made it, no call \
             of it can be checked [conc.chan.payload] [mem.region.escape]. Call the closure where \
             it was made, or hand over the channel itself and let the other side send: a channel \
             argument is checked at every call that passes it.",
        );
        self.diags.push(d);
    }

    /// s229 (#665): E1010 at an argument a callee may send.
    fn report_sent_argument(
        &mut self,
        a: &ArgFlow<'t>,
        site: SiteId,
        sr: RegionId,
        sink: &SentFlow,
        callee: &str,
    ) {
        let region = self.show_region(sr);
        let alloc = self.sites[site.0 as usize].span;
        let is_proc = self.is_proc_region(sr);
        let arg_text = self.text(a.span);
        let shown = if arg_text.len() <= 40 && !arg_text.contains('\n') {
            format!("`{arg_text}`")
        } else {
            "this argument".to_string()
        };
        let on = if sink.span == a.span {
            "the channel it reaches".to_string()
        } else {
            format!("`{}`", sink.text)
        };
        let headline = if is_proc {
            format!(
                "`{callee}` may send {shown} on {on}, and its bytes live in {region}, the proc's \
                 own region, which is freed when the proc exits — before a receiver could ever \
                 use them"
            )
        } else {
            format!(
                "`{callee}` may send {shown} on {on}, and its bytes live in {region}, which is \
                 freed before a receiver could ever use them"
            )
        };
        let mut d = Diagnostic::error(codes::E1010, a.span, headline)
            .with_label(format!("this argument's bytes are in {region}"))
            .with_secondary(sink.span, sink.label(true))
            .with_secondary(alloc, format!("allocated here, into {region}"));
        if let Some((name, intro)) = self.region_span(sr) {
            d = d.with_secondary(
                intro,
                if is_proc {
                    format!(
                        "`{name}` is a `spawn proc` entry: a proc owns its regions and they \
                         bulk-free at its exit, so nothing built here outlives it \
                         ([conc.proc.kill])"
                    )
                } else {
                    format!(
                        "region `{name}` is created here and freed with its scope — everything \
                         in it is freed wholesale"
                    )
                },
            );
        }
        d = d.with_note(Self::sent_through_note(is_proc));
        // The one edit that is sound AT the call: an interpolation
        // builds the bytes in the current region, and that helps
        // exactly when the current region outlives this frame (the
        // call sits under `in r { }` for a region handed in).
        let ambient = self.ambient();
        let ambient_outlives = !matches!(self.rt.binding(ambient), Some(Binding::Local(_)));
        if a.is_str
            && !a.owned
            && ambient_outlives
            && arg_text
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'.')
        {
            d = d.with_suggestion(Suggestion::new(
                "to hand the callee bytes built in the current region, which outlives this \
                 frame, materialize the string at the call"
                    .to_string(),
                vec![(a.span, format!("\"{{{arg_text}}}\""))],
                Applicability::Maybe,
            ));
        }
        self.diags.push(d);
    }

    /// s229 (#665): the note both sent-through-a-call diagnostics end on.
    fn sent_through_note(is_proc: bool) -> &'static str {
        if is_proc {
            "a call may send what it is handed: a callee given a channel can send any other \
             argument on it, or a value it builds in its caller's current region, and a payload \
             must outlive the frame that sends it [conc.chan.payload] [mem.region.escape]. A \
             proc's regions die with the proc ([conc.proc.kill] step 3): build the bytes in the \
             SPAWNER and pass them in as a parameter, and send them from the proc entry itself — \
             or send a payload that owns no region storage (a literal, an `int`, a `bool`)."
        } else {
            "a call may send what it is handed: a callee given a channel can send any other \
             argument on it, or a value it builds in its caller's current region, and a payload \
             must outlive the frame that sends it [conc.chan.payload] [mem.region.escape] — a \
             channel is never tied to a region, so its receiver may read after any region block \
             has closed. Make the call where the bytes outlive the frame: build the value and \
             make the call outside the region block, or hand the callee a scalar (`s.len`) \
             instead of the bytes."
        }
    }

    /// s227 (wolf-lang#660, `[mem.region.escape]`): **what a call can
    /// keep, it is taken to keep.** A callee may store one argument's
    /// bytes into another: `l.last = copy s` shares `s`'s bytes (ruling
    /// #35) and `(mut xs).push(s)` lends them (`[mem.region.edge.elem]`),
    /// and neither is refused in the callee, where both are parameters.
    /// So at the call every `mut` argument gains the sites of every
    /// other argument that can reach it — an owned (`take`/`mut`)
    /// argument's heap values, and any argument's shareable bytes when
    /// the `mut` argument's type can name such bytes — and a non-`Copy`
    /// result gains the `read` arguments' the same way (the `take`/`mut`
    /// ones already ride it). A builtin container method keeps exactly
    /// its `store` parameter, and its result is drawn from its receiver.
    ///
    /// Until this pin a `mut` argument gained ONE site, the call's own,
    /// minted in the ambient region. That pins it only while the
    /// ambient region is the shortest-lived one any argument lives in;
    /// `in r { f(mut outer, s) }` re-aims the ambient at `r` and the
    /// pin is gone, so `outer` kept `s`'s bytes past the region block
    /// that built them: freed bytes printed on native and release,
    /// stale ones on the checked machine, `region-fault` on lupin.
    fn flow_kept_arguments(
        &mut self,
        flows: &[ArgFlow<'t>],
        builtin: bool,
        callee: &str,
        call: Span,
        result: Option<(&mut Val, bool)>,
    ) {
        let ambient = self.ambient();
        for (ti, t) in flows.iter().enumerate() {
            for &(place, pty) in &t.muts {
                // s252 (`[mem.region.scalar]`): nor can a scalar-only one.
                if self.places.is_copy(place) || pty.is_some_and(|t| self.scalar_only(t, 0)) {
                    continue;
                }
                let Base::Local(l) = self.places.get(place).base else {
                    continue;
                };
                let holds_bytes = pty.map(|t| self.may_lend_bytes(t, 0)).unwrap_or(true);
                for (ai, a) in flows.iter().enumerate() {
                    if ai == ti || a.sites.is_empty() {
                        continue;
                    }
                    let reaches = (a.owned || (a.lends && holds_bytes)) && (!builtin || a.store);
                    if !reaches {
                        continue;
                    }
                    for &s in &a.sites {
                        if self.holds.get(&l).is_some_and(|m| m.contains_key(&s)) {
                            continue;
                        }
                        let entry = self.shares.entry(l).or_default();
                        if entry.contains_key(&s) {
                            continue;
                        }
                        entry.insert(s, a.span);
                        // A parameter's pseudo-site rides for the
                        // ambient-clean verdict alone (s255: `(mut
                        // ds).push(take d)` makes `ds` another
                        // parameter's keeper, which the verdict must
                        // see); its bytes outlive this frame and
                        // escape no region in it (s207's rule for
                        // `copy`), so it is never a kept flow to
                        // report.
                        if self.sites[s.0 as usize].kind.is_param() {
                            continue;
                        }
                        let arg_text = self.text(a.span);
                        let rebuild = a.is_str
                            && !a.owned
                            && !self.rt.same(self.sites[s.0 as usize].region, ambient)
                            && arg_text
                                .bytes()
                                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'.');
                        self.kept.insert(
                            (l, s),
                            KeptFlow {
                                callee: callee.to_string(),
                                arg: a.span,
                                arg_text,
                                target: t.span,
                                target_text: self.text(t.span),
                                rebuild,
                            },
                        );
                    }
                }
            }
        }
        if let Some((out, recv_only)) = result {
            for a in flows {
                // A builtin method's result is drawn from its receiver
                // alone (`m.pairs()`, `xs.pop()`, `m.remove(k)`).
                if !a.lends || (recv_only && !a.is_recv) {
                    continue;
                }
                for &s in &a.sites {
                    if self.sites[s.0 as usize].kind.is_param() {
                        continue;
                    }
                    if out.sites.binary_search(&s).is_ok() {
                        continue;
                    }
                    if let Err(i) = out.views.binary_search(&s) {
                        out.views.insert(i, s);
                    }
                }
            }
            if out.origin.is_none() && !out.views.is_empty() {
                out.origin = Some(call);
            }
        }
    }

    /// s165 (wolf-lang#366): E1014 through a rebinding. `var c = b` on
    /// a `read` parameter `b` moves nothing the caller gave up — `c` is
    /// the caller's value under a second name — so a write or a `take`
    /// through `c` is the write or the give-away E1014 already refuses
    /// on `b`. A whole reassignment of `c` replaces the binding and
    /// writes nothing of the caller's, so it stays legal (wolf-std's
    /// `var key0 = key` … `key0 = sum256(key0)` is that shape).
    fn check_lent_holder_write(
        &mut self,
        l: u32,
        place: PlaceId,
        span: Span,
        verb: &str,
        label: &str,
    ) {
        let whole = self.places.get(place).proj.is_empty();
        if whole && verb == "assigned" {
            return;
        }
        // A holder is this frame's own aggregate around the lent handle:
        // its fields are inline words on every tier. A write that
        // reaches its target through FIELD steps only replaces those
        // words — `r.pos = n`, `r.b = other` — and writes nothing of
        // the caller's; so does a `mut` lend of a `Copy` field. What
        // reaches the caller's storage is a step THROUGH a container
        // (`r.b[0] = …`), or a `mut`/`take` of anything that can still
        // reach the handle.
        let field_path = self
            .places
            .get(place)
            .proj
            .iter()
            .all(|p| matches!(p, Proj::Field(_)));
        if !whole
            && field_path
            && (matches!(verb, "assigned through" | "modified") || self.places.is_copy(place))
        {
            return;
        }
        if self.locals[l as usize].is_copy {
            return;
        }
        // A `mut` parameter that received a lent value was already
        // refused at the store (E1002): one root cause, one report.
        if self.locals[l as usize].param_mode == Some(Some(wolf_ast::ParamMode::Mut)) {
            return;
        }
        let Some((&p, &moved)) = self.lent_holds.get(&l).and_then(|m| m.iter().next()) else {
            return;
        };
        let holder = self.locals[l as usize].name.clone();
        let pname = self.locals[p as usize].name.clone();
        let decl = self.locals[p as usize].span;
        let shown = self.show_place_now(place);
        let label = if label == "write through a `read` parameter" {
            format!("a write to `{pname}`'s value, through `{holder}`")
        } else {
            format!("`take` gives away `{pname}`'s value, through `{holder}`")
        };
        self.diags.push(
            Diagnostic::error(
                codes::E1014,
                span,
                if whole {
                    format!(
                        "`{shown}` holds `{pname}`'s value, and `{pname}` is `read` for the whole \
                         call, so it cannot be {verb}"
                    )
                } else {
                    format!(
                        "`{shown}` reaches `{pname}`'s value through `{holder}`, and `{pname}` is \
                         `read` for the whole call, so it cannot be {verb}"
                    )
                },
            )
            .with_label(label)
            .with_secondary(
                moved,
                format!("`{pname}` is moved here, but the caller still holds it — `{holder}` is a second name for the caller's value"),
            )
            .with_secondary(
                decl,
                format!("`{pname}` is declared without a mode — that spells `read`, immutable for the call"),
            )
            .with_note(
                "moving a `read` parameter into another binding does not make it this \
                 function's own: the caller kept it [mem.tier0.mode.read]. Write `copy` at \
                 the move to get an independent value, or declare the parameter \
                 `mut` (to change the caller's value, spelled at call sites) or `take` (to \
                 consume it).",
            )
            .with_suggestion(Suggestion::new(
                "to get a value of this function's own, copy it at the move".to_string(),
                vec![(Span::new(moved.file, moved.lo, moved.lo), "copy ".to_string())],
                Applicability::Maybe,
            )),
        );
    }

    /// s165 (wolf-lang#366, `[mem.tier0.mode.read]`,
    /// `[mem.tier0.excl.1]`): a lent value leaving the activation —
    /// returned, sent, stored into module state or into a `mut`
    /// parameter, or handed to a `take` callee as part of a
    /// temporary. The caller still holds the value, so wherever it
    /// lands becomes a second live, writable path to it: E1002. Static
    /// only — no runtime cost; the fix (`copy`) is the one allocation
    /// the program then spells.
    fn refuse_lent_escape(&mut self, val: &Val, span: Span, how: &str) {
        for &(p, moved) in &val.lent {
            if !self.lent_escapes.insert((p, span)) {
                continue;
            }
            let pname = self.locals[p as usize].name.clone();
            let decl = self.locals[p as usize].span;
            let mut d = Diagnostic::error(
                codes::E1002,
                span,
                format!(
                    "`{pname}` is the caller's value, and it is {how} here while the caller \
                     still holds it"
                ),
            )
            .with_label(format!(
                "this would be a second live path to the value `{pname}` was lent"
            ));
            if moved != span {
                d = d.with_secondary(moved, format!("`{pname}`'s value is moved out here"));
            }
            d = d
                .with_secondary(
                    decl,
                    format!(
                        "`{pname}` is declared without a mode — that spells `read`: lent for \
                         the call, and still the caller's after it"
                    ),
                )
                .with_note(
                    "a `read` parameter is lent, never given [mem.tier0.mode.read]. Handing it \
                     on past the call would leave two places able to write one value, with no \
                     `shared` spelled anywhere [mem.tier0.excl.1]. Hand on an independent value \
                     with `copy`, or declare the parameter `take` so the caller gives it up \
                     (call sites then spell `take`).",
                )
                .with_suggestion(Suggestion::new(
                    "to hand on an independent value, copy it at the move".to_string(),
                    vec![(
                        Span::new(moved.file, moved.lo, moved.lo),
                        "copy ".to_string(),
                    )],
                    Applicability::Maybe,
                ));
            self.diags.push(d);
        }
    }

    /// `take` spelled on a `read` parameter at a call site — E1014's
    /// move-out sibling (s157, wolf-lang#60). `[mem.tier0.mode.read]`
    /// says a mode-less parameter is the caller's value, immutable
    /// for the whole call and still the caller's after it; handing it
    /// to a `take` callee ends that value where the caller cannot see
    /// it. E1014 already refuses the write; this refuses the give-away.
    fn check_read_param_take(&mut self, place: PlaceId, span: Span) {
        self.check_read_param_write(
            place,
            span,
            "taken from the caller",
            "`take` moves the caller's value out of a `read` parameter",
        );
    }

    /// A mutating use of a place the enclosing `for` iterates — E1013
    /// (s72, D40: `[mem.iter.excl]` — the loop holds a read claim on
    /// its container for the loop's whole extent). Returns whether it
    /// reported, so moves can recover as reads instead of cascading
    /// into the old E1001 reads-as-moves accident (#15).
    fn check_iter_claim(&mut self, place: PlaceId, span: Span, verb: &str) -> bool {
        let hit = self
            .iter_claims
            .iter()
            .rev()
            .find(|&&(claimed, _)| self.places.overlap(claimed, place))
            .copied();
        let Some((claimed, head)) = hit else {
            return false;
        };
        let shown = self.show_place_now(place);
        let container = self.show_place_now(claimed);
        self.diags.push(
            Diagnostic::error(
                codes::E1013,
                span,
                format!("`{shown}` is being iterated, so it cannot be {verb}"),
            )
            .with_label("the container changes under the loop")
            .with_secondary(
                head,
                format!("the `for` loop holds `{container}` from here, for its whole extent"),
            )
            .with_note(
                "iterating holds a read claim on the container for the loop's extent \
                 [mem.iter.excl]. Collect the changes into a second list and apply them \
                 after the loop — or use an index loop (`var i = 0` … `while i < xs.len`), \
                 whose condition re-reads the length every pass.",
            ),
        );
        true
    }

    /// Where the statement stream stands now.
    fn mark(&self) -> Mark {
        Mark {
            block: self.cur.0 as usize,
            stmt: self.blocks[self.cur.0 as usize].stmts.len(),
            blocks: self.blocks.len(),
        }
    }

    /// EG3 (eg03): every local a statement emitted since `from` may
    /// write — an `Init`, `Mutate` or `Move` of a place based on it, or
    /// a nested call's `mut`/`take` lend of one. Closure bodies are
    /// counted too (they do not run here, but counting them only
    /// refuses more). A write through a borrower is not a statement on
    /// the local; the proof's callers exclude loaned locals for that.
    fn locals_written_since(&self, from: Mark) -> Vec<u32> {
        let mut out: Vec<u32> = Vec::new();
        let mut note = |p: PlaceId| {
            if let Base::Local(l) = self.places.get(p).base
                && !out.contains(&l)
            {
                out.push(l);
            }
        };
        for (bi, block) in self.blocks.iter().enumerate() {
            let start = if bi == from.block {
                from.stmt
            } else if bi >= from.blocks {
                0
            } else {
                continue;
            };
            for st in block.stmts.iter().skip(start) {
                match st {
                    Stmt::Init { place, .. }
                    | Stmt::Mutate { place, .. }
                    | Stmt::Move { place, .. }
                    | Stmt::Uninit { place, .. } => note(*place),
                    Stmt::Call(c) => {
                        for &(p, _) in c.mut_args.iter().chain(c.take_args.iter()) {
                            note(p);
                        }
                    }
                    _ => {}
                }
            }
        }
        out.sort_unstable();
        out
    }

    /// s168 — the check that decides whether lending a container
    /// ELEMENT is sound.
    ///
    /// A `mut` argument is exclusive for the WHOLE call, and the rest
    /// of the argument list is evaluated inside that claim.
    ///
    /// s178 (#449) — and the extent is the argument evaluation and
    /// NOTHING ELSE. `[mem.tier0.excl.1]` reads "at every program
    /// point", so a claim an `if` or `match` arm made is not live at
    /// the join and a call after the join does not conflict with it.
    /// The first version of this walk took block INDEX order for
    /// program order: it admitted every block numbered above the
    /// call's. But [`Self::eval_if`] mints `then_block`, then `join`,
    /// and only then `else_block`, and [`Self::eval_match`] mints
    /// `join` before every arm — so the arms outrank the join they
    /// flow into, and the walk read backwards into arms that had
    /// already finished. It refused a program every release through
    /// 0.2.14 and lupin 0.1.38 run, at 12 sites in boreutils and 16 in
    /// lobo. The bound below is the fix: the mark carries the block
    /// COUNT, and only blocks minted since it are new. This catches a
    /// nested CALL that claims the same place —
    /// `f(mut xs[0], grow(mut xs))`.
    ///
    /// It is not a nicety. Measured before the check existed: the
    /// lowerer minted the element's address for the first argument,
    /// the nested call grew the list and freed the buffer under it,
    /// and the native lane wrote through the stale pointer and printed
    /// `1` where the checked machine printed `6` — a silent wrong
    /// answer with no diagnostic on either lane. The same shape over a
    /// spilled field (`f(mut r.a, g(mut r))`) loses the callee's write
    /// to the writeback instead, which is wrong more quietly still.
    ///
    /// s186 (wolf-lang#476, ruled 2026-09-30 as "two-phase reads",
    /// `[mem.tier0.excl.4]`) — a later argument may READ the claimed
    /// place (the claim takes effect at call entry, and every such
    /// read ends before it), but a WRITE or a MOVE of it inside a later
    /// argument is E1002: `bump(mut a, { a = 5; 1 })` printed `6` on
    /// the checked machine and `2` on native through 0.2.19. Every store
    /// and move this argument emitted is compared now, outside closure
    /// bodies (which do not run where they are written); the argument's
    /// OWN top-level place and what it put on the call surface are
    /// [`crate::excl`]'s.
    ///
    /// s192 (wolf-lang#487) — `arg_muts` includes a `mut` receiver's
    /// claims, because the receiver is the first argument:
    /// `(mut xs).push({ xs = [9]; 5 })` is the twin of the block write
    /// above and printed `1 9` on every lane through 0.2.19.
    ///
    /// wolf-lang#1275 (`[mem.tier0.mode.read]`, decided 2026-12-09) — a
    /// non-`Copy` place passed `read` is lent from the moment its argument
    /// is evaluated, so `arg_reads`, the `read` lends of the arguments
    /// before this one (a receiver's first), forbid the same accesses:
    /// `f(g[0], { (mut g[0]).push(5); 0 })` ran on every compiling machine
    /// through 0.2.46, the callee seeing the list as the later argument
    /// left it. A read of the place stays legal, as beside a `mut` claim.
    /// A place both claimed and lent is reported once, as claimed.
    ///
    /// `[mem.model.order]`: a `defer` or `errdefer` of a scope around the
    /// call (`arg_depth`, the scope depth when this argument began) is not
    /// the argument's. A `?`, `return`, `break` or `continue` in the
    /// argument lowers it on its exit edge, but it runs after control has
    /// left the call, which is never entered on that edge: no earlier
    /// lend or claim reached a callee. So
    /// `defer release(mut r)` then `read_loaded(r, parse(s)?)` is clean.
    /// A cleanup of a scope inside the argument still runs inside it and
    /// is checked like any statement the argument emits.
    fn check_nested_claims_after_lends(
        &mut self,
        from: Mark,
        arg_depth: usize,
        arg_muts: &[(PlaceId, Span)],
        arg_reads: &[(PlaceId, Span)],
        own: &[Span],
    ) {
        if arg_muts.is_empty() && arg_reads.is_empty() {
            return;
        }
        // The earlier argument `p` meets, and whether it claimed `mut`.
        let lend_of = |this: &Self, p: PlaceId| {
            arg_muts
                .iter()
                .find(|&&(m, _)| this.places.overlap(m, p))
                .map(|&(m, s)| (m, s, true))
                .or_else(|| {
                    arg_reads
                        .iter()
                        .find(|&&(m, _)| this.places.overlap(m, p))
                        .map(|&(m, s)| (m, s, false))
                })
        };
        let mut hits: Vec<(PlaceId, Span, bool, PlaceId, Span, &'static str)> = Vec::new();
        let mut accesses: Vec<(PlaceId, Span, &'static str)> = Vec::new();
        for (bi, block) in self.blocks.iter().enumerate() {
            // s178 (#449): the extent is what THIS argument emitted,
            // and nothing else. A block that already existed when the
            // mark was taken cannot hold a statement this argument
            // emitted — except the mark's own block, from the mark's
            // statement on. Everything the argument lowered lives
            // either there or in a block minted since.
            let start = if bi == from.block {
                from.stmt
            } else if bi >= from.blocks {
                0
            } else {
                continue;
            };
            for (si, st) in block.stmts.iter().enumerate().skip(start) {
                if self
                    .cleanup_stmts
                    .get(&(bi, si))
                    .is_some_and(|&scope| scope < arg_depth)
                {
                    continue;
                }
                let deferred = self.deferred_stmts.contains(&(bi, si));
                match st {
                    Stmt::Call(c) => {
                        let claims = c
                            .mut_args
                            .iter()
                            .map(|&(p, s)| (p, s, "goes `mut`"))
                            .chain(c.take_args.iter().map(|&(p, s)| (p, s, "moves away")));
                        for (p, s, word) in claims {
                            if let Some((m, mspan, claimed)) = lend_of(self, p) {
                                hits.push((m, mspan, claimed, p, s, word));
                            }
                        }
                    }
                    _ if deferred => {}
                    Stmt::Move { place, span } => accesses.push((*place, *span, "moves away")),
                    Stmt::Init { place, span } | Stmt::Mutate { place, span } => {
                        accesses.push((*place, *span, "is written"))
                    }
                    _ => {}
                }
            }
        }
        // One report per access site: a nested claim above already
        // covers its own span (a `take` argument is also a `Move`), and
        // the argument's own place is answered elsewhere.
        let mut seen: std::collections::HashSet<Span> = hits.iter().map(|h| h.4).collect();
        seen.extend(own.iter().copied());
        let mut found: Vec<(PlaceId, Span, bool, PlaceId, Span, &'static str)> = Vec::new();
        for (p, s, word) in accesses {
            if seen.contains(&s) {
                continue;
            }
            if let Some((m, mspan, claimed)) = lend_of(self, p) {
                seen.insert(s);
                found.push((m, mspan, claimed, p, s, word));
            }
        }
        for (m, mspan, claimed, p, s, word) in found {
            let (a, b) = (self.show_place_now(m), self.show_place_now(p));
            let receiver = self.receiver_claims.contains(&mspan);
            let relation = if m == p {
                "the same place twice is never disjoint.".to_string()
            } else if self.places.spelled_prefix(m, p) || self.places.spelled_prefix(p, m) {
                format!("`{a}` and `{b}` are a path and its prefix [mem.model.path.disjoint].")
            } else if self.places.covers(m, p) || self.places.covers(p, m) {
                elements_one_place(&a, &b)
            } else {
                format!("`{a}` and `{b}` can reach the same memory.")
            };
            if !claimed {
                self.diags.push(
                    Diagnostic::error(
                        codes::E1002,
                        s,
                        format!("`{b}` {word} while `{a}` is lent to the call being evaluated"),
                    )
                    .with_label("an access inside the outer call's lend")
                    .with_secondary(mspan, lent_here(&a, receiver))
                    .with_note(format!(
                        "{relation} A `read` argument is lent from the moment it is evaluated, \
                         so a later argument may read the place but may not write or move it: \
                         the callee reads the value it was given for the whole call \
                         [mem.tier0.mode.read].{} Make the change before the call.",
                        receiver_lend_is_first(receiver)
                    )),
                );
                continue;
            }
            self.diags.push(
                Diagnostic::error(
                    codes::E1002,
                    s,
                    format!("`{b}` {word} while `{a}` is lent `mut` to the call being evaluated"),
                )
                .with_label("an access inside the outer call's `mut` claim")
                .with_secondary(mspan, claimed_here(&a, receiver))
                .with_note(format!(
                    "{relation} A later argument may read a place an earlier `mut` argument \
                     claims, but it may not write or move it: the callee receives the place \
                     exclusively [mem.tier0.excl.4].{} Make the change before the call.",
                    receiver_is_first(receiver)
                )),
            );
        }
        for (m, mspan, claimed, p, s, word) in hits {
            let (a, b) = (self.show_place_now(m), self.show_place_now(p));
            let receiver = self.receiver_claims.contains(&mspan);
            let relation = if m == p {
                "the same place twice is never disjoint.".to_string()
            } else if self.places.spelled_prefix(m, p) {
                format!("`{a}` and `{b}` are a path and its prefix [mem.model.path.disjoint].")
            } else if self.places.covers(m, p) || self.places.covers(p, m) {
                elements_one_place(&a, &b)
            } else {
                format!("`{a}` and `{b}` can reach the same memory.")
            };
            if !claimed {
                self.diags.push(
                    Diagnostic::error(
                        codes::E1002,
                        s,
                        format!("`{b}` {word} in a call evaluated while `{a}` is lent to the call"),
                    )
                    .with_label("a claim inside the outer call's lend")
                    .with_secondary(mspan, lent_here(&a, receiver))
                    .with_note(format!(
                        "{relation} A `read` argument is lent from the moment it is evaluated, \
                         and the arguments after it are evaluated inside that lend \
                         [mem.tier0.excl.4].{} Evaluate the inner call into a local BEFORE the \
                         outer one.",
                        receiver_lend_is_first(receiver)
                    )),
                );
                continue;
            }
            self.diags.push(
                Diagnostic::error(
                    codes::E1002,
                    s,
                    format!("`{b}` {word} in a call evaluated while `{a}` is lent `mut`"),
                )
                .with_label("a second claim inside the outer call's extent")
                .with_secondary(mspan, claimed_here(&a, receiver))
                .with_note(format!(
                    "{relation} A `mut` argument is exclusive for the whole call, and the \
                     arguments after it are evaluated inside that claim [mem.tier0.excl].{} \
                     Evaluate the inner call into a local BEFORE the outer one.",
                    receiver_is_first(receiver)
                )),
            );
        }
    }

    // ---------------------------------------------------- places ----

    /// Struct field types of a place type, for sibling interning and
    /// member typing.
    fn fields_of(&self, t: Ty<'t>) -> Option<Vec<(String, Ty<'t>)>> {
        match t.kind() {
            TyKind::Nominal { module, name, args } => {
                match self.sigs.get(*module as usize, name)? {
                    ItemSig::Struct(ss) => {
                        // s94: an applied generic struct's fields answer
                        // with the ARGUMENT type where the declaration
                        // wrote the bare parameter (`v: T` under `Box[
                        // List[int]]` is the List — region content the
                        // walks must see, copyness the moves must see).
                        // A field mentioning a parameter inside a
                        // compound type would need interning this
                        // immutable view cannot do: the whole struct
                        // answers `None`, and the member walk's own
                        // refusal names the place. A bare generic use
                        // (arity mismatch) also answers `None`.
                        if ss.generic && args.len() != ss.generics.len() {
                            return None;
                        }
                        let mut out = Vec::with_capacity(ss.fields.len());
                        for f in &ss.fields {
                            let fty = match self.sigs.table.kind(f.ty) {
                                TyKind::Rigid(r) => {
                                    let i = ss.generics.iter().position(|g| g == r)?;
                                    Ty {
                                        table: t.table,
                                        id: args[i],
                                    }
                                }
                                _ if mentions_rigid(&self.sigs.table, f.ty) => return None,
                                _ => Ty {
                                    table: &self.sigs.table,
                                    id: f.ty,
                                },
                            };
                            out.push((f.name.clone(), fty));
                        }
                        Some(out)
                    }
                    _ => None,
                }
            }
            TyKind::Tuple(elems) => Some(
                elems
                    .iter()
                    .enumerate()
                    .map(|(i, id)| {
                        (
                            i.to_string(),
                            Ty {
                                table: t.table,
                                id: *id,
                            },
                        )
                    })
                    .collect(),
            ),
            _ => None,
        }
    }

    /// s213 (wolf-lang#579): `base.member` where `base` names an
    /// imported module (no local shadows it) and `member` one of its
    /// module items — the (module, item) pair.
    fn qualified_item(
        &self,
        base: &'t GreenNode,
        member: &wolf_ast::GreenToken,
    ) -> Option<(usize, String)> {
        if base.kind != SyntaxKind::PathExpr {
            return None;
        }
        let bname = self.text(PathExpr::cast(base)?.ident()?.span);
        if self.lookup(&bname).is_some() {
            return None;
        }
        let target = wolf_sema::module_bindings(self.pkg, self.module, self.file)
            .into_iter()
            .find(|(n, _)| *n == bname)
            .map(|(_, m)| m)?;
        let mname = self.text(member.span);
        matches!(self.sigs.get(target, &mname), Some(ItemSig::Global(_))).then_some((target, mname))
    }

    /// A module item's place: `name` in `module` (this module's bare
    /// name, or the module a qualified `m.X` names — s213).
    fn global_place(
        &mut self,
        module: usize,
        name: String,
        e: &'t GreenNode,
    ) -> Option<(PlaceId, Option<Ty<'t>>)> {
        let Some(ItemSig::Global(g)) = self.sigs.get(module, &name) else {
            return None;
        };
        // kw09 (`[mem.static.2]`, K11 = A): every read and
        // write of a module `var` is raw-tier — it is
        // shared by every task, and the safe tier's
        // data-race freedom does not reach it. One report
        // per site (a place is resolved more than once).
        if g.kind == wolf_sema::GlobalKind::Var
            && !self.in_unsafe()
            && self.static_sites.insert((e.span.lo, e.span.hi))
        {
            self.diags.push(
                Diagnostic::error(
                    codes::E1301,
                    e.span,
                    format!(
                        "the module `var` `{name}` is read or written only in an `unsafe` block"
                    ),
                )
                .with_label("module state in safe code")
                .with_note(
                    "a module `var` is shared by every task, and the safe tier's \
                         data-race freedom does not reach it ([mem.static.2]). Access it \
                         inside `unsafe { }` and state what keeps it race-free — one \
                         thread, or a lock you hold — in a `# Safety:` comment; a module \
                         `let` or `const` reads freely.",
                ),
            );
        }
        let ty = g.ty.map(|id| Ty {
            table: &self.sigs.table,
            id,
        });
        let place = Place {
            base: Base::Global(module as u32, name),
            proj: Vec::new(),
        };
        let copy = ty.map(|t| is_copy(self.sigs, t, 0)).unwrap_or(false);
        Some((self.places.intern(place, copy), ty))
    }

    /// Resolve an expression to a place, if it names one. Interns the
    /// place *and its field siblings at every projection step*, so the
    /// move analysis can expand partial re-initializations over the
    /// interned universe.
    fn as_place(&mut self, e: &'t GreenNode) -> Option<(PlaceId, Option<Ty<'t>>)> {
        match e.kind {
            SyntaxKind::ParenExpr => {
                let inner = ParenExpr::cast(e)?.expr()?;
                self.as_place(inner)
            }
            SyntaxKind::PathExpr => {
                let t = PathExpr::cast(e)?.ident()?;
                let name = self.text(t.span);
                if let Some(local) = self.lookup(&name) {
                    let ty = self.tys[local.0 as usize];
                    let place = Place {
                        base: Base::Local(local.0),
                        proj: Vec::new(),
                    };
                    let copy = ty.map(|t| is_copy(self.sigs, t, 0)).unwrap_or(false);
                    return Some((self.places.intern(place, copy), ty));
                }
                // A module-level `let`/`var`/`const` item: a place for
                // mode agreement and same-call exclusivity; moves are
                // not tracked on module state (later campaign).
                self.global_place(self.module, name, e)
            }
            SyntaxKind::MemberExpr => {
                let m = MemberExpr::cast(e)?;
                let base = m.base()?;
                let member = m.member()?;
                // s213 (wolf-lang#579): `m.X`, another module's item read
                // through its module's name, is that item's place — the
                // ring a `var` needs and exclusivity reach it as they
                // reach the bare name in its own module.
                if let Some((target, mname)) = self.qualified_item(base, member) {
                    return self.global_place(target, mname, e);
                }
                let (base_id, base_ty) = self.as_place(base)?;
                let fname = self.text(member.span);
                let base_place = self.places.get(base_id).clone();
                // Intern every sibling field at this step (typed), so
                // whole-value moves can expand into per-field residue.
                let mut field_ty = None;
                if let Some(bt) = base_ty
                    && let Some(fields) = self.fields_of(bt)
                {
                    for (name, fty) in &fields {
                        let mut proj = base_place.proj.clone();
                        proj.push(Proj::Field(name.clone()));
                        let sibling = Place {
                            base: base_place.base.clone(),
                            proj,
                        };
                        self.places.intern(sibling, is_copy(self.sigs, *fty, 0));
                        if *name == fname {
                            field_ty = Some(*fty);
                        }
                    }
                }
                let mut proj = base_place.proj;
                proj.push(Proj::Field(fname));
                let place = Place {
                    base: base_place.base,
                    proj,
                };
                // Builtin members (`xs.len`) are not in `fields_of`;
                // the checker's recorded type answers for them, so a
                // copy read never masquerades as a move (#6).
                let field_ty = field_ty.or_else(|| self.expr_ty(e.span));
                let copy = field_ty.map(|t| is_copy(self.sigs, t, 0)).unwrap_or(false);
                Some((self.places.intern(place, copy), field_ty))
            }
            // s21 — container element access: `pool[h]` / `xs[i]`.
            // The container is the place base ([mem.shared.handle.3]);
            // every element is one `Opaque` place. Index operands
            // evaluate here (left-to-right law) and the access emits
            // its check: a generational `handle-check` on pools (trap
            // `stale-handle`, X5) or a bounds `checked-op` on lists
            // (trap `bounds`, D25). A refusal inside the index returns
            // `None`; the caller's value fallback re-raises it.
            SyntaxKind::BracketApply => {
                let b = wolf_ast::BracketApply::cast(e)?;
                let recv = b.callee()?;
                let (base_id, base_ty) = self.as_place(recv)?;
                let container = base_ty.map(|t| t.kind().clone());
                if !matches!(
                    container,
                    Some(TyKind::Pool(_) | TyKind::List(_) | TyKind::Map(..))
                ) {
                    return None; // not a container place (s17 surface)
                }
                // s227 (#660): the index's own value is kept for the
                // one position that KEEPS it — a `Map` store's key
                // (`lower_assign`).
                let mut index = Val::none();
                for a in b.args().into_iter().flat_map(|l| l.args()) {
                    if let Some(v) = wolf_ast::Arg::value(a)
                        && wolf_ast::is_expr_kind(v.kind)
                    {
                        match self.eval_value(v) {
                            Ok(val) => index.merge(val),
                            Err(_) => return None,
                        }
                    }
                }
                self.last_index = index;
                let base_place = self.places.get(base_id).clone();
                let mut proj = base_place.proj;
                proj.push(self.elem_step(b, base_ty));
                let place = Place {
                    base: base_place.base,
                    proj,
                };
                let elem_ty = self.expr_ty(e.span);
                // s152: `m[k]` READS as `V ! {none}` — a fresh value
                // answered by the lookup, so the place copies exactly
                // when `V` does (an `int`-valued map is read twice
                // without a move); the union wrapper is the row, not
                // storage.
                //
                // s157 (#313): every container reads its element type
                // off the CONTAINER, never off the access's own span.
                // An access in TARGET position (`xs[i] = v`) is a
                // place, not a typed expression, so sema records
                // nothing under its span and `expr_ty` answers
                // `None` — which used to read as "not copy". The
                // element place is interned once and memoized by
                // shape, so that one wrong bit outlived the access:
                // every later read of any element of that list became
                // a MOVE, and the collapsed `Opaque` projection
                // spread it over the whole container. `visited[0] = 1`
                // before a loop that reads `visited[c + 1]` was the
                // thirteen-line witness.
                let copy = match (&container, base_ty) {
                    (Some(TyKind::Map(_, v)), Some(bt)) => is_copy(
                        self.sigs,
                        Ty {
                            table: bt.table,
                            id: *v,
                        },
                        0,
                    ),
                    (Some(TyKind::List(el) | TyKind::Pool(el)), Some(bt)) => is_copy(
                        self.sigs,
                        Ty {
                            table: bt.table,
                            id: *el,
                        },
                        0,
                    ),
                    _ => elem_ty.map(|t| is_copy(self.sigs, t, 0)).unwrap_or(false),
                };
                let pid = self.places.intern(place, copy);
                match container {
                    Some(TyKind::Pool(_)) => {
                        self.push(Stmt::HandleCheck {
                            place: pid,
                            span: e.span,
                        });
                        self.blocks[self.cur.0 as usize].trap = true;
                    }
                    // s152 (`[mem.map.absent]`): a `Map` index never
                    // traps — an absent key is the `none` row on the
                    // read and an insert on the write.
                    Some(TyKind::Map(..)) => {}
                    _ => {
                        self.push(Stmt::CheckedOp { span: e.span });
                        self.blocks[self.cur.0 as usize].trap = true;
                    }
                }
                Some((pid, elem_ty))
            }
            _ => None,
        }
    }

    /// The callee-side view-set footprint (`[mem.tier0.excl.3]`,
    /// E1008): inside `fn m(mut self.{x, y})`, every touch of `self`
    /// must stay inside the view.
    fn check_view(&mut self, place: PlaceId, span: Span) {
        let Some((self_local, fields, decl)) = self.view.clone() else {
            return;
        };
        let p = self.places.get(place);
        if p.base != Base::Local(self_local.0) {
            return;
        }
        let outside = match p.proj.first() {
            None => true, // `self` whole
            Some(Proj::Field(f)) => !fields.contains(f),
            Some(Proj::Lit(_) | Proj::Sym(_) | Proj::Off(..) | Proj::Opaque) => true,
        };
        if outside {
            let shown = self.show_place_now(place);
            let view = fields.join(", ");
            self.diags.push(
                Diagnostic::error(
                    codes::E1008,
                    span,
                    format!(
                        "this method declares a view of `self.{{{view}}}`, but touches `{shown}`"
                    ),
                )
                .with_label("outside the declared view")
                .with_secondary(decl, "the view set is declared here")
                .with_note(
                    "callers rely on the view: they may use the other fields while this \
                     method runs. Add the field to the view set, or take plain `mut self`.",
                ),
            );
        }
    }

    fn show_place_now(&self, id: PlaceId) -> String {
        let place = self.places.get(id);
        let mut out = match &place.base {
            Base::Local(l) => self.locals[*l as usize].name.clone(),
            Base::Global(_, name) => name.clone(),
        };
        for step in &place.proj {
            match step {
                Proj::Field(f) => {
                    out.push('.');
                    out.push_str(f);
                }
                Proj::Lit(k) => out.push_str(&format!("[{k}]")),
                Proj::Sym(l) => out.push_str(&format!("[{}]", self.locals[*l as usize].name)),
                Proj::Off(l, k) => {
                    out.push_str(&format!("[{} + {k}]", self.locals[*l as usize].name))
                }
                Proj::Opaque => out.push_str("[_]"),
            }
        }
        out
    }

    /// `[mem.model.place.elem]`: the step an index mints. A literal
    /// whose kind the container's key type takes (an integer on a
    /// `List` or an integer-keyed `Map`; a plain string, `bool` or
    /// `char` literal on a `Map` keyed by that type) is a `Lit`, by
    /// value; a plain local of any `Copy` type — an integer index, a
    /// `str`/`char`/`bool` key, a `Pool` handle — is a `Sym` (R3's
    /// spelling, eg01b: the maintainer's ruling widened R1/R3 from
    /// integer locals to `Copy` ones); everything else — an
    /// expression, an escaped or interpolated string, a signed literal,
    /// a local whose type is not `Copy` — is `Opaque`, one place with
    /// every index (item 2, the default). EG3 (eg03): on a `List`, a
    /// plain `int` local plus a positive integer literal (`xs[i + 1]`)
    /// is an `Off`, R1's spelling; any other sum, a difference, a zero
    /// offset and a parenthesized index stay `Opaque`.
    fn elem_step(&self, b: wolf_ast::BracketApply<'t>, container: Option<Ty<'t>>) -> Proj {
        let args: Vec<_> = b.args().into_iter().flat_map(|l| l.args()).collect();
        let [a] = args.as_slice() else {
            return Proj::Opaque;
        };
        if a.mode().is_some() {
            return Proj::Opaque;
        }
        let Some(v) = wolf_ast::Arg::value(*a) else {
            return Proj::Opaque;
        };
        // R3's spelling: a plain local of a `Copy` type. The value of an
        // unwritten `Copy` local is fixed, so two uses of it name one
        // element (a handle one slot, whose generation the access
        // checks); whether it IS unwritten between two uses is the
        // moves pass's question, not this one.
        if v.kind == SyntaxKind::PathExpr {
            let Some(local) = PathExpr::cast(v)
                .and_then(|p| p.ident())
                .and_then(|id| self.lookup(&self.text(id.span)))
            else {
                return Proj::Opaque;
            };
            return match self.tys[local.0 as usize] {
                Some(ty) if is_copy(self.sigs, ty, 0) => Proj::Sym(local.0),
                _ => Proj::Opaque,
            };
        }
        // EG3's R1 spelling (eg03): `i + k` on a `List`, `i` a plain
        // `int` local, `k` a positive integer literal. Whether `i` keeps
        // its value between two uses is the call surface's question
        // (`CallSurface::unstable`), not this one.
        if v.kind == SyntaxKind::BinExpr
            && let Some(TyKind::List(_)) = container.map(|c| c.kind().clone())
            && let Some(d) = wolf_ast::BinExpr::cast(v)
            && d.op().map(|t| t.kind) == Some(SyntaxKind::Plus)
            && let (Some(l), Some(r)) = (d.lhs(), d.rhs())
            && l.kind == SyntaxKind::PathExpr
            && r.kind == SyntaxKind::LiteralExpr
        {
            let local = PathExpr::cast(l)
                .and_then(|p| p.ident())
                .and_then(|id| self.lookup(&self.text(id.span)));
            let k = int_literal_value(self.text(r.span).trim());
            return match (local, k) {
                (Some(local), Some(k))
                    if k > 0
                        && k <= i64::MAX as u128
                        && matches!(
                            self.tys[local.0 as usize].map(|t| t.kind().clone()),
                            Some(TyKind::Prim(Prim::Int))
                        ) =>
                {
                    Proj::Off(local.0, k)
                }
                _ => Proj::Opaque,
            };
        }
        // The key type the literal must be a value of.
        let key: Option<TyKind> = container.and_then(|c| match c.kind() {
            TyKind::List(_) => Some(TyKind::Prim(Prim::Int)),
            TyKind::Map(k, _) => Some(c.table.kind(*k).clone()),
            _ => None, // `Pool`: a handle is a run-time value
        });
        let Some(key) = key else {
            return Proj::Opaque;
        };
        let int_key = matches!(key, TyKind::Prim(p) if p.is_integer());
        let text = self.text(v.span);
        let t = text.trim();
        match v.kind {
            SyntaxKind::LiteralExpr => {
                if int_key && let Some(n) = int_literal_value(t) {
                    return Proj::Lit(Key::Int(n));
                }
                if matches!(key, TyKind::Prim(Prim::Bool)) {
                    match t {
                        "true" => return Proj::Lit(Key::Bool(true)),
                        "false" => return Proj::Lit(Key::Bool(false)),
                        _ => {}
                    }
                }
                if matches!(key, TyKind::Prim(Prim::Char))
                    && let Some(inner) = t.strip_prefix('\'').and_then(|r| r.strip_suffix('\''))
                    && !inner.is_empty()
                    && !inner.contains(['\\', '\''])
                {
                    return Proj::Lit(Key::Char(inner.to_string()));
                }
                Proj::Opaque
            }
            SyntaxKind::StringExpr
                if matches!(key, TyKind::Prim(Prim::Str))
                    && t.len() >= 2
                    && t.starts_with('"')
                    && t.ends_with('"')
                    && !t[1..t.len() - 1].contains(['\\', '{', '}', '"']) =>
            {
                Proj::Lit(Key::Str(t[1..t.len() - 1].to_string()))
            }
            _ => Proj::Opaque,
        }
    }

    // ------------------------------------------------- place uses ----

    fn emit_read(&mut self, place: PlaceId, span: Span) {
        self.check_view(place, span);
        self.push(Stmt::Read { place, span });
    }

    fn emit_move(&mut self, place: PlaceId, span: Span) {
        self.check_view(place, span);
        // Module-level state is never move-tracked (s18): a global
        // read in value position is a read.
        if matches!(self.places.get(place).base, Base::Global(..)) {
            self.push(Stmt::Read { place, span });
            return;
        }
        // wolf-lang#1092 (`[mem.tier0.mode.read]`, `[mem.tier0.excl.1]`): a
        // region parameter without a mode is lent, and its binding in the
        // caller frees it. Recover as a read.
        if self.refuse_lent_region_move(place, span) {
            self.push(Stmt::Read { place, span });
            return;
        }
        // Moving the iterated container out from under its loop is
        // E1013; recover as a read so the one true error is not
        // followed by an E1001 echo on the loop's back edge.
        if self.check_iter_claim(place, span, "moved away") {
            self.push(Stmt::Read { place, span });
            return;
        }
        // wolf-lang#1092: told by the type, so a region whose identity this
        // walk lost (one of two, picked by an `if`) is recorded too.
        if self.places.get(place).proj.is_empty()
            && let Base::Local(l) = self.places.get(place).base
            && self.tys[l as usize].is_some_and(|t| matches!(t.kind(), TyKind::RegionTy))
        {
            self.region_moves.push((self.locals[l as usize].span, span));
        }
        // Moving a region value whole: affine transfer — its free is
        // no longer this frame's ([mem.region.freeze.2]). Moving it
        // while its window is open is E1005 (s20,
        // [mem.region.freeze.3]): the open pins the handle.
        if self.places.get(place).proj.is_empty()
            && let Base::Local(l) = self.places.get(place).base
            && let Some(Some(rid)) = self.region_local.get(&l).copied()
        {
            self.check_transfer_closed(rid, span);
            self.moved_region[rid.0 as usize] = true;
            self.region_moved_from.insert(l);
            self.push(Stmt::Move { place, span });
            if !self.frozen_region.contains_key(&rid.0) {
                let handoff = self.handoffs;
                self.handoffs += 1;
                self.region_handoff.insert(rid.0, handoff);
                self.region_ends.push(rid);
                self.push(Stmt::RegionEnd {
                    region: rid,
                    handoff: Some(handoff),
                    span,
                });
            }
            return;
        }
        self.push(Stmt::Move { place, span });
    }

    /// wolf-lang#1092: the region's latest move arrived — at a binding, a
    /// field, the caller, a freeze — so the region did not end there.
    fn region_arrived(&mut self, rid: RegionId) {
        if let Some(h) = self.region_handoff.remove(&rid.0) {
            self.kept_handoffs.insert(h);
        }
    }

    /// wolf-lang#1092 (`[mem.region.escape]`): control leaves the scopes
    /// `[depth..]` here, and every region value bound in them ends with its
    /// binding, unless it is frozen or leaves in `kept`. The close of a
    /// scope sweeps a region that never moves ([`Self::sweep_region_close`]);
    /// this is the rest: a region that moved, whose new owner is one of
    /// these bindings, and the edges that skip the close.
    fn end_regions(&mut self, depth: usize, kept: &[RegionId], span: Span) {
        let mut ends: Vec<RegionId> = Vec::new();
        for scope in self.scopes[depth.min(self.scopes.len())..].iter().rev() {
            for (_, local) in &scope.names {
                let Some(Some(rid)) = self.region_local.get(&local.0).copied() else {
                    continue;
                };
                if self.rt.regions[rid.0 as usize].kind != RegionKind::Value
                    || self.frozen_region.contains_key(&rid.0)
                    || self.region_parent.contains_key(&rid.0)
                    || kept.contains(&rid)
                    || ends.contains(&rid)
                {
                    continue;
                }
                // Moved to a binding outside these scopes: it ends there.
                let mark = self.scopes[depth].locals_mark as u32;
                if self.region_local.iter().any(|(&l, &r)| {
                    r == Some(rid) && l < mark && !self.region_moved_from.contains(&l)
                }) {
                    continue;
                }
                ends.push(rid);
            }
        }
        let mark = self.scopes.get(depth).map_or(0, |s| s.locals_mark);
        for region in ends {
            self.sweep_region_tasks(region, mark, span);
            self.region_ends.push(region);
            self.push(Stmt::RegionEnd {
                region,
                handoff: None,
                span,
            });
        }
    }

    /// wolf-lang#1092: a move of a whole region parameter declared without a
    /// mode — returned, sent, rebound, frozen — would leave the region with
    /// two owners, each of which frees it. E1002, once per move; a `take`
    /// spelled on it has its own report (E1014). Holds for a `spawn proc`
    /// entry too: the same fn can be called directly, where the region is
    /// the caller's.
    fn refuse_lent_region_move(&mut self, place: PlaceId, span: Span) -> bool {
        let p = self.places.get(place);
        let Base::Local(l) = p.base else { return false };
        if !p.proj.is_empty()
            || self.locals[l as usize].param_mode != Some(None)
            || !self.tys[l as usize].is_some_and(|t| matches!(t.kind(), TyKind::RegionTy))
        {
            return false;
        }
        if self
            .diags
            .iter()
            .any(|d| d.code == codes::E1014 && d.primary.span == span)
        {
            return true;
        }
        let name = self.locals[l as usize].name.clone();
        let decl = self.locals[l as usize].span;
        self.diags.push(
            Diagnostic::error(
                codes::E1002,
                span,
                format!(
                    "`{name}` is the caller's region, and it is given away here while the \
                     caller still holds it"
                ),
            )
            .with_label("this would give the region a second owner")
            .with_secondary(
                decl,
                format!(
                    "`{name}` is declared without a mode — that spells `read`: lent for the \
                     call, and still the caller's after it"
                ),
            )
            .with_note(
                "a region is freed by the one binding that owns it, and a parameter without a \
                 mode owns nothing [mem.tier0.mode.read]. Open it here with `in r { … }`, or \
                 pass it on as an argument. A function that returns or sends a region makes it \
                 itself (`let r = region()`).",
            ),
        );
        true
    }

    fn emit_init(&mut self, place: PlaceId, span: Span) {
        self.check_view(place, span);
        // A whole-place (re)binding replaces the value; a projected
        // init writes *into* the value — frozen data rejects the
        // latter (s20, [mem.region.freeze.1]). A `read` parameter
        // rejects both (s72, D39: the binding holds the caller's
        // value for the whole call).
        let projected = !self.places.get(place).proj.is_empty();
        if projected {
            self.check_frozen_write(place, span, "assigned through");
        }
        self.check_read_param_write(
            place,
            span,
            if projected {
                "assigned through"
            } else {
                "assigned"
            },
            "write through a `read` parameter",
        );
        self.check_iter_claim(place, span, "assigned");
        self.push(Stmt::Init { place, span });
    }

    fn emit_mutate(&mut self, place: PlaceId, span: Span) {
        self.check_view(place, span);
        self.check_frozen_write(place, span, "modified");
        self.check_read_param_write(place, span, "modified", "write through a `read` parameter");
        self.check_iter_claim(place, span, "modified");
        self.push(Stmt::Mutate { place, span });
    }

    /// Use a place in value position: `Copy` copies, otherwise the
    /// value moves out (`[mem.tier0.move.1]`).
    fn use_value(&mut self, place: PlaceId, span: Span) {
        if self.places.is_copy(place) {
            self.emit_read(place, span);
        } else {
            self.emit_move(place, span);
        }
    }

    // ------------------------------------------- the unsafe tier (s22) ----

    fn in_unsafe(&self) -> bool {
        self.unsafe_depth > 0
    }

    /// E1301 — the missing-ring error. States the ring, never
    /// moralizes: the raw tier is simpler, not scarier (D11).
    fn require_unsafe(&mut self, what: &str, span: Span) {
        if self.in_unsafe() {
            return;
        }
        self.diags.push(
            Diagnostic::error(
                codes::E1301,
                span,
                format!("{what} needs an `unsafe` block"),
            )
            .with_label("raw-tier operation in safe code")
            .with_note(
                "raw pointers are inert data anywhere — only the tier's operations \
                 need the ring. Wrap this in `unsafe { }` and state the invariant in \
                 a `# Safety:` comment; the rules inside are simpler than the safe \
                 tier's, not stricter.",
            ),
        );
    }

    /// W1301 — the `# Safety:` style lint ([mem.boundary.doc],
    /// advisory): an `unsafe` block should state the invariant it
    /// maintains, either in the contiguous comment lines immediately
    /// above it or inside the block itself.
    fn lint_safety_comment(&mut self, span: Span) {
        let block = String::from_utf8_lossy(&self.src[span.lo as usize..span.hi as usize]);
        if block.contains("# Safety") {
            return;
        }
        // Contiguous `//` lines immediately above the block (the
        // partial line holding `unsafe` itself is cut first).
        let head = String::from_utf8_lossy(&self.src[..span.lo as usize]);
        let head = &head[..head.rfind('\n').unwrap_or(0)];
        for line in head.lines().rev() {
            let t = line.trim();
            if t.is_empty() || !t.starts_with("//") {
                break;
            }
            if t.contains("# Safety") {
                return;
            }
        }
        let kw = Span::new(span.file, span.lo, (span.lo + 6).min(span.hi));
        self.diags.push(
            Diagnostic::warning(
                codes::W1301,
                kw,
                "this `unsafe` block does not state its invariant".to_string(),
            )
            .with_label("add a `# Safety:` comment")
            .with_note(
                "the block discharges a proof obligation the checker cannot; write \
                 the invariant down for the auditors who will read this ring \
                 (`// # Safety: …` above the block).",
            ),
        );
    }

    /// `assume noalias p, q` ([mem.unsafe.raw.2]): operands must be
    /// raw pointers (E1304) inside the ring (E1301); the fact licenses
    /// O5 and its violation is P5 — checked dynamically by s23/is04,
    /// never approximated here.
    fn lower_assume(&mut self, stmt: &'t GreenNode) -> R<()> {
        self.require_unsafe("`assume noalias`", stmt.span);
        let d = wolf_ast::AssumeStmt::cast(stmt).expect("kind");
        let mut ops: Vec<String> = Vec::new();
        for op in d.exprs() {
            if let Some((place, _)) = self.as_place(op) {
                self.emit_read(place, op.span);
            } else {
                self.eval_value(op)?;
            }
            let is_ptr = matches!(
                self.expr_ty(op.span).map(|t| t.kind().clone()),
                Some(TyKind::Ptr(_) | TyKind::Error | TyKind::Never)
            );
            if !is_ptr {
                let shown = self.rendered_expr_ty(op.span);
                self.diags.push(
                    Diagnostic::error(
                        codes::E1304,
                        op.span,
                        format!(
                            "`assume noalias` takes raw pointers, but this operand is `{shown}`"
                        ),
                    )
                    .with_label("not a raw pointer")
                    .with_note(
                        "safe values already carry stronger, checked aliasing facts \
                         (`mut` is exclusive, `read` is frozen) — `assume` exists only \
                         for `*T` values the checker cannot see through.",
                    ),
                );
            }
            ops.push(self.text(op.span));
        }
        self.push(Stmt::Assume {
            ops: ops.join(", "),
            span: stmt.span,
        });
        Ok(())
    }

    /// `borrow r from p` — re-entry door 1 ([mem.unsafe.door]).
    /// Static requirements, checked locally (D11: each op's rule is
    /// short and local): the ring (E1301), a `region` left operand and
    /// a `*T` right operand (E1305). The claim itself — p addresses
    /// r's live allocation, correctly typed — is the P6 obligation,
    /// dynamic by design.
    fn eval_borrow_from(&mut self, e: &'t GreenNode) -> R<Val> {
        self.require_unsafe("the `borrow … from …` door", e.span);
        let d = wolf_ast::BorrowExpr::cast(e).expect("kind");
        let mut door = ("<region>".to_string(), "<ptr>".to_string());
        if let Some(r) = d.borrowed() {
            if let Some((place, _)) = self.as_place(r) {
                self.emit_read(place, r.span);
            } else {
                self.eval_value(r)?;
            }
            let is_region = matches!(
                self.expr_ty(r.span).map(|t| t.kind().clone()),
                Some(TyKind::RegionTy | TyKind::Error | TyKind::Never)
            );
            if !is_region {
                let shown = self.rendered_expr_ty(r.span);
                self.door_misuse(r.span, "a `region` value", &shown);
            }
            door.0 = self.text(r.span);
        }
        if let Some(p) = d.source() {
            if let Some((place, _)) = self.as_place(p) {
                self.emit_read(place, p.span);
            } else {
                self.eval_value(p)?;
            }
            let is_ptr = matches!(
                self.expr_ty(p.span).map(|t| t.kind().clone()),
                Some(TyKind::Ptr(_) | TyKind::Error | TyKind::Never)
            );
            if !is_ptr {
                let shown = self.rendered_expr_ty(p.span);
                self.door_misuse(p.span, "a raw pointer (`*T`)", &shown);
            }
            door.1 = self.text(p.span);
        }
        self.push(Stmt::Door {
            region: door.0,
            ptr: door.1,
            span: e.span,
        });
        Ok(Val::none())
    }

    fn door_misuse(&mut self, span: Span, wanted: &str, got: &str) {
        self.diags.push(
            Diagnostic::error(
                codes::E1305,
                span,
                format!("`borrow … from …` needs {wanted} here, but this is `{got}`"),
            )
            .with_label("the door's claim has nothing to check against")
            .with_note(
                "door 1 asserts \"this pointer addresses that region's live \
                 allocation\" — it needs the region on the left and the raw pointer \
                 on the right. The other door is a checked `handle`, which \
                 re-validates its generation at every access.",
            ),
        );
    }

    /// A raw-pointer element access `p[i]` ([mem.unsafe.raw.1]):
    /// C-shaped, no bounds, no validity — statically only the ring is
    /// required; the access is recorded for s23/is04 attribution
    /// (P1/P3/P4/L1/L2, writes additionally P2/T2).
    fn raw_index(&mut self, e: &'t GreenNode, write: bool) -> R<()> {
        let verb = if write {
            "a raw pointer write"
        } else {
            "a raw pointer read"
        };
        self.require_unsafe(verb, e.span);
        let b = wolf_ast::BracketApply::cast(e).expect("kind");
        let mut ptr = "<ptr>".to_string();
        if let Some(recv) = b.callee() {
            if let Some((place, _)) = self.as_place(recv) {
                self.emit_read(place, recv.span);
            } else {
                self.eval_value(recv)?;
            }
            ptr = self.text(recv.span);
        }
        for a in b.args().into_iter().flat_map(|l| l.args()) {
            if let Some(v) = wolf_ast::Arg::value(a)
                && wolf_ast::is_expr_kind(v.kind)
            {
                if let Some((place, _)) = self.as_place(v) {
                    self.emit_read(place, v.span);
                } else {
                    self.eval_value(v)?;
                }
            }
        }
        if write {
            self.push(Stmt::RawWrite { ptr, span: e.span });
        } else {
            self.push(Stmt::RawRead { ptr, span: e.span });
        }
        Ok(())
    }

    /// kw06: prefix `*p` — `p[0]` spelled as a dereference
    /// ([mem.unsafe.raw.1]). The same ring requirement and the same
    /// attribution statement as `raw_index`; the pointer's own read is
    /// a separate statement when it is a place.
    fn raw_deref(&mut self, e: &'t GreenNode, write: bool) -> R<()> {
        let verb = if write {
            "a raw pointer write"
        } else {
            "a raw pointer read"
        };
        self.require_unsafe(verb, e.span);
        let mut ptr = "<ptr>".to_string();
        if let Some(operand) = PrefixExpr::cast(e).and_then(|d| d.operand()) {
            if let Some((place, _)) = self.as_place(operand) {
                self.emit_read(place, operand.span);
            } else {
                self.eval_value(operand)?;
            }
            ptr = self.text(operand.span);
        }
        if write {
            self.push(Stmt::RawWrite { ptr, span: e.span });
        } else {
            self.push(Stmt::RawRead { ptr, span: e.span });
        }
        Ok(())
    }

    /// s213 (wolf-lang#577): the raw element a field path is rooted at
    /// — `p[i]` through a raw pointer, or `*p` (through parens) — when
    /// `e` is `root.f`, `root.f.g`, ….
    fn raw_field_root(&self, e: &'t GreenNode) -> Option<&'t GreenNode> {
        let mut cur = e;
        let mut stepped = false;
        loop {
            match cur.kind {
                SyntaxKind::MemberExpr => {
                    cur = MemberExpr::cast(cur)?.base()?;
                    stepped = true;
                }
                SyntaxKind::ParenExpr => cur = ParenExpr::cast(cur)?.expr()?,
                _ if stepped && (self.is_raw_index(cur) || self.is_raw_deref(cur)) => {
                    return Some(cur);
                }
                _ => return None,
            }
        }
    }

    /// Is `e` a prefix `*p`? Sema types the operand as a raw pointer
    /// (anything else is its error), so the spelling decides.
    fn is_raw_deref(&self, e: &GreenNode) -> bool {
        e.kind == SyntaxKind::PrefixExpr
            && PrefixExpr::cast(e)
                .and_then(|d| d.op())
                .is_some_and(|t| t.kind == SyntaxKind::Star)
    }

    /// Is `e` a `p[i]` access through a raw pointer? (The bracket
    /// place machinery owns containers; the raw tier owns this.)
    fn is_raw_index(&self, e: &GreenNode) -> bool {
        if e.kind != SyntaxKind::BracketApply {
            return false;
        }
        wolf_ast::BracketApply::cast(e)
            .and_then(|b| b.callee())
            .and_then(|recv| self.expr_ty(recv.span))
            .is_some_and(|t| matches!(t.kind(), TyKind::Ptr(_)))
    }

    // ---------------------------------------------------- defers ----

    /// Lower pending defers for scopes `[depth..]`, innermost first,
    /// each scope's defers in reverse declaration order (LIFO).
    /// `error_path` includes `errdefer`s.
    fn emit_defers(&mut self, depth: usize, error_path: bool) -> R<()> {
        if self.in_defer {
            return Ok(());
        }
        self.in_defer = true;
        let mut pending: Vec<(usize, Cleanup<'t>)> = Vec::new();
        for (i, scope) in self.scopes.iter().enumerate().skip(depth).rev() {
            for c in scope.cleanup.iter().rev() {
                if let Cleanup::Defer(_, is_err) = c
                    && *is_err
                    && !error_path
                {
                    continue;
                }
                pending.push((i, *c));
            }
        }
        let mut result = Ok(());
        for (scope, c) in pending {
            self.cleanup_scope = Some(scope);
            match c {
                Cleanup::Defer(expr, _) => {
                    if let Err(nyc) = self.eval_value(expr) {
                        result = Err(nyc);
                        break;
                    }
                }
                // s21: the recorded RC drop, LIFO with the defers
                // ([mem.shared.drop.1]); drop-if-live semantics, so a
                // moved-away local's drop never re-fires. The
                // declaration span is the anchor.
                Cleanup::DropLocal(l) => {
                    let span = self.locals[l.0 as usize].span;
                    let place = self.places.intern(
                        Place {
                            base: Base::Local(l.0),
                            proj: Vec::new(),
                        },
                        false,
                    );
                    self.push(Stmt::Drop { place, span });
                }
                Cleanup::Join(l) => {
                    let span = self.locals[l.0 as usize].span;
                    self.push(Stmt::UseBorrower { local: l, span });
                }
            }
        }
        self.cleanup_scope = None;
        self.in_defer = false;
        result
    }

    // ------------------------------------------------ expressions ----

    /// Evaluate an expression for its value: a place moves (or
    /// copies); everything else recurses structurally in evaluation
    /// order (`[mem.model.order]`). Returns the value's region
    /// provenance (s19).
    /// An expression's value and its region provenance. s252
    /// (`[mem.region.scalar]`): a scalar-only value carries none, so the
    /// rule is applied once here, over every form below.
    fn eval_value(&mut self, e: &'t GreenNode) -> R<Val> {
        // An operator, a call or a literal uses its operands together, once
        // the last is evaluated. Everything else either passes one value on
        // or runs statements of its own.
        let frame = match e.kind {
            SyntaxKind::CallExpr
            | SyntaxKind::BinExpr
            | SyntaxKind::TupleExpr
            | SyntaxKind::ListLit
            | SyntaxKind::StructLit
            | SyntaxKind::StringExpr
            | SyntaxKind::BracketApply => Some(Some(Vec::new())),
            SyntaxKind::LiteralExpr
            | SyntaxKind::PathExpr
            | SyntaxKind::MemberExpr
            | SyntaxKind::ParenExpr
            | SyntaxKind::PrefixExpr
            | SyntaxKind::CastExpr
            | SyntaxKind::TryExpr => None,
            _ => Some(None),
        };
        let framed = frame.is_some();
        self.operands.extend(frame);
        let v = self.eval_value_inner(e)?;
        if framed && let Some(Some(waited)) = self.operands.pop() {
            self.use_waiting_operands(waited);
        }
        let v = self.scalar_strip(self.expr_ty(e.span), v);
        self.operand_waits(&v, e.span);
        Ok(v)
    }

    /// wolf-lang#1092: `val`, evaluated at `span`, is an operand of the
    /// expression being walked, and waits for the ones after it.
    fn operand_waits(&mut self, val: &Val, span: Span) {
        if self.region_local.is_empty() {
            return;
        }
        let sites = val.reads();
        if sites.is_empty() {
            return;
        }
        let seen = self.region_ends.len();
        if let Some(Some(waiting)) = self.operands.last_mut() {
            // `(s)` and `s?` hand on what `s` already put here.
            while waiting
                .last()
                .is_some_and(|w| span.lo <= w.span.lo && w.span.hi <= span.hi)
            {
                waiting.pop();
            }
            waiting.push(Waiting { sites, span, seen });
        }
    }

    /// [`Self::operand_waits`] for an argument named by a place, which the
    /// call reads without evaluating it as a value.
    fn place_waits(&mut self, place: PlaceId, span: Span) {
        if !self.region_local.is_empty() {
            // A number read out of a list is its own word already.
            let val = self.val_of_place(place, span);
            let val = self.scalar_strip(self.expr_ty(span), val);
            self.operand_waits(&val, span);
        }
    }

    /// wolf-lang#1092 (`[mem.region.intra.2]`, `[mem.model.order]`): operands
    /// are evaluated left to right and used together afterwards. One whose
    /// region a later operand ended would be read from freed storage, so its
    /// use is written into the flow here: a binding of its own, read once.
    /// The moves pass then answers it path by path, as it does a named value
    /// (`f(s, g()?)` ends `s`'s region only on the edge that leaves).
    fn use_waiting_operands(&mut self, waited: Vec<Waiting>) {
        for w in waited {
            let ended: Vec<RegionId> = self.region_ends[w.seen..].to_vec();
            let names_one = w.sites.iter().any(|&s| {
                ended
                    .iter()
                    .any(|&r| self.rt.same(self.sites[s.0 as usize].region, r))
            });
            if !names_one {
                continue;
            }
            // In no scope: it can shadow nothing.
            let local = self.locals.len() as u32;
            self.locals.push(Local {
                name: self.text(w.span),
                span: w.span,
                ty: "?".to_string(),
                is_copy: true,
                param_mode: None,
            });
            self.tys.push(None);
            self.local_depth.push(self.ambient.len());
            for s in w.sites {
                self.shares
                    .entry(local)
                    .or_default()
                    .entry(s)
                    .or_insert(w.span);
            }
            let place = self.places.intern(
                Place {
                    base: Base::Local(local),
                    proj: Vec::new(),
                },
                true,
            );
            self.push(Stmt::Read {
                place,
                span: w.span,
            });
            // The next turn of a loop evaluates it afresh.
            self.push(Stmt::Init {
                place,
                span: w.span,
            });
        }
    }

    fn eval_value_inner(&mut self, e: &'t GreenNode) -> R<Val> {
        match e.kind {
            SyntaxKind::LiteralExpr => Ok(Val::none()),
            SyntaxKind::PathExpr | SyntaxKind::MemberExpr | SyntaxKind::BracketApply => {
                // s22: `p[i]` through a raw pointer is a raw-tier
                // access, not a container place.
                if self.is_raw_index(e) {
                    self.raw_index(e, false)?;
                    return Ok(Val::none());
                }
                // s128 (#171): `cs[a..b]` — a List slice is a FRESH
                // List built from a READ of the source (lupin's copy
                // semantics, measured): the receiver is read, never
                // moved, and the value is a new allocation in the
                // ambient region — a CallResult-shaped site, exactly
                // like `chars()`.
                if e.kind == SyntaxKind::BracketApply
                    && let Some(bapp) = wolf_ast::BracketApply::cast(e)
                    && let Some(recv) = bapp.callee()
                    && self
                        .expr_ty(recv.span)
                        .is_some_and(|t| matches!(t.kind(), TyKind::List(_)))
                    && let Some(rn) = bapp
                        .args()
                        .into_iter()
                        .flat_map(|l| l.args())
                        .filter_map(wolf_ast::Arg::value)
                        .find(|v| v.kind == SyntaxKind::RangeExpr)
                {
                    if let Some((rp, _)) = self.as_place(recv) {
                        self.emit_read(rp, recv.span);
                        // The elements are copied once the endpoints have
                        // run, and one of them may end the list's region.
                        self.place_waits(rp, recv.span);
                    } else {
                        self.eval_value(recv)?;
                    }
                    if let Some(d) = wolf_ast::RangeExpr::cast(rn) {
                        for ep in d.endpoints() {
                            let inner = if ep.kind == SyntaxKind::FromEndExpr {
                                wolf_ast::FromEndExpr::cast(ep).and_then(|f| f.expr())
                            } else {
                                Some(ep)
                            };
                            if let Some(x) = inner {
                                self.eval_value(x)?;
                            }
                        }
                    }
                    let ty = self.rendered_expr_ty(e.span);
                    let site = self.alloc_site(ty, SiteKind::CallResult, e.span);
                    return Ok(Val::site(site, e.span));
                }
                if let Some((place, _)) = self.as_place(e) {
                    // A `Copy` use duplicates a region-free scalar:
                    // no site flows (this is what keeps a Copy field
                    // read from pinning its parent's region).
                    // s153 (#310): a `str` is `Copy` — its two-word
                    // view copies — but the BYTES it views live where
                    // they were built, so a `str` read carries the
                    // place's sites (`[mem.region.escape]`: a
                    // region-built `str` leaving its frame is E1010).
                    // s160 (#321) extended this from whole-local reads
                    // to PROJECTED ones: `d.title` out of a
                    // region-local `Doc` returned `regions` from freed
                    // bytes, because a `Copy` field read flowed no
                    // site — the rule that rightly keeps an `int`
                    // field from pinning its parent's region, and is
                    // wrong for a `str` whose bytes live in it. The
                    // net is deliberately the parent's whole site set:
                    // per-field site tracking does not exist, so a
                    // literal-initialized field (`Doc { title:
                    // "static" }`) is flagged too — conservative,
                    // never unsound, and `copy` is the first rung.
                    let str_view = self.is_str_expr(e.span);
                    let mut val = if self.places.is_copy(place) && !str_view {
                        // s229 (#665): a fn value is a word, but a
                        // closure that captured a channel is still one
                        // when it is read out of its binding.
                        let mut v = Val::none();
                        if let Base::Local(l) = self.places.get(place).base {
                            v.sends = self.senders.get(&l).cloned();
                        }
                        if v.sends.is_some() {
                            v.origin = Some(e.span);
                        }
                        // wolf-lang#1115: a row value is `Copy` when its
                        // payloads are (`int ! {Failed(str)}`), and its
                        // payload provenance still rides the read.
                        v.payload = self.payload_of_place(place);
                        // wolf-lang#1092: and a closure names what it
                        // captured under every name.
                        v.reaches = self.reaches_of_place(place);
                        v.captures = self.captures_of_place(place);
                        v
                    } else {
                        self.val_of_place(place, e.span)
                    };
                    val.lent = self.lent_of_place(place, e.span);
                    self.use_value(place, e.span);
                    return Ok(val);
                }
                // A field of a temporary: evaluate the base; the
                // projection itself has no place effects.
                if e.kind == SyntaxKind::MemberExpr
                    && let Some(base) = MemberExpr::cast(e).and_then(|m| m.base())
                {
                    return self.eval_value(base);
                }
                // s21: a bracket access that did not resolve to a
                // container place (temporary receiver, or a refusal
                // inside the index that `as_place` could not carry) —
                // re-evaluate the constituents so the refusal
                // surfaces; a temporary container's element read has
                // no further place effects.
                if e.kind == SyntaxKind::BracketApply
                    && let Some(b) = wolf_ast::BracketApply::cast(e)
                {
                    let mut val = Val::none();
                    if let Some(r) = b.callee() {
                        val.merge(self.eval_value(r)?);
                    }
                    for a in b.args().into_iter().flat_map(|l| l.args()) {
                        if let Some(v) = wolf_ast::Arg::value(a)
                            && wolf_ast::is_expr_kind(v.kind)
                        {
                            val.merge(self.eval_value(v)?);
                        }
                    }
                    return Ok(val);
                }
                // s233 (wolf-lang#678): a declared fn named as a value.
                // If it may leave a proc running with what it is handed,
                // no call through the value can be asked.
                if let Some((key, name)) = self.fn_item_named(e) {
                    self.procs.values.push((e.span, key, name));
                }
                Ok(Val::none()) // item reference (fn value, enum type, …)
            }
            SyntaxKind::StringExpr => {
                let d = StringExpr::cast(e).expect("kind");
                let mut built = false;
                for i in d.interps() {
                    built = true;
                    if let Some(hole) = i.expr() {
                        // Interpolation formats the value: a read.
                        if let Some((place, _)) = self.as_place(hole) {
                            self.emit_read(place, hole.span);
                            self.place_waits(place, hole.span);
                        } else {
                            self.eval_value(hole)?;
                        }
                    }
                }
                // s153 (#310, `[mem.region.escape]`): a hole makes this
                // a BUILT str — `+` is defined as `"{s}{u}"`
                // (`[type.str.concat]`), so the two are one allocation
                // site in the ambient region. A plain literal's bytes
                // are static and it stays site-free.
                if built {
                    let ty = self.rendered_expr_ty(e.span);
                    let site = self.alloc_site(ty, SiteKind::CallResult, e.span);
                    return Ok(Val::site(site, e.span));
                }
                Ok(Val::none())
            }
            SyntaxKind::ParenExpr => match ParenExpr::cast(e).and_then(|p| p.expr()) {
                Some(inner) => self.eval_value(inner),
                None => Ok(Val::none()),
            },
            SyntaxKind::TupleExpr => {
                // Tuples aggregate by value; they are not allocation
                // sites of their own (`[mem.model.alloc]` names
                // struct literals, collection ctors, closures).
                let mut val = Val::none();
                for elem in TupleExpr::cast(e).expect("kind").elems() {
                    val.merge(self.eval_value(elem)?);
                }
                Ok(val)
            }
            SyntaxKind::Block => {
                let b = AstBlock::cast(e).expect("kind");
                self.walk_block(b, true)
            }
            SyntaxKind::PrefixExpr => self.eval_prefix(e),
            SyntaxKind::BinExpr => self.eval_bin(e),
            SyntaxKind::CastExpr => {
                let inner = CastExpr::cast(e).and_then(|c| c.expr());
                // s98 (D47) — a dyn cast: the pair's data half
                // borrows the operand PLACE. Deriving the pair READS
                // the place (never moves it — same Tree Borrows rule
                // as the raw bridge below); the borrow is claimed
                // where the pair lands. Provenance flows: the pair
                // holds whatever the place held, so the region story
                // (escape, free-before-use) rides the existing site
                // machinery unchanged.
                if let Some((_src_t, _tgt_t, CastKind::Unsize)) = self.casts.get(&e.span).copied() {
                    let Some(x) = inner else {
                        return Ok(Val::none());
                    };
                    let Some((place, _)) = self.as_place(x) else {
                        // Sema admits only place-shaped operands
                        // (E0810); a shape its syntax passes and this
                        // checker cannot name is the conservative
                        // reading's residue, recorded for D47.
                        return Err(NotYet {
                            construct: "a dyn cast of a place this checker cannot name (D47's conservative reading)",
                            span: e.span,
                        });
                    };
                    self.emit_read(place, e.span);
                    let mut val = self.val_of_place(place, e.span);
                    val.borrowed = vec![place];
                    self.unclaimed_pairs.push((e.span, false));
                    return Ok(val);
                }
                // s22 — a raw pointer bridge ([mem.prov.expose]):
                // ring-gated; the operand is *read*, never moved —
                // deriving a pointer is not a use (Tree Borrows), and
                // `r as *u8` must leave the region value live.
                if let Some((src_t, tgt_t, CastKind::Raw)) = self.casts.get(&e.span).copied() {
                    self.require_unsafe("a pointer cast", e.span);
                    if let Some(x) = inner {
                        if let Some((place, _)) = self.as_place(x) {
                            self.emit_read(place, x.span);
                        } else {
                            self.eval_value(x)?;
                        }
                        let kind_of = |id: TyId| self.tb.table.kind(id).clone();
                        let dir = match (kind_of(src_t), kind_of(tgt_t)) {
                            (TyKind::Ptr(_), TyKind::Ptr(_)) => "ptr->ptr",
                            (TyKind::Ptr(_), _) => "ptr->int",
                            (TyKind::RegionTy, _) => "region->ptr",
                            _ => "int->ptr",
                        };
                        let what = self.text(x.span);
                        self.push(Stmt::Expose {
                            what,
                            dir,
                            span: e.span,
                        });
                    }
                    return Ok(Val::none());
                }
                match inner {
                    Some(inner) => self.eval_value(inner),
                    None => Ok(Val::none()),
                }
            }
            SyntaxKind::RangeExpr => {
                // s37: `^n` endpoints (D25 end-relative slicing) read
                // their inner offset expression; the marker itself has
                // no place effects.
                for end in RangeExpr::cast(e).expect("kind").endpoints() {
                    if end.kind == SyntaxKind::FromEndExpr {
                        if let Some(inner) = wolf_ast::FromEndExpr::cast(end).and_then(|f| f.expr())
                        {
                            self.eval_value(inner)?;
                        }
                    } else {
                        self.eval_value(end)?;
                    }
                }
                Ok(Val::none())
            }
            SyntaxKind::TryExpr => {
                let d = wolf_ast::TryExpr::cast(e).expect("kind");
                let mut val = match d.expr() {
                    Some(inner) => self.eval_value(inner)?,
                    None => Val::none(),
                };
                // wolf-lang#1115 (`[mem.region.escape]`): the error edge
                // hands the caller the payload, so the payload — and
                // only the payload — must outlive the frame, as a
                // returned value must. A callee builds its error where
                // its caller allocates, so `region r { inner()? }` would
                // hand back bytes `r` frees at its close: E1010 here.
                self.demand_payload_outlives_frame(&val, e.span, "propagated");
                // The ok edge carries no error.
                val.payload.clear();
                // `?` is a branch (D30): the error edge leaves the
                // function, running errdefers + defers (LIFO).
                let err = self.new_block();
                let ok = self.new_block();
                self.goto(self.cur, ok);
                self.goto(self.cur, err);
                let resume = self.cur;
                self.cur = err;
                self.emit_defers(0, true)?;
                self.end_regions(self.ret_depth, &[], e.span);
                let exit = self.exit;
                self.goto(self.cur, exit);
                self.cur = resume;
                self.cur = ok;
                Ok(val)
            }
            SyntaxKind::CallExpr => self.eval_call(e),
            // `[a, b, c]` (s158, `[type.list.lit.value]`): the value is
            // a FRESH `List[T]` allocated into the ambient region
            // ([mem.region.create.3]) with the elements stored into
            // it — exactly what `List[T]()` plus a `push` per element
            // is, so the allocation story is the container ctor's and
            // nothing new is ruled. Elements evaluate left to right,
            // once each, before the list exists ([mem.model.order]).
            SyntaxKind::ListLit => {
                let d = wolf_ast::ListLit::cast(e).expect("kind");
                let mut parts: Vec<(Val, Span)> = Vec::new();
                for item in d.elems() {
                    let v = self.eval_value(item)?;
                    parts.push((v, item.span));
                }
                let ty = self.rendered_expr_ty(e.span);
                let site = self.alloc_site(ty, SiteKind::Lit, e.span);
                let region = self.sites[site.0 as usize].region;
                let mut val = Val::site(site, e.span);
                for (ev, sp) in parts {
                    self.demand_store(&ev, region, Some(e.span), sp, false);
                    val.merge(ev);
                }
                val.region = None;
                Ok(val)
            }
            SyntaxKind::StructLit => {
                let d = StructLit::cast(e).expect("kind");
                let mut parts: Vec<(Option<String>, Val, Span)> = Vec::new();
                for f in d.fields() {
                    if let Some(v) = FieldInit::value(f) {
                        // Field initializers consume their values.
                        let fv = self.eval_value(v)?;
                        let fname = f.name().map(|t| self.text(t.span));
                        parts.push((fname, fv, v.span));
                    }
                }
                // The construction is an allocation site in the
                // ambient region ([mem.region.create.3]); embedded
                // values must be co-located.
                let ty = self.rendered_expr_ty(e.span);
                let site = self.alloc_site(ty, SiteKind::Lit, e.span);
                let region = self.sites[site.0 as usize].region;
                let mut val = Val::site(site, e.span);
                for (fname, fv, sp) in parts {
                    if let Some(r) = fv.region {
                        // A region value moved into a field: the iso
                        // edge ([mem.region.edge.iso]) — the aggregate
                        // becomes the owner (the parent edge in the
                        // region forest), the free is no longer this
                        // frame's, and the field path keeps the
                        // identity so `in h.child { }` resolves.
                        self.moved_region[r.0 as usize] = true;
                        self.region_arrived(r);
                        self.region_parent.insert(r.0, region);
                        if let Some(f) = fname {
                            val.region_fields.push((f, r));
                        }
                    }
                    self.demand_store(&fv, region, Some(e.span), sp, false);
                    let fields = std::mem::take(&mut val.region_fields);
                    val.merge(fv);
                    val.region_fields = fields;
                }
                val.region = None;
                Ok(val)
            }
            SyntaxKind::IfExpr => self.eval_if(e),
            SyntaxKind::MatchExpr => self.eval_match(e),
            SyntaxKind::WhileExpr => self.eval_while(e),
            SyntaxKind::ForExpr => self.eval_for(e),
            SyntaxKind::LoopExpr => self.eval_loop(e),
            SyntaxKind::ElseExpr => self.eval_else(e),
            SyntaxKind::ReturnExpr => {
                let d = ReturnExpr::cast(e).expect("kind");
                let mut returned: Vec<RegionId> = Vec::new();
                if let Some(v) = d.value() {
                    let mut val = self.eval_value(v)?;
                    returned.extend(val.region);
                    // wolf-lang#1194, wolf-lang#1203: a `return` in a
                    // capturing closure answers the closure's caller. A
                    // piece of a capture it answers is copied by the
                    // machines, so a captured `read` parameter's lend
                    // does not leave with it (the tail spelling, which
                    // ran, and this one, which was E1002, now agree).
                    if let Some(ctx) = self.closure_ctx.last_mut() {
                        if Self::carries_capture(ctx, &val) {
                            ctx.answer_copy = true;
                        }
                        let captured_lent = ctx.captured_lent.clone();
                        val.lent.retain(|(p, _)| !captured_lent.contains(p));
                    }
                    self.demand_outlives_frame(&val, v.span);
                }
                self.emit_defers(self.ret_depth, false)?;
                self.end_regions(self.ret_depth, &returned, e.span);
                let exit = self.exit;
                self.goto(self.cur, exit);
                let dead = self.new_block();
                self.cur = dead;
                Ok(Val::none())
            }
            SyntaxKind::BreakExpr => {
                let Some(frame) = self.loops.last() else {
                    return Ok(Val::none()); // parse-adjacent wreckage
                };
                let (target, depth) = (frame.break_to, frame.scope_depth);
                self.emit_defers(depth, false)?;
                self.end_regions(depth, &[], e.span);
                self.goto(self.cur, target);
                let dead = self.new_block();
                self.cur = dead;
                Ok(Val::none())
            }
            SyntaxKind::ContinueExpr => {
                let Some(frame) = self.loops.last() else {
                    return Ok(Val::none());
                };
                let (target, depth) = (frame.continue_to, frame.scope_depth);
                self.emit_defers(depth, false)?;
                self.end_regions(depth, &[], e.span);
                self.goto(self.cur, target);
                let dead = self.new_block();
                self.cur = dead;
                Ok(Val::none())
            }
            SyntaxKind::ClosureExpr => self.eval_closure(e),
            SyntaxKind::FromEndExpr => Err(NotYet {
                construct: "end-relative `^n` slicing places (the std surface)",
                span: e.span,
            }),
            SyntaxKind::RegionBlock => self.eval_region_block(e),
            SyntaxKind::RegionValue => self.eval_region_value(e),
            SyntaxKind::InBlock => self.eval_in_block(e),
            SyntaxKind::FreezeExpr => self.eval_freeze(e),
            // s22 — ring 1: the block's value crosses back into the
            // safe tier, where every safe-tier invariant re-applies
            // (the re-entry contract: what comes out is an ordinary,
            // fully-typed value — doors and handle checks vouched for
            // it inside).
            SyntaxKind::UnsafeBlock => {
                let d = wolf_ast::UnsafeBlock::cast(e).expect("kind");
                self.lint_safety_comment(e.span);
                let kw = Span::new(e.span.file, e.span.lo, (e.span.lo + 6).min(e.span.hi));
                self.push(Stmt::UnsafeEnter { span: kw });
                self.unsafe_depth += 1;
                let val = match d.body() {
                    Some(b) => self.walk_block(b, true),
                    None => Ok(Val::none()),
                };
                self.unsafe_depth -= 1;
                let val = val?;
                self.push(Stmt::UnsafeExit {
                    span: end_span(e.span),
                });
                Ok(val)
            }
            // Inline C and asm have no pinned semantics (c10: s48/s50)
            // — only the rule that they are unsafe-tier.
            SyntaxKind::InlineC | SyntaxKind::AsmExpr => Err(NotYet {
                construct: "inline C / asm (unsafe tier)",
                span: e.span,
            }),
            // s73 — the conc surface. The single-threaded check CFG
            // models each construct conservatively: task closures run
            // "once, here" (captures are by-copy reads per S-10;
            // E1101 already rejected cross-task mutation), select
            // arms are alternative branches, `when` bodies run under
            // payload rebinds. Interleaving soundness is the type
            // system's (E1101/E1102/E1103) + the runtime's; this
            // tier checks moves/exclusivity/loans per task body.
            SyntaxKind::ScopeExpr => self.eval_conc_scope(e),
            SyntaxKind::SelectExpr => self.eval_select(e),
            SyntaxKind::WhenExpr => self.eval_when(e),
            SyntaxKind::SpawnExpr => self.eval_spawn(e),
            SyntaxKind::BorrowExpr => self.eval_borrow_from(e),
            _ => Err(NotYet {
                construct: "this expression shape (memory tier)",
                span: e.span,
            }),
        }
    }

    // ---------------------------------------------- region forms ----

    /// `region(strategy?)` — a first-class region value: created, not
    /// opened; the ambient is untouched until `in` (X4).
    fn eval_region_value(&mut self, e: &'t GreenNode) -> R<Val> {
        let d = RegionValue::cast(e).expect("kind");
        // The cap budget (s132, [mem.region.cap.1]) evaluates at
        // creation: an int expr — walked for the move/loan facts it
        // may carry, placeless for this tier.
        if let Some(cap) = d.cap()
            && let Some(v) = cap.value()
        {
            self.eval_value(v)?;
        }
        let strategy = self.parse_strategy(d.strategy());
        let rid = self.new_region("<region>", RegionKind::Value, strategy, e.span);
        Ok(Val {
            sites: Vec::new(),
            views: Vec::new(),
            region: Some(rid),
            origin: Some(e.span),
            region_fields: Vec::new(),
            borrowed: Vec::new(),
            lent: Vec::new(),
            sends: None,
            payload: Vec::new(),
            reaches: Vec::new(),
            captures: Vec::new(),
        })
    }

    /// `region name? (: strategy)? { … }` — create + open + scope +
    /// free (`[mem.region.create.1]`): the block body runs with the
    /// region ambient; the exit frees it wholesale (unless the affine
    /// value was moved away — then the free is no longer ours, and
    /// s20 owns the rest of that story).
    fn eval_region_block(&mut self, e: &'t GreenNode) -> R<Val> {
        let d = RegionBlock::cast(e).expect("kind");
        // The cap budget evaluates at creation, OUTSIDE the region's
        // scope and ambient (s132, [mem.region.cap.1]).
        if let Some(cap) = d.cap()
            && let Some(v) = cap.value()
        {
            self.eval_value(v)?;
        }
        let strategy = self.parse_strategy(d.strategy());
        let name_tok = d.name();
        let name = name_tok
            .map(|t| self.text(t.span))
            .unwrap_or_else(|| "<region>".to_string());
        let intro = name_tok.map(|t| t.span).unwrap_or(e.span);
        let rid = self.new_region(&name, RegionKind::Scope, strategy, intro);
        let outer_mark = self.locals.len();
        self.push(Stmt::RegionOpen {
            region: rid,
            span: intro,
        });
        self.check_open_antichain(rid, intro);
        self.open_stack.push((rid, intro));
        self.ambient.push(rid);
        self.push_scope();
        if let Some(t) = name_tok {
            // The sugar name is an affine region-typed binding,
            // usable by `in name { }` (and, illegally until s20's
            // E1005, by `move`).
            let ty = self.local_tys.get(&t.span).map(|&id| Ty {
                table: &self.tb.table,
                id,
            });
            let local = self.declare(&name, t.span, ty);
            let place = self.places.intern(
                Place {
                    base: Base::Local(local.0),
                    proj: Vec::new(),
                },
                false,
            );
            self.push(Stmt::Init {
                place,
                span: t.span,
            });
            self.region_local.insert(local.0, Some(rid));
        }
        let mut val = match d.body() {
            Some(b) => self.walk_block(b, true)?,
            None => Val::none(),
        };
        let close_span = end_span(e.span);
        self.close_scope(close_span)?;
        self.ambient.pop();
        self.open_stack.pop();
        if !self.moved_region[rid.0 as usize] {
            self.sweep_region_close(rid, outer_mark, close_span, &mut val);
            self.push(Stmt::RegionClose {
                region: rid,
                span: close_span,
            });
        }
        val.region = None;
        Ok(val)
    }

    /// `in r { … }` — rebind the ambient region for the block
    /// (`[mem.region.create.3]`). Re-entering an already-open region
    /// is idempotent — openness is depth-counted
    /// (`[mem.region.open.1]`). Not a free: no escape sweep here.
    /// Since s20, `r` may also be a one-step field path (`in h.child`)
    /// — opening a region through the iso edge that stashes it; the
    /// antichain check (`[mem.region.multiopen]`) decides whether the
    /// open is legal, and a frozen region refuses to open at all.
    fn eval_in_block(&mut self, e: &'t GreenNode) -> R<Val> {
        let d = InBlock::cast(e).expect("kind");
        let rid = match d.region() {
            Some(rexpr) => {
                let known = match self.as_place(rexpr) {
                    Some((place, _)) if self.places.get(place).proj.is_empty() => {
                        self.emit_read(place, rexpr.span);
                        match self.places.get(place).base {
                            Base::Local(l) => self.region_local.get(&l).copied().flatten(),
                            Base::Global(..) => None,
                        }
                    }
                    Some((place, _)) => {
                        self.emit_read(place, rexpr.span);
                        let p = self.places.get(place);
                        match (&p.base, p.proj.as_slice()) {
                            (Base::Local(l), [Proj::Field(f)]) => {
                                self.region_field.get(&(*l, f.clone())).copied()
                            }
                            _ => None,
                        }
                    }
                    _ => None,
                };
                match known {
                    Some(rid) => rid,
                    None => {
                        return Err(NotYet {
                            construct: "region flow beyond bindings and one-step iso fields",
                            span: rexpr.span,
                        });
                    }
                }
            }
            None => self.ambient(),
        };
        // A frozen region never reopens: its window closed forever
        // when `freeze` promoted it ([mem.region.freeze.1]).
        if let Some(&fspan) = self.frozen_region.get(&rid.0) {
            self.conflicted = true;
            let region = self.show_region(rid);
            self.diags.push(
                Diagnostic::error(
                    codes::E1012,
                    e.span,
                    format!("{region} is frozen, so it cannot be opened for mutation"),
                )
                .with_label("`in` opens a region for writing")
                .with_secondary(
                    fspan,
                    "the freeze happens here — the promotion to `imm` is deep and permanent",
                )
                .with_note(
                    "`freeze` promotes the whole graph to `imm`: readable and shareable \
                     from anywhere, forever, and never writable again. Do the mutation \
                     before the freeze, or build a fresh region and `copy` what you need.",
                ),
            );
        }
        self.push(Stmt::RegionOpen {
            region: rid,
            span: e.span,
        });
        self.check_open_antichain(rid, e.span);
        self.open_stack.push((rid, e.span));
        self.ambient.push(rid);
        let val = match d.body() {
            Some(b) => self.walk_block(b, true)?,
            None => Val::none(),
        };
        self.ambient.pop();
        self.open_stack.pop();
        self.push(Stmt::RegionClose {
            region: rid,
            span: end_span(e.span),
        });
        Ok(val)
    }

    /// `freeze r` / `freeze region { … }` — promotion to `imm` (s20,
    /// `[mem.region.freeze.1]`): consumes the affine region value (a
    /// move — E1005 fires at the chokepoint if the window is open,
    /// `[mem.region.freeze.3]`), then relabels the whole owned
    /// subtree frozen: never freed, never written, referencable from
    /// anywhere.
    fn eval_freeze(&mut self, e: &'t GreenNode) -> R<Val> {
        let d = FreezeExpr::cast(e).expect("kind");
        let Some(operand) = d.expr() else {
            return Ok(Val::none());
        };
        if operand.kind == SyntaxKind::RegionBlock {
            return self.eval_frozen_block(operand, e.span);
        }
        let rid = match self.as_place(operand) {
            Some((place, _)) if self.places.get(place).proj.is_empty() => {
                let known = match self.places.get(place).base {
                    Base::Local(l) => self.region_local.get(&l).copied().flatten(),
                    Base::Global(..) => None,
                };
                // The freeze consumes the value (affine): the move
                // statement carries use-after-freeze to E1001, and
                // the open-window check to E1005.
                self.use_value(place, operand.span);
                known
            }
            _ => self.eval_value(operand)?.region,
        };
        let Some(rid) = rid else {
            return Err(NotYet {
                construct: "freezing a region whose identity is not statically known",
                span: operand.span,
            });
        };
        self.freeze_region(rid, e.span);
        Ok(Val {
            sites: Vec::new(),
            views: Vec::new(),
            region: Some(rid),
            origin: Some(e.span),
            region_fields: Vec::new(),
            borrowed: Vec::new(),
            lent: Vec::new(),
            sends: None,
            payload: Vec::new(),
            reaches: Vec::new(),
            captures: Vec::new(),
        })
    }

    /// `freeze region { … }` — build-then-freeze: the block runs with
    /// the region ambient, and the closing brace promotes instead of
    /// freeing. Everything the block allocated — including its value
    /// and anything stashed in outer bindings — is `imm` from here on
    /// (`[mem.region.freeze.1]`; frozen is the region's end state,
    /// not a leak). No escape sweep: escaping frozen data is the
    /// point.
    fn eval_frozen_block(&mut self, e: &'t GreenNode, freeze_span: Span) -> R<Val> {
        let d = RegionBlock::cast(e).expect("kind");
        let strategy = self.parse_strategy(d.strategy());
        let name_tok = d.name();
        let name = name_tok
            .map(|t| self.text(t.span))
            .unwrap_or_else(|| "<region>".to_string());
        let intro = name_tok.map(|t| t.span).unwrap_or(e.span);
        let rid = self.new_region(&name, RegionKind::Scope, strategy, intro);
        self.push(Stmt::RegionOpen {
            region: rid,
            span: intro,
        });
        self.check_open_antichain(rid, intro);
        self.open_stack.push((rid, intro));
        self.ambient.push(rid);
        self.push_scope();
        let mut val = match d.body() {
            Some(b) => self.walk_block(b, true)?,
            None => Val::none(),
        };
        let close_span = end_span(e.span);
        self.close_scope(close_span)?;
        self.ambient.pop();
        self.open_stack.pop();
        self.push(Stmt::RegionClose {
            region: rid,
            span: close_span,
        });
        self.freeze_region(rid, freeze_span);
        val.region = None;
        Ok(val)
    }

    /// `copy region name? { … }` (s216, `[mem.region.copyout]`,
    /// wolf-lang#612): the block runs with its region ambient exactly as
    /// `region { … }` does, and at the closing brace its VALUE is
    /// deep-copied into the region that was ambient at the block's
    /// entry — every `str` the value reaches materialized there — and
    /// only then is the block's region freed. So the value that leaves
    /// is a fresh allocation in the enclosing region and carries none of
    /// the block's sites; everything ELSE the escape sweep refuses
    /// stands unchanged (an outer binding, module state, a channel, a
    /// `return` or `break` carrying a block value out — those leave by
    /// other edges, uncopied). A value whose type the copy cannot make
    /// independent — a region, a closure, a cell, a channel or other
    /// runtime handle, a raw pointer, a trait object, an unresolved type
    /// parameter — is E1010 at the block: it would still name the dying
    /// region.
    fn eval_copied_block(&mut self, e: &'t GreenNode, copy_span: Span) -> R<Val> {
        let d = RegionBlock::cast(e).expect("kind");
        if let Some(cap) = d.cap()
            && let Some(v) = cap.value()
        {
            self.eval_value(v)?;
        }
        let strategy = self.parse_strategy(d.strategy());
        let name_tok = d.name();
        let name = name_tok
            .map(|t| self.text(t.span))
            .unwrap_or_else(|| "<region>".to_string());
        let intro = name_tok.map(|t| t.span).unwrap_or(e.span);
        let rid = self.new_region(&name, RegionKind::Scope, strategy, intro);
        let outer_mark = self.locals.len();
        self.push(Stmt::RegionOpen {
            region: rid,
            span: intro,
        });
        self.check_open_antichain(rid, intro);
        self.open_stack.push((rid, intro));
        self.ambient.push(rid);
        self.push_scope();
        if let Some(t) = name_tok {
            let ty = self.local_tys.get(&t.span).map(|&id| Ty {
                table: &self.tb.table,
                id,
            });
            let local = self.declare(&name, t.span, ty);
            let place = self.places.intern(
                Place {
                    base: Base::Local(local.0),
                    proj: Vec::new(),
                },
                false,
            );
            self.push(Stmt::Init {
                place,
                span: t.span,
            });
            self.region_local.insert(local.0, Some(rid));
        }
        let inner = match d.body() {
            Some(b) => self.walk_block(b, true)?,
            None => Val::none(),
        };
        let close_span = end_span(e.span);
        self.close_scope(close_span)?;
        self.ambient.pop();
        self.open_stack.pop();
        // The copy: made while the block's region is still live, in the
        // enclosing ambient (this frame's ambient again, after the pop).
        let ty = self.expr_ty(copy_span);
        let mut out = Val::none();
        if let Some(t) = ty {
            if let Some(what) = self.copy_out_refusal(t, 0) {
                self.refuse_copy_out(rid, &what, copy_span, close_span);
            } else if !is_copy(self.sigs, t, 0) || may_name_bytes(t) {
                let rendered = self.rendered_expr_ty(copy_span);
                let site = self.alloc_site(rendered, SiteKind::Lit, copy_span);
                out = Val::site(site, copy_span);
            }
        }
        // What is left of the block's own value is the original, which
        // dies with the region and leaves by no edge: nothing of it is
        // swept. Outer bindings still are.
        let _ = inner;
        if !self.moved_region[rid.0 as usize] {
            let mut gone = Val::none();
            self.sweep_region_close(rid, outer_mark, close_span, &mut gone);
            self.push(Stmt::RegionClose {
                region: rid,
                span: close_span,
            });
        }
        Ok(out)
    }

    /// s216 (`[mem.region.copyout]`): the first part of a type that
    /// `copy region { … }` cannot copy out of its region — `None` when
    /// the whole value can be made independent (scalars, `str`, ranges,
    /// handles, `List`, `Map`, structs, tuples, enums, error rows and
    /// distinct types over those). Struct fields and enum payloads are
    /// read through the declaration, an applied generic's bare
    /// parameter as its argument.
    fn copy_out_refusal(&self, t: Ty<'t>, depth: u32) -> Option<String> {
        self.copy_out_refusal_in(t, depth, &mut Vec::new(), false)
    }

    /// s255 (`[mem.region.outer-write]`): the same question for the
    /// materializing copy a store into an outer value makes, where a
    /// TYPE PARAMETER is admitted: this tier lowers a generic body once
    /// with its parameters rigid (std's `map.set` is `m[k] = copy v`
    /// over `V`), while the native tiers lower each instantiation and
    /// `deep_copy_out` there refuses a part no copy can make
    /// independent, by name, exactly as `deep_copy_in` did for the
    /// same stores before this clause. `copy region { }` keeps its
    /// static refusal of a parameter: its copy is made once, by the
    /// block, in the body that names the parameter.
    fn copy_out_refusal_for_store(&self, t: Ty<'t>) -> Option<String> {
        self.copy_out_refusal_in(t, 0, &mut Vec::new(), true)
    }

    fn copy_out_refusal_in(
        &self,
        t: Ty<'t>,
        depth: u32,
        seen: &mut Vec<(u32, String)>,
        params_ok: bool,
    ) -> Option<String> {
        if depth > 32 {
            return Some("a type nested too deep to copy".to_string());
        }
        let at = |id: TyId| Ty { table: t.table, id };
        let shown = || render(t.table, t.id, &|_| Err("_"));
        if params_ok
            && matches!(
                t.kind(),
                TyKind::Rigid(_) | TyKind::Var(_) | TyKind::Proj(..)
            )
        {
            return None;
        }
        match t.kind() {
            TyKind::Error
            | TyKind::Never
            | TyKind::Unit
            | TyKind::Prim(_)
            | TyKind::Wrapping(_)
            | TyKind::Range(_)
            | TyKind::Handle(_)
            | TyKind::ExitReason
            | TyKind::InferredRow { .. }
            | TyKind::OpenTail => None,
            TyKind::Distinct(inner) => {
                self.copy_out_refusal_in(at(*inner), depth + 1, seen, params_ok)
            }
            TyKind::List(e) => self.copy_out_refusal_in(at(*e), depth + 1, seen, params_ok),
            TyKind::Map(k, v) => self
                .copy_out_refusal_in(at(*k), depth + 1, seen, params_ok)
                .or_else(|| self.copy_out_refusal_in(at(*v), depth + 1, seen, params_ok)),
            TyKind::Tuple(items) => items
                .iter()
                .find_map(|&id| self.copy_out_refusal_in(at(id), depth + 1, seen, params_ok)),
            TyKind::ErrUnion(ok, row) => self
                .copy_out_refusal_in(at(*ok), depth + 1, seen, params_ok)
                .or_else(|| self.copy_out_refusal_in(at(*row), depth + 1, seen, params_ok)),
            TyKind::Row { tags, .. } => tags
                .iter()
                .flat_map(|(_, ps)| ps.iter())
                .find_map(|&id| self.copy_out_refusal_in(at(id), depth + 1, seen, params_ok)),
            TyKind::Nominal { module, name, args } => {
                // A recursive type is answered by its first visit.
                if seen.iter().any(|(m, n)| m == module && n == name) {
                    return None;
                }
                seen.push((*module, name.clone()));
                let member = |generics: &[String], fty: TyId| -> Ty<'t> {
                    if let TyKind::Rigid(r) = self.sigs.table.kind(fty)
                        && let Some(k) = generics.iter().position(|g| g == r)
                        && k < args.len()
                    {
                        return at(args[k]);
                    }
                    Ty {
                        table: &self.sigs.table,
                        id: fty,
                    }
                };
                match self.sigs.get(*module as usize, name) {
                    Some(ItemSig::Struct(ss)) => ss.fields.iter().find_map(|f| {
                        self.copy_out_refusal_in(
                            member(&ss.generics, f.ty),
                            depth + 1,
                            seen,
                            params_ok,
                        )
                    }),
                    Some(ItemSig::Enum {
                        generics, variants, ..
                    }) => variants
                        .iter()
                        .flat_map(|v| v.payload.iter())
                        .find_map(|&p| {
                            self.copy_out_refusal_in(
                                member(generics, p),
                                depth + 1,
                                seen,
                                params_ok,
                            )
                        }),
                    Some(ItemSig::Distinct { base, .. }) => self.copy_out_refusal_in(
                        Ty {
                            table: &self.sigs.table,
                            id: *base,
                        },
                        depth + 1,
                        seen,
                        params_ok,
                    ),
                    _ => None,
                }
            }
            TyKind::RegionTy => Some("a region value".to_string()),
            TyKind::Fn(..) => Some(format!("a fn value (`{}`)", shown())),
            TyKind::Shared(_) | TyKind::Weak(_) => Some(format!("a cell (`{}`)", shown())),
            TyKind::Chan(_) | TyKind::Mutex(_) | TyKind::TaskScope | TyKind::Proc(_) => {
                Some(format!("a runtime handle (`{}`)", shown()))
            }
            TyKind::Pool(_) => Some(format!("a pool (`{}`)", shown())),
            TyKind::Ptr(_) => Some(format!("a raw pointer (`{}`)", shown())),
            _ => Some(format!("a value of type `{}`", shown())),
        }
    }

    /// s216: E1010 for a `copy region { … }` whose value's type has a
    /// part the copy cannot make independent of the dying region.
    fn refuse_copy_out(&mut self, rid: RegionId, what: &str, copy_span: Span, close_span: Span) {
        self.conflicted = true;
        self.tainted_region[rid.0 as usize] = true;
        let region = self.show_region(rid);
        let mut d = Diagnostic::error(
            codes::E1010,
            copy_span,
            format!(
                "this block's value cannot be copied out of {region}: it holds {what}, which a \
                 copy cannot make independent of the region it names"
            ),
        )
        .with_label("`copy region { … }` copies its value into the enclosing region")
        .with_secondary(
            close_span,
            "the region is freed here — anything still naming it would dangle",
        );
        if let Some((name, intro)) = self.region_span(rid) {
            d = d.with_secondary(intro, format!("region `{name}` is created here"));
        }
        d = d.with_note(
            "`copy region { … }` ([mem.region.copyout]) copies the block's value \
             deep into the region the block was entered from: strings, lists, maps, \
             structs, tuples, enums and error rows of them. A region, a closure, a \
             `shared`/`weak` cell, a channel or other runtime handle, a raw pointer or \
             a trait object has no such copy. Return plain data from the block and \
             rebuild the handle outside it.",
        );
        self.diags.push(d);
    }

    /// `: rc` / `: pool(T)` — parsed, carried; arena is the default
    /// (`[mem.region.create.1]`: strategy changes cost, never safety).
    fn parse_strategy(&self, strat: Option<&GreenNode>) -> Strategy {
        let Some(s) = strat else {
            return Strategy::Arena;
        };
        if let Some(ty) = s.nodes().next() {
            return Strategy::Pool(self.text(ty.span));
        }
        let word = s
            .tokens()
            .find(|t| t.kind == SyntaxKind::Ident)
            .map(|t| self.text(t.span));
        match word.as_deref() {
            Some("rc") => Strategy::Rc,
            _ => Strategy::Arena,
        }
    }

    fn eval_prefix(&mut self, e: &'t GreenNode) -> R<Val> {
        let d = PrefixExpr::cast(e).expect("kind");
        let Some(operand) = d.operand() else {
            return Ok(Val::none());
        };
        match d.op().map(|t| t.kind) {
            // kw06: `*p` reads through a raw pointer.
            Some(SyntaxKind::Star) => {
                self.raw_deref(e, false)?;
                Ok(Val::none())
            }
            // s155 (`[type.trait.op]`): `-x` on a user type or a type
            // parameter is `Neg.neg(x)` — a read argument, a call
            // result.
            Some(SyntaxKind::Minus) if self.op_dispatches(e.span) => {
                self.eval_op_dispatch(e, [Some(operand), None])
            }
            // s216 (`[mem.region.copyout]`, wolf-lang#612): `copy
            // region { … }` — the block's value leaves as a copy made
            // in the enclosing region before the free.
            Some(SyntaxKind::CopyKw) if operand.kind == SyntaxKind::RegionBlock => {
                self.eval_copied_block(operand, e.span)
            }
            Some(SyntaxKind::CopyKw) => {
                // s255 (`[mem.region.outer-write]`): `copy e` written at
                // a store into an OUTER value — a `mut` parameter's
                // place, or a binding outside an enclosing `region`/`in`
                // block — is the MATERIALIZING copy `copy region { }`
                // makes, aimed at the outer value's region (a
                // container's own, or the region ambient where the
                // binding was declared): every `str` reached is re-made
                // there, every `List`/`Map` gets a fresh buffer there.
                // So the copy is a fresh site in that region and shares
                // no byte with anything — not the operand's `str`s
                // (ruling #35's sharing copy is the one for every other
                // position), not the block's. A value a copy cannot make
                // independent (a region value, a fn value, a cell, a
                // handle, a type parameter) is refused by name, as
                // `copy region { }` refuses it.
                if let Some(target) = self.copy_target.take() {
                    let (inner, ty) = if let Some((place, ty)) = self.as_place(operand) {
                        self.emit_read(place, operand.span);
                        (self.val_of_place(place, operand.span), ty)
                    } else {
                        let v = self.eval_value(operand)?;
                        let ty = self.expr_ty(e.span).or_else(|| self.expr_ty(operand.span));
                        (v, ty)
                    };
                    let Some(t) = ty else {
                        return Ok(inner);
                    };
                    if let Some(what) = self.copy_out_refusal_for_store(t) {
                        self.conflicted = true;
                        let region = self.show_region(target);
                        self.diags.push(
                            Diagnostic::error(
                                codes::E1010,
                                e.span,
                                format!(
                                    "this `copy` cannot make the value independent of the \
                                     block: {what}"
                                ),
                            )
                            .with_label(format!(
                                "a store into a value outside the block copies into {region}, \
                                 and this part has no copy there"
                            ))
                            .with_note(
                                "`copy` at a store into an outer value is a deep copy made in \
                                 the outer value's region ([mem.region.outer-write]), the one \
                                 `copy region { … }` makes; a region value, a fn value, a \
                                 `shared`/`weak` cell, a channel, a task or proc handle, a \
                                 `Pool`, a raw pointer, a trait object or a type parameter has \
                                 no such copy. Build the value where the outer value lives, or \
                                 keep it in storage the outer value already owns.",
                            ),
                        );
                        return Ok(Val::none());
                    }
                    if self.scalar_only(t, 0) {
                        return Ok(Val::none());
                    }
                    let rendered = self.rendered_expr_ty(e.span);
                    let site = self.alloc_site_in(rendered, SiteKind::Lit, e.span, target);
                    let mut out = Val::site(site, e.span);
                    out.borrowed = inner.borrowed;
                    out.sends = inner.sends;
                    return Ok(out);
                }
                // `copy x`: an independent value from any type —
                // never a move ([mem.tier0.move.3]). The duplicate is
                // a fresh allocation in the ambient region: `copy`
                // deliberately breaks region linkage (the fix
                // ladder's first rung).
                if let Some((place, ty)) = self.as_place(operand) {
                    self.emit_read(place, operand.span);
                    if !self.places.is_copy(place) {
                        let rendered = ty
                            .map(|t| render(t.table, t.id, &|_| Err("_")))
                            .unwrap_or_else(|| "?".to_string());
                        let site = self.alloc_site(rendered, SiteKind::Lit, e.span);
                        let mut out = Val::site(site, e.span);
                        self.ride_shared_bytes(place, ty, &mut out);
                        return Ok(out);
                    }
                    // s207 (wolf-lang#540): "a `str`'s bytes are
                    // immutable and the copy shares them"
                    // (`[mem.tier0.move.3]`) — native and release lower
                    // `copy s` as `s`, and lupin answers the same — so
                    // the copy names the bytes `s` names and carries
                    // the sites a plain read of `s` carries, except a
                    // parameter's pseudo-site: a parameter's bytes
                    // outlive this frame, so they can never escape a
                    // region in it, and E1004's fix-it ("`copy` the
                    // value into its container's region") keeps the
                    // meaning it had. Until s207 the copy carried no
                    // site at all, so `region scratch { let s = "re" +
                    // "gions"; let t = copy s; t }` printed from freed
                    // bytes on all three tiers while lupin traps
                    // `region-fault`.
                    if self.is_str_expr(operand.span) {
                        let mut v = Val::none();
                        v.sites = self
                            .val_of_place(place, operand.span)
                            .sites
                            .into_iter()
                            .filter(|s| !self.sites[s.0 as usize].kind.is_param())
                            .collect();
                        v.views = self.views_of_place(place);
                        if !v.sites.is_empty() || !v.views.is_empty() {
                            v.origin = Some(e.span);
                        }
                        return Ok(v);
                    }
                    Ok(Val::none())
                } else {
                    // s252 (wolf-lang#816, `[mem.tier0.move.3]`): `copy e`
                    // of a non-place — a call result, a block — is the
                    // same duplicate as a place's: the lowering deep-copies
                    // it into the ambient region (wolf_wir's
                    // `deep_copy_in`), so it is a fresh allocation there
                    // and shares only the `str` bytes it reaches, never
                    // the operand's placement. Before s252 the operand's
                    // sites passed through, so `m.s = copy g(mut t)` was
                    // E1004 "from `t`'s region" — the store E1004's own
                    // note says `copy` repairs.
                    let inner = self.eval_value(operand)?;
                    let ty = self.expr_ty(e.span).or_else(|| self.expr_ty(operand.span));
                    let Some(t) = ty else {
                        return Ok(inner);
                    };
                    if is_copy(self.sigs, t, 0) {
                        // A `Copy` value is its own copy; a `str` shares
                        // its bytes and carries their sites, a
                        // parameter's pseudo-site excepted (s207).
                        let mut v = inner;
                        v.sites
                            .retain(|s| !self.sites[s.0 as usize].kind.is_param());
                        return Ok(v);
                    }
                    let rendered = self.rendered_expr_ty(e.span);
                    let site = self.alloc_site(rendered, SiteKind::Lit, e.span);
                    let mut out = Val::site(site, e.span);
                    if self.may_lend_bytes(t, 0) {
                        for s in inner.sites.iter().chain(inner.views.iter()).copied() {
                            if self.sites[s.0 as usize].kind.is_param() {
                                continue;
                            }
                            if let Err(i) = out.views.binary_search(&s) {
                                out.views.insert(i, s);
                            }
                        }
                    }
                    out.borrowed = inner.borrowed;
                    out.sends = inner.sends;
                    Ok(out)
                }
            }
            Some(SyntaxKind::MoveKw) => {
                if let Some((place, _)) = self.as_place(operand) {
                    let mut val = if self.places.is_copy(place) {
                        Val::none()
                    } else {
                        self.val_of_place(place, operand.span)
                    };
                    val.lent = self.lent_of_place(place, operand.span);
                    // `move x` EMPTIES the place, whatever `x`'s type
                    // is (wolf-lang#444). Not `use_value`: that is the
                    // rule for a place in value position, where
                    // `[mem.tier0.move.3]`'s implicit copy applies
                    // because the program said nothing — a `Copy`
                    // place read there stays live. Here the program
                    // said `move`, and the interpreter's dynamic
                    // judgement is the same on every type: `move s`
                    // for `s: str` then reading `s` is
                    // `trap(use-after-move)` at the read
                    // (`[mem.tier0.move.2]`).
                    //
                    // The leaf the maintainer moved in wolf-book ch07
                    // §7.2 is a `str`, and `str` is `Copy`
                    // (`is_copy`, above), so `use_value` lowered the
                    // whole expression as a read: no `Stmt::Move` was
                    // pushed, no move site existed, and every lane
                    // printed the moved value with no diagnostic. The
                    // field path was never the problem — the move was
                    // not recorded at all. Siblings stay live either
                    // way: `[mem.model.path.disjoint]` decides that,
                    // and it decides it over the place this records.
                    self.emit_move(place, operand.span);
                    Ok(val)
                } else {
                    self.eval_value(operand)
                }
            }
            Some(SyntaxKind::Amp) => Err(NotYet {
                construct: "first-class borrow expressions (typeable with the region campaign)",
                span: e.span,
            }),
            Some(SyntaxKind::SharedKw) => {
                // `shared v` — the Tier-2 RC cell ([mem.shared.rc.1]).
                // The payload moves into the cell (MVS), and from
                // here on RC owns it: the cell and its payload are
                // exempt from every region demand, exactly like `imm`
                // data — the `[mem.region.edge]` Tier-2 column. The
                // cell itself is an allocation at the creation site
                // ([mem.model.alloc]).
                let operand_val = if let Some((place, _)) = self.as_place(operand) {
                    let v = if self.places.is_copy(place) {
                        Val::none()
                    } else {
                        self.val_of_place(place, operand.span)
                    };
                    self.use_value(place, operand.span);
                    v
                } else {
                    self.eval_value(operand)?
                };
                for &s in &operand_val.sites {
                    self.shared_site.insert(s);
                }
                let ty = self.rendered_expr_ty(e.span);
                let site = self.alloc_site(ty, SiteKind::Lit, e.span);
                self.shared_site.insert(site);
                self.rc_cells.push(site);
                Ok(Val::site(site, e.span))
            }
            _ => self.eval_value(operand),
        }
    }

    // ------------------------------------------- the conc surface ----
    // (s73 — see the dispatch comment: single-threaded conservative
    // models; the cross-task laws are typing's and the runtime's.)

    /// Declare + init one binder at `span`, typed from sema's locals.
    fn declare_init(&mut self, name: &str, span: Span) -> LocalId {
        let ty = self.local_tys.get(&span).map(|&id| Ty {
            table: &self.tb.table,
            id,
        });
        let local = self.declare(name, span, ty);
        let place = self.places.intern(
            Place {
                base: Base::Local(local.0),
                proj: Vec::new(),
            },
            self.locals[local.0 as usize].is_copy,
        );
        self.push(Stmt::Init { place, span });
        local
    }

    /// `scope name? { … }` — the handle binds over the body; the
    /// block's value is the body's ([conc.task.scope]). The join is
    /// the runtime's fact; here the body simply runs.
    fn eval_conc_scope(&mut self, e: &'t GreenNode) -> R<Val> {
        let d = wolf_ast::ScopeExpr::cast(e).expect("kind");
        self.push_scope();
        if let Some(name) = d.name() {
            let nm = self.text(name.span);
            let mark = self.locals.len();
            let holder = self.holder(&nm, name.span);
            if let Some(scope) = self.scopes.last_mut() {
                scope.cleanup.push(Cleanup::Join(holder));
            }
            let handle = self.declare_init(&nm, name.span);
            self.task_scopes.insert(handle.0, self.tasks.len());
            self.tasks.push(Tasks {
                handle: nm,
                mark,
                holder: Some(holder),
                reads: BTreeMap::new(),
            });
        }
        let out = match d.body() {
            Some(b) => self.walk_block(b, true),
            None => Ok(Val::none()),
        };
        let out = out?;
        self.close_scope(end_span(e.span))?;
        Ok(out)
    }

    /// A closure: the body models as "runs once, here" — captured
    /// reads are reads, closure locals live in their own scope. The
    /// closure VALUE carries no sites, but it BORROWS every captured
    /// place (s105 — the s98 pair design, plural): sema's capture
    /// record names them, each becomes a shared borrow claimed where
    /// the value lands (a spawn argument's call surface, a binding's
    /// scoped loans), and writes under a live closure refuse through
    /// the same NLL engine dyn pairs use.
    fn eval_closure(&mut self, e: &'t GreenNode) -> R<Val> {
        let d = wolf_ast::ClosureExpr::cast(e).expect("kind");
        // The capture record (keyed by this closure's span). Resolved
        // to places BEFORE the body walk, at the derivation point —
        // the borrow begins where the env is built.
        let cap_names: Vec<String> = self
            .tb
            .task_captures
            .iter()
            .find(|(sp, _)| *sp == e.span)
            .map(|(_, caps)| caps.iter().map(|c| c.name.clone()).collect())
            .unwrap_or_default();
        let mut borrowed: Vec<PlaceId> = Vec::new();
        // wolf-lang#1194, wolf-lang#1203 (`[type.fn.value]`): what this
        // closure captures, and which captures the machines copy whole
        // where it is built.
        let mut ctx = ClosureCtx {
            captured_sites: std::collections::BTreeSet::new(),
            captured_lent: std::collections::BTreeSet::new(),
            answer_copy: false,
        };
        let mut copy_names: Vec<String> = Vec::new();
        let mut captured = Val::none();
        for name in &cap_names {
            let Some(local) = self.lookup(name) else {
                continue; // not a frame local (module state): no place
            };
            self.note_capture(&mut ctx, &mut copy_names, name, local.0);
            let place = self.places.intern(
                Place {
                    base: Base::Local(local.0),
                    proj: Vec::new(),
                },
                self.locals[local.0 as usize].is_copy,
            );
            self.emit_read(place, e.span);
            captured.reach(self.val_of_place(place, e.span).reads());
            borrowed.push(place);
        }
        // The closure body is walked inline in the enclosing CFG, but
        // a `return` in it leaves the CLOSURE (#268): its exit is a
        // join block of its own, and its defers run from the
        // closure's scope inward.
        let (saved_exit, saved_depth) = (self.exit, self.ret_depth);
        let closure_exit = self.new_block();
        self.exit = closure_exit;
        self.deferred_depth += 1;
        self.push_scope();
        self.ret_depth = self.scopes.len() - 1;
        // wolf-lang#1076 (`[gram.expr.closure]`: `param_mode? IDENT`): a
        // closure parameter written without a mode is `read`, as a
        // function's is, so a write to it is E1014 — the refusal
        // `fn f(n: int) { n = n + 1 }` already gets. Until then the mode
        // was dropped and every machine ran the write. Only the `read`
        // mode is recorded: the `mut` and `take` rules that read
        // `param_mode` (the caller's place, initialized at every exit)
        // have no call-site half for a fn value, whose parameters sema
        // types as `read` (E1007 refuses `g(mut n)`).
        //
        // wolf-lang#1197 (`[mem.tier0.mode.read]`): such a parameter is
        // also lent, as a nested fn's is (s186), when its type can reach
        // shared storage, so a piece of it the closure answers is E1002
        // and a write through a binding holding one is E1014.
        let mut own_params: Vec<u32> = Vec::new();
        if let Some(params) = d.params() {
            for p in params.params() {
                if let Some(n) = p.name() {
                    let nm = self.text(n.span);
                    let local = self.declare_init(&nm, n.span);
                    if p.mode().is_none() {
                        self.locals[local.0 as usize].param_mode = Some(None);
                        if let Some(ty) = self.tys[local.0 as usize]
                            && !is_copy(self.sigs, ty, 0)
                            && !matches!(ty.kind(), TyKind::Shared(_) | TyKind::Weak(_))
                        {
                            self.lent_params.insert(local.0);
                            own_params.push(local.0);
                        }
                    }
                }
            }
        }
        self.closure_ctx.push(ctx);
        let tail = match d.body() {
            Some(b) if b.kind == SyntaxKind::Block => {
                let blk = AstBlock::cast(b).expect("kind");
                self.walk_block(blk, true)?
            }
            Some(b) => self.eval_value(b)?,
            None => Val::none(),
        };
        // s150 (#300): the tail leaves the closure — a capturing
        // closure produced there (`fn(f, g) fn(x) f(g(x))`) is claimed
        // by that exit, its captured values demanded to outlive the
        // frame, exactly as a function's return claims one.
        self.claim_closure_leaving(&tail, e.span);
        // wolf-lang#1203: an answer that is, or holds, a piece of a
        // capture is copied by the machines (see `ClosureCtx`).
        let ctx = self.closure_ctx.pop().expect("pushed above");
        let answer_copy = ctx.answer_copy || Self::carries_capture(&ctx, &tail);
        if !copy_names.is_empty() {
            self.closure_copies.captures.push((e.span, copy_names));
        }
        if answer_copy {
            self.closure_copies.answers.push(e.span);
        }
        // wolf-lang#1197: the tail is the closure's answer, so a lent
        // piece of the closure's own parameter leaving through it is
        // E1002, as at a nested fn's tail (a `return` reaches the same
        // check through `demand_outlives_frame`). Only the closure's own
        // parameters: a capture of the enclosing frame's `read` parameter
        // is the closure's capture, and what a capture holds is
        // wolf-lang#1194's.
        let mut answer = Val::none();
        answer.lent = tail
            .lent
            .iter()
            .filter(|(p, _)| own_params.contains(p))
            .copied()
            .collect();
        let at = tail.origin.unwrap_or_else(|| end_span(e.span));
        self.refuse_lent_escape(&answer, at, "returned");
        self.close_scope(end_span(e.span))?;
        self.deferred_depth -= 1;
        self.goto(self.cur, closure_exit);
        self.cur = closure_exit;
        self.exit = saved_exit;
        self.ret_depth = saved_depth;
        if borrowed.is_empty() {
            return Ok(Val::none());
        }
        // s229 (wolf-lang#665): a closure that captured a channel able
        // to carry bytes sends what it is called with, and what it
        // builds wherever it is called.
        let sends = borrowed
            .iter()
            .find_map(|&p| self.capture_reaches_byte_channel(p));
        self.unclaimed_pairs.push((e.span, true));
        Ok(Val {
            sites: Vec::new(),
            views: Vec::new(),
            region: None,
            origin: Some(e.span),
            region_fields: Vec::new(),
            borrowed,
            lent: Vec::new(),
            sends,
            payload: Vec::new(),
            reaches: captured.reaches,
            captures: Vec::new(),
        })
    }

    /// wolf-lang#1194 (`[type.fn.value]`): record one capture of the
    /// closure being built. A capture rooted at the caller's value — a
    /// `read` or `mut` parameter, or a binding that holds a `read`
    /// parameter's value — whose type can reach shared storage is copied
    /// whole into the closure where it is built; a capture of a value this
    /// frame owns keeps the header copy, since the closure is its only
    /// holder once the frame ends.
    fn note_capture(
        &self,
        ctx: &mut ClosureCtx,
        copy_names: &mut Vec<String>,
        name: &str,
        local: u32,
    ) {
        if let Some(h) = self.holds.get(&local) {
            ctx.captured_sites.extend(h.keys().copied());
        }
        if let Some(h) = self.shares.get(&local) {
            ctx.captured_sites.extend(h.keys().copied());
        }
        if self.lent_params.contains(&local) {
            ctx.captured_lent.insert(local);
        }
        let held = self.lent_holds.get(&local);
        if let Some(m) = held {
            ctx.captured_lent.extend(m.keys().copied());
        }
        let callers = self.lent_params.contains(&local)
            || held.is_some_and(|m| !m.is_empty())
            || self.locals[local as usize].param_mode == Some(Some(wolf_ast::ParamMode::Mut));
        let shares = self.tys[local as usize].is_none_or(|t| self.may_share(t, 0));
        if callers && shares && !self.locals[local as usize].is_copy {
            copy_names.push(name.to_string());
        }
    }

    /// wolf-lang#1203: is this answer, or does it hold, a piece of one of
    /// the closure's captures — a site a captured local holds, or a
    /// `read` parameter's lend a capture carries?
    fn carries_capture(ctx: &ClosureCtx, v: &Val) -> bool {
        v.sites.iter().any(|s| ctx.captured_sites.contains(s))
            || v.views.iter().any(|s| ctx.captured_sites.contains(s))
            || v.lent.iter().any(|(p, _)| ctx.captured_lent.contains(p))
    }

    /// `select { … }` — arms are alternative branches (exactly one
    /// commits, [conc.select.ready]): a fan/join diamond, one scope
    /// per arm with its binder.
    fn eval_select(&mut self, e: &'t GreenNode) -> R<Val> {
        let d = wolf_ast::SelectExpr::cast(e).expect("kind");
        // Evaluate every arm's source/duration head in the fan block
        // (readiness is observed before any arm body runs).
        let arms: Vec<_> = d.arms().collect();
        for arm in &arms {
            let body = arm.body();
            let head = arm
                .syntax()
                .nodes()
                .filter(|n| wolf_ast::is_expr_kind(n.kind))
                .find(|n| body.is_none_or(|b| !std::ptr::eq(*n as *const _, b as *const _)));
            if let Some(h) = head {
                match self.as_place(h) {
                    Some((place, _)) => self.emit_read(place, h.span),
                    None => {
                        self.eval_value(h)?;
                    }
                }
            }
        }
        let fan = self.cur;
        // `[conc.select.ready]` (wolf-lang#1143): with no timeout arm, a
        // cancellation that reaches a select that can block leaves it as
        // `?` would — an error edge out of the frame from the fan, running
        // errdefers and defers (LIFO) — and the must-join dataflow counts
        // it as a path out of the frame like any `?` (`[conc.proc.arg]`).
        // The `cancelled` tag carries no payload.
        if arms.iter().any(|a| !a.is_timeout()) && !arms.iter().any(|a| a.is_timeout()) {
            let err = self.new_block();
            self.goto(fan, err);
            self.cur = err;
            self.emit_defers(0, true)?;
            self.end_regions(self.ret_depth, &[], e.span);
            let exit = self.exit;
            self.goto(self.cur, exit);
            self.cur = fan;
        }
        let join = self.new_block();
        for arm in &arms {
            let arm_block = self.new_block();
            self.goto(fan, arm_block);
            self.cur = arm_block;
            // s233 (wolf-lang#678): an arm that receives from a local
            // receives an exit when that local is a proc's monitor —
            // the proc is gone ([conc.proc.kill] step 4 delivers after
            // its regions are freed).
            if !arm.is_timeout() {
                let body = arm.body();
                let head = arm
                    .syntax()
                    .nodes()
                    .filter(|n| wolf_ast::is_expr_kind(n.kind))
                    .find(|n| body.is_none_or(|b| !std::ptr::eq(*n as *const _, b as *const _)));
                if let Some(l) = head.and_then(|h| self.path_local(h)) {
                    self.proc_event(crate::procjoin::Ev::RecvExit(l));
                }
            }
            self.push_scope();
            if let Some(pat) = arm.pattern() {
                let mut binds = Vec::new();
                collect_binding_spans(pat, &mut binds);
                for span in binds {
                    let name = self.text(span);
                    self.declare_init(&name, span);
                }
            }
            if let Some(b) = arm.body() {
                match b.kind {
                    SyntaxKind::Block => {
                        let blk = AstBlock::cast(b).expect("kind");
                        self.walk_block(blk, false)?;
                    }
                    _ => {
                        self.eval_value(b)?;
                    }
                }
            }
            self.close_scope(end_span(arm.syntax().span))?;
            self.goto(self.cur, join);
        }
        if arms.is_empty() {
            self.goto(fan, join);
        }
        self.cur = join;
        Ok(Val::none())
    }

    /// `when (a, b) { … }` — operands are read (acquisition borrows
    /// the cells), simple paths rebind to their payloads over the
    /// body ([conc.when.body]).
    fn eval_when(&mut self, e: &'t GreenNode) -> R<Val> {
        let d = wolf_ast::WhenExpr::cast(e).expect("kind");
        self.push_scope();
        for op in d.operands() {
            match self.as_place(op) {
                Some((place, _)) => self.emit_read(place, op.span),
                None => {
                    self.eval_value(op)?;
                }
            }
            if op.kind == SyntaxKind::PathExpr
                && let Some(t) = wolf_ast::PathExpr::cast(op).and_then(|p| p.ident())
            {
                let name = self.text(t.span);
                self.declare_init(&name, t.span);
            }
        }
        let out = match d.body() {
            Some(b) => self.walk_block(b, true),
            None => Ok(Val::none()),
        };
        let out = out?;
        self.close_scope(end_span(e.span))?;
        Ok(out)
    }

    /// `spawn proc f(args)` — the handle value is a plain word; the
    /// arguments cross into a failure domain that OUTLIVES this
    /// frame, so they are not lent for a call's extent the way
    /// `f(args)`'s are.
    ///
    /// s170 (wolf-lang#312): but a FROZEN argument is shared, not
    /// moved. `[mem.region.freeze.1]` makes frozen data immutable
    /// forever and shareable across threads, and `[conc.chan.imm]`
    /// says `imm` data crosses by reference with no move — so the
    /// one reason to move a spawn argument (the spawner might still
    /// write it, or free it) cannot arise. Before this, every
    /// argument here went through [`Self::eval_value`], which moves
    /// out of a place whatever the callee's parameter mode is, so
    /// handing one frozen snapshot to two procs was E1001 on the
    /// second `spawn` — while the same two calls written as plain
    /// calls compiled, because [`Self::lower_arg`] reads a `read`
    /// parameter's place instead of moving it. That divergence is
    /// what held ch16 §16.4's snapshot block to one machine.
    ///
    /// Everything else still moves. A proc outlives its spawner, so
    /// a mutable local's bytes cannot be lent to it, and the move is
    /// what makes `[abi.native.procenv]`'s per-proc copy honest.
    fn eval_spawn(&mut self, e: &'t GreenNode) -> R<Val> {
        let d = wolf_ast::SpawnExpr::cast(e).expect("kind");
        // s229 (wolf-lang#678, the spawn twin of #665): the arguments
        // as the frame rule reads them — a proc outlives the frame
        // that spawned it, with whatever it was handed.
        let mut flows: Vec<ArgFlow<'t>> = Vec::new();
        if let Some(args) = d.args() {
            for a in args.args() {
                let Some(v) = a.value() else { continue };
                let mut sites: Vec<SiteId> = Vec::new();
                let mut sends = None;
                match self.as_place(v) {
                    Some((place, _)) if self.frozen_at(place).is_some() => {
                        self.emit_read(place, v.span);
                    }
                    _ => {
                        let av = self.eval_value(v)?;
                        sites.extend(av.sites.iter().copied());
                        sites.extend(av.views.iter().copied());
                        sites.extend(self.captured_sites(v, Some(&av)));
                        sends = av.sends;
                    }
                }
                let ty = self.value_ty(v);
                flows.push(ArgFlow {
                    span: v.span,
                    sites,
                    owned: true,
                    lends: ty.is_none_or(|t| self.may_lend_bytes(t, 0)),
                    store: false,
                    is_str: ty.is_some_and(|t| matches!(t.kind(), TyKind::Prim(Prim::Str))),
                    is_recv: false,
                    muts: Vec::new(),
                    sink: ty.is_none_or(|t| self.reaches_byte_channel(t, 0)),
                    sink_direct: ty.is_some_and(|t| matches!(t.kind(), TyKind::Chan(_))),
                    sink_capture: sends,
                });
            }
        }
        let callee = d
            .proc_path()
            .map(|p| self.text(p.syntax().span))
            .unwrap_or_else(|| "the proc".to_string());
        self.demand_spawn_arguments_outlive(&flows, &callee);
        let args: Vec<Arg<'t>> = d.args().into_iter().flat_map(|a| a.args()).collect();
        let region_args = self.region_args(&args, 0);
        if !region_args.is_empty() {
            let summary = self
                .calls
                .get(&e.span)
                .and_then(|c| c.decl_span)
                .and_then(|ds| self.region_out_table.and_then(|t| t.get(&ds)))
                .cloned()
                .unwrap_or_else(RegionOut::unknown);
            let sends = flows.iter().any(|f| f.sink || f.sink_capture.is_some());
            self.region_arguments_sent(&region_args, &summary, &callee, sends, true);
        }
        self.record_spawn(e, &d, &flows, &callee);
        Ok(Val::none())
    }

    /// s233 (wolf-lang#678's helper half, `[conc.proc.arg]`): what this
    /// spawn tells the must-join check. Arguments that can name a
    /// parameter's bytes or the caller region's raise an obligation the
    /// frame must meet before it returns; in a closure or a nested fn,
    /// any argument that can name bytes and is not a literal does,
    /// against that frame's exit. The spawn is also a call of the proc
    /// entry, so a proc that leaves a grandchild running with its
    /// parameter makes this frame answer for it.
    fn record_spawn(
        &mut self,
        e: &'t GreenNode,
        d: &wolf_ast::SpawnExpr<'t>,
        flows: &[ArgFlow<'t>],
        callee: &str,
    ) {
        use crate::procjoin::{ArgEdge, CallEdge, Ev, SpawnOb};
        self.last_spawn = None;
        let inner = self.in_inner_frame();
        let values: Vec<&'t GreenNode> = d
            .args()
            .into_iter()
            .flat_map(|a| a.args())
            .filter_map(Arg::value)
            .collect();
        let mut marks = BTreeSet::new();
        let mut edges: Vec<ArgEdge> = Vec::new();
        let mut inner_arg: Option<(Span, String)> = None;
        for (k, f) in flows.iter().enumerate() {
            if !f.lends {
                continue;
            }
            let mut fsites = f.sites.clone();
            if let Some(v) = values.get(k) {
                fsites.extend(self.param_bytes_named(v));
            }
            let (m, _) = self.proc_marks(&fsites);
            let literal = values.get(k).is_some_and(|v| self.is_literal_arg(v));
            if inner && inner_arg.is_none() && !literal {
                inner_arg = Some((f.span, self.text(f.span)));
            }
            marks.extend(m.iter().copied());
            edges.push(ArgEdge {
                param: k as u32,
                span: f.span,
                text: self.text(f.span),
                marks: m,
                hit: None,
                opaque: !literal,
            });
        }
        if let Some(key) = self.calls.get(&e.span).and_then(|c| c.decl_span) {
            self.procs.calls.push(CallEdge {
                span: e.span,
                callee: key,
                name: callee.to_string(),
                args: edges,
                ambient_mark: false,
                ambient_hit: None,
                spawn: true,
                inner,
            });
        }
        if marks.is_empty() && inner_arg.is_none() {
            return;
        }
        let ob = self.procs.spawns.len() as u32;
        self.procs.spawns.push(SpawnOb {
            span: e.span,
            callee: callee.to_string(),
            marks,
            inner_exit: inner.then_some(self.exit.0),
            inner_arg,
        });
        self.proc_event(Ev::Gen(ob));
        self.last_spawn = Some(ob);
    }

    fn eval_bin(&mut self, e: &'t GreenNode) -> R<Val> {
        let d = wolf_ast::BinExpr::cast(e).expect("kind");
        let (lhs, rhs) = (d.lhs(), d.rhs());
        let op = d.op().map(|t| t.kind);
        match op {
            // Short-circuit: the right side is control flow.
            Some(SyntaxKind::AmpAmp | SyntaxKind::PipePipe) => {
                if let Some(l) = lhs {
                    self.eval_value(l)?;
                }
                let rhs_block = self.new_block();
                let join = self.new_block();
                self.goto(self.cur, rhs_block);
                self.goto(self.cur, join);
                self.cur = rhs_block;
                if let Some(r) = rhs {
                    self.eval_value(r)?;
                }
                self.goto(self.cur, join);
                self.cur = join;
                Ok(Val::none())
            }
            _ => {
                // s155 (`[type.trait.op]`): an operator carrying a
                // dispatch record is a trait call — its operands are
                // read arguments (lent for the call, never moved), and
                // a non-`Copy` answer is a call result of its own.
                if self.op_dispatches(e.span) {
                    return self.eval_op_dispatch(e, [lhs, rhs]);
                }
                if let Some(l) = lhs {
                    self.eval_value(l)?;
                }
                if let Some(r) = rhs {
                    self.eval_value(r)?;
                }
                if matches!(
                    op,
                    Some(
                        SyntaxKind::Plus
                            | SyntaxKind::Minus
                            | SyntaxKind::Star
                            | SyntaxKind::Slash
                            | SyntaxKind::Percent
                    )
                ) && self.is_checked_int_op(lhs, rhs)
                {
                    self.push(Stmt::CheckedOp { span: e.span });
                    self.blocks[self.cur.0 as usize].trap = true;
                }
                // s153 (wolf-lang#310, `[mem.region.escape]`): `+` on
                // `str` operands builds a fresh `str`
                // (`[type.str.concat]`) — an allocation in the ambient
                // region at the site of the `+`, never in an operand's.
                // The operands' own sites do not flow: their bytes
                // were COPIED into the new allocation. Before s153 the
                // result was a site-free copy view, so a `str` built
                // by `+` inside `region scratch { }` and returned (or
                // sent) read freed bytes with no diagnostic.
                if op == Some(SyntaxKind::Plus) && self.is_str_expr(e.span) {
                    let ty = self.rendered_expr_ty(e.span);
                    let site = self.alloc_site(ty, SiteKind::CallResult, e.span);
                    return Ok(Val::site(site, e.span));
                }
                Ok(Val::none())
            }
        }
    }

    /// s160 (wolf-lang#321, `[mem.region.escape]`): does this call
    /// MATERIALIZE a `str` — build a genuinely new byte sequence —
    /// rather than answer a view of its receiver?
    ///
    /// `[mem.str.view]` names the view side: `trim`/`trim_start`/
    /// `trim_end`, `get`, `strip_prefix`/`strip_suffix`, and the
    /// pieces of `split`/`words`/`lines` are all subslices of the
    /// receiver's own storage and allocate nothing, so they are no
    /// site. The methods of `region_sites::STR_METHOD_SITES` are the
    /// other side — each builds fresh bytes in the ambient region exactly
    /// as `+` does — and the mem tier could not see them, because `str` is
    /// `Copy` and a `Copy` result never made `ret_heap`. That is how
    /// `region scratch { let s = "re".repeat(2); s }` printed `rere` from
    /// freed bytes with no diagnostic on either tier.
    ///
    /// The host builtins of `region_sites::HOST_STR_SITES` are the FREE
    /// producers: each copies its answer into the ambient region (an
    /// ordinary owned `str`), and its row is why `is_str_expr` alone
    /// cannot see it. The name must reach the prelude: a module's own
    /// declaration or a local of the same name wins the bare name
    /// (`[conf.resolve.ambient]`), as `wolf_wir::lower` and the checked
    /// machine read it, and a call to one is a declared call, whose
    /// result may be static or a view of an argument. The list's own
    /// comments say why each name is there, and its test holds it against
    /// the runtime.
    fn is_materializing_str_call(&self, e: &'t GreenNode, cs: Option<&CallSig>) -> bool {
        let Some(d) = CallExpr::cast(e) else {
            return false;
        };
        let Some(callee) = d.callee() else {
            return false;
        };
        if self.is_host_builtin_call(&d, cs)
            && crate::region_sites::HOST_STR_SITES.contains(&self.text(callee.span).as_str())
        {
            return self.is_str_or_str_row(e.span);
        }
        if !self.is_str_expr(e.span) {
            return false;
        }
        let Some(m) = MemberExpr::cast(callee) else {
            return false;
        };
        let Some(name) = m.member() else {
            return false;
        };
        if !crate::region_sites::STR_METHOD_SITES.contains(&self.text(name.span).as_str()) {
            return false;
        }
        // The receiver must be a `str`: a user type with a method by
        // one of these names is somebody else's, and its result is
        // already a call result by the ordinary rule.
        let Some(base) = m.base() else {
            return false;
        };
        let recv = match ParenExpr::cast(base).and_then(|p| p.expr()) {
            Some(inner) => inner,
            None => base,
        };
        self.is_str_expr(recv.span)
    }

    /// s171 (wolf-lang#392, `[mem.str.view]`): does this call answer a
    /// VIEW of a `str` receiver — a subslice of the receiver's own
    /// storage — rather than build fresh bytes?
    ///
    /// The view family of `[mem.region.escape]`: `trim`/`trim_start`/
    /// `trim_end`, `get`, `strip_prefix`/`strip_suffix`, and
    /// `split`/`words`/`lines`, whose LIST is an allocation but whose
    /// pieces are subslices of the receiver ("the LIST is, never the
    /// strings inside it").
    ///
    /// `bytes()` is deliberately NOT here. It is governed by
    /// `[mem.str.view.lend]`, which materializes a real `List[byte]`
    /// copy in exactly the positions that would escape — a `let`
    /// binding or a return — so pinning the receiver's region on it
    /// would refuse programs that copy and are safe.
    fn is_str_view_call(&self, e: &'t GreenNode) -> bool {
        let Some(callee) = CallExpr::cast(e).and_then(|d| d.callee()) else {
            return false;
        };
        let Some(m) = MemberExpr::cast(callee) else {
            return false;
        };
        let Some(name) = m.member() else {
            return false;
        };
        if !matches!(
            self.text(name.span).as_str(),
            "trim"
                | "trim_start"
                | "trim_end"
                | "get"
                | "strip_prefix"
                | "strip_suffix"
                | "split"
                | "words"
                | "lines"
        ) {
            return false;
        }
        // The receiver must be a `str`: a user type with a method by
        // one of these names is somebody else's.
        let Some(base) = m.base() else {
            return false;
        };
        let recv = match ParenExpr::cast(base).and_then(|p| p.expr()) {
            Some(inner) => inner,
            None => base,
        };
        self.is_str_expr(recv.span)
    }

    /// wolf-lang#1115: is this a row whose error payload can name bytes
    /// — a tag carrying a `str` or anything with storage, or a row with
    /// an open tail (unknown, so yes)? Marks and scalar payloads name
    /// none, and their `?` demands nothing.
    fn row_payload_has_bytes(&self, t: Ty<'t>) -> bool {
        let TyKind::ErrUnion(_, row) = t.kind() else {
            return false;
        };
        let sub = |id: TyId| Ty { table: t.table, id };
        match t.table.kind(*row) {
            TyKind::Row { tags, tail } => {
                tail.is_some()
                    || tags
                        .iter()
                        .flat_map(|(_, ps)| ps.iter())
                        .any(|&p| !self.scalar_only(sub(p), 0))
            }
            _ => true,
        }
    }

    /// Is the expression at `span` typed `str`, or `str` behind an
    /// error row (s160)? A raising producer's result is the same
    /// materialization whether or not the row is still on it.
    fn is_str_or_str_row(&self, span: Span) -> bool {
        let Some(t) = self.expr_ty(span) else {
            return false;
        };
        match t.kind() {
            TyKind::Prim(Prim::Str) => true,
            TyKind::ErrUnion(ok, _) => {
                matches!(t.table.kind(*ok), TyKind::Prim(Prim::Str))
            }
            _ => false,
        }
    }

    /// wolf-lang#1377 (`[mem.list.copy-within]`): `List`'s range copy
    /// moves its elements as bytes, which is a whole copy only of an
    /// element that reaches no storage ([`Self::scalar_only`],
    /// `[mem.region.scalar]`). Any other element type — a type parameter
    /// included, which `scalar_only` answers no for — is E1017 at the
    /// method name. The builtin answers this name on every `List`
    /// (`[type.method.resolve]` step (1)), so the receiver's type alone
    /// decides that this is the builtin.
    fn copy_within_class(&mut self, d: &CallExpr<'t>) {
        let Some(m) = d.callee().and_then(MemberExpr::cast) else {
            return;
        };
        let Some(name) = m.member() else {
            return;
        };
        if self.text(name.span) != wolf_sema::prelude::LIST_COPY_WITHIN {
            return;
        }
        let Some(base) = m.base() else {
            return;
        };
        let recv = ParenExpr::cast(base).and_then(|p| p.expr()).unwrap_or(base);
        let Some(t) = self.expr_ty(recv.span) else {
            return;
        };
        let TyKind::List(el) = t.kind() else {
            return;
        };
        let elem = Ty {
            table: t.table,
            id: *el,
        };
        if self.scalar_only(elem, 0) {
            return;
        }
        let shown = render(elem.table, elem.id, &|_| Err("_"));
        let method = wolf_sema::prelude::LIST_COPY_WITHIN;
        self.diags.push(
            Diagnostic::error(
                codes::E1017,
                name.span,
                format!(
                    "`{method}` copies elements as their bytes, and a `{shown}` may hold \
                     storage elsewhere"
                ),
            )
            .with_label("two slots of the list would share that storage")
            .with_note(
                "only an element that reaches no storage is whole as its bytes: an integer, \
                 a float, a `bool`, a `char`, a `byte`, or a tuple, struct, enum or row made \
                 only of those. A `str`'s bytes, a container's buffer, a closure, a handle and \
                 a type parameter all reach storage [mem.region.scalar].",
            )
            .with_note(
                "copy these elements with a loop of index stores, `xs[to + k] = copy \
                 xs[from + k]`, in the order that reads each element before it is \
                 overwritten [mem.list.copy-within].",
            ),
        );
    }

    /// s216 (wolf-lang#618): the receiver's type of a method call
    /// spelled `recv.m(…)` / `(mut recv).m(…)`.
    fn expr_ty_of_receiver(&self, d: &CallExpr<'t>) -> Option<Ty<'_>> {
        let base = MemberExpr::cast(d.callee()?)?.base()?;
        let recv = match ParenExpr::cast(base).and_then(|p| p.expr()) {
            Some(inner) => inner,
            None => base,
        };
        self.expr_ty(recv.span)
    }

    /// s216 (wolf-lang#618): is this method call one of the builtin
    /// surfaces — a receiver whose type sema dispatches to its own
    /// tables (`[type.str]`, the prelude containers and cells, the
    /// conc handles, the raw pointer), never to a declared method?
    /// Mirrors `wolf_sema::check::method_call`'s dispatch.
    fn recv_is_builtin(&self, d: &CallExpr<'t>) -> bool {
        self.expr_ty_of_receiver(d).is_some_and(|t| {
            matches!(
                t.kind(),
                TyKind::Prim(Prim::Str)
                    | TyKind::Shared(_)
                    | TyKind::Weak(_)
                    | TyKind::List(_)
                    | TyKind::Pool(_)
                    | TyKind::Map(..)
                    | TyKind::Chan(_)
                    | TyKind::TaskScope
                    | TyKind::Mutex(_)
                    | TyKind::Proc(_)
                    | TyKind::ExitReason
                    | TyKind::Ptr(_)
            )
        })
    }

    /// s216 (wolf-lang#618): a call to a host builtin by its prelude
    /// name — no declaration (sema records none for the prelude), no
    /// receiver, and no local binding of that name in the way. A host
    /// builtin's `str` lives in the process root arena or in static
    /// data (`wolf_rt`'s `ambient_copy`) and is no site, unless
    /// `region_sites::HOST_STR_SITES` names it: those are built in the
    /// current region, and `is_materializing_str_call` makes each a site.
    fn is_host_builtin_call(&self, d: &CallExpr<'t>, cs: Option<&CallSig>) -> bool {
        if cs.is_some_and(|c| c.decl_span.is_some() || c.has_self) {
            return false;
        }
        let Some(callee) = d.callee() else {
            return false;
        };
        if callee.kind != SyntaxKind::PathExpr {
            return false;
        }
        let name = self.text(callee.span);
        self.lookup(&name).is_none() && wolf_sema::prelude::in_prelude(&name)
    }

    /// Is the expression at `span` typed `str` (s153)?
    fn is_str_expr(&self, span: Span) -> bool {
        self.expr_ty(span)
            .is_some_and(|t| matches!(t.kind(), TyKind::Prim(Prim::Str)))
    }

    /// Does the checker's dispatch table name this operator span
    /// (`[type.trait.op]`: `a + b` on a user type is `Add.add(a, b)`)?
    fn op_dispatches(&self, span: Span) -> bool {
        self.tb.dispatch.iter().any(|(s, _)| *s == span)
    }

    /// An operator that dispatches through a trait, at the mem tier:
    /// each operand is a `read` argument — a place is read and lent
    /// for the call, a temporary is evaluated — and the answer is a
    /// call result: nothing for a `Copy` answer, a fresh site for a
    /// non-`Copy` one (a user `Money` from `Money + Money`).
    fn eval_op_dispatch(
        &mut self,
        e: &'t GreenNode,
        operands: [Option<&'t GreenNode>; 2],
    ) -> R<Val> {
        for side in operands.into_iter().flatten() {
            if let Some((place, _)) = self.as_place(side) {
                self.emit_read(place, side.span);
                self.place_waits(place, side.span);
                self.mark_region_lent(place);
            } else {
                self.eval_value(side)?;
            }
        }
        let ret_heap = self
            .expr_ty(e.span)
            .map(|t| !result_is_copy(self.sigs, t))
            .unwrap_or(false);
        if !ret_heap {
            return Ok(Val::none());
        }
        let ty = self.rendered_expr_ty(e.span);
        let site = self.alloc_site(ty, SiteKind::CallResult, e.span);
        Ok(Val::site(site, e.span))
    }

    /// X3: `+ - * / %` on integer operands trap (overflow/div-zero);
    /// `wrapping[T]` and floats do not.
    fn is_checked_int_op(&self, lhs: Option<&GreenNode>, rhs: Option<&GreenNode>) -> bool {
        let is_int = |n: Option<&GreenNode>| {
            n.and_then(|n| self.expr_tys.get(&n.span))
                .map(|&id| {
                    matches!(
                        self.tb.table.kind(id),
                        TyKind::Prim(p) if p.is_integer() || *p == Prim::Byte
                    )
                })
                .unwrap_or(false)
        };
        is_int(lhs) || is_int(rhs)
    }

    fn eval_if(&mut self, e: &'t GreenNode) -> R<Val> {
        let d = IfExpr::cast(e).expect("kind");
        let Some(header) = d.header() else {
            return self.eval_if_inner(e);
        };
        self.push_scope();
        self.lower_binders(header)?;
        let out = self.eval_if_inner(e)?;
        self.close_scope(end_span(e.span))?;
        Ok(out)
    }

    fn eval_if_inner(&mut self, e: &'t GreenNode) -> R<Val> {
        let d = IfExpr::cast(e).expect("kind");
        // s233: a condition the must-join check can read path by path.
        let pj_cond = d.condition().and_then(|c| self.branch_cond(c));
        if let Some(cond) = d.condition() {
            self.eval_value(cond)?;
        }
        let then_block = self.new_block();
        let join = self.new_block();
        self.goto(self.cur, then_block);
        let cond_block = self.cur;
        self.cur = then_block;
        let mut val = Val::none();
        if let Some(tb) = d.then_block() {
            val.merge(self.walk_block(tb, true)?);
        }
        self.goto(self.cur, join);
        match d.else_branch() {
            Some(else_node) => {
                let else_block = self.new_block();
                self.goto(cond_block, else_block);
                self.cur = else_block;
                match else_node.kind {
                    SyntaxKind::Block => {
                        let b = AstBlock::cast(else_node).expect("kind");
                        val.merge(self.walk_block(b, true)?);
                    }
                    _ => val.merge(self.eval_value(else_node)?),
                }
                self.goto(self.cur, join);
                if let Some((local, cmp, lit)) = pj_cond {
                    self.procs.branches.push(crate::procjoin::Branch {
                        block: cond_block.0,
                        then_b: then_block.0,
                        else_b: else_block.0,
                        local,
                        cmp,
                        lit,
                    });
                }
            }
            None => {
                self.goto(cond_block, join);
                if let Some((local, cmp, lit)) = pj_cond {
                    self.procs.branches.push(crate::procjoin::Branch {
                        block: cond_block.0,
                        then_b: then_block.0,
                        else_b: join.0,
                        local,
                        cmp,
                        lit,
                    });
                }
            }
        }
        self.cur = join;
        Ok(val)
    }

    fn eval_match(&mut self, e: &'t GreenNode) -> R<Val> {
        let d = MatchExpr::cast(e).expect("kind");
        // wolf-lang#1198, wolf-lang#1334: the value of a scrutinee that is
        // not a place — a temporary (`match (xs[0], 1)`, `match (t, 0)`)
        // or a call's result — which every arm binding holds below.
        let mut temp_val: Option<Val> = None;
        let scrut_place = match d.scrutinee() {
            Some(s) => match self.as_place(s) {
                Some((place, _)) => {
                    self.emit_read(place, s.span);
                    Some((place, s.span))
                }
                None => {
                    temp_val = Some(self.eval_value(s)?);
                    None
                }
            },
            None => None,
        };
        let scrut_val = scrut_place.map(|(p, sp)| {
            let mut v = self.val_of_place(p, sp);
            // s165 (#366): a non-`Copy` binding moves its piece out
            // of the scrutinee below — out of the caller's value, when
            // the scrutinee is a `read` parameter.
            v.lent = self.lent_of_place(p, sp);
            v
        });
        // wolf-lang#1092: a guard runs before the arms below it are tested,
        // so what it ends is gone for them. The walk fans every arm out of
        // the scrutinee; a guard that ends a region also leads to each arm
        // below it, and the next one that tests the scrutinee reads it again.
        let again = scrut_val
            .clone()
            .map(|v| self.scalar_strip(d.scrutinee().and_then(|s| self.expr_ty(s.span)), v))
            .or_else(|| temp_val.clone())
            .zip(d.scrutinee())
            .map(|(v, s)| Waiting {
                sites: v.reads(),
                span: s.span,
                seen: self.region_ends.len(),
            });
        let mut guard_failed: Vec<BlockId> = Vec::new();
        let mut test_again = false;
        let mut revived = false;
        let fan = self.cur;
        let join = self.new_block();
        let mut out = Val::none();
        for arm in d.arms() {
            let arm_block = self.new_block();
            self.goto(fan, arm_block);
            for &failed in &guard_failed {
                self.goto(failed, arm_block);
            }
            self.cur = arm_block;
            if test_again
                && (revived
                    || arm
                        .pattern()
                        .is_some_and(|p| p.kind != SyntaxKind::WildcardPat))
            {
                test_again = false;
                self.use_waiting_operands(again.iter().cloned().collect());
            }
            self.push_scope();
            let mut moved_scrut = false;
            if let Some(pat) = arm.pattern() {
                let mut binds = Vec::new();
                collect_binding_spans(pat, &mut binds);
                // `[gram.pat.nullary.scope]`: a bare name that spells a
                // case of the scrutinee's type (`Empty => …`, `gone => …`)
                // tests it and binds nothing, so inside the arm the name
                // resolves as it does outside the `match`. The typechecker
                // binds a local for every other identifier pattern; declare
                // exactly those.
                binds.retain(|s| self.local_tys.contains_key(s));
                for span in binds {
                    let name = self.text(span);
                    let ty = self.local_tys.get(&span).map(|&id| Ty {
                        table: &self.tb.table,
                        id,
                    });
                    let local = self.declare(&name, span, ty);
                    let place = self.places.intern(
                        Place {
                            base: Base::Local(local.0),
                            proj: Vec::new(),
                        },
                        self.locals[local.0 as usize].is_copy,
                    );
                    self.push(Stmt::Init { place, span });
                    // A binding's piece stays in the scrutinee's
                    // region: it inherits the site set.
                    if let Some(sv) = scrut_val.clone() {
                        self.hold(local.0, &sv, span);
                    }
                    // wolf-lang#1198, wolf-lang#1334: a binding over a value
                    // that is not a place holds that whole value, as a
                    // `let` pattern over the same value does
                    // (`bind_pattern_inits`: a destructuring conservatively
                    // gives every binding the whole set). Its lend makes a
                    // return E1002 and a write through it E1014
                    // (`[mem.tier0.mode.read]`); its allocation sites keep
                    // a region's value in its region (`[mem.region.escape]`,
                    // E1010).
                    if let Some(tv) = temp_val.clone() {
                        self.hold(local.0, &tv, span);
                    }
                    // A non-`Copy` binding takes its piece out of a
                    // place scrutinee: field-granular payload paths
                    // are a non-target, so the whole place moves in
                    // this arm (conservative, matching the dynamic
                    // machine's whole-value binding).
                    if !self.locals[local.0 as usize].is_copy
                        && !moved_scrut
                        && let Some((sp, sspan)) = scrut_place
                    {
                        self.emit_move(sp, sspan);
                        moved_scrut = true;
                    }
                }
            }
            if let Some(guard) = arm.guard() {
                // The guard node wraps its condition expression (s27:
                // feeding the wrapper to the walker refused honestly —
                // now the condition itself evaluates).
                if let Some(cond) = guard.nodes().find(|n| wolf_ast::is_expr_kind(n.kind)) {
                    let seen = self.region_ends.len();
                    self.eval_value(cond)?;
                    if self.region_ends.len() > seen {
                        let failed = self.new_block();
                        let passed = self.new_block();
                        self.goto(self.cur, failed);
                        self.goto(self.cur, passed);
                        self.cur = failed;
                        // The binding above takes its piece only when the
                        // arm is taken.
                        if moved_scrut && let Some((place, span)) = scrut_place {
                            self.push(Stmt::Init { place, span });
                            revived = true;
                        }
                        guard_failed.push(failed);
                        test_again = true;
                        self.cur = passed;
                    }
                }
            }
            if let Some(body) = arm.body() {
                out.merge(self.eval_value(body)?);
            }
            self.close_scope(end_span(arm.syntax().span))?;
            self.goto(self.cur, join);
        }
        self.cur = join;
        Ok(out)
    }

    fn eval_while(&mut self, e: &'t GreenNode) -> R<Val> {
        let d = WhileExpr::cast(e).expect("kind");
        let Some(binding) = d.header() else {
            return self.eval_while_plain(e);
        };
        let head = self.new_block();
        let exit = self.new_block();
        self.goto(self.cur, head);
        self.cur = head;
        self.loops.push(LoopFrame {
            break_to: exit,
            continue_to: head,
            scope_depth: self.scopes.len(),
        });
        self.push_scope();
        self.lower_binders(binding)?;
        if let Some(cond) = d.condition() {
            self.eval_value(cond)?;
        }
        let body = self.new_block();
        let failed_test = self.new_block();
        self.goto(self.cur, body);
        self.goto(self.cur, failed_test);
        self.cur = failed_test;
        // The final false test initialized its own binding too. Emit
        // that edge's cleanup without removing the body edge's names.
        self.emit_scope_close(end_span(e.span), false, &mut Val::none())?;
        self.goto(self.cur, exit);
        self.cur = body;
        if let Some(b) = d.body() {
            self.walk_block(b, false)?;
        }
        self.close_scope(end_span(e.span))?;
        self.loops.pop();
        self.goto(self.cur, head);
        self.cur = exit;
        Ok(Val::none())
    }

    fn eval_while_plain(&mut self, e: &'t GreenNode) -> R<Val> {
        let d = WhileExpr::cast(e).expect("kind");
        let head = self.new_block();
        self.goto(self.cur, head);
        self.cur = head;
        if let Some(cond) = d.condition() {
            self.eval_value(cond)?;
        }
        let body = self.new_block();
        let exit = self.new_block();
        self.goto(self.cur, body);
        self.goto(self.cur, exit);
        self.cur = body;
        self.loops.push(LoopFrame {
            break_to: exit,
            continue_to: head,
            scope_depth: self.scopes.len(),
        });
        if let Some(b) = d.body() {
            self.walk_block(b, false)?;
        }
        self.loops.pop();
        self.goto(self.cur, head);
        self.cur = exit;
        Ok(Val::none())
    }

    fn eval_for(&mut self, e: &'t GreenNode) -> R<Val> {
        let d = ForExpr::cast(e).expect("kind");
        // s72, D40 ([mem.iter.excl]): iterating a place is a READ
        // with a claim held for the loop's extent — never a move. The
        // container stays live behind the walk and after it (the
        // E1001 reads-as-moves accident of #15 died here by ruling);
        // mut uses inside the body are E1013's, checked at their own
        // emission sites against the claim stack. A `Copy` iterable
        // is copied at loop entry and carries no claim — the same
        // instant-read model as `Copy` call arguments.
        let mut claimed = false;
        // EG3's R2 (eg03): `LO..HI` / `LO..=HI` with integer-literal
        // bounds, as the half-open range of values the index takes.
        let literal_range = d.iterable().and_then(|it| {
            let r = RangeExpr::cast(it)?;
            let ends: Vec<_> = r.endpoints().collect();
            let [lo, hi] = ends.as_slice() else {
                return None;
            };
            if lo.kind != SyntaxKind::LiteralExpr || hi.kind != SyntaxKind::LiteralExpr {
                return None;
            }
            let lo = int_literal_value(self.text(lo.span).trim())?;
            let hi = int_literal_value(self.text(hi.span).trim())?;
            Some((
                lo,
                if r.is_inclusive() {
                    hi.saturating_add(1)
                } else {
                    hi
                },
            ))
        });
        // s207 (wolf-lang#540, `[mem.region.escape]`): the sites an
        // element may name. A `for` binding is read out of its
        // iterable exactly as `xs[i]` is, so it carries what `xs[i]`
        // carries — the place's sites, or the value's — and a piece of
        // `split`/`words`/`lines` carries its receiver's. Until s207
        // the binding carried nothing, so `for w in s.words() { last =
        // w }` handed `last` out of the region with no diagnostic while
        // `s.split(",")[0]` was E1010.
        let mut elem_sites: Vec<SiteId> = Vec::new();
        // s227 (#660): and the bytes the iterable shares.
        let mut elem_views: Vec<SiteId> = Vec::new();
        // s229 (#665): an element of a list of sending closures is one.
        let mut elem_sends: Option<String> = None;
        // wolf-lang#1092: and names what the closures captured.
        let mut elem_reaches: Vec<SiteId> = Vec::new();
        // wolf-lang#1092: every site the iterable is read from.
        let mut walked: Vec<SiteId> = Vec::new();
        if let Some(iter) = d.iterable() {
            match self.as_place(iter) {
                Some((place, _)) => {
                    self.emit_read(place, iter.span);
                    let iv = self.val_of_place(place, iter.span);
                    walked = iv.reads();
                    elem_reaches = iv.reaches;
                    elem_sites = iv.sites;
                    elem_views = iv.views;
                    elem_sends = iv.sends;
                    if !self.places.is_copy(place) {
                        self.iter_claims.push((place, iter.span));
                        claimed = true;
                    }
                }
                None => {
                    let iv = self.eval_value(iter)?;
                    walked = iv.reads();
                    elem_reaches = iv.reaches;
                    elem_sites = iv.sites;
                    elem_views = iv.views;
                    elem_sends = iv.sends;
                }
            }
            // A channel's own allocation holds no payload's bytes, and
            // `[conc.chan.payload]` already refuses a region-built one.
            if self
                .expr_ty(iter.span)
                .is_some_and(|t| matches!(t.kind(), TyKind::Chan(_)))
            {
                elem_sites.clear();
                walked.clear();
            }
            elem_sites.retain(|s| !self.view_lists.contains(s));
        }
        let head = self.new_block();
        let seen = self.region_ends.len();
        self.goto(self.cur, head);
        let body = self.new_block();
        let exit = self.new_block();
        self.goto(head, body);
        self.goto(head, exit);
        self.cur = body;
        self.push_scope();
        let mut index_locals: Vec<u32> = Vec::new();
        if let Some(pat) = d.pattern() {
            let mut binds = Vec::new();
            collect_binding_spans(pat, &mut binds);
            for span in binds {
                let name = self.text(span);
                let ty = self.local_tys.get(&span).map(|&id| Ty {
                    table: &self.tb.table,
                    id,
                });
                let names_bytes = ty.is_none_or(may_name_bytes);
                let local = self.declare(&name, span, ty);
                index_locals.push(local.0);
                let place = self.places.intern(
                    Place {
                        base: Base::Local(local.0),
                        proj: Vec::new(),
                    },
                    self.locals[local.0 as usize].is_copy,
                );
                self.push(Stmt::Init { place, span });
                if names_bytes && (!elem_sites.is_empty() || !elem_views.is_empty()) {
                    let mut v = Val::none();
                    v.sites = elem_sites.clone();
                    v.views = elem_views.clone();
                    self.hold(local.0, &v, span);
                }
                if elem_sends.is_some() || !elem_reaches.is_empty() {
                    let mut v = Val::none();
                    v.sends = elem_sends.clone();
                    v.reaches = elem_reaches.clone();
                    self.hold(local.0, &v, span);
                }
            }
        }
        self.loops.push(LoopFrame {
            break_to: exit,
            continue_to: head,
            scope_depth: self.scopes.len(),
        });
        let body_mark = self.mark();
        if let Some(b) = d.body() {
            self.walk_block(b, false)?;
        }
        // R2 holds for the one index of a literal range that the body
        // never writes (a `for` binding is assignable, `[gram.pat]`).
        if let (Some(range), [index]) = (literal_range, index_locals.as_slice())
            && !self.locals_written_since(body_mark).contains(index)
        {
            self.induction.insert(*index, range);
        }
        self.loops.pop();
        if claimed {
            self.iter_claims.pop();
        }
        self.close_scope(end_span(e.span))?;
        self.goto(self.cur, head);
        // wolf-lang#1092: each turn reads the iterable again, after what the
        // turn before it ended.
        if let Some(iter) = d.iterable() {
            self.cur = head;
            self.use_waiting_operands(vec![Waiting {
                sites: walked,
                span: iter.span,
                seen,
            }]);
        }
        self.cur = exit;
        Ok(Val::none())
    }

    fn eval_loop(&mut self, e: &'t GreenNode) -> R<Val> {
        let d = wolf_ast::LoopExpr::cast(e).expect("kind");
        let head = self.new_block();
        let exit = self.new_block();
        self.goto(self.cur, head);
        self.cur = head;
        self.loops.push(LoopFrame {
            break_to: exit,
            continue_to: head,
            scope_depth: self.scopes.len(),
        });
        if let Some(b) = d.body() {
            self.walk_block(b, false)?;
        }
        self.loops.pop();
        self.goto(self.cur, head);
        self.cur = exit;
        Ok(Val::none())
    }

    fn eval_else(&mut self, e: &'t GreenNode) -> R<Val> {
        let d = ElseExpr::cast(e).expect("kind");
        let mut out = Val::none();
        // wolf-lang#1199, wolf-lang#1334: what the handler's bindings hold
        // below. The binding is the error's payload: it holds the handled
        // value's lend, since a `read` parameter's error payload is a piece
        // of the parameter as its ok value is (`[mem.tier0.mode.read]`), and
        // the sites the payload's provenance names (wolf-lang#1115's
        // `PayloadFrom`), so a region's payload stays in its region
        // (`[mem.region.escape]`): a site the payload may share, and for a
        // payload its callee built in a region, the call's own result site
        // there. Not the whole handled value's sites: a payload whose bytes
        // are static names none.
        let mut handled = Val::none();
        if let Some(s) = d.scrutinized() {
            let mut sv = self.eval_value(s)?;
            for p in sv.payload.clone() {
                match p {
                    PayloadFrom::Site(site) => {
                        if !handled.sites.contains(&site) {
                            handled.sites.push(site);
                        }
                    }
                    PayloadFrom::Built { region, call } => {
                        for &site in sv.sites.iter().chain(sv.views.iter()) {
                            let a = &self.sites[site.0 as usize];
                            if a.span == call
                                && a.region == region
                                && !handled.sites.contains(&site)
                            {
                                handled.sites.push(site);
                            }
                        }
                    }
                }
            }
            // wolf-lang#1115: the handled value is the ok one; the
            // error, payload and all, went to the handler.
            sv.payload.clear();
            handled.lent = sv.lent.clone();
            out.merge(sv);
        }
        let fallback = self.new_block();
        let join = self.new_block();
        self.goto(self.cur, join); // ok path
        self.goto(self.cur, fallback);
        self.cur = fallback;
        self.push_scope();
        if let Some(pat) = d.handler_pattern() {
            let mut binds = Vec::new();
            collect_binding_spans(pat, &mut binds);
            for span in binds {
                let name = self.text(span);
                let ty = self.local_tys.get(&span).map(|&id| Ty {
                    table: &self.tb.table,
                    id,
                });
                let local = self.declare(&name, span, ty);
                let place = self.places.intern(
                    Place {
                        base: Base::Local(local.0),
                        proj: Vec::new(),
                    },
                    self.locals[local.0 as usize].is_copy,
                );
                self.push(Stmt::Init { place, span });
                self.hold(local.0, &handled, span);
            }
        }
        if let Some(fb) = d.fallback() {
            out.merge(self.eval_value(fb)?);
        }
        // wolf-lang#1335 (`[mem.tier0.mode.read]`): only a value that can
        // reach shared storage is an alias when two paths hold it — the
        // rule `lent_of_place` applies to a place. An `else` whose answer
        // cannot (`o else |e| 0` over an `int` ok type, or a `str`) hands
        // back a copy, so the answer carries no lend; `let n = o else |e|
        // 0; n` already carried none.
        if let Some(t) = self.expr_ty(e.span)
            && !self.may_share(t, 0)
        {
            out.lent.clear();
        }
        self.close_scope(end_span(e.span))?;
        self.goto(self.cur, join);
        self.cur = join;
        Ok(out)
    }

    // ----------------------------------------------------- calls ----

    fn eval_call(&mut self, e: &'t GreenNode) -> R<Val> {
        let d = CallExpr::cast(e).expect("kind");
        let cs = self.calls.get(&e.span).copied();
        // EG3 (eg03): the statement stream before the callee, receiver
        // and arguments lower — what they write is `unstable`.
        let call_mark = self.mark();
        let mut surface = CallSurface {
            callee: cs.map(|c| c.callee.clone()).unwrap_or_else(|| {
                d.callee()
                    .map(|c| self.text(c.span))
                    .unwrap_or_else(|| "<call>".to_string())
            }),
            span: e.span,
            mut_args: Vec::new(),
            read_args: Vec::new(),
            take_args: Vec::new(),
            c_call: cs.map(|c| c.c_call).unwrap_or(false),
            unstable: Vec::new(),
        };
        // s22: a call through the `import c` namespace is unsafe-tier
        // (D11) — the ring is required, and the call is always emitted
        // as the FFI attribution point ([mem.boundary.ffi]).
        if surface.c_call {
            self.require_unsafe(&format!("the C call `{}`", surface.callee), e.span);
        }
        // kw11 (`[conc.mm.fence]`): the ambient `fence(o)` — sema
        // recorded no call surface for it, exactly where the name is
        // the builtin's. Every order but `seq_cst` is raw-tier (E1301:
        // a weaker fence is reasoned about only beside raw accesses);
        // the operand is a mark, never evaluated.
        if cs.is_none()
            && let Some(callee) = d.callee()
            && callee.kind == SyntaxKind::PathExpr
            && self.text(callee.span) == "fence"
        {
            let arg = d
                .args()
                .into_iter()
                .flat_map(|a| a.args())
                .find_map(Arg::value);
            let o = arg.map(|a| wolf_ast::atomic::order_operand(a, |s| self.text(s)));
            if !matches!(
                o,
                Some(wolf_ast::atomic::OrderOperand::Mark(
                    wolf_ast::atomic::Order::SeqCst
                ))
            ) {
                self.require_unsafe("a fence weaker than `Order.seq_cst`", e.span);
            }
            return Ok(Val::none());
        }
        self.copy_within_class(&d);
        // Sites whose data the callee receives by `take`/`mut`: it
        // may embed them in the result (the conservative carry).
        let mut carry: Vec<SiteId> = Vec::new();
        // s171 (#392): the receiver's own sites, kept apart from
        // `carry` because a `[mem.str.view]` product subslices the
        // RECEIVER and never an argument — `s.strip_prefix(p)` views
        // `s`, so `p`'s sites must not attach to the result.
        let mut recv_sites: Vec<SiteId> = Vec::new();
        // s216 (wolf-lang#618): the sites a `read` argument names, for
        // a call whose `str` result may be a view of an argument's
        // bytes (see `declared_str` below). Kept apart from `carry`,
        // which feeds every non-`Copy` result as before.
        let mut read_sites: Vec<SiteId> = Vec::new();
        // s227 (wolf-lang#660): every argument as the kept-argument
        // rule reads it ([`Self::flow_kept_arguments`]).
        let mut flows: Vec<ArgFlow<'t>> = Vec::new();
        // s227: the bytes each argument's value shares (`Val::views`),
        // in argument order.
        let mut arg_views: Vec<SiteId> = Vec::new();
        // The receiver, when the resolved callee takes `self` and the
        // call site spells `recv.method(…)`.
        let mut receiver_done = false;
        // kw11: the argument slots that are order operands (marks,
        // never evaluated) when this is an atomic operation on `*T`.
        let mut atomic_orders: &[usize] = &[];
        // s150 (`[conc.chan.payload]`): `ch.send(v)` — the payload
        // leaves this frame for a receiver, so it is demanded to
        // outlive the frame exactly as a returned value is.
        let mut chan_send = false;
        // s233 (wolf-lang#678): the call as the must-join check reads
        // it — each argument's marks, the handles it is handed, and a
        // join or an exit received through the receiver.
        let mut pj_args: Vec<crate::procjoin::ArgEdge> = Vec::new();
        let mut pj_vias: Vec<(u32, u32)> = Vec::new();
        let mut pj_recv: Option<crate::procjoin::Ev> = None;
        // s233: how many of `arg_views` are the receiver's.
        let mut recv_views = 0usize;
        // s255 (`[mem.region.outer-write]`): the root local of a `mut`
        // `List`/`Map` receiver — its growth, and a `copy` pushed into
        // it, land in the container's own region.
        let mut recv_container_root: Option<u32> = None;
        // s270b (wolf-lang#948, `[mem.region.outer-write]`): a builtin
        // store's PLAIN element whose copy reaches the heap — the value
        // wolf-lang#385 copies into the container, in the AMBIENT region
        // (`deep_copy_in`, `__wolf_rt_list32_copy`): its span and type.
        let mut stored_copy: Option<(Span, String)> = None;
        // s255: each `mut` argument's place with the callee's declared
        // index for it (the receiver is 0), for the ambient-clean table.
        let mut mut_arg_index: Vec<(PlaceId, u32)> = Vec::new();
        // wolf-lang#1275: a `read` receiver's lend, when the receiver is a
        // place; it begins before the first argument is evaluated.
        let mut recv_reads: Vec<(PlaceId, Span)> = Vec::new();
        if let Some(cs) = cs
            && cs.has_self
            && let Some(callee) = d.callee()
            && callee.kind == SyntaxKind::MemberExpr
            && let Some(m) = MemberExpr::cast(callee)
            && let Some(base) = m.base()
        {
            let selfp = cs.params.first().cloned();
            let recv_expr = match ParenExpr::cast(base) {
                Some(p) if p.mode().is_some() => p.expr().unwrap_or(base),
                _ => base,
            };
            chan_send = cs.callee == "send"
                && matches!(
                    self.expr_ty(recv_expr.span).map(|t| t.kind().clone()),
                    Some(TyKind::Chan(_))
                );
            if let Some(selfp) = selfp {
                self.lower_receiver(
                    recv_expr,
                    base.span,
                    &selfp,
                    &mut surface,
                    &mut carry,
                    &mut recv_sites,
                    &mut arg_views,
                )?;
                if selfp.mode.is_none() && self.as_place(recv_expr).is_some() {
                    recv_reads = surface.read_args.clone();
                }
                recv_views = arg_views.len();
                // s227 (#660): the receiver is the call's first
                // argument in the kept-argument rule too.
                let ty = self.value_ty(recv_expr);
                // s255: a `mut` receiver is parameter 0; a `mut`
                // container receiver's root is where its growth lands.
                if selfp.mode == Some(ParamMode::Mut)
                    && let Some(&(place, _)) = surface.mut_args.first()
                {
                    mut_arg_index.push((place, 0));
                    if ty.is_some_and(|t| self.is_container_ty(t, 0))
                        && let Base::Local(l) = self.places.get(place).base
                    {
                        recv_container_root = Some(l);
                    }
                }
                let mut sites: Vec<SiteId> = carry.clone();
                sites.extend(recv_sites.iter().copied());
                sites.extend(arg_views.iter().copied());
                sites.extend(self.captured_sites(recv_expr, None));
                flows.push(ArgFlow {
                    span: base.span,
                    sites,
                    owned: selfp.mode.is_some(),
                    lends: ty.map(|t| self.may_lend_bytes(t, 0)).unwrap_or(true),
                    store: false,
                    is_str: false,
                    is_recv: true,
                    muts: surface.mut_args.iter().map(|&(p, _)| (p, ty)).collect(),
                    sink: ty.is_none_or(|t| self.reaches_byte_channel(t, 0)),
                    sink_direct: ty.is_some_and(|t| matches!(t.kind(), TyKind::Chan(_))),
                    sink_capture: match self.as_place(recv_expr) {
                        Some((place, _)) => self.val_of_place(place, base.span).sends,
                        None => None,
                    },
                });
                // s233: the receiver is parameter 0.
                if let Some(f) = flows.last() {
                    let fsites = f.sites.clone();
                    let (fspan, flends) = (f.span, f.lends);
                    if flends {
                        let (m, hit) = self.proc_marks(&fsites);
                        pj_args.push(crate::procjoin::ArgEdge {
                            param: 0,
                            span: fspan,
                            text: self.text(fspan),
                            marks: m,
                            hit,
                            opaque: !self.is_literal_arg(recv_expr),
                        });
                    }
                }
                let recv_proc = self
                    .expr_ty(recv_expr.span)
                    .is_some_and(|t| matches!(t.kind(), TyKind::Proc(_)));
                if let Some(l) = self.path_local(recv_expr) {
                    if recv_proc && cs.callee == "join" {
                        pj_recv = Some(crate::procjoin::Ev::Join(l));
                    } else if cs.callee == "recv" {
                        pj_recv = Some(crate::procjoin::Ev::RecvExit(l));
                    } else if recv_proc {
                        pj_vias.push((0, l));
                    }
                }
            }
            // s21: `clone()` on a `shared` receiver is the recorded
            // dup — Perceus inserts RC ops at genuine fan-out only,
            // and explicit clones are exactly that set today.
            if cs.callee == "clone"
                && matches!(
                    self.expr_ty(recv_expr.span).map(|t| t.kind().clone()),
                    Some(TyKind::Shared(_))
                )
                && matches!(
                    recv_expr.kind,
                    SyntaxKind::PathExpr | SyntaxKind::MemberExpr
                )
                && let Some((place, _)) = self.as_place(recv_expr)
            {
                self.push(Stmt::Dup {
                    place,
                    span: e.span,
                });
            }
            // s22: strict-provenance ops on a raw-pointer receiver
            // (RFC 3559's shape) — ring-gated derivations, recorded
            // for attribution; deriving is never an access
            // (creation-is-not-a-use). `is_null` is a plain compare
            // and stays free.
            if matches!(
                self.expr_ty(recv_expr.span).map(|t| t.kind().clone()),
                Some(TyKind::Ptr(_))
            ) && matches!(
                cs.callee.as_str(),
                "addr" | "with_addr" | "expose" | "with_exposed"
            ) {
                self.require_unsafe(&format!("the provenance op `{}`", cs.callee), e.span);
                let ptr = self.text(recv_expr.span);
                if matches!(cs.callee.as_str(), "expose" | "with_exposed") {
                    let dir = if cs.callee == "expose" {
                        "ptr->int"
                    } else {
                        "int->ptr"
                    };
                    self.push(Stmt::Expose {
                        what: ptr.clone(),
                        dir,
                        span: e.span,
                    });
                }
                self.push(Stmt::ProvOp {
                    op: cs.callee.clone(),
                    ptr,
                    span: e.span,
                });
            }
            // kw07 (`[mem.unsafe.volatile]`): a volatile read or write
            // is an ACCESS through the pointer — ring-gated like `p[i]`
            // and recorded as the same raw access, so the dynamic rows
            // (P1–P4, L1, L2, and L3 for a misaligned address) are
            // attributed to it.
            if matches!(
                self.expr_ty(recv_expr.span).map(|t| t.kind().clone()),
                Some(TyKind::Ptr(_))
            ) && matches!(cs.callee.as_str(), "read_volatile" | "write_volatile")
            {
                let write = cs.callee == "write_volatile";
                self.require_unsafe(
                    if write {
                        "a volatile write"
                    } else {
                        "a volatile read"
                    },
                    e.span,
                );
                let ptr = self.text(recv_expr.span);
                if write {
                    self.push(Stmt::RawWrite { ptr, span: e.span });
                } else {
                    self.push(Stmt::RawRead { ptr, span: e.span });
                }
            }
            // kw11 (`[conc.mm.atomic.raw]`): an atomic operation is an
            // ACCESS through the pointer — ring-gated like `p[i]` and
            // recorded as the raw read and/or write it is, so the
            // dynamic rows (P1–P4, L1, L2, and L4 for a misaligned
            // address) are attributed to it.
            if matches!(
                self.expr_ty(recv_expr.span).map(|t| t.kind().clone()),
                Some(TyKind::Ptr(_))
            ) && let Some(op) = wolf_ast::atomic::AtomicOp::from_method(&cs.callee)
            {
                self.require_unsafe(&format!("the atomic operation `{}`", cs.callee), e.span);
                let ptr = self.text(recv_expr.span);
                if op.reads() {
                    self.push(Stmt::RawRead {
                        ptr: ptr.clone(),
                        span: e.span,
                    });
                }
                if op.writes() {
                    self.push(Stmt::RawWrite { ptr, span: e.span });
                }
                atomic_orders = op.order_slots();
            }
            receiver_done = true;
        }
        // A constructor's callee is a type head (`Node`, or the s21
        // `List[handle Node]` bracket form), not a value — nothing to
        // evaluate.
        let is_ctor = cs.map(|c| c.ctor).unwrap_or(false);
        // wolf-lang#1115: an error-row tag raised with a payload
        // (`Failed("bound {n}")`): sema checks it against the expected
        // row and records no call signature, the callee names no local,
        // and the name is one of the value's row's tags (a host stub
        // such as `str_from_utf8` is typed as a row too, but its name is
        // no tag). Its payload's sites are the payload's provenance
        // ([`Val::payload`]).
        let tag_ctor = cs.is_none()
            && d.callee()
                .filter(|c| c.kind == SyntaxKind::PathExpr)
                .and_then(PathExpr::cast)
                .and_then(|p| p.ident())
                .map(|t| self.text(t.span))
                .is_some_and(|name| {
                    self.lookup(&name).is_none()
                        && self.expr_ty(e.span).is_some_and(|t| match t.kind() {
                            TyKind::ErrUnion(_, row) => match t.table.kind(*row) {
                                TyKind::Row { tags, .. } => tags.iter().any(|(n, _)| *n == name),
                                _ => false,
                            },
                            _ => false,
                        })
                });
        let mut tag_payload: Vec<SiteId> = Vec::new();
        // s229 (#665): the called closure's capture that reaches a
        // channel carrying bytes, when there is one.
        let mut callee_sink: Option<SentFlow> = None;
        // s229: the arguments of a call with no resolved signature (a
        // closure called through its binding), as the sent-argument
        // rule reads them. Kept apart from `flows`, which feeds s227's
        // rule for declared callees.
        let mut loose: Vec<ArgFlow<'t>> = Vec::new();
        if !receiver_done
            && !is_ctor
            && let Some(callee) = d.callee()
        {
            // Callee expressions with effects: a fn-typed place is
            // read; a member path's base may be one.
            // s229 (wolf-lang#665): a called closure sends through
            // what it CAPTURED (`Val::sends`).
            let sends = match callee.kind {
                SyntaxKind::PathExpr | SyntaxKind::MemberExpr => match self.as_place(callee) {
                    Some((place, _)) => {
                        self.emit_read(place, callee.span);
                        self.place_waits(place, callee.span);
                        self.val_of_place(place, callee.span).sends
                    }
                    None => None,
                },
                _ => self.eval_value(callee)?.sends,
            };
            callee_sink = sends.map(|text| SentFlow {
                span: callee.span,
                text,
                captured: true,
                direct: false,
            });
        }
        // Arguments, left to right.
        let args: Vec<Arg<'_>> = d.args().into_iter().flat_map(|a| a.args()).collect();
        let offset = usize::from(cs.map(|c| c.has_self).unwrap_or(false));
        let mut ctor_parts: Vec<(Val, Span)> = Vec::new();
        // Spelled `mut` arguments seen so far, in evaluation order —
        // the claims a later argument may read but not write, move or
        // claim again (s168, s186's `[mem.tier0.excl.4]`). s192
        // (wolf-lang#487): a `mut` receiver is the call's first
        // argument, so its claims (the view set's fields, when it
        // names one) seed the list. Nothing else has reached the
        // surface's `mut` list yet. Before s192 the receiver stayed
        // out, and `(mut xs).push({ xs = [9]; 5 })` ran and lost the
        // push on every lane.
        let mut arg_muts: Vec<(PlaceId, Span)> = surface.mut_args.clone();
        self.receiver_claims
            .extend(arg_muts.iter().map(|&(_, s)| s));
        // wolf-lang#1275: the `read` lends of the arguments seen so far,
        // each begun when its argument was evaluated; a later argument may
        // read them but not write, move or claim them. A `read` receiver's
        // seeds the list, and a report against it names the receiver.
        let mut arg_reads: Vec<(PlaceId, Span)> = recv_reads;
        self.receiver_claims
            .extend(arg_reads.iter().map(|&(_, s)| s));
        for (i, arg) in args.iter().enumerate() {
            let Some(v) = Arg::value(*arg) else { continue };
            if atomic_orders.contains(&i) {
                continue;
            }
            let site_mode = Arg::mode(*arg);
            let declared = cs.and_then(|c| c.params.get(i + offset));
            match (cs, declared) {
                (Some(cs), Some(param)) if cs.ctor => {
                    if let Some(mode) = site_mode {
                        self.mode_mismatch(cs, param, *arg, v, Some(mode), None);
                    }
                    let pv = self.eval_value(v)?; // payloads move in
                    ctor_parts.push((pv, v.span));
                }
                (Some(cs), Some(param)) => {
                    let before = (
                        carry.len(),
                        read_sites.len(),
                        surface.mut_args.len(),
                        arg_views.len(),
                    );
                    self.arg_sends = None;
                    // s255 (`[mem.region.outer-write]`): a `copy` pushed
                    // into an outer container is aimed at the
                    // container's own region.
                    let mut materialized = false;
                    if param.store
                        && let Some(l) = recv_container_root
                        && self.is_outer_write(l)
                        && self.is_copy_prefix(v)
                    {
                        self.copy_target = Some(self.outer_target(l, true));
                        materialized = true;
                    }
                    let lowered = self.lower_arg(
                        cs,
                        param,
                        *arg,
                        v,
                        site_mode,
                        &mut surface,
                        &mut carry,
                        &mut read_sites,
                        &mut arg_views,
                        &mut arg_muts,
                        &mut arg_reads,
                        chan_send,
                    );
                    self.copy_target = None;
                    lowered?;
                    let arg_sends = self.arg_sends.take();
                    // s255: this argument's `mut` places, by the
                    // callee's declared index.
                    for &(p, _) in &surface.mut_args[before.2..] {
                        mut_arg_index.push((p, (i + offset) as u32));
                    }
                    // s227 (#660): what this argument put on the
                    // call, by itself.
                    let ty = self.value_ty(v);
                    // s270b (wolf-lang#948): a builtin store's element
                    // passed PLAINLY is copied into the container
                    // (wolf-lang#385), and the lowering makes that copy
                    // in the AMBIENT region (`deep_copy_in`) — never the
                    // container's — whenever the copy reaches the heap. A
                    // `take` moves the value itself (its own sites ride
                    // below, as an owned argument's) and a `copy` aimed at
                    // an outer container is made in that container's region
                    // (s255); neither makes this second copy.
                    if param.store
                        && site_mode != Some(ParamMode::Take)
                        && !materialized
                        && ty.is_some_and(|t| self.copy_reaches_heap(t, 0))
                    {
                        let rendered = ty
                            .map(|t| render(t.table, t.id, &|_| Err("_")))
                            .unwrap_or_else(|| "?".to_string());
                        stored_copy = Some((v.span, rendered));
                    }
                    // s252 (`[mem.region.scalar]`): a scalar-only
                    // argument names nothing — not a parameter's
                    // pseudo-site either — for the result or another
                    // argument to carry.
                    if ty.is_some_and(|t| self.scalar_only(t, 0)) {
                        carry.truncate(before.0);
                        read_sites.truncate(before.1);
                        arg_views.truncate(before.3);
                    }
                    let mut sites: Vec<SiteId> = carry[before.0..].to_vec();
                    sites.extend(read_sites[before.1..].iter().copied());
                    sites.extend(arg_views[before.3..].iter().copied());
                    // wolf-lang#1505: a builtin store keeps a temporary
                    // whole (it has no other owner to copy it for).
                    let stored = param.store
                        && (site_mode == Some(ParamMode::Take)
                            || (sites.iter().any(|s| self.region_arg_sites.contains(s))
                                && self.as_place(v).is_none()));
                    flows.push(ArgFlow {
                        span: v.span,
                        sites,
                        owned: param.mode.is_some() || stored,
                        lends: ty.map(|t| self.may_lend_bytes(t, 0)).unwrap_or(true),
                        store: param.store,
                        is_str: ty.is_some_and(|t| matches!(t.kind(), TyKind::Prim(Prim::Str))),
                        is_recv: false,
                        muts: surface.mut_args[before.2..]
                            .iter()
                            .map(|&(p, _)| (p, ty))
                            .collect(),
                        sink: ty.is_none_or(|t| self.reaches_byte_channel(t, 0)),
                        sink_direct: ty.is_some_and(|t| matches!(t.kind(), TyKind::Chan(_))),
                        sink_capture: arg_sends,
                    });
                    // s233: what this argument hands a callee that may
                    // leave a proc running with it.
                    let pidx = (i + offset) as u32;
                    if ty.is_none_or(|t| self.may_lend_bytes(t, 0)) {
                        let mut psites = flows.last().map(|f| f.sites.clone()).unwrap_or_default();
                        psites.extend(self.captured_sites(v, None));
                        psites.extend(self.param_bytes_named(v));
                        let (m, hit) = self.proc_marks(&psites);
                        pj_args.push(crate::procjoin::ArgEdge {
                            param: pidx,
                            span: v.span,
                            text: self.text(v.span),
                            marks: m,
                            hit,
                            opaque: !self.is_literal_arg(v),
                        });
                    }
                    if ty.is_some_and(|t| matches!(t.kind(), TyKind::Proc(_)))
                        && let Some(l) = self.path_local(v)
                    {
                        pj_vias.push((pidx, l));
                    }
                }
                _ => {
                    // No resolved signature (builtin `print`, host
                    // stubs, or error-suppressed): arguments are
                    // reads — never silent moves.
                    let mut sites: Vec<SiteId> = Vec::new();
                    if let Some((place, _)) = self.as_place(v) {
                        self.emit_read(place, v.span);
                        self.place_waits(place, v.span);
                        if callee_sink.is_some() {
                            sites.extend(self.sites_of_place(place).into_iter().map(|(s, _)| s));
                            sites.extend(self.views_of_place(place));
                            sites.extend(self.captured_sites(v, None));
                        }
                        if tag_ctor {
                            tag_payload
                                .extend(self.sites_of_place(place).into_iter().map(|(s, _)| s));
                            tag_payload.extend(self.views_of_place(place));
                        }
                    } else {
                        let av = self.eval_value(v)?;
                        if callee_sink.is_some() {
                            sites.extend(av.sites.iter().copied());
                            sites.extend(av.views.iter().copied());
                            sites.extend(self.captured_sites(v, Some(&av)));
                        }
                        if tag_ctor {
                            tag_payload.extend(av.sites.iter().copied());
                            tag_payload.extend(av.views.iter().copied());
                        }
                    }
                    // s229 (#665): a closure that captured a channel is
                    // being called — its arguments are what it may send.
                    if callee_sink.is_some() {
                        let ty = self.value_ty(v);
                        loose.push(ArgFlow {
                            span: v.span,
                            sites,
                            owned: false,
                            lends: ty.is_none_or(|t| self.may_lend_bytes(t, 0)),
                            store: false,
                            is_str: ty.is_some_and(|t| matches!(t.kind(), TyKind::Prim(Prim::Str))),
                            is_recv: false,
                            muts: Vec::new(),
                            sink: false,
                            sink_direct: false,
                            sink_capture: None,
                        });
                    }
                }
            }
        }
        if !surface.mut_args.is_empty()
            || !surface.read_args.is_empty()
            || !surface.take_args.is_empty()
        {
            for &(place, span) in surface
                .mut_args
                .iter()
                .chain(surface.read_args.iter())
                .chain(surface.take_args.iter())
            {
                self.check_view(place, span);
            }
        }
        // -------------------------------- region attribution (s19) --
        // Enum construction is an allocation site like a struct
        // literal; payloads must be co-located.
        if cs.map(|c| c.ctor).unwrap_or(false) {
            let ty = self.rendered_expr_ty(e.span);
            let site = self.alloc_site(ty, SiteKind::Lit, e.span);
            let region = self.sites[site.0 as usize].region;
            if self
                .expr_ty(e.span)
                .is_some_and(|t| matches!(t.kind(), TyKind::Chan(_)))
            {
                self.channel_sites.insert(site);
            }
            let mut val = Val::site(site, e.span);
            for (pv, sp) in ctor_parts {
                if let Some(r) = pv.region {
                    // The payload owns the region: an iso edge, with
                    // the constructed value as parent
                    // ([mem.region.edge.iso]).
                    self.moved_region[r.0 as usize] = true;
                    self.region_arrived(r);
                    self.region_parent.insert(r.0, region);
                }
                self.demand_store(&pv, region, Some(e.span), sp, false);
                val.merge(pv);
            }
            val.region = None;
            return Ok(val);
        }
        // A real call: the callee's default scheme (Cyclone rules)
        // says its result — and anything it keeps — lands in *its*
        // caller's region, which is this function's ambient at the
        // call site ([mem.region.create.3], D12). A non-`Copy` result
        // is therefore an ambient allocation here; `mut` arguments
        // may legally be replaced with fresh ambient allocations, so
        // they gain the call site too.
        //
        // "And anything it keeps" is the half no SITE records: a
        // callee that builds a list and returns its length allocates
        // into this ambient and hands back an int. #192 — mark the
        // ambient so W1001 cannot call it empty on the strength of a
        // site list that never had a chance to see those bytes.
        let ambient_here = self.ambient();
        self.callee_ambient.push(ambient_here);
        let ret_ty = self.expr_tys.get(&e.span).map(|&id| Ty {
            table: &self.tb.table,
            id,
        });
        // A region return counts behind an error row too (s73:
        // `ch.recv()` on a `channel[region]` is `region ! {closed,
        // cancelled}` — the ok half is the fresh region identity).
        let ret_region = match ret_ty.map(|t| t.kind().clone()) {
            Some(TyKind::RegionTy) => true,
            Some(TyKind::ErrUnion(ok, _)) => {
                matches!(ret_ty.map(|t| t.table.kind(ok)), Some(TyKind::RegionTy))
            }
            _ => false,
        };
        // #192: allocation-free reads THROUGH the error row, the way
        // `ret_region` just did — see [`result_is_copy`].
        let ret_heap = !ret_region
            && ret_ty
                .map(|t| !result_is_copy(self.sigs, t))
                .unwrap_or(false);
        // s252 (#801, `[mem.region.scalar]`): a `mut` argument of a
        // scalar-only type can hold nothing the callee builds — the
        // callee may replace its words, never with storage.
        let scalar_muts: BTreeSet<PlaceId> = flows
            .iter()
            .flat_map(|f| f.muts.iter())
            .filter(|(_, ty)| ty.is_some_and(|t| self.scalar_only(t, 0)))
            .map(|(p, _)| *p)
            .collect();
        // s255 (`[mem.region.outer-write]`): a `mut` argument to a
        // parameter the callee's own lowering proved AMBIENT-CLEAN gains
        // nothing from the call — nothing the callee builds in this
        // ambient can be reached from it afterwards — so it is neither
        // pinned to the call's region nor made to share the other
        // arguments' bytes. The table is keyed by the callee's name
        // span and the parameter's declared index; a callee it does not
        // know (a fn value, a trait method, a C call, a body outside the
        // build) is not clean. The unclean verdict's span is kept for
        // the region's close: E1010 there names the callee's own store.
        let decl = cs.and_then(|c| c.decl_span);
        let mut clean_places: BTreeSet<PlaceId> = BTreeSet::new();
        let mut unclean_at: Vec<(PlaceId, u32, Span)> = Vec::new();
        if let (Some(ds), Some(table)) = (decl, self.mut_clean) {
            for &(p, idx) in &mut_arg_index {
                match table.get(&(ds, idx)) {
                    Some(Ok(())) => {
                        clean_places.insert(p);
                    }
                    Some(Err(at)) => unclean_at.push((p, idx, *at)),
                    None => {}
                }
            }
        }
        let mut_targets: Vec<PlaceId> = surface
            .mut_args
            .iter()
            .map(|(p, _)| *p)
            .filter(|p| {
                !self.places.is_copy(*p) && !scalar_muts.contains(p) && !clean_places.contains(p)
            })
            .collect();
        // s255: a builtin container method's receiver grows in the
        // container's own region (the one its header remembers), never
        // in the block open at the call: the site that stands for the
        // growth is attributed there.
        let builtin_recv_early = receiver_done && self.recv_is_builtin(&d);
        let site_region = match recv_container_root {
            Some(l) if builtin_recv_early => Some(self.outer_target(l, true)),
            _ => None,
        };
        let has_surface = !surface.mut_args.is_empty()
            || !surface.read_args.is_empty()
            || !surface.take_args.is_empty();
        let callee = surface.callee.clone();
        if has_surface || surface.c_call {
            surface.unstable = self.locals_written_since(call_mark);
            self.push(Stmt::Call(surface));
        }
        // s160 (wolf-lang#321): a `str`-producing builtin that
        // materializes is an allocation in the ambient region, the
        // same site `+` mints (s153, #310) — `ret_heap` never saw it,
        // because `str` is `Copy`.
        let str_site = self.is_materializing_str_call(e, cs);
        // s216 (wolf-lang#618, `[mem.region.escape]`): a call to a
        // DECLARED callee — a module or std fn, an impl method, a fn
        // value, a nested fn — whose result is a `str` (or a `str`
        // behind a row). The callee builds in ITS caller's region,
        // which is this frame's ambient at the call (D12,
        // `[mem.region.create.3]`), so a built result is an ambient
        // allocation here exactly as a non-`Copy` result is; and its
        // result may instead be a view of bytes an argument or the
        // receiver names, so those sites ride it too. `str` is `Copy`,
        // so `ret_heap` never saw it: `region scratch { out = build(7) }`
        // handed `out` freed bytes on checked, native and release while
        // lupin traps `region-fault`. The builtins keep their own
        // rules: the `str` surface above (views carry the receiver,
        // the four producers are sites), a container's element read
        // carries the receiver (below), and a host builtin's bytes are
        // the process root's, static, or (for `region_sites::HOST_STR_SITES`)
        // the current region's, a site by name above.
        let builtin_recv = receiver_done && self.recv_is_builtin(&d);
        let static_callee = cs
            .and_then(|c| c.decl_span)
            .is_some_and(|ds| self.static_strs.is_some_and(|set| set.contains(&ds)));
        let declared_str = !ret_heap
            && !ret_region
            && !str_site
            && !static_callee
            && !cs.is_some_and(|c| c.c_call)
            && !builtin_recv
            && !self.is_host_builtin_call(&d, cs)
            && self.is_str_or_str_row(e.span);
        let ret_alloc = ret_heap || str_site || declared_str;
        let mut out = Val::none();
        if ret_alloc || !mut_targets.is_empty() {
            let ty = if ret_alloc {
                self.rendered_expr_ty(e.span)
            } else {
                format!("{callee}(..)")
            };
            let site = match site_region {
                Some(r) => self.alloc_site_in(ty, SiteKind::CallResult, e.span, r),
                None => self.alloc_site(ty, SiteKind::CallResult, e.span),
            };
            if str_site {
                let host = match callee.as_str() {
                    "env_get" => Some("env_get"),
                    "fs_read_text" => Some("fs_read_text"),
                    _ => None,
                };
                if let Some(name) = host {
                    self.host_text_origins.insert(site, name);
                }
            }
            // s255: what E1010 at the region's close says of this site.
            for &(p, idx, at) in &unclean_at {
                if mut_targets.contains(&p)
                    && let Some(cs) = cs
                    && let Some(param) = cs.params.get(idx as usize)
                {
                    self.call_unclean.entry(site).or_insert(UncleanCall {
                        callee: callee.clone(),
                        param: param.name.clone(),
                        at,
                    });
                }
            }
            if ret_heap && self.is_str_view_call(e) {
                self.view_lists.insert(site);
            }
            // s21: a call handing back a `shared`/`weak` cell
            // (`clone`, `downgrade`) — the result is RC-owned, not
            // region-owned.
            if matches!(
                ret_ty.map(|t| t.kind()),
                Some(TyKind::Shared(_) | TyKind::Weak(_))
            ) {
                self.shared_site.insert(site);
                self.rc_cells.push(site);
            }
            if ret_alloc {
                out = Val::site(site, e.span);
                // The operands' sites do NOT flow into a materialized
                // `str`: their bytes were copied into the new
                // allocation, never shared ([mem.region.escape]).
                if ret_heap {
                    for s in carry.iter().copied() {
                        if let Err(i) = out.sites.binary_search(&s) {
                            out.sites.insert(i, s);
                        }
                    }
                }
                // s216 (#618): what a declared `str` result may view —
                // a `take`/`mut` argument's data, a `read` argument's,
                // the receiver's. A parameter's pseudo-site does not
                // ride: its bytes outlive this frame and escape no
                // region in it (s207's rule for `copy`).
                if declared_str {
                    let viewed: Vec<SiteId> = carry
                        .iter()
                        .chain(read_sites.iter())
                        .chain(recv_sites.iter())
                        .copied()
                        .filter(|s| !self.sites[s.0 as usize].kind.is_param())
                        .collect();
                    for s in viewed {
                        if let Err(i) = out.sites.binary_search(&s) {
                            out.sites.insert(i, s);
                        }
                    }
                }
            }
            // s270b (wolf-lang#948, `[mem.region.outer-write]`): the site
            // above stands for the GROWTH, which s255 rightly put in the
            // container's own region; the element a plain store copies
            // in is a second allocation, made where the copy is made —
            // the ambient region (wolf-lang#385, `deep_copy_in`). Without
            // this site the receiver held nothing of the block: a plain
            // `push` of a `List`, or of a struct holding one, into an
            // outer list was admitted inside a `region` block (and a
            // callee doing it was judged ambient-clean), the copy's
            // header and its later growth lived in the block, and native
            // and release read the freed arena after it — yew's heap of
            // slots, #948. So the receiver holds the copy, and the
            // block's close refuses it (E1010), naming the push; `copy`
            // at the store is the repair.
            if site_region.is_some()
                && builtin_recv_early
                && let Some((cspan, cty)) = stored_copy.take()
            {
                let copied = self.alloc_site(cty, SiteKind::Lit, cspan);
                let copy_val = Val::site(copied, cspan);
                for &place in &mut_targets {
                    if let Base::Local(l) = self.places.get(place).base {
                        self.hold(l, &copy_val, cspan);
                    }
                }
            }
            let call_val = Val::site(site, e.span);
            for place in mut_targets {
                if let Base::Local(l) = self.places.get(place).base {
                    self.hold(l, &call_val, e.span);
                }
            }
        }
        // s227 (wolf-lang#660, `[mem.region.escape]`): what the callee
        // may keep of one argument in another, and in a non-`Copy`
        // result. A builtin method keeps exactly its `store`
        // parameter, and its result is drawn from its receiver.
        // Sema records a builtin method's "declaration" as the member
        // name at the call itself (it has none), so a declaration span
        // inside this call is the mark of one — whatever the receiver's
        // spelling (`(mut m).remove(k)` has no typed receiver span).
        let builtin_method = cs.is_some_and(|c| {
            c.has_self
                && c.decl_span.is_some_and(|ds| {
                    ds.file == e.span.file && ds.lo >= e.span.lo && ds.hi <= e.span.hi
                })
        });
        let result_shares = (ret_heap && ret_ty.map(|t| self.may_lend_bytes(t, 0)).unwrap_or(true))
            || declared_str
            || (builtin_method && !str_site && self.is_str_or_str_row(e.span));
        // s233: the call, for the must-join check — a declared callee's
        // (never a builtin method's or the C membrane's); then what it
        // did to a handle: joined it, received its exit, or handed it on.
        if let Some(key) = cs.and_then(|c| c.decl_span)
            && !builtin_method
            && !cs.is_some_and(|c| c.c_call || c.ctor)
        {
            let (ambient_mark, ambient_hit) = self.proc_ambient(e.span);
            let inner = self.in_inner_frame();
            self.procs.calls.push(crate::procjoin::CallEdge {
                span: e.span,
                callee: key,
                name: callee.clone(),
                args: std::mem::take(&mut pj_args),
                ambient_mark,
                ambient_hit,
                spawn: false,
                inner,
            });
            for (param, local) in pj_vias.drain(..) {
                self.proc_event(crate::procjoin::Ev::JoinVia {
                    callee: key,
                    param,
                    local,
                });
            }
        }
        if builtin_method && let Some(ev) = pj_recv.take() {
            self.proc_event(ev);
        }
        // s255: a clean parameter keeps no other argument's bytes either.
        if !clean_places.is_empty() {
            for f in &mut flows {
                f.muts.retain(|(p, _)| !clean_places.contains(p));
            }
        }
        self.flow_kept_arguments(
            &flows,
            builtin_method,
            &callee,
            e.span,
            if result_shares {
                Some((&mut out, builtin_method))
            } else {
                None
            },
        );
        // wolf-lang#1115 (`[mem.region.escape]`, `[mem.region.create.3]`):
        // where this call's error payload lives. A raised tag's payload
        // is its operands' bytes. A call to a fn or fn value whose row
        // carries a payload with bytes gets them where its callee builds
        // (this frame's ambient region, D12) and from what its arguments
        // name, as far as the callee's own lowering says
        // ([`PayloadOut`]); a callee nobody summarized is assumed to do
        // both. Builtins, host stubs and the C membrane raise payload-free
        // marks.
        if tag_ctor {
            for s in tag_payload {
                out.add_payload(PayloadFrom::Site(s));
            }
        } else if let Some(c) = cs
            && !c.ctor
            && !c.c_call
            && !builtin_method
            && !self.is_host_builtin_call(&d, cs)
            && ret_ty.is_some_and(|t| self.row_payload_has_bytes(t))
        {
            let summary = c
                .decl_span
                .and_then(|ds| self.payload_table.and_then(|t| t.get(&ds)))
                .copied()
                .unwrap_or(PayloadOut {
                    built: true,
                    views: true,
                });
            if summary.built {
                out.add_payload(PayloadFrom::Built {
                    region: ambient_here,
                    call: e.span,
                });
            }
            if summary.views {
                let named: Vec<SiteId> = carry
                    .iter()
                    .chain(read_sites.iter())
                    .chain(recv_sites.iter())
                    .chain(arg_views.iter())
                    .copied()
                    .collect();
                for s in named {
                    out.add_payload(PayloadFrom::Site(s));
                }
            }
        }
        // wolf-lang#1505: a region argument's data goes on through a call
        // that takes it over, or that a container method draws it from, into
        // a result of any type that can hold storage.
        if self
            .expr_ty(e.span)
            .is_some_and(|t| !self.scalar_only(t, 0))
        {
            for f in &flows {
                if !f.owned && !(builtin_method && f.is_recv) {
                    continue;
                }
                for s in &f.sites {
                    if self.region_arg_sites.contains(s)
                        && let Err(i) = out.views.binary_search(s)
                    {
                        out.views.insert(i, *s);
                    }
                }
            }
            if out.origin.is_none() && !out.views.is_empty() {
                out.origin = Some(e.span);
            }
        }
        // wolf-lang#1505: and what it lets out of the regions it was passed.
        if !builtin_method
            && !is_ctor
            && !tag_ctor
            && !cs.is_some_and(|c| c.c_call)
            && !self.is_host_builtin_call(&d, cs)
        {
            let region_args = self.region_args(&args, offset as u32);
            if !region_args.is_empty() {
                let sends = callee_sink.is_some()
                    || flows.iter().any(|f| f.sink || f.sink_capture.is_some());
                let summary = decl
                    .and_then(|ds| self.region_out_table.and_then(|t| t.get(&ds)))
                    .cloned()
                    .unwrap_or_else(RegionOut::unknown);
                let doors = (
                    ret_heap || declared_str,
                    ret_ty.is_some_and(|t| self.row_payload_has_bytes(t)),
                );
                self.region_arguments_let_out(
                    &region_args,
                    &summary,
                    (&callee, e.span),
                    &mut_arg_index,
                    &mut out,
                    doors,
                );
                self.region_arguments_sent(&region_args, &summary, &callee, sends, false);
            }
        }
        // s229 (wolf-lang#665, `[mem.region.escape]`,
        // `[conc.chan.payload]`): what the callee may SEND of what it is
        // handed. A builtin method sends nothing but `send`'s own
        // payload, demanded where it was lowered; a `scope`'s `spawn`
        // runs its closure in this frame, where the body's own sends
        // are checked.
        if builtin_method {
            // A builtin container store keeps a sending closure as it
            // keeps anything else: the container holds one from here.
            if let Some(name) = flows
                .iter()
                .find(|f| f.store)
                .and_then(|f| f.sink_capture.clone())
            {
                for f in flows.iter().filter(|f| f.is_recv) {
                    for &(place, _) in &f.muts {
                        if let Base::Local(l) = self.places.get(place).base {
                            self.senders.entry(l).or_insert_with(|| name.clone());
                        }
                    }
                }
            }
        }
        if !builtin_method && !chan_send {
            flows.extend(loose);
            self.demand_sent_by_callee(&flows, callee_sink.as_ref(), &callee, e.span, true);
        }
        // wolf-lang#1092: `s.bytes()` reads the bytes of `s` in place where
        // it is indexed, iterated or lent (`[mem.str.view.lend]`), and a
        // closure a call answers, or puts into a `mut` argument, may be one
        // it was handed, or have captured what it was.
        if !self.region_local.is_empty() {
            if cs.is_some_and(|c| c.callee == "bytes")
                && self
                    .expr_ty_of_receiver(&d)
                    .is_some_and(|t| matches!(t.kind(), TyKind::Prim(Prim::Str)))
            {
                out.reach(recv_sites.iter().chain(&arg_views).copied());
            }
            let mut handed: BTreeSet<SiteId> = BTreeSet::new();
            for f in &flows {
                handed.extend(f.sites.iter().copied());
            }
            let recv = d.callee().and_then(MemberExpr::cast).and_then(|m| m.base());
            for v in args.iter().filter_map(|a| Arg::value(*a)).chain(recv) {
                if let Some(l) = self.root_local_of(v)
                    && let Some(m) = self.reach_holds.get(&l)
                {
                    handed.extend(m.iter().copied());
                }
            }
            if !handed.is_empty() {
                if self.expr_ty(e.span).is_some_and(|t| self.reaches_fn(t, 0)) {
                    out.reach(handed.iter().copied());
                }
                for &(place, _) in &mut_arg_index {
                    if let Base::Local(l) = self.places.get(place).base
                        && self.tys[l as usize].is_none_or(|t| self.reaches_fn(t, 0))
                    {
                        let entry = self.reach_holds.entry(l).or_default();
                        entry.extend(handed.iter().copied());
                    }
                }
            }
        }
        // s171 (wolf-lang#392, `[mem.region.escape]`): a
        // `[mem.str.view]` product is a subslice of the receiver's own
        // storage, so its bytes live exactly where the receiver's do
        // and it carries the RECEIVER's sites. Allocating nothing and
        // pointing nowhere are different properties: "allocates
        // nothing" governs the ACCOUNT (a view still charges zero, and
        // `#[noalloc]` is unaffected), never WHERE the bytes are.
        //
        // Until this pin a view was site-free, so `region scratch {
        // let s = a + b; s.trim() }` returned a view into bytes the
        // region had already freed — while `s` itself leaving was
        // E1010. The same bytes, one word narrower, and only one of
        // those two answers can be right.
        // s216 (#618): a builtin container method answering a `str`
        // (`xs.get(i)`, `m.get(k)`, `xs.pop()`, `xs.last()`) hands back
        // an ELEMENT, whose bytes live where the container's elements
        // do — what `xs[i]` carries as a place read, the call carries
        // as the receiver's sites.
        let elem_str = builtin_recv
            && !self.is_str_view_call(e)
            && !str_site
            && self.is_str_or_str_row(e.span)
            && !self
                .expr_ty_of_receiver(&d)
                .is_some_and(|t| matches!(t.kind(), TyKind::Prim(Prim::Str)));
        if elem_str {
            recv_sites.extend(carry.iter().copied());
        }
        if self.is_str_view_call(e) || elem_str {
            for s in recv_sites {
                if let Err(i) = out.sites.binary_search(&s) {
                    out.sites.insert(i, s);
                }
            }
            // s233: a view of a parameter's `str` still names that
            // parameter's bytes — the pseudo-site rides as a view, the
            // one place it is read.
            for &s in &arg_views[..recv_views.min(arg_views.len())] {
                if self.sites[s.0 as usize].kind == SiteKind::ParamBytes
                    && let Err(i) = out.views.binary_search(&s)
                {
                    out.views.insert(i, s);
                }
            }
            if out.origin.is_none() && !out.sites.is_empty() {
                out.origin = Some(e.span);
            }
        }
        if ret_region {
            // A call returning a region value (s20, the
            // scheme-carrying interface's shape): the callee hands
            // over a region it created — a fresh, distinct identity
            // on this side, whose affine value is the unique handle.
            // Never promotion-eligible: its create happened in the
            // callee, so the create/free pair is not frame-local.
            let rid = self.new_region("<region>", RegionKind::Value, Strategy::Arena, e.span);
            self.tainted_region[rid.0 as usize] = true;
            out.region = Some(rid);
            out.origin = Some(e.span);
        }
        if !is_ctor && !tag_ctor {
            let recv = d.callee().and_then(MemberExpr::cast).and_then(|m| m.base());
            self.tasks_read(recv, &args, &flows, &callee, e.span);
            if !recv.is_some_and(|r| self.is_scope_handle(r)) {
                self.closures_past_call(recv, &args, chan_send, e.span, &mut out);
            }
        }
        Ok(out)
    }

    /// wolf-lang#1505: a call's region arguments, by declared index.
    fn region_args(&mut self, args: &[Arg<'t>], offset: u32) -> Vec<RegionArg> {
        let mut out = Vec::new();
        for (i, arg) in args.iter().enumerate() {
            let Some(v) = Arg::value(*arg) else { continue };
            if !self
                .value_ty(v)
                .is_some_and(|t| matches!(t.kind(), TyKind::RegionTy))
            {
                continue;
            }
            let region = match self.as_place(v) {
                Some((place, _)) => {
                    let p = self.places.get(place);
                    let known = match (&p.base, p.proj.as_slice()) {
                        (Base::Local(l), []) => self.region_local.get(l).copied().flatten(),
                        (Base::Local(l), [Proj::Field(f)]) => {
                            self.region_field.get(&(*l, f.clone())).copied()
                        }
                        _ => None,
                    };
                    // A place whose region is not statically known opens
                    // nowhere (`in` refuses it by name), and is no
                    // temporary.
                    let Some(known) = known else { continue };
                    Some(known)
                }
                None => None,
            };
            out.push(RegionArg {
                param: i as u32 + offset,
                region,
                span: v.span,
            });
        }
        out
    }

    /// `take`/`mut` hand the callee data it may keep or replace: the
    /// held sites escape this frame's certainty (no stack promotion)
    /// and are carried into the call's result set.
    fn escape_to_callee(&mut self, place: PlaceId, carry: &mut Vec<SiteId>) {
        self.mark_region_lent(place);
        for (s, _) in self.sites_of_place(place) {
            self.mark_escape(s, "passed to a call");
            carry.push(s);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn lower_receiver(
        &mut self,
        recv: &'t GreenNode,
        recv_span: Span,
        selfp: &ParamSig,
        surface: &mut CallSurface,
        carry: &mut Vec<SiteId>,
        recv_sites: &mut Vec<SiteId>,
        arg_views: &mut Vec<SiteId>,
    ) -> R<()> {
        match selfp.mode {
            None => {
                // `read self`: immutably lent for the call.
                if let Some((place, ty)) = self.as_place(recv) {
                    // s185 (wolf-lang#474, wolffe-lang/wolf-interp#149,
                    // ruled 2026-09-30): a header method reads the
                    // header, never an element, so the read — and the
                    // call surface's `read` entry, which the moves pass
                    // checks too — lands on `recv.len`, the member step
                    // item 1(c) already keeps apart from every element.
                    // Every other `read self` method reads the whole
                    // receiver, as before. Regions and sites stay the
                    // whole value's: the header read changes which
                    // PLACE is used, not what the value holds.
                    let read_at = self
                        .header_place(place, ty, recv, &surface.callee)
                        .unwrap_or(place);
                    self.emit_read(read_at, recv_span);
                    self.mark_region_lent(place);
                    // s171 (#392): the receiver's OWN sites, recorded
                    // for a `[mem.str.view]` product that subslices
                    // its storage. Deliberately not `escape_to_callee`
                    // — taking a view of a value does not make it
                    // escape, and marking it so would cost every
                    // `trim` its stack promotion.
                    recv_sites.extend(self.sites_of_place(place).into_iter().map(|(s, _)| s));
                    arg_views.extend(self.views_of_place(place));
                    if self.places.is_copy(place) {
                        self.place_waits(place, recv_span);
                    } else {
                        surface.read_args.push((read_at, recv_span));
                    }
                } else {
                    let rv = self.eval_value(recv)?;
                    arg_views.extend(rv.views.iter().copied());
                    // A temporary receiver — `("a" + "b").trim()` —
                    // carries the sites of the value it was built from.
                    recv_sites.extend(rv.sites.iter().copied());
                    // s98: `(p as dyn T).m()` — the receiver pair's
                    // borrow is call-extent, same as an argument.
                    if !rv.borrowed.is_empty() {
                        for &b in &rv.borrowed {
                            surface.read_args.push((b, recv_span));
                        }
                        self.claim_dyn(&rv);
                    }
                }
            }
            Some(ParamMode::Mut) => match self.as_place(recv) {
                Some((place, ty)) => {
                    self.check_frozen_write(place, recv_span, "passed as `mut`");
                    self.check_read_param_write(
                        place,
                        recv_span,
                        "lent `mut`",
                        "write through a `read` parameter",
                    );
                    self.check_iter_claim(place, recv_span, "lent `mut`");
                    self.check_region_lend(place, recv_span);
                    self.escape_to_callee(place, carry);
                    arg_views.extend(self.views_of_place(place));
                    match &selfp.view {
                        Some(view) => {
                            // The view set narrows the exclusive
                            // footprint to the named fields
                            // ([mem.tier0.excl.3]).
                            let base_place = self.places.get(place).clone();
                            let fields = ty.and_then(|t| self.fields_of(t));
                            for fname in view {
                                let fty = fields.as_ref().and_then(|fs| {
                                    fs.iter().find(|(n, _)| n == fname).map(|(_, t)| *t)
                                });
                                let mut proj = base_place.proj.clone();
                                proj.push(Proj::Field(fname.clone()));
                                let id = self.places.intern(
                                    Place {
                                        base: base_place.base.clone(),
                                        proj,
                                    },
                                    fty.map(|t| is_copy(self.sigs, t, 0)).unwrap_or(false),
                                );
                                surface.mut_args.push((id, recv_span));
                            }
                        }
                        None => surface.mut_args.push((place, recv_span)),
                    }
                }
                None => self.mut_needs_place(recv_span),
            },
            Some(ParamMode::Take) => {
                if let Some((place, _)) = self.as_place(recv) {
                    self.check_read_param_take(place, recv_span);
                    self.escape_to_callee(place, carry);
                    arg_views.extend(self.views_of_place(place));
                    self.place_waits(place, recv_span);
                    self.emit_move(place, recv_span);
                    surface.take_args.push((place, recv_span));
                } else {
                    let val = self.eval_value(recv)?;
                    arg_views.extend(val.views.iter().copied());
                    self.refuse_lent_escape(&val, recv_span, "given to a `take` receiver");
                    self.mark_val_escape(&val, "passed to a call");
                    carry.extend(val.sites);
                }
            }
        }
        Ok(())
    }

    /// `[mem.model.place.elem]` 1(c)'s header reads (s185, the
    /// maintainer's ruling of 2026-09-30 on wolf-lang#474 and
    /// wolffe-lang/wolf-interp#149): `len`, `count` and `is_empty` on a
    /// builtin `List`, `Map` or `Pool` read only the container's header.
    /// The place such a call reads is the header member `recv.len` — the
    /// place `xs.len` already denotes — so a moved or claimed element of
    /// the receiver does not meet it, and a move or claim of the whole
    /// receiver still does (a prefix). `None` for every other method:
    /// `push`, `get`, `pop`, `pairs`, an impl method's `self` (a user
    /// type's method named `count` included) read the whole receiver.
    fn header_place(
        &mut self,
        place: PlaceId,
        ty: Option<Ty<'t>>,
        recv: &'t GreenNode,
        method: &str,
    ) -> Option<PlaceId> {
        if !matches!(method, "len" | "count" | "is_empty") {
            return None;
        }
        let ty = ty.or_else(|| self.expr_ty(recv.span))?;
        if !matches!(
            ty.kind(),
            TyKind::List(_) | TyKind::Map(..) | TyKind::Pool(_)
        ) {
            return None;
        }
        let mut header = self.places.get(place).clone();
        header.proj.push(Proj::Field("len".to_string()));
        Some(self.places.intern(header, true))
    }

    #[allow(clippy::too_many_arguments)]
    fn lower_arg(
        &mut self,
        cs: &CallSig,
        param: &ParamSig,
        arg: Arg<'t>,
        v: &'t GreenNode,
        site_mode: Option<ParamMode>,
        surface: &mut CallSurface,
        carry: &mut Vec<SiteId>,
        read_sites: &mut Vec<SiteId>,
        arg_views: &mut Vec<SiteId>,
        arg_muts: &mut Vec<(PlaceId, Span)>,
        arg_reads: &mut Vec<(PlaceId, Span)>,
        sent: bool,
    ) -> R<()> {
        // wolf-lang#385, ruled option 3: a builtin container STORE
        // keeps its argument inside the receiver, so its `read` value
        // parameter is the one place a call site may ALSO spell
        // `take` — plain COPIES the element in and the caller keeps
        // its value, `take` moves it ([mem.region.edge.elem]).
        // Everywhere else a site mode must equal the declaration
        // exactly (X1, E1007).
        let store_take = param.store && site_mode == Some(ParamMode::Take);
        if site_mode != param.mode && !store_take {
            self.mode_mismatch(cs, param, arg, v, site_mode, param.mode);
        }
        // s168: everything this argument emits happens inside any
        // `mut` claim an EARLIER argument of the same call already
        // spelled, so mark the statement stream here and check what
        // lands after it.
        let mark = self.mark();
        // The scopes around the call: their cleanups are not this
        // argument's ([`Self::check_nested_claims_after_lends`]).
        let arg_depth = self.scopes.len();
        // Only claims spelled by EARLIER arguments: an argument is
        // never checked against its own. wolf-lang#1275: and the `read`
        // lends they made, which began when each was evaluated.
        let prior_muts: Vec<(PlaceId, Span)> = arg_muts.clone();
        let prior_reads: Vec<(PlaceId, Span)> = arg_reads.clone();
        // s186 (#476): the argument's own top-level place, whose access
        // the call surface answers (`excl`); the nested scan skips it.
        let mut own: Option<Span> = None;
        let surface_mark = (surface.read_args.len(), surface.take_args.len());
        let effective = if store_take {
            Some(ParamMode::Take)
        } else {
            param.mode
        };
        match effective {
            None => {
                if let Some(mode) = site_mode
                    && mode == ParamMode::Take
                {
                    // The site spelled `take` against a `read`
                    // parameter: already reported; keep read
                    // semantics (the callee does not consume).
                }
                if let Some((place, _)) = self.as_place(v) {
                    own = Some(v.span);
                    self.emit_read(place, v.span);
                    self.mark_region_lent(place);
                    read_sites.extend(self.sites_of_place(place).into_iter().map(|(s, _)| s));
                    arg_views.extend(self.views_of_place(place));
                    // s227 (#660): a bound closure names its captures'
                    // bytes.
                    read_sites.extend(self.captured_sites(v, None));
                    // s229 (#665): and may send through them.
                    self.arg_sends = self.val_of_place(place, v.span).sends;
                    if sent {
                        // wolf-lang#1523 (`[mem.region.scalar]`): a place's
                        // sites are its whole root's, and a number read out
                        // of a list (`xs.len`, `xs[0]`) is none of them.
                        let pv = self.val_of_place(place, v.span);
                        let mut pv = self.scalar_strip(self.expr_ty(v.span), pv);
                        pv.lent = self.lent_of_place(place, v.span);
                        self.demand_sent_outlives_frame(&pv, v.span);
                    }
                    if self.places.is_copy(place) {
                        self.place_waits(place, v.span);
                    } else {
                        // Non-`Copy` read arguments are lent for the
                        // whole call — a lend INTO the call, which
                        // `excl` refuses beside an overlapping `mut`.
                        // `Copy` ones were copied at evaluation: s186
                        // (ruled 2026-09-30, `[mem.tier0.excl.4]`)
                        // retires D39's refusal of that read after an
                        // earlier `mut` argument (`f(mut a, a.x)`) —
                        // a claim takes effect at call entry, after
                        // the read has ended, as the receiver's
                        // always did (`xs.push(xs.len)`).
                        surface.read_args.push((place, v.span));
                        // wolf-lang#1275: and the lend begins here, so a
                        // later argument may not write, move or claim it.
                        arg_reads.push((place, v.span));
                    }
                } else {
                    let av = self.eval_value(v)?;
                    read_sites.extend(av.sites.iter().copied());
                    arg_views.extend(av.views.iter().copied());
                    // s227 (#660): a closure argument names its
                    // captures' bytes.
                    read_sites.extend(self.captured_sites(v, Some(&av)));
                    // s229 (#665): and may send through them.
                    self.arg_sends = av.sends.clone();
                    if sent {
                        self.demand_sent_outlives_frame(&av, v.span);
                    }
                    // s98: a dyn cast in argument position — the
                    // pair's borrow is call-extent: the place joins
                    // the read surface (immutably lent for the call)
                    // and dies with it.
                    if !av.borrowed.is_empty() {
                        for &b in &av.borrowed {
                            surface.read_args.push((b, v.span));
                        }
                        self.claim_dyn(&av);
                    }
                }
            }
            Some(ParamMode::Mut) => match self.as_place(v) {
                Some((place, _)) => {
                    self.check_frozen_write(place, v.span, "passed as `mut`");
                    self.check_read_param_write(
                        place,
                        v.span,
                        "lent `mut`",
                        "write through a `read` parameter",
                    );
                    self.check_iter_claim(place, v.span, "lent `mut`");
                    self.check_region_lend(place, v.span);
                    self.escape_to_callee(place, carry);
                    arg_views.extend(self.views_of_place(place));
                    surface.mut_args.push((place, v.span));
                    arg_muts.push((place, v.span));
                }
                None => {
                    self.mut_needs_place(v.span);
                    self.eval_value(v)?;
                }
            },
            Some(ParamMode::Take) => {
                if let Some((place, _)) = self.as_place(v) {
                    own = Some(v.span);
                    self.check_read_param_take(place, v.span);
                    self.escape_to_callee(place, carry);
                    arg_views.extend(self.views_of_place(place));
                    self.place_waits(place, v.span);
                    self.emit_move(place, v.span);
                    surface.take_args.push((place, v.span));
                } else {
                    // Consuming a temporary is fine — it never had
                    // another owner — unless it carries a lent value
                    // (s165, #366): then the callee would own the
                    // caller's value.
                    let val = self.eval_value(v)?;
                    arg_views.extend(val.views.iter().copied());
                    self.refuse_lent_escape(&val, v.span, "given to a `take` parameter");
                    self.mark_val_escape(&val, "passed to a call");
                    carry.extend(val.sites);
                }
            }
        }
        // What this argument put on the call surface (a closure's or a
        // dyn cast's borrow, a place's lend) `excl` answers pairwise.
        let answered: Vec<Span> = own
            .into_iter()
            .chain(surface.read_args[surface_mark.0..].iter().map(|&(_, s)| s))
            .chain(surface.take_args[surface_mark.1..].iter().map(|&(_, s)| s))
            .collect();
        self.check_nested_claims_after_lends(mark, arg_depth, &prior_muts, &prior_reads, &answered);
        Ok(())
    }

    /// E1007 — call-site mode agreement (X1, the c03 handoff): the
    /// argument's spelling must equal the parameter's declaration.
    /// Points at the argument, never the callee.
    fn mode_mismatch(
        &mut self,
        cs: &CallSig,
        param: &ParamSig,
        arg: Arg<'t>,
        v: &GreenNode,
        site: Option<ParamMode>,
        declared: Option<ParamMode>,
    ) {
        let mode_word = |m: ParamMode| match m {
            ParamMode::Mut => "mut",
            ParamMode::Take => "take",
        };
        let pname = if param.name.is_empty() {
            "this parameter".to_string()
        } else {
            format!("`{}`", param.name)
        };
        let mode_token_span = arg
            .syntax()
            .tokens()
            .find(|t| matches!(t.kind, SyntaxKind::MutKw | SyntaxKind::TakeKw))
            .map(|t| t.span);
        let (message, suggestion) = match (site, declared) {
            (None, Some(m)) => (
                format!(
                    "`{}` declares {pname} as `{}`, but the call site does not say so",
                    cs.callee,
                    mode_word(m)
                ),
                Some(Suggestion::new(
                    format!("write the argument's mode: `{} …`", mode_word(m)),
                    vec![(
                        Span::new(v.span.file, v.span.lo, v.span.lo),
                        format!("{} ", mode_word(m)),
                    )],
                    Applicability::MachineApplicable,
                )),
            ),
            (Some(m), None) => (
                if cs.ctor {
                    format!(
                        "`{}` builds a value: its arguments carry no call-site mode",
                        cs.callee
                    )
                } else {
                    format!(
                        "`{}` takes {pname} as plain `read` — no mode is written for it",
                        cs.callee,
                    )
                },
                mode_token_span.map(|ts| {
                    Suggestion::new(
                        format!("remove the `{}`", mode_word(m)),
                        vec![(Span::new(ts.file, ts.lo, v.span.lo), String::new())],
                        Applicability::MachineApplicable,
                    )
                }),
            ),
            (Some(s), Some(d)) => (
                format!(
                    "`{}` declares {pname} as `{}`, but the call site says `{}`",
                    cs.callee,
                    mode_word(d),
                    mode_word(s)
                ),
                mode_token_span.map(|ts| {
                    Suggestion::new(
                        format!("write `{}`", mode_word(d)),
                        vec![(ts, mode_word(d).to_string())],
                        Applicability::MachineApplicable,
                    )
                }),
            ),
            (None, None) => return,
        };
        let mut diag = Diagnostic::error(codes::E1007, v.span, message).with_label("this argument");
        let decl = if param.name.is_empty() {
            cs.decl_span.unwrap_or(param.span)
        } else {
            param.span
        };
        diag = diag.with_secondary(decl, "the parameter is declared here");
        if let Some(s) = suggestion {
            diag = diag.with_suggestion(s);
        }
        self.diags.push(diag);
    }

    /// E1009 — `mut` lends a location; a temporary has none.
    fn mut_needs_place(&mut self, span: Span) {
        self.diags.push(
            Diagnostic::error(
                codes::E1009,
                span,
                "a `mut` argument must name a place — a variable or a field path",
            )
            .with_label("this is a temporary value")
            .with_note(
                "the callee's writes would vanish with the temporary. Bind the value \
                 first: `var t = …`, then pass `mut t`.",
            ),
        );
    }

    // ------------------------------------------------ statements ----

    fn walk_block(&mut self, b: AstBlock<'t>, want_value: bool) -> R<Val> {
        let fn_body = std::mem::take(&mut self.walking_fn_body);
        self.push_scope();
        let stmts: Vec<&GreenNode> = b.statements().collect();
        let last_value_stmt = if want_value {
            b.trailing_expr().map(|e| e.span)
        } else {
            None
        };
        let mut out = Val::none();
        for stmt in stmts {
            match stmt.kind {
                SyntaxKind::ExprStmt => {
                    let d = ExprStmt::cast(stmt).expect("kind");
                    if let Some(e) = d.expr() {
                        let is_value = Some(e.span) == last_value_stmt;
                        // Value or discarded, the expression's effects
                        // are the same: a place in value position
                        // moves out (into the block's value or into a
                        // dropped temporary). Only the trailing value
                        // flows onward.
                        let val = self.eval_value(e)?;
                        if is_value {
                            out = val;
                        }
                    }
                }
                SyntaxKind::LetDecl => self.lower_let(stmt)?,
                SyntaxKind::VarDecl => self.lower_var(stmt)?,
                SyntaxKind::ConstDecl => self.lower_const(stmt)?,
                SyntaxKind::AssignStmt => self.lower_assign(stmt)?,
                SyntaxKind::DeferStmt => {
                    let d = DeferStmt::cast(stmt).expect("kind");
                    if let Some(e) = d.expr() {
                        let is_err = d.is_errdefer();
                        self.scopes
                            .last_mut()
                            .expect("scope")
                            .cleanup
                            .push(Cleanup::Defer(e, is_err));
                    }
                }
                SyntaxKind::AssumeStmt => self.lower_assume(stmt)?,
                // #116b: a nested named fn — capture-free (the
                // checker refused captures by name), so its body is a
                // self-contained frame: params are its own locals,
                // walked in its own scope exactly as a capture-free
                // closure's body is. The NAME binds as an initialized
                // Copy local (a fn value is one code pointer).
                //
                // wolf-lang#466 (s186): the parameters carry their
                // declared modes, as a module fn's do (`lower_fn`): a
                // `read` one is E1014 to write and lent when it can
                // reach shared storage (s165), and a `mut` one must be
                // initialized at every return of the NESTED fn (s184),
                // checked at its own exit (`Cfg::nested_exits`).
                SyntaxKind::FnDecl => {
                    let d = wolf_ast::FnDecl::cast(stmt).expect("kind");
                    // A `return` in the nested fn leaves the nested fn
                    // (#268): its own exit join and defer depth, as
                    // `eval_closure`.
                    let (saved_exit, saved_depth) = (self.exit, self.ret_depth);
                    // A nested fn's `return` leaves the nested fn, not an
                    // enclosing closure.
                    let saved_ctx = std::mem::take(&mut self.closure_ctx);
                    let fn_exit = self.new_block();
                    self.exit = fn_exit;
                    self.push_scope();
                    self.ret_depth = self.scopes.len() - 1;
                    let mut param_locals: Vec<u32> = Vec::new();
                    if let Some(params) = d.params() {
                        for p in params.params() {
                            if let Some(n) = p.name() {
                                let nm = self.text(n.span);
                                let local = self.declare_init(&nm, n.span);
                                let mode = p.mode();
                                self.locals[local.0 as usize].param_mode = Some(mode);
                                if mode.is_none()
                                    && let Some(ty) = self.tys[local.0 as usize]
                                    && !is_copy(self.sigs, ty, 0)
                                    && !matches!(ty.kind(), TyKind::Shared(_) | TyKind::Weak(_))
                                {
                                    self.lent_params.insert(local.0);
                                }
                                param_locals.push(local.0);
                            }
                        }
                    }
                    if let Some(b) = d.body() {
                        // The tail is the nested fn's result: a lent
                        // `read` parameter leaving through it is s165's
                        // E1002, as at a module fn's tail.
                        let tail = self.walk_block(b, true)?;
                        let at = tail.origin.unwrap_or_else(|| end_span(b.syntax().span));
                        self.refuse_lent_escape(&tail, at, "returned");
                    }
                    self.close_scope(end_span(stmt.span))?;
                    self.closure_ctx = saved_ctx;
                    self.nested_exits.push((fn_exit, param_locals));
                    self.goto(self.cur, fn_exit);
                    self.cur = fn_exit;
                    self.exit = saved_exit;
                    self.ret_depth = saved_depth;
                    if let Some(n) = d.name() {
                        let nm = self.text(n.span);
                        self.declare_init(&nm, n.span);
                    }
                }
                k if k.is_item() => {
                    return Err(NotYet {
                        construct: "nested item declarations",
                        span: stmt.span,
                    });
                }
                _ => {}
            }
        }
        if fn_body {
            // The value is judged where it is returned; a region it hands to
            // the caller does not end with the body either.
            let mut returned = Val {
                region: out.region,
                ..Val::none()
            };
            self.close_scope_of(end_span(b.syntax().span), &mut returned)?;
        } else {
            self.close_scope_of(end_span(b.syntax().span), &mut out)?;
        }
        Ok(out)
    }

    /// Emit the scope's own defers (normal path, LIFO), free the
    /// first-class regions whose values die with it (s19: a region
    /// value's last-use free is approximated by its binding scope's
    /// end), and pop it.
    fn close_scope(&mut self, close_span: Span) -> R<()> {
        self.close_scope_of(close_span, &mut Val::none())
    }

    /// [`Self::close_scope`] for a scope that has a value: a region value
    /// bound in the scope is freed at its end, so the scope's own value may
    /// not live in it (`[mem.region.escape]`: "the block's own value").
    fn close_scope_of(&mut self, close_span: Span, val: &mut Val) -> R<()> {
        let result = self.emit_scope_close(close_span, true, val);
        self.scopes.pop();
        result
    }

    /// A second exit edge may need the same cleanup while its lexical
    /// names remain available to lower the other edge.
    fn emit_scope_close(&mut self, close_span: Span, mark_moved: bool, val: &mut Val) -> R<()> {
        let depth = self.scopes.len() - 1;
        // wolf-lang#1092 (`[mem.region.escape]`): the block's value is made
        // before its defers run, and one of them may end its region.
        let made = Waiting {
            sites: val.reads(),
            span: val.origin.unwrap_or(close_span),
            seen: self.region_ends.len(),
        };
        let result = self.emit_defers(depth, false);
        self.use_waiting_operands(vec![made]);
        let (mark, owned): (usize, Vec<LocalId>) = {
            let scope = self.scopes.last().expect("scope");
            (
                scope.locals_mark,
                scope.names.iter().map(|(_, id)| *id).collect(),
            )
        };
        let mut swept: Vec<RegionId> = Vec::new();
        for local in owned {
            let Some(Some(rid)) = self.region_local.get(&local.0).copied() else {
                continue;
            };
            if self.rt.regions[rid.0 as usize].kind != RegionKind::Value {
                continue;
            }
            if self.moved_region[rid.0 as usize] {
                // The affine value left this binding, or did on some path:
                // where it ended is `end_regions`' below. The scope's value
                // may not live in it either way.
                if val.region != Some(rid)
                    && !self.frozen_region.contains_key(&rid.0)
                    && !self.region_parent.contains_key(&rid.0)
                {
                    self.sweep_region_value(rid, close_span, val);
                }
                continue;
            }
            self.sweep_region_close(rid, mark, close_span, val);
            swept.push(rid);
            self.push(Stmt::RegionClose {
                region: rid,
                span: close_span,
            });
            // One free per region: a second binding in an outer scope
            // cannot free it again.
            if mark_moved {
                self.moved_region[rid.0 as usize] = true;
            }
        }
        swept.extend(val.region);
        self.end_regions(depth, &swept, close_span);
        result
    }

    fn bind_pattern_inits(&mut self, pat: &'t GreenNode, has_init: bool, val: &Val) {
        let mut binds = Vec::new();
        collect_binding_spans(pat, &mut binds);
        let single = binds.len() == 1;
        for span in binds {
            let name = self.text(span);
            let ty = self.local_tys.get(&span).map(|&id| Ty {
                table: &self.tb.table,
                id,
            });
            let local = self.declare(&name, span, ty);
            // s21: a `shared`/`weak` local carries an RC drop
            // obligation at its scope's exit, LIFO with the defers
            // ([mem.shared.drop.1]).
            if matches!(
                ty.map(|t| t.kind()),
                Some(TyKind::Shared(_) | TyKind::Weak(_))
            ) && let Some(scope) = self.scopes.last_mut()
            {
                scope.cleanup.push(Cleanup::DropLocal(local));
            }
            let place = self.places.intern(
                Place {
                    base: Base::Local(local.0),
                    proj: Vec::new(),
                },
                self.locals[local.0 as usize].is_copy,
            );
            if has_init {
                self.push(Stmt::Init { place, span });
                // The binding holds whatever the initializer held (a
                // destructuring conservatively gives every binding
                // the whole set).
                self.hold(local.0, val, span);
                // s98 (D47): the pair's data half borrows its place —
                // a SHARED loan, borrower = this binding. The NLL
                // engine scopes it by the binding's liveness and
                // refuses writes/moves of the place while the pair is
                // needed. A copy of the binding does not extend the
                // loan (recorded for a D47 addendum); the region story
                // rides the held sites regardless.
                if single && !val.borrowed.is_empty() {
                    for &borrowed in &val.borrowed {
                        let loan = crate::cfg::LoanId(self.loans.len() as u32);
                        self.loans.push(crate::cfg::Loan {
                            place: borrowed,
                            kind: crate::cfg::LoanKind::Shared,
                            borrower: local,
                            origin: span,
                            two_phase: false,
                            hold: crate::cfg::Hold::Name,
                        });
                        self.push(Stmt::Borrow { loan, span });
                    }
                    self.claim_dyn(val);
                }
                if single && let Some(rid) = val.region {
                    // `let r = region()`: the value region takes the
                    // binding's name (dump/diagnostic identity).
                    if self.rt.regions[rid.0 as usize].name == "<region>" {
                        self.rt.regions[rid.0 as usize].name = name.clone();
                        self.rt.regions[rid.0 as usize].span = span;
                    }
                    self.region_arrived(rid);
                    self.region_local.insert(local.0, Some(rid));
                }
                if single {
                    // `let h = Holder { child: move c }`: the field
                    // path `h.child` keeps the region identity (s20 —
                    // `in h.child { }` opens through the iso edge).
                    for (f, r) in &val.region_fields {
                        self.region_field.insert((local.0, f.clone()), *r);
                    }
                }
            } else {
                self.push(Stmt::Uninit { place, span });
            }
        }
    }

    fn lower_let(&mut self, stmt: &'t GreenNode) -> R<()> {
        self.lower_binders(stmt)
    }

    fn lower_var(&mut self, stmt: &'t GreenNode) -> R<()> {
        self.lower_binders(stmt)
    }

    /// Every binder of a `let`/`var`, in source order — a comma group
    /// is the sequence of single bindings (D63).
    fn lower_binders(&mut self, stmt: &'t GreenNode) -> R<()> {
        for b in wolf_ast::binding_binders(stmt) {
            // s128 (#173): a tuple pattern over a PLACE initializer
            // moves each bound element out of its own sub-place —
            // partial moves per the tier-0 discipline; `_` leaves its
            // element untouched.
            if let (Some(pat), Some(init)) = (b.pattern, b.init)
                && pat.kind == SyntaxKind::TuplePat
                && !self.is_raw_index(init)
                && let Some((place, ty)) = self.as_place(init)
            {
                self.bind_tuple_from_place(pat, place, ty, init.span);
                continue;
            }
            // s129 (#179): a struct pattern over a PLACE initializer —
            // the s128 tuple discipline generalized to NAMED fields
            // (`Proj::Field(name)`): each named field moves (or
            // copies) out of its own sub-place; omission and `..`
            // leave fields untouched, so the source stays field-wise
            // live.
            if let (Some(pat), Some(init)) = (b.pattern, b.init)
                && pat.kind == SyntaxKind::StructPat
                && !self.is_raw_index(init)
                && let Some((place, ty)) = self.as_place(init)
            {
                self.bind_struct_from_place(pat, place, ty, init.span);
                continue;
            }
            self.last_spawn = None;
            let (has_init, val) = match b.init {
                Some(init) => (true, self.eval_value(init)?),
                None => (false, Val::none()),
            };
            let spawned = self.last_spawn.take();
            if let Some(pat) = b.pattern {
                self.bind_pattern_inits(pat, has_init, &val);
                // s233: a single name bound to a handle, a monitor or a
                // literal is something the must-join check follows.
                let mut binds = Vec::new();
                collect_binding_spans(pat, &mut binds);
                if let ([span], Some(init)) = (binds.as_slice(), b.init)
                    && let Some(local) = self.lookup(&self.text(*span))
                {
                    self.proc_bind(local.0, init, spawned);
                    // wolf-lang#1519: a `let` of a scope handle is that scope.
                    if stmt.kind == SyntaxKind::LetDecl
                        && let Some(l) = self.path_local(init)
                        && let Some(&scope) = self.task_scopes.get(&l)
                    {
                        self.task_scopes.insert(local.0, scope);
                    }
                }
            }
        }
        Ok(())
    }

    /// wolf-lang#1192 (`[mem.tier0.mode.read]`): the value a pattern
    /// binds for one leaf `sub` over the element place `ep` — nothing
    /// for a `Copy` piece, else the place's value with its lent set, so
    /// a piece of a `read` parameter (or of a binding that holds one) is
    /// lent exactly as a field read of it is: E1002 when it leaves the
    /// call, E1014 when a write through it reaches the caller's storage.
    /// A piece whose type cannot reach shared storage carries none. The
    /// lent set records the INITIALIZER's span, where the `copy` both
    /// reports suggest belongs (`let (a, n) = copy p`); at the binder it
    /// would read `let (copy a, n) = p`, which does not parse.
    fn pattern_piece(&self, ep: PlaceId, ety: Option<Ty<'t>>, sub: Span, init: Span) -> Val {
        if self.places.is_copy(ep) {
            return Val::none();
        }
        let mut val = self.val_of_place(ep, sub);
        if ety.is_none_or(|t| self.may_share(t, 0)) {
            val.lent = self.lent_of_place(ep, init);
        }
        val
    }

    /// `let (x, y) = p` where `p` names a place: every element place
    /// is interned first (the move analysis expands partial residue
    /// over the interned universe), then each BOUND element is
    /// consumed from its own sub-place — a copy for Copy elements, a
    /// move otherwise — and bound as a single binding. Nested tuple
    /// patterns recurse; `_` elements are interned but never touched.
    /// `init` is the initializer's span: a bound piece's lent set
    /// records it ([`Self::pattern_piece`]).
    fn bind_tuple_from_place(
        &mut self,
        pat: &'t GreenNode,
        base: PlaceId,
        base_ty: Option<Ty<'t>>,
        init: Span,
    ) {
        let subs: Vec<&'t GreenNode> = pat.nodes().filter(|n| is_pattern_kind(n.kind)).collect();
        let elems = base_ty.and_then(|t| self.fields_of(t));
        let base_place = self.places.get(base).clone();
        let mut eplaces = Vec::with_capacity(subs.len());
        let n = subs.len().max(elems.as_ref().map(|e| e.len()).unwrap_or(0));
        for i in 0..n {
            let ety = elems.as_ref().and_then(|e| e.get(i)).map(|(_, t)| *t);
            let mut proj = base_place.proj.clone();
            proj.push(Proj::Field(i.to_string()));
            let ep = self.places.intern(
                Place {
                    base: base_place.base.clone(),
                    proj,
                },
                ety.map(|t| is_copy(self.sigs, t, 0)).unwrap_or(false),
            );
            eplaces.push((ep, ety));
        }
        for (i, sub) in subs.iter().enumerate() {
            if sub.kind == SyntaxKind::WildcardPat {
                continue;
            }
            let Some(&(ep, ety)) = eplaces.get(i) else {
                continue;
            };
            if sub.kind == SyntaxKind::TuplePat {
                self.bind_tuple_from_place(sub, ep, ety, init);
                continue;
            }
            if sub.kind == SyntaxKind::StructPat {
                self.bind_struct_from_place(sub, ep, ety, init);
                continue;
            }
            let val = self.pattern_piece(ep, ety, sub.span, init);
            if !self.places.is_copy(ep) {
                self.pattern_moves.push(sub.span);
            }
            self.use_value(ep, sub.span);
            self.bind_pattern_inits(sub, true, &val);
        }
    }

    /// `let Point { x, .. } = p` where `p` names a place (s129,
    /// #179): [`Self::bind_tuple_from_place`]'s discipline over NAMED
    /// fields. When the struct's declaration is resolvable, EVERY
    /// declared field's place is interned first (the move analysis
    /// expands partial residue over the interned universe); each
    /// field the pattern names is then consumed from its own
    /// sub-place — a copy for Copy fields, a move otherwise — and
    /// bound as a single binding. Nested tuple/struct patterns
    /// recurse; omitted fields and `..` are interned but never
    /// touched. Without a resolvable declaration only the named
    /// fields intern, conservatively non-Copy — the tuple precedent's
    /// unknown-type posture.
    fn bind_struct_from_place(
        &mut self,
        pat: &'t GreenNode,
        base: PlaceId,
        base_ty: Option<Ty<'t>>,
        init: Span,
    ) {
        let d = wolf_ast::StructPat::cast(pat).expect("kind");
        let declared = base_ty.and_then(|t| self.fields_of(t));
        let base_place = self.places.get(base).clone();
        let mut fplaces: Vec<(String, PlaceId, Option<Ty<'t>>)> = Vec::new();
        if let Some(fields) = &declared {
            for (fname, fty) in fields {
                let mut proj = base_place.proj.clone();
                proj.push(Proj::Field(fname.clone()));
                let ep = self.places.intern(
                    Place {
                        base: base_place.base.clone(),
                        proj,
                    },
                    is_copy(self.sigs, *fty, 0),
                );
                fplaces.push((fname.clone(), ep, Some(*fty)));
            }
        }
        for f in d.fields() {
            let Some(nspan) = f.name_span() else { continue };
            let fname = self.text(nspan);
            let Some(sub) = f.pattern() else { continue };
            if sub.kind == SyntaxKind::WildcardPat {
                continue;
            }
            let (ep, ety) = match fplaces.iter().find(|(n, ..)| *n == fname) {
                Some(&(_, ep, ety)) => (ep, ety),
                None => {
                    if declared.is_some() {
                        // Unknown field: sema reported it (E0403);
                        // nothing to move.
                        continue;
                    }
                    let mut proj = base_place.proj.clone();
                    proj.push(Proj::Field(fname.clone()));
                    let ep = self.places.intern(
                        Place {
                            base: base_place.base.clone(),
                            proj,
                        },
                        false,
                    );
                    (ep, None)
                }
            };
            if sub.kind == SyntaxKind::TuplePat {
                self.bind_tuple_from_place(sub, ep, ety, init);
                continue;
            }
            if sub.kind == SyntaxKind::StructPat {
                self.bind_struct_from_place(sub, ep, ety, init);
                continue;
            }
            let val = self.pattern_piece(ep, ety, sub.span, init);
            if !self.places.is_copy(ep) {
                self.pattern_moves.push(sub.span);
            }
            self.use_value(ep, sub.span);
            self.bind_pattern_inits(sub, true, &val);
        }
    }

    /// A local `const` binds like a `let` (its comptime evaluation is
    /// the s16 pass; here it is a binding with an initializer).
    fn lower_const(&mut self, stmt: &'t GreenNode) -> R<()> {
        let d = wolf_ast::ConstDecl::cast(stmt).expect("kind");
        let (has_init, val) = match d.init() {
            Some(init) => (true, self.eval_value(init)?),
            None => (false, Val::none()),
        };
        if let Some(name) = d.name() {
            let span = name.span;
            let text = self.text(span);
            let ty = self.local_tys.get(&span).map(|&id| Ty {
                table: &self.tb.table,
                id,
            });
            let local = self.declare(&text, span, ty);
            let place = self.places.intern(
                Place {
                    base: Base::Local(local.0),
                    proj: Vec::new(),
                },
                self.locals[local.0 as usize].is_copy,
            );
            if has_init {
                self.push(Stmt::Init { place, span });
                self.hold(local.0, &val, span);
            } else {
                self.push(Stmt::Uninit { place, span });
            }
        }
        Ok(())
    }

    fn lower_assign(&mut self, stmt: &'t GreenNode) -> R<()> {
        self.last_spawn = None;
        self.lower_assign_inner(stmt)?;
        let spawned = self.last_spawn.take();
        // s233: `x = <handle | monitor | literal>` to a whole local is
        // something the must-join check follows (the assignment's own
        // write already made it forget what `x` held).
        let d = AssignStmt::cast(stmt).expect("kind");
        if d.op().map(|t| t.kind) == Some(SyntaxKind::Eq)
            && let (Some(place), Some(v)) = (d.place(), d.value())
            && let Some(local) = self.path_local(place)
        {
            self.proc_bind(local, v, spawned);
        }
        Ok(())
    }

    fn lower_assign_inner(&mut self, stmt: &'t GreenNode) -> R<()> {
        let d = AssignStmt::cast(stmt).expect("kind");
        // wolf-lang#438 (`[mem.region.edge.elem]`): a plain `=` through
        // a container index is `push`'s twin, not a move.
        let elem_store = d.op().map(|t| t.kind) == Some(SyntaxKind::Eq)
            && d.place()
                .is_some_and(|p| p.kind == SyntaxKind::BracketApply && !self.is_raw_index(p));
        // s255 (`[mem.region.outer-write]`): a `copy` on the right of a
        // store into an outer value is aimed at that value's region.
        if let Some(p) = d.place() {
            self.aim_copy(p, d.value());
        }
        // wolf-lang#1092 (`[mem.model.order]`): the stored value is made
        // first and waits for the index, which may end its region.
        let waits = d.place().is_some_and(|p| {
            !self.is_raw_deref(p) && !self.is_raw_index(p) && self.raw_field_root(p).is_none()
        });
        if waits {
            self.operands.push(Some(Vec::new()));
        }
        let val = match d.value() {
            Some(v) if elem_store => self.eval_elem_stored(v, d.takes())?,
            Some(v) => self.eval_value(v)?,
            None => Val::none(),
        };
        self.copy_target = None;
        let Some(place_expr) = d.place() else {
            return Ok(());
        };
        // s255: a `Map` store keeps its key (s227), so `m[copy k] = v`
        // into an outer map materializes the key in the map's region.
        if place_expr.kind == SyntaxKind::BracketApply
            && !self.is_raw_index(place_expr)
            && let Some(b) = wolf_ast::BracketApply::cast(place_expr)
            && let Some(key) = b
                .args()
                .into_iter()
                .flat_map(|l| l.args())
                .find_map(Arg::value)
        {
            self.aim_copy(place_expr, Some(key));
        }
        // s22: `p[i] = v` / `p[i] op= v` through a raw pointer is a
        // raw-tier write (compound also reads), not a place effect;
        // kw06: so is `*p = v` / `*p op= v`.
        if self.is_raw_deref(place_expr) {
            if d.op().map(|t| t.kind != SyntaxKind::Eq).unwrap_or(false) {
                self.raw_deref(place_expr, false)?;
            }
            self.raw_deref(place_expr, true)?;
            return Ok(());
        }
        if self.is_raw_index(place_expr) {
            if d.op().map(|t| t.kind != SyntaxKind::Eq).unwrap_or(false) {
                self.raw_index(place_expr, false)?;
            }
            self.raw_index(place_expr, true)?;
            return Ok(());
        }
        // s213 (wolf-lang#577): `p[i].f = v` / `(*p).f = v` (nested
        // field paths too) — a raw-tier write of the element's bytes at
        // the field (`[mem.unsafe.raw.1]`): the ring, the pointer's and
        // the index's reads, and the attribution statement, exactly as
        // `p[i] = v`; a compound operator also reads.
        if let Some(root) = self.raw_field_root(place_expr) {
            let compound = d.op().map(|t| t.kind != SyntaxKind::Eq).unwrap_or(false);
            if self.is_raw_deref(root) {
                if compound {
                    self.raw_deref(root, false)?;
                }
                self.raw_deref(root, true)?;
            } else {
                if compound {
                    self.raw_index(root, false)?;
                }
                self.raw_index(root, true)?;
            }
            return Ok(());
        }
        self.last_index = Val::none();
        let resolved = self.as_place(place_expr);
        self.copy_target = None;
        if waits && let Some(Some(waited)) = self.operands.pop() {
            self.use_waiting_operands(waited);
        }
        let Some((place, _)) = resolved else {
            return Err(NotYet {
                construct: "assignment through this place shape",
                span: place_expr.span,
            });
        };
        // s255 (`[mem.region.outer-write]`): a fn value stored through a
        // `mut` parameter keeps it unclean by type (see `reaches_fn`).
        if let Base::Local(l) = self.places.get(place).base
            && self.locals[l as usize].param_mode == Some(Some(ParamMode::Mut))
            && let Some(v) = d.value()
            && self.expr_ty(v.span).is_some_and(|t| self.reaches_fn(t, 0))
        {
            self.param_fn_store.entry(l).or_insert(place_expr.span);
        }
        // s227 (wolf-lang#660's door, `[mem.region.escape]`): a store
        // through a `Map` index may INSERT, and the map keeps the key —
        // a `str` key's bytes are shared, never copied. So the map
        // shares the key's bytes, exactly as a callee's `mut` map
        // shares an argument it may store. `in st { m[s] = 1 }` with
        // `s` built in an enclosing region block left a key of freed
        // bytes: native and release answered `m[k] else 0` with `0`
        // for the key just stored. (A `List` index is an `int` and
        // names nothing.)
        if place_expr.kind == SyntaxKind::BracketApply
            && let Base::Local(l) = self.places.get(place).base
        {
            let key = std::mem::take(&mut self.last_index);
            let mut kept = Val::none();
            for s in key.sites.iter().chain(key.views.iter()).copied() {
                if self.sites[s.0 as usize].kind.is_param() {
                    continue;
                }
                if let Err(i) = kept.views.binary_search(&s) {
                    kept.views.insert(i, s);
                }
            }
            self.hold(l, &kept, place_expr.span);
        }
        let compound = d.op().map(|t| t.kind != SyntaxKind::Eq).unwrap_or(false);
        if compound {
            self.emit_mutate(place, place_expr.span);
            let arith = matches!(
                d.op().map(|t| t.kind),
                Some(
                    SyntaxKind::PlusEq
                        | SyntaxKind::MinusEq
                        | SyntaxKind::StarEq
                        | SyntaxKind::SlashEq
                        | SyntaxKind::PercentEq
                )
            );
            if arith && self.is_checked_int_op(Some(place_expr), None) {
                self.push(Stmt::CheckedOp { span: stmt.span });
                self.blocks[self.cur.0 as usize].trap = true;
            }
            // s153 (#310, `[mem.region.escape]`): `s += u` on a `str`
            // is `s = s + u` (`[type.str.concat]`) — a fresh allocation
            // in the ambient region that lands in the place exactly as
            // the `=` form's value does.
            // The target's span is a place, not a typed expression
            // (sema types it through `place_type` and records nothing
            // under its span), so the append is recognized by its
            // operand: `+=` admits a `str` or `char` right side only
            // when the target is a `str` ([type.str.concat],
            // [type.str.concat.mix]).
            let str_append = d.op().map(|t| t.kind) == Some(SyntaxKind::PlusEq)
                && d.value().is_some_and(|v| {
                    self.expr_ty(v.span)
                        .is_some_and(|t| matches!(t.kind(), TyKind::Prim(Prim::Str | Prim::Char)))
                });
            if str_append {
                let site = self.alloc_site("str".to_string(), SiteKind::CallResult, stmt.span);
                let built = Val::site(site, stmt.span);
                self.flow_store(place, place_expr, &built);
            }
        } else {
            self.emit_init(place, place_expr.span);
            self.flow_store(place, place_expr, &val);
        }
        Ok(())
    }

    /// The right-hand side of a store through a container index
    /// (wolf-lang#438, ruled "align" 2026-09-24: the index store follows
    /// `push`, `[mem.region.edge.elem]`). A PLAIN store of a non-`Copy`
    /// place COPIES it in — exactly `xs[i] = copy v`: `v` is read, never
    /// moved, stays live after the statement, and what lands in the
    /// container is a fresh allocation in the ambient region, the
    /// function's own, so a `read` `v` stored plainly is no longer the
    /// caller's value escaping (#366's E1002 does not apply — a copy is
    /// not a lend). `xs[i] = take v` MOVES it, as `push(take v)` does,
    /// including its E1014 on a `read` `v`. A `Copy` place (and `str`,
    /// whose view is `Copy`) is its own copy and evaluates exactly as
    /// before; so does a temporary — it has no other owner, and copying
    /// it again would buy nothing — and a region value, whose identity
    /// the iso edge tracks (`[mem.region.edge.iso]`).
    fn eval_elem_stored(&mut self, v: &'t GreenNode, takes: bool) -> R<Val> {
        let Some((place, ty)) = self.as_place(v) else {
            return self.eval_value(v);
        };
        if takes {
            self.check_read_param_take(place, v.span);
            let val = if self.places.is_copy(place) {
                Val::none()
            } else {
                self.val_of_place(place, v.span)
            };
            self.emit_move(place, v.span);
            return Ok(val);
        }
        if self.places.is_copy(place) || self.val_of_place(place, v.span).region.is_some() {
            return self.eval_value(v);
        }
        self.emit_read(place, v.span);
        self.place_waits(place, v.span);
        // s255 (`[mem.region.scalar]`): the copy a plain index store makes
        // of a scalar-only value — a struct of scalars, yew's `Cell`,
        // `Timer`, `Sel` — is its own inline words: no allocation, no
        // site, no region named. Before this it minted the same ambient
        // site a heap-reaching value's copy does, which pinned every
        // `g.back[i] = cell` to the block it ran in.
        if ty.is_some_and(|t| self.scalar_only(t, 0)) {
            return Ok(Val::none());
        }
        let rendered = ty
            .map(|t| render(t.table, t.id, &|_| Err("_")))
            .unwrap_or_else(|| "?".to_string());
        let site = self.alloc_site(rendered, SiteKind::Lit, v.span);
        let mut out = Val::site(site, v.span);
        self.ride_shared_bytes(place, ty, &mut out);
        Ok(out)
    }

    /// The region flow of a store (s19): the value's sites land in the
    /// place — held by the local, co-located with the container it is
    /// embedded in, or demanded `ρ_static` for module state. Shared by
    /// `=` and, since s153 (#310), by `+=` on a `str`, whose fresh
    /// allocation lands exactly as an assigned one would.
    fn flow_store(&mut self, place: PlaceId, place_expr: &'t GreenNode, val: &Val) {
        // s165 (#366): a `mut` parameter is the caller's place — a lent
        // value stored anywhere in it outlives the call.
        if let Base::Local(l) = self.places.get(place).base
            && self.locals[l as usize].param_mode == Some(Some(wolf_ast::ParamMode::Mut))
        {
            let pname = self.locals[l as usize].name.clone();
            self.refuse_lent_escape(
                val,
                place_expr.span,
                &format!("stored into the `mut` parameter `{pname}`"),
            );
        }
        // ------------------------------- region flow (s19) ------
        match self.places.get(place).base.clone() {
            Base::Local(l) => {
                let whole = self.places.get(place).proj.is_empty();
                if !whole {
                    // An embedding store demands co-location with
                    // the container's own allocation(s).
                    if let Some(r) = val.region {
                        // A region value stored into a field: the
                        // iso edge ([mem.region.edge.iso]) — the
                        // container's region becomes the parent,
                        // the free is no longer this frame's, and
                        // the field path keeps the identity.
                        self.moved_region[r.0 as usize] = true;
                        self.region_arrived(r);
                        if let Some(&(c, _)) = self.sites_of_place(place).first() {
                            let target = self.sites[c.0 as usize].region;
                            self.region_parent.insert(r.0, target);
                        }
                        if let [Proj::Field(f)] = self.places.get(place).proj.as_slice() {
                            self.region_field.insert((l, f.clone()), r);
                        }
                    }
                    let containers = self.sites_of_place(place);
                    if let Some(&(c, _)) = containers.first() {
                        let target = self.sites[c.0 as usize].region;
                        let cspan = self.sites[c.0 as usize].span;
                        // `[mem.region.edge]` (s156, wolf-lang#333): a
                        // store THROUGH a container index lends the
                        // value, the way the builtin container methods
                        // already do. `fn set_g[K, V](mut m: Map[K, V],
                        // k: K, v: V) { m[k] = v }` was E1004 — the
                        // single most ordinary function a keyed
                        // container has, unwritable without a `copy` —
                        // while its `List` twin `fn push_g[T](mut xs:
                        // List[T], v: T) { (mut xs).push(v) }` was
                        // fine, because `push`'s value parameter is a
                        // `read` and a read is a lend, so nothing ever
                        // told the solver the value lands inside the
                        // receiver. Two operations that are one
                        // operation to a reader needed different
                        // source, and only one of them had a
                        // diagnostic explaining itself. `push` is the
                        // permissive one and the one the whole
                        // container corpus is written against, so the
                        // index store is lent to match rather than
                        // `push` tightened to match it. What is NOT
                        // lent is the region-block escape below
                        // (`Unify::Conflict`): a value provably
                        // outliving its region is a different claim,
                        // and `region tmp { xs[i] = … }` still refuses.
                        // The debt this defers is a signature surface
                        // for declaring two parameters share a region,
                        // which the E1004 note has named as planned
                        // since s19 and which would let BOTH forms say
                        // what they mean.
                        let lend = self
                            .places
                            .get(place)
                            .proj
                            .last()
                            .is_some_and(Proj::is_index);
                        let before = self.diags.len();
                        self.demand_store(val, target, Some(cspan), place_expr.span, lend);
                        // s255 (`[mem.region.outer-write]`): the store
                        // refused is into a value outside an open block
                        // — name the one-word repair the clause admits.
                        if self.diags.len() > before
                            && self.is_outer_write(l)
                            && let Some(d) = self.diags.last_mut()
                        {
                            d.notes.push(
                                "this stores into a value declared outside the open `region` \
                                 block. Such a store keeps nothing of the block when the stored \
                                 value names no region (a scalar, a literal) or is written `copy \
                                 e` at the store: that `copy` is a deep copy made in the outer \
                                 value's region — the container's own for a `push`, an index or \
                                 `Map` store or a `List`/`Map` replaced, the region ambient where \
                                 the binding was declared for any other field \
                                 [mem.region.outer-write]."
                                    .to_string(),
                            );
                        }
                    }
                } else if let Some(rid) = val.region {
                    self.region_arrived(rid);
                    match self.region_local.get(&l).copied() {
                        Some(Some(prev)) if prev != rid => {
                            // Rebound to a different region on
                            // some path: identity is no longer
                            // static — `in` on it refuses.
                            self.region_local.insert(l, None);
                        }
                        _ => {
                            self.region_local.insert(l, Some(rid));
                        }
                    }
                }
                self.hold(l, val, place_expr.span);
            }
            Base::Global(..) => {
                // Module state outlives every frame: `ρ_static`.
                self.demand_static(val, place_expr.span);
            }
        }
    }
}

/// The closing-brace span of a braced construct (the "freed here"
/// anchor).
fn end_span(span: Span) -> Span {
    Span::new(span.file, span.hi.saturating_sub(1), span.hi)
}

/// Collect the binding-ident spans of a pattern, in source order
/// ([gram.pat]: wildcard, literal, ident, path-with-sub-patterns,
/// tuple, or, `@`-binding). The caller reads the names from source.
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

impl<'t> Lowerer<'t> {
    // -------------------------------------------------- entry points --

    /// s216 (wolf-lang#618): see [`Lowerer::static_strs`].
    pub(crate) fn with_static_strs(mut self, set: &'t std::collections::HashSet<Span>) -> Self {
        self.static_strs = Some(set);
        self
    }

    pub(crate) fn new(
        pkg: &'t Package,
        sigs: &'t SigTables,
        tb: &'t TypedBody,
        module: usize,
        file: usize,
    ) -> Self {
        let src = &pkg.files[file].raw.src;
        let calls = tb.calls.iter().map(|(s, c)| (*s, c)).collect();
        let local_tys = tb.locals.iter().map(|(_, s, t)| (*s, *t)).collect();
        let expr_tys = tb.exprs.iter().map(|(s, t)| (*s, *t)).collect();
        let casts = tb
            .casts
            .iter()
            .map(|(s, src_t, tgt_t, k)| (*s, (*src_t, *tgt_t, *k)))
            .collect();
        // b0: entry, b1: exit.
        let blocks = vec![Block::default(), Block::default()];
        Lowerer {
            static_strs: None,
            pkg,
            sigs,
            tb,
            module,
            file,
            src,
            calls,
            local_tys,
            expr_tys,
            blocks,
            locals: Vec::new(),
            tys: Vec::new(),
            places: crate::place::PlaceTable::new(),
            cur: BlockId(0),
            exit: BlockId(1),
            ret_depth: 0,
            scopes: Vec::new(),
            loops: Vec::new(),
            view: None,
            in_defer: false,
            diags: Vec::new(),
            rt: RegionTable::default(),
            ambient: Vec::new(),
            sites: Vec::new(),
            site_escape: Vec::new(),
            holds: BTreeMap::new(),
            shares: BTreeMap::new(),
            last_index: Val::none(),
            kept: BTreeMap::new(),
            senders: BTreeMap::new(),
            arg_sends: None,
            view_lists: BTreeSet::new(),
            lent_params: BTreeSet::new(),
            lent_holds: BTreeMap::new(),
            payload_holds: BTreeMap::new(),
            reach_holds: BTreeMap::new(),
            payload_out: PayloadOut::default(),
            closure_ctx: Vec::new(),
            closure_copies: crate::ClosureCopies::default(),
            region_moves: Vec::new(),
            payload_table: None,
            region_out_table: None,
            region_out: RegionOut::default(),
            region_params: Vec::new(),
            region_arg_sites: BTreeSet::new(),
            operands: Vec::new(),
            region_ends: Vec::new(),
            region_moved_from: BTreeSet::new(),
            region_handoff: HashMap::new(),
            handoffs: 0,
            kept_handoffs: BTreeSet::new(),
            walking_fn_body: false,
            fn_exit: None,
            lent_escapes: std::collections::HashSet::new(),
            region_local: HashMap::new(),
            moved_region: Vec::new(),
            tainted_region: Vec::new(),
            lent_region: Vec::new(),
            promoted: Vec::new(),
            callee_ambient: Vec::new(),
            conflicted: false,
            pattern_moves: Default::default(),
            static_region: None,
            proc_region: None,
            open_stack: Vec::new(),
            region_parent: HashMap::new(),
            frozen_region: HashMap::new(),
            frozen_site: BTreeMap::new(),
            shared_site: BTreeSet::new(),
            rc_cells: Vec::new(),
            region_field: HashMap::new(),
            iter_claims: Vec::new(),
            unsafe_depth: 0,
            static_sites: std::collections::HashSet::new(),
            loans: Vec::new(),
            unclaimed_pairs: Vec::new(),
            deferred_depth: 0,
            nested_exits: Vec::new(),
            deferred_stmts: std::collections::HashSet::new(),
            cleanup_scope: None,
            cleanup_stmts: HashMap::new(),
            receiver_claims: std::collections::HashSet::new(),
            induction: HashMap::new(),
            casts,
            procs: crate::procjoin::BodyProcs::default(),
            param_index: HashMap::new(),
            param_regions: Vec::new(),
            param_fn_store: BTreeMap::new(),
            last_spawn: None,
            local_depth: Vec::new(),
            copy_target: None,
            mut_clean: None,
            param_locals: Vec::new(),
            call_unclean: HashMap::new(),
            host_text_origins: HashMap::new(),
            tasks: vec![Tasks {
                handle: String::new(),
                mark: 0,
                holder: None,
                reads: BTreeMap::new(),
            }],
            channel_sites: BTreeSet::new(),
            task_scopes: HashMap::new(),
        }
    }

    /// wolf-lang#1505: the package's region-parameter summaries, consulted
    /// at every call that passes a region (see [`RegionOut`]).
    pub(crate) fn with_region_out_table(mut self, table: &'t RegionOutTable) -> Self {
        self.region_out_table = Some(table);
        self
    }

    /// wolf-lang#1115: the package's callee-payload summaries, consulted
    /// at every call whose row carries a payload with bytes (see
    /// [`PayloadOut`]).
    pub(crate) fn with_payload_table(mut self, table: &'t PayloadTable) -> Self {
        self.payload_table = Some(table);
        self
    }

    /// s255 (`[mem.region.outer-write]`): the package's ambient-clean
    /// table, consulted at every call that passes a `mut` argument.
    pub(crate) fn with_mut_clean(mut self, table: &'t MutClean) -> Self {
        self.mut_clean = Some(table);
        self
    }

    /// Lower a function body. `params` come from the elaborated
    /// signature (modes and view sets included).
    ///
    /// `proc_entry` (s160, wolf-lang#355, `[mem.region.proc]`): this
    /// function is named by a `spawn proc` somewhere in the package.
    /// `[mem.region.create.3]`'s default — "the caller's current
    /// region" — has no caller to name here: `spawn proc` starts a
    /// failure domain (`[conc.proc.1]`) that outlives its spawner's
    /// frame by design, and `[conc.proc.kill]` step 3 bulk-frees the
    /// proc's regions at its exit. So the body's ambient is a region
    /// frame-local to the PROC, and anything allocated in it that
    /// leaves the proc — a channel payload above all — is E1010,
    /// exactly as a `region scratch { }`-built value leaving its
    /// block is. Parameters are untouched: their regions are the
    /// spawner's, which outlive the proc, so handing the bytes in is
    /// the fix the diagnostic prescribes. `Some(span)` carries the
    /// function's name token — where the proc's region is introduced,
    /// and where the diagnostic's "created here" secondary points.
    pub(crate) fn lower_fn(
        mut self,
        name: &str,
        params: &[ParamSig],
        body: AstBlock<'t>,
        proc_entry: Option<Span>,
    ) -> R<Lowered> {
        // The implicit caller-region parameter: the ambient default
        // (D12, [mem.region.create.3]).
        let caller = self.new_region(
            "caller",
            RegionKind::Caller,
            Strategy::Arena,
            end_span(body.syntax().span),
        );
        self.ambient.push(caller);
        self.push_scope();
        // wolf-lang#1115: this body's own exits, told apart from a
        // closure's (each closure body swaps `exit` for its own).
        self.fn_exit = Some(self.exit);
        for (pi, p) in params.iter().enumerate() {
            let pi = pi as u32;
            let ty = Ty {
                table: &self.sigs.table,
                id: p.ty,
            };
            let local = self.declare(&p.name, p.span, Some(ty));
            self.locals[local.0 as usize].param_mode = Some(p.mode);
            if p.name == "self"
                && let Some(view) = &p.view
            {
                self.view = Some((local, view.clone(), p.span));
            }
            // s255 (`[mem.region.outer-write]`): every `mut` parameter
            // gets an ambient-clean verdict at `finish`.
            if p.mode == Some(ParamMode::Mut) {
                self.param_locals.push((local.0, pi));
            }
            // Cyclone defaults: every heap-reaching parameter position
            // gets a fresh, generalized region variable — a C-shaped
            // signature costs zero annotations.
            match ty.kind() {
                TyKind::RegionTy => {
                    let rid = self.new_region(&p.name, RegionKind::Param, Strategy::Arena, p.span);
                    self.region_local.insert(local.0, Some(rid));
                    self.region_params.push((rid, pi));
                }
                _ if !is_copy(self.sigs, ty, 0) => {
                    // s165 (#366): a non-`Copy` `read` parameter is a
                    // lent value. `shared`/`weak` cells are the
                    // sanctioned alias (RC-owned, [mem.shared]) and
                    // are not.
                    if p.mode.is_none() && !matches!(ty.kind(), TyKind::Shared(_) | TyKind::Weak(_))
                    {
                        self.lent_params.insert(local.0);
                    }
                    let rid = self.new_region(&p.name, RegionKind::Param, Strategy::Arena, p.span);
                    let rendered = render(ty.table, ty.id, &|_| Err("_"));
                    let sid = SiteId(self.sites.len() as u32);
                    self.sites.push(AllocSite {
                        span: p.span,
                        ty: rendered,
                        region: rid,
                        kind: SiteKind::Param,
                    });
                    self.site_escape.push(None);
                    self.holds.entry(local.0).or_default().insert(sid, p.span);
                    self.param_index.insert(sid, pi);
                    self.param_regions.push((rid, pi));
                }
                // s233 (wolf-lang#678): a `Copy` parameter that can
                // name bytes — a `str`, a fn value — carries a
                // pseudo-site too, as a VIEW in the caller's region:
                // invisible to every placement and escape rule (a view
                // outside a frame-local region is skipped by all of
                // them), read only by the must-join check to say which
                // parameter's bytes a spawned proc may read.
                TyKind::Proc(_) => {
                    self.procs.proc_params.push((pi, local.0));
                }
                _ if self.may_lend_bytes(ty, 0) => {
                    let sid = SiteId(self.sites.len() as u32);
                    self.sites.push(AllocSite {
                        span: p.span,
                        ty: render(ty.table, ty.id, &|_| Err("_")),
                        region: caller,
                        kind: SiteKind::ParamBytes,
                    });
                    self.site_escape.push(None);
                    self.shares.entry(local.0).or_default().insert(sid, p.span);
                    self.param_index.insert(sid, pi);
                }
                _ => {}
            }
        }
        if let Some(intro) = proc_entry {
            // The proc's own root region. It is never swept at a
            // close (there is no close: the proc's exit frees it) and
            // never promoted, so it can neither trip W1001 nor claim
            // a stack-promotion fact it has not earned.
            let rid = self.new_region(
                &format!("proc:{name}"),
                RegionKind::Scope,
                Strategy::Arena,
                intro,
            );
            self.proc_region = Some(rid);
            self.ambient.push(rid);
        }
        self.walking_fn_body = true;
        let val = self.walk_block(body, true)?;
        if proc_entry.is_some() {
            self.ambient.pop();
        }
        // The trailing value is the function's result: the default
        // scheme's "result lands in the caller's region".
        let result_span = val.origin.unwrap_or_else(|| end_span(body.syntax().span));
        self.demand_outlives_frame(&val, result_span);
        self.close_scope(end_span(body.syntax().span))?; // the param scope
        self.check_unclaimed_dyn()?;
        let exit = self.exit;
        self.goto(self.cur, exit);
        Ok(self.finish(name))
    }

    /// Lower a module-level item initializer as a body with no
    /// parameters. Its ambient is `ρ_static`: module state allocates
    /// in the static region and lives forever.
    pub(crate) fn lower_init(mut self, name: &str, init: &'t GreenNode) -> R<Lowered> {
        let st = self.new_region("static", RegionKind::Static, Strategy::Arena, init.span);
        self.static_region = Some(st);
        self.ambient.push(st);
        self.push_scope();
        self.eval_value(init)?;
        self.close_scope(end_span(init.span))?;
        self.check_unclaimed_dyn()?;
        let exit = self.exit;
        self.goto(self.cur, exit);
        Ok(self.finish(name))
    }

    /// s98 (D47's conservative reading): a dyn pair may land in a
    /// binding (a scoped loan) or a call's argument/receiver surface
    /// (a call-extent lend) — nowhere else, because nowhere else can
    /// this checker SEE the borrow. A pair left unclaimed flowed into
    /// a return, an aggregate, a container, a match — each a real
    /// future shape, each needing the borrow story written first;
    /// refuse by name rather than let the pair outlive its place.
    fn check_unclaimed_dyn(&self) -> Result<(), NotYet> {
        match self.unclaimed_pairs.first() {
            None => Ok(()),
            Some(&(span, closure)) => Err(NotYet {
                construct: if closure {
                    "a capturing closure inside a container or a struct literal \
                     (bind it, pass it, or return it — [type.fn.value])"
                } else {
                    "a dyn pair outside a binding or argument position (bind it or pass it)"
                },
                span,
            }),
        }
    }

    /// s255 (`[mem.region.outer-write]`): the ambient-clean verdict of
    /// each `mut` parameter, read off this body's own lowering. A
    /// parameter is clean when, over the whole body, its root never
    /// held or shared a site outside ITS OWN region — the generalized
    /// parameter region its storage arrived in, where its containers
    /// grow and the copies aimed at it land — other than its own entry
    /// sites and the static region's. Everything else is the caller's
    /// and the callee cannot know it outlives the parameter: the body's
    /// ambient (the caller's region, where every temporary the callee
    /// builds lands, D12; the proc's own for a `spawn proc` entry),
    /// another parameter's bytes or region (a `take` argument pushed, a
    /// `str` or fn-value argument stored: `region_kept_arg_take`,
    /// `region_kept_arg_closure` — the first verdict read only the
    /// ambient and let both through), a region parameter's region
    /// (`in keep { }`), a block's. Under the clause that is exactly:
    /// scalar stores, container stores of scalars or of `copy`s (the
    /// container's own region), containers replaced by `copy` (the old
    /// header's), calls handing the parameter to a clean parameter, and
    /// the mutators that store nothing; a flat field or whole store of
    /// anything else — a `copy` included, whose target is the entry
    /// ambient — is not. A move out of the parameter is covered by its
    /// re-initialization (the move checker demands one before every
    /// return): that store is read here like any other.
    fn mut_clean_verdicts(&self, name: &str) -> Vec<(u32, Result<(), Span>)> {
        self.param_locals
            .iter()
            .map(|&(l, idx)| {
                let own: Option<RegionId> = self
                    .param_regions
                    .iter()
                    .find(|&&(_, pi)| pi == idx)
                    .map(|&(r, _)| r);
                let mut first: Option<Span> = None;
                // A recursive call pinned by this body's own unclean
                // verdict from an earlier round of the fixpoint masks
                // the store that made it; that store is reported first.
                let mut first_self: Option<Span> = None;
                let held = self.holds.get(&l).into_iter().flat_map(|m| m.iter());
                let shared = self.shares.get(&l).into_iter().flat_map(|m| m.iter());
                for (&s, &sp) in held.chain(shared) {
                    let site = &self.sites[s.0 as usize];
                    let own_entry = self.param_index.get(&s) == Some(&idx);
                    let own_region = own == Some(site.region);
                    let is_static =
                        self.rt.regions[site.region.0 as usize].kind == RegionKind::Static;
                    if own_entry || own_region || is_static {
                        continue;
                    }
                    let self_call = self.call_unclean.get(&s).is_some_and(|u| u.callee == name);
                    let slot = if self_call {
                        &mut first_self
                    } else {
                        &mut first
                    };
                    if slot.is_none_or(|f| (sp.file, sp.lo) < (f.file, f.lo)) {
                        *slot = Some(sp);
                    }
                }
                if let Some(&sp) = self.param_fn_store.get(&l)
                    && first.is_none_or(|f| (sp.file, sp.lo) < (f.file, f.lo))
                {
                    first = Some(sp);
                }
                (idx, first.or(first_self).map_or(Ok(()), Err))
            })
            .collect()
    }

    /// wolf-lang#1505: this body's [`RegionOut`], once it is walked: what the
    /// exits recorded, and what a `mut` parameter still holds.
    fn region_out_of_params(&self) -> RegionOut {
        let mut out = self.region_out.clone();
        if self.region_params.is_empty() {
            return out;
        }
        for &(l, idx) in &self.param_locals {
            let held = self.holds.get(&l).into_iter().flat_map(|m| m.keys());
            let shared = self.shares.get(&l).into_iter().flat_map(|m| m.keys());
            for &s in held.chain(shared) {
                if !self.frozen_site.contains_key(&s)
                    && !self.shared_site.contains(&s)
                    && let Some(param) = self.region_param_of(s)
                {
                    out.kept.insert((idx, param));
                }
            }
        }
        out
    }

    /// wolf-lang#1092: for each region some statement ends, the bindings that
    /// may hold its data. A site already refused where the region closes is
    /// not reported again at its uses.
    fn region_holders(&mut self) -> BTreeMap<u32, Vec<PlaceId>> {
        let ended: BTreeSet<RegionId> = self
            .blocks
            .iter()
            .flat_map(|b| b.stmts.iter())
            .filter_map(|s| match s {
                Stmt::RegionEnd {
                    region, handoff, ..
                } if handoff.is_none_or(|h| !self.kept_handoffs.contains(&h)) => Some(*region),
                _ => None,
            })
            .collect();
        let mut out = BTreeMap::new();
        for region in ended {
            let mut locals: BTreeSet<u32> = BTreeSet::new();
            let all: Vec<(u32, SiteId)> = self
                .holds
                .iter()
                .chain(self.shares.iter())
                .flat_map(|(&l, m)| m.keys().map(move |&s| (l, s)))
                .chain(
                    self.reach_holds
                        .iter()
                        .flat_map(|(&l, m)| m.iter().map(move |&s| (l, s))),
                )
                .collect();
            for (l, s) in all {
                if !self.shared_site.contains(&s)
                    && !self.already_conflicted(s)
                    && self.rt.same(self.sites[s.0 as usize].region, region)
                {
                    locals.insert(l);
                }
            }
            let places = locals
                .into_iter()
                .map(|l| {
                    let is_copy = self.locals[l as usize].is_copy;
                    self.places.intern(
                        Place {
                            base: Base::Local(l),
                            proj: Vec::new(),
                        },
                        is_copy,
                    )
                })
                .collect();
            out.insert(region.0, places);
        }
        out
    }

    fn finish(mut self, name: &str) -> Lowered {
        let _ = (self.pkg, self.file);
        let mut_clean = self.mut_clean_verdicts(name);
        let region_out = self.region_out_of_params();
        let region_holders = self.region_holders();
        // s21: the static atomicity bit — non-atomic unless a freeze
        // (the one statically-visible sharing point checkable today;
        // cross-thread transfer refuses until c05/c07) reaches the
        // cell. Thread-exclusivity is structural, never a runtime
        // test.
        let rc_cells: Vec<(SiteId, bool)> = self
            .rc_cells
            .iter()
            .map(|&s| (s, self.frozen_site.contains_key(&s)))
            .collect();
        let regions = crate::regions::summarize(
            name,
            self.rt,
            &self.sites,
            &self.site_escape,
            &self.promoted,
            &self.callee_ambient,
            self.conflicted,
        );
        Lowered {
            cfg: Cfg {
                name: name.to_string(),
                blocks: self.blocks,
                locals: self.locals,
                places: self.places,
                loans: self.loans,
                regions: regions.regions.clone(),
                sites: self.sites,
                entry: BlockId(0),
                exit: BlockId(1),
                pattern_moves: self.pattern_moves,
                nested_exits: self.nested_exits,
                induction: self.induction,
                region_holders,
                kept_handoffs: self.kept_handoffs,
            },
            diags: self.diags,
            regions,
            rc_cells,
            procs: self.procs,
            mut_clean,
            payload_out: self.payload_out,
            region_out,
            closure_copies: self.closure_copies,
            region_moves: self.region_moves,
        }
    }
}

/// The value of an integer literal's text (`[gram.lex.number]`: decimal
/// or a `0x`/`0o`/`0b` radix, `_` separators), or `None` when it is not
/// one (a float, a `char`) or does not fit.
fn int_literal_value(t: &str) -> Option<u128> {
    let digits: String = t.chars().filter(|&c| c != '_').collect();
    let (radix, body) = match digits.get(..2) {
        Some("0x") => (16, &digits[2..]),
        Some("0o") => (8, &digits[2..]),
        Some("0b") => (2, &digits[2..]),
        _ => (10, digits.as_str()),
    };
    if body.is_empty() || !body.chars().all(|c| c.is_digit(radix)) {
        return None;
    }
    u128::from_str_radix(body, radix).ok()
}

/// s192 (wolf-lang#487): the secondary label on the claim a nested
/// access meets — a `mut` receiver is named as one.
fn claimed_here(a: &str, receiver: bool) -> String {
    if receiver {
        format!("`{a}` is the call's `mut` receiver here")
    } else {
        format!("`{a}` is passed `mut` here")
    }
}

/// wolf-lang#1275: where a `read` lend a later argument met was made.
fn lent_here(a: &str, receiver: bool) -> String {
    if receiver {
        format!("`{a}` is the call's receiver here, lent for the whole call")
    } else {
        format!("`{a}` is passed here, lent for the whole call")
    }
}

/// wolf-lang#1275: the sentence a `read` receiver's report adds.
fn receiver_lend_is_first(receiver: bool) -> &'static str {
    if receiver {
        " A receiver is the call's first argument."
    } else {
        ""
    }
}

/// s192 (wolf-lang#487): the sentence a receiver's report adds.
fn receiver_is_first(receiver: bool) -> &'static str {
    if receiver {
        " A `mut` receiver is the call's first argument."
    } else {
        ""
    }
}

/// The claim note for two paths that conflict only through an index
/// step (`[mem.model.place.elem]`, eg02): a run-time index against any
/// other index (item 2). A member of the container never reaches here:
/// 1(c) holds under a claim too (eg02b).
pub(crate) fn elements_one_place(a: &str, b: &str) -> String {
    format!(
        "`{a}` and `{b}` may be one element: an index that is not a literal is one place \
         with every other index of its container; only two different literals, two offsets \
         `i + a` and `i + b` of one local the call leaves unwritten, and a loop index over \
         literal bounds against a literal outside them are distinct [mem.model.place.elem]."
    )
}
