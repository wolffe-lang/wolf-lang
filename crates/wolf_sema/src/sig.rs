//! Item signature elaboration (Target 1).
//!
//! Every item declares its full signature (no inference across
//! item boundaries, ever; SE-0244's "a mistake"). This pass elaborates
//! each module item's signature against resolved names into the
//! interned [`TypeTable`], producing the [`SigTables`] that body
//! checking consumes: the elaborated signature set is exactly the
//! interface content, so the module interface stays the typing
//! firewall — checking module M's bodies needs only M's bodies plus
//! dependency *signatures*, never dependency bodies.
//!
//! Missing annotations on items are parse-adjacent diagnostics (E0407)
//! with insertion fix-its: the compiler may know the type, but makes
//! you write it.
//!
//! Type forms beyond the checkable universe (generic instantiations,
//! trait names in type position) elaborate as *opaque* tokens
//! ([`TyKind::Unsupported`]): values of such types pass around by
//! equality, and every operation on them is NotYetCheckable — the
//! checker never guesses.

use std::collections::{BTreeMap, BTreeSet};

use wolf_ast::{
    ConstDecl, EnumDecl, FnDecl, GreenNode, PathType, StructDecl, SyntaxKind, TypeDecl,
    is_type_kind,
};
use wolf_diag::{Applicability, Diagnostic, Suggestion, codes};
use wolf_span::Span;

use crate::graph::{BindTarget, Binding, ItemKind, Package};
use crate::types::{Prim, TyId, TyKind, TypeTable, render};

/// One function parameter's elaborated signature.
#[derive(Debug, Clone)]
pub struct ParamSig {
    pub name: String,
    pub ty: TyId,
    /// The parameter's span (the "declared here" secondary for E0401
    /// argument mismatches and E0402).
    pub span: Span,
    /// The declared passing mode (X1): `None` is the default `read`.
    /// On a `self` receiver this is the mode the call site must spell
    /// — `(mut p).norm()` / `(take p).consume()` (E0804); the
    /// exclusivity/move *checking* behind the modes is c04's
    /// (`wolf_mem`).
    pub mode: Option<wolf_ast::ParamMode>,
    /// The `self.{a, b}` view set on a `mut self` receiver
    /// ([mem.tier0.excl.3]): the exact field set the method may touch,
    /// in declaration order. `None` on ordinary parameters and on
    /// unannotated receivers (the full view). Part of the signature
    /// surface — `wolf interface` renders it and the interface hash
    /// covers it (via the rendered param list).
    pub view: Option<Vec<String>>,
    /// wolf-lang#385: this parameter is a **builtin container store**
    /// that keeps its argument inside the receiver (`push`'s value,
    /// `Pool.init`'s value). The mode it declares is `read`, and a
    /// plain argument is COPIED in (`[mem.region.edge.elem]`); unlike
    /// every other `read` parameter the call site MAY spell `take`,
    /// which moves the element instead. `false` everywhere else, where
    /// a site mode must equal the declaration exactly (X1, E1007).
    pub store: bool,
}

/// A resolved trait bound on a generic parameter (`T: Show` — module
/// + name identify the trait globally).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundRef {
    pub module: usize,
    pub name: String,
    /// The bound path's span (provenance for E0501/E0502).
    pub span: Span,
}

/// One generic parameter with its resolved bounds (the archetype
/// a body checks against — the only known facts about the parameter).
#[derive(Debug, Clone)]
pub struct GenericSig {
    pub name: String,
    /// The parameter's declaration span (where an add-this-bound
    /// suggestion inserts).
    pub span: Span,
    pub bounds: Vec<BoundRef>,
}

/// One function item's elaborated signature.
#[derive(Debug, Clone)]
pub struct FnSig {
    pub params: Vec<ParamSig>,
    /// The declared return type; `()` when no `->` is written. `!T`
    /// elaborates as an opaque-row error union (rows are sealed later).
    pub ret: TyId,
    pub name_span: Span,
    /// The `-> …` node's span (the "because" locus of return-type
    /// provenance), if written.
    pub ret_span: Option<Span>,
    /// The explicit `! {row}` node's span, if written (E0602 fix-its
    /// insert new tags just before its closing `}`).
    pub row_span: Option<Span>,
    /// Generic parameters, in order, with resolved bounds. Non-empty
    /// ⇒ calls instantiate (fresh existentials per parameter,
    /// argument-driven, bounds checked at the call site only).
    pub generics: Vec<GenericSig>,
    /// `comptime fn` (s16): calls with comptime-known arguments
    /// evaluate during checking; the body itself checks like any
    /// other body.
    pub comptime: bool,
    /// `#[trusted]` (unsafe-tier ring 2): this function's unsafe blocks
    /// assert invariants the checker cannot see. `Some(obligation)`
    /// carries the declared contract text (`#[trusted("…")]`; empty
    /// for the bare attribute). Trusted functions roster per-module in
    /// the `wolfi` interface (both hash partitions) and must be
    /// declared in the package manifest (E1303, `wolf audit`'s
    /// supply-chain surface).
    pub trusted: Option<String>,
    /// c28 — `#[consttime]` (spec/09 `[ct.attr]`): this function's
    /// body is subject to the constant-time taint discipline. Every
    /// parameter is secret unless named in `public(…)`; lowering
    /// carries the contract onto the WIR function, where the taint
    /// verifier enforces it (`[ct.taint]`). `None` = ordinary
    /// function, and the tier costs nothing.
    pub consttime: Option<CtSig>,
    /// wolf-lang#549 — which side of the C membrane this function stands on
    /// (`[abi.c.export]`, `[abi.c.import]`): `None` for an ordinary
    /// wolf function.
    pub membrane: Option<Membrane>,
    /// A C ellipsis follows the named parameters (`[abi.c.variadic]`).
    /// Kept separately: it is neither a parameter nor a wolf fn type.
    pub variadic: bool,
}

/// The two sides of the C membrane a function item can stand on
/// (`[abi.c.seams]`; wolf-lang#549, wolf-lang#513 and #521).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Membrane {
    /// `export fn f(…) { … }`, or `extern "c" fn f(…) { … }` with a
    /// body: a wolf function C calls — one global symbol under its own
    /// name, the C convention.
    Export,
    /// `extern "c" fn f(…)` with no body: a C function wolf calls.
    /// A call is a raw-tier operation (E1301), like `c.malloc`.
    Import,
}

impl Membrane {
    /// The side a fn declaration stands on, from its spelling.
    pub fn of(d: FnDecl<'_>) -> Option<Membrane> {
        match (d.extern_abi().is_some(), d.is_export(), d.body().is_some()) {
            (true, _, false) => Some(Membrane::Import),
            (true, _, true) | (false, true, _) => Some(Membrane::Export),
            (false, false, _) => None,
        }
    }
}

/// The parsed `#[consttime]` contract on one function ([ct.attr]):
/// which parameters the author exempted as public. Unmatched or
/// malformed `public(…)` entries are E1607 at elaboration — a
/// misspelled exemption must not silently strengthen the contract.
#[derive(Debug, Clone)]
pub struct CtSig {
    /// Parameter NAMES declared public, deduplicated, in attribute
    /// order. Everything else (receiver included) is secret.
    pub public: Vec<String>,
    /// The attribute path's span (the "because" locus for membrane
    /// and sink refusals that cite the contract).
    pub span: Span,
}

impl FnSig {
    /// The generic parameter names (rigid names in scope for
    /// lowering).
    pub fn generic_names(&self) -> Vec<String> {
        self.generics.iter().map(|g| g.name.clone()).collect()
    }
}

/// One struct field's elaborated signature.
#[derive(Debug, Clone)]
pub struct FieldSig {
    pub name: String,
    pub ty: TyId,
    pub span: Span,
}

/// A struct item's elaborated signature.
#[derive(Debug, Clone)]
pub struct StructSig {
    pub generic: bool,
    /// Generic parameter names, in declaration order (`2c6980a`). The
    /// rigid names the field types were elaborated under; an applied
    /// `Nominal { args }` substitutes positionally against these.
    /// (Bounds on data-type parameters are not elaborated anywhere
    /// yet; when they are, this becomes `Vec<GenericSig>`.)
    pub generics: Vec<String>,
    pub fields: Vec<FieldSig>,
    pub name_span: Span,
    /// `#[repr(c)]` is written on the item (`[abi.layout.c]`): the one
    /// struct shape that crosses the C membrane by value
    /// (`[abi.c.types]`; read by lowering, wolf-lang#549).
    pub repr_c: bool,
    /// `#[repr(c, packed)]` (`[abi.layout.packed]`, wolf-lang#573): alignment 1,
    /// no padding. Never set without `repr_c` (E0820 refuses that).
    pub packed: bool,
    /// `#[repr(c, align(N))]` (`[abi.layout.align]`, wolf-lang#573): the
    /// struct's alignment is at least `N`, a power of two (E0820
    /// refuses any other). Never set beside `packed`.
    pub align: Option<u64>,
}

/// Which module-state form a [`GlobalSig`] is (`[mem.static]`,
/// `[abi.link.extern]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GlobalKind {
    /// `const`: its value; no storage (`[mem.static.1]`).
    Const,
    /// module `let`: immutable data in `.rodata` (`[mem.static.1]`).
    Let,
    /// module `var`: writable data, raw-tier access (`[mem.static.2]`).
    Var,
    /// `extern "c" let NAME: *T`: a link-time symbol's address
    /// (`[abi.link.extern]`, wolf-lang#576).
    Extern,
}

/// wolf-lang#576 (`[mem.static.3]`): is `ty` a type module state holds at this
/// cut — static data whose initial bytes the compiler can emit? The
/// integers, `byte`, `bool` and the floats for every form, and `str`
/// for a `const` or `let` (its literal; a `var` of `str` would store a
/// region's view in state every task shares). Anything else is
/// refused by name where the item is executed or lowered. wolf-lang#824
/// (wolf-lang#814): "the integers" include `wrapping[T]` over an
/// integer type, whose value is its width's bits exactly as the plain
/// type's is — yew's `const PRIME: wrapping[u64] = …` was refused
/// where the same literal typed `u64` was accepted.
pub fn is_static_data(table: &TypeTable, ty: TyId, kind: GlobalKind) -> bool {
    match table.kind(ty) {
        TyKind::Prim(p) => match p {
            Prim::Str => kind != GlobalKind::Var,
            Prim::Char => false,
            _ => true,
        },
        TyKind::Wrapping(inner) => {
            matches!(table.kind(*inner), TyKind::Prim(p) if p.is_integer())
        }
        _ => false,
    }
}

/// A `const`/module-level `let`/`var` item's elaborated signature.
#[derive(Debug, Clone)]
pub struct GlobalSig {
    /// The form (wolf-lang#576): what lowering emits and which tier reads it.
    pub kind: GlobalKind,
    /// `None` when the annotation is missing (reported as E0407; uses
    /// of the item are then NotYetCheckable, never guessed).
    pub ty: Option<TyId>,
    pub name_span: Span,
    /// For an item-level `let`: the `let` keyword's span — assignment
    /// to the global is E0410, and the fix-it rewrites this token to
    /// `var`. `None` for `var` and `const` globals.
    pub let_kw: Option<Span>,
}

/// One enum variant's elaborated signature (variant construction
/// `Color.Red` / `Color.Rgb(…)` and the exhaustiveness ctor universe).
#[derive(Debug, Clone)]
pub struct VariantSig {
    pub name: String,
    /// Payload types, in order (empty for payload-less variants).
    pub payload: Vec<TyId>,
    pub span: Span,
}

/// One module item's elaborated signature.
#[derive(Debug, Clone)]
pub enum ItemSig {
    Fn(FnSig),
    Struct(StructSig),
    /// An enum with its variant table: construction and match
    /// exhaustiveness both read `variants`.
    Enum {
        generic: bool,
        /// As [`StructSig::generics`] (`2c6980a`).
        generics: Vec<String>,
        name_span: Span,
        variants: Vec<VariantSig>,
    },
    /// A type alias; non-generic aliases expand during lowering.
    Alias {
        generic: bool,
    },
    /// `type X = distinct T` — an **adapter type** (the sanctioned
    /// orphan escape): a nominal type of its own, with its OWN empty
    /// impl set (nothing inherited), whose recorded `base` is the
    /// layout-identity fact for c05 — `as` casts between the adapter
    /// and its base are free and bidirectional (no-ops at lowering).
    Distinct {
        base: TyId,
        name_span: Span,
    },
    Trait,
    /// `error IoErrors = {…}` — an error-set alias (wolf-lang#357,
    /// `[type.err.alias]`). No type is recorded because the alias IS
    /// not a type: its row is read from the item's own syntax at every
    /// use, the way a trait alias's bound list is.
    ErrorSet {
        name_span: Span,
    },
    Global(GlobalSig),
}

/// The elaborated signature set of a whole package: the typing
/// firewall. Body checking borrows this immutably (Target 5).
#[derive(Debug)]
pub struct SigTables {
    pub table: TypeTable,
    /// Per module (parallel to `Package::modules`): name → signature.
    pub modules: Vec<BTreeMap<String, ItemSig>>,
    /// Dotted module names for rendering.
    pub module_names: Vec<String>,
    /// Every trait declaration, by global identity.
    pub traits: BTreeMap<crate::traits::TraitRef, crate::traits::TraitDef>,
    /// Every impl block, coherence-checked.
    pub impls: Vec<crate::traits::ImplDef>,
    /// Signature-elaboration + trait/coherence + row-sealing
    /// diagnostics (E0407, E05xx, E06xx), deterministic order.
    pub diagnostics: Vec<Diagnostic>,
    /// Sealed inferred rows: `(module, fn name, rendered sealed
    /// signature)` — module-private facts, shown by `wolf interface`
    /// but never serialized or hashed (private items are not
    /// interface surface).
    pub sealed: Vec<(usize, String, String)>,
    /// The origin-marker regions (`c1ca543`, `[gram.attr.index]`):
    /// which subscript sites count from 1. Scanned once here so both
    /// executing lanes (WIR lowering, checked executor) and the body
    /// checker read one map; its E0813 diagnostics ride
    /// `diagnostics`.
    pub origins: crate::origin::OriginMap,
}

impl SigTables {
    pub fn get(&self, module: usize, name: &str) -> Option<&ItemSig> {
        self.modules.get(module)?.get(name)
    }
}

/// Elaborate every module item's signature (dependency-first order so
/// the process is deterministic; lowering itself is order-independent
/// because aliases expand on demand).
pub fn build_sigs(pkg: &Package) -> SigTables {
    let mut lower = Lower {
        pkg,
        table: TypeTable::new(),
        alias_stack: Vec::new(),
        err_alias_stack: Vec::new(),
        err_alias_loops: BTreeSet::new(),
        err_alias_loop_diags: Vec::new(),
        diags: Vec::new(),
    };
    // wolf-lang#1064 (`[type.err.alias.cycle]`, as amended): every error-set
    // alias's own row is checked where the alias is declared, used or not,
    // and before any row that names one — so a loop is reported where it
    // closes in declaration order, once, and a row that names an alias
    // reports nothing about the alias's own row again.
    for &m in &pkg.topo {
        for item in &pkg.tables[m].items {
            if item.kind == ItemKind::Error {
                lower.check_error_alias(m, &item.name);
            }
        }
    }
    let mut modules: Vec<BTreeMap<String, ItemSig>> = vec![BTreeMap::new(); pkg.modules.len()];
    for &m in &pkg.topo {
        let mut sigs = BTreeMap::new();
        for item in &pkg.tables[m].items {
            let sig = lower.item_sig(m, item);
            sigs.insert(item.name.clone(), sig);
        }
        modules[m] = sigs;
    }
    // Every loop the walk above met, and any a signature's row met first.
    let loops = std::mem::take(&mut lower.err_alias_loop_diags);
    lower.diags.extend(loops);
    // The trait layer: trait declarations, impls, coherence, dyn use
    // checks — all elaborating into the same base table.
    let (traits, impls) = crate::traits::build(&mut lower);
    let mut diagnostics = lower.diags;
    // The origin-marker scan (`c1ca543`): syntax-only, so it rides
    // signature elaboration and every later consumer reads one map.
    let origin_scan = crate::origin::scan_origins(pkg);
    diagnostics.extend(origin_scan.diagnostics);
    // The closed attribute set and the one ABI string (K13, K7):
    // syntax-only, beside the origin scan, so every lane refuses the
    // same attributes at the same phase.
    diagnostics.extend(crate::attrs::check(pkg));
    let mut sigs = SigTables {
        table: lower.table,
        modules,
        module_names: pkg.modules.iter().map(|md| md.dotted()).collect(),
        traits,
        impls,
        diagnostics,
        sealed: Vec::new(),
        origins: origin_scan.map,
    };
    // The row layer: seal every inferred row to its concrete tag set
    // (cycle-aware fixpoint over each module's call graph) and reject
    // inferred rows on exported items (E0605).
    crate::rows::seal(pkg, &mut sigs);
    // The entry-signature rule (#106): a root-module `main` is the
    // program's entry, and its shape is a property of the declaration
    // — ruled here, not at some backend's shim.
    check_entry_sig(&mut sigs);
    // wolf-lang#573 (`[abi.layout.packed]`): an aligned struct inside a packed
    // one has no single C layout (E0820) — a whole-signature question.
    let packed = crate::layout::check_aligned_in_packed(&sigs);
    sigs.diagnostics.extend(packed);
    // `[type.rec]` (wolf-lang#1062): a type that contains itself by value
    // has no finite size (E0404), checked where it is declared.
    let rec = crate::rectype::check(pkg, &sigs);
    sigs.diagnostics.extend(rec);
    wolf_diag::sort_diagnostics(&mut sigs.diagnostics);
    sigs
}

/// E0414 (#106) — what `main` may look like. The root module's `main`
/// is the entry the process calls, so its signature is a whole-program
/// contract: no parameters (the process has none to hand it), no
/// generics (nothing instantiates the entry), and a return the process
/// can be handed an exit status from — `()`, `int`, or an error union
/// over either (`!int`, `!()`, `int ! {…}`: the ok value exits, an
/// error value is `error: <tag>` + exit 1). Everything else used
/// to run on the checked rung with the value silently dropped and
/// refuse at the native rung's C-entry shim — a lane divergence AND a
/// codegen-phase answer to a declaration-shape question. Exit-code
/// numerics stay #32's open spec question; this rules only the shapes.
/// Runs after row sealing so `-> !T` inferred rows are concrete.
fn check_entry_sig(sigs: &mut SigTables) {
    // wolf-lang#554 (`[abi.target.entry]`): on the freestanding target `main` is
    // an ordinary function — the entry is the `export fn` the boot code
    // calls — so no process hands it anything and no shape applies.
    if crate::attrs::build_target() == crate::attrs::FREESTANDING_TARGET {
        return;
    }
    let Some(ItemSig::Fn(f)) = sigs.get(0, "main") else {
        return;
    };
    let ret_ok = {
        let ok_ty = match *sigs.table.kind(f.ret) {
            TyKind::ErrUnion(ok, _) => ok,
            _ => f.ret,
        };
        // `Error` unifies with everything: the wreck already
        // has its own diagnostic, never a cascade off it.
        matches!(
            sigs.table.kind(ok_ty),
            TyKind::Unit | TyKind::Prim(Prim::Int) | TyKind::Error
        )
    };
    let (span, what, label): (Span, String, &str) = if !f.params.is_empty() {
        let n = f.params.len();
        (
            f.name_span,
            format!(
                "`main` is the entry the process calls, and the process hands it no \
                 arguments — this one wants {n}"
            ),
            "declared with parameters here",
        )
    } else if !f.generics.is_empty() {
        (
            f.name_span,
            "`main` is the entry the process calls, so nothing exists to choose its \
             type arguments — it cannot be generic"
                .to_string(),
            "declared generic here",
        )
    } else if !ret_ok {
        let no_vars = |_: u32| -> Result<TyId, &'static str> { Err("_") };
        let found = crate::types::render(&sigs.table, f.ret, &no_vars);
        (
            f.ret_span.unwrap_or(f.name_span),
            format!(
                "`main` returns `{found}`, which is not a type the process can be \
                 handed"
            ),
            "the process can take an exit status from `()`, `int`, or an error \
             union over them",
        )
    } else {
        return;
    };
    sigs.diagnostics.push(
        Diagnostic::error(codes::E0414, span, what)
            .with_label(label)
            .with_note(
                "the entry's legal shapes: `fn main()`, `fn main() -> int`, \
                 `fn main() -> !int` (and `!()` / an explicit error row over \
                 `int` or `()`). An ok value becomes the exit status; an error \
                 value prints `error: <tag>` and exits 1 (D30).",
            ),
    );
}

/// The module-namespace bindings of `file` within `module`, as
/// (bound name, package-module index) — the subset a consumer outside
/// sema (the lowering's qualified fn-value read, #116) can act on.
/// Item/std/c bindings are deliberately absent: their uses type
/// through sema's own paths and never reach the namespace fallback.
pub fn module_bindings(pkg: &Package, module: usize, file: usize) -> Vec<(String, usize)> {
    bindings_for(pkg, module, file)
        .iter()
        .filter_map(|b| match b.target {
            crate::graph::BindTarget::PkgModule(m) => Some((b.name.clone(), m)),
            _ => None,
        })
        .collect()
}

/// Resolve a typed bare item read after local lookup. In particular, a
/// function value has no CallSig to supply a declaration span. Aliases
/// belong to the reading file, not to the whole module or package.
pub fn item_binding<'a>(
    pkg: &'a Package,
    module: usize,
    file: usize,
    name: &'a str,
) -> (usize, &'a str) {
    if let Some(b) = bindings_for(pkg, module, file)
        .iter()
        .find(|b| b.name == name)
        && let crate::graph::BindTarget::Item { module, name } = &b.target
    {
        return (*module, name);
    }
    (module, name)
}

/// The import bindings of `file` within `module`.
pub(crate) fn bindings_for(pkg: &Package, module: usize, file: usize) -> &[Binding] {
    let md = &pkg.modules[module];
    let slot = md
        .files
        .iter()
        .position(|&f| f == file)
        .expect("file belongs to module");
    &md.bindings[slot]
}

/// The AST node of a module item (by its recorded decl ordinal).
pub(crate) fn item_node<'a>(pkg: &'a Package, item: &crate::graph::Item) -> &'a GreenNode {
    pkg.files[item.file]
        .parse
        .root
        .nodes()
        .filter(|n| n.kind.is_item())
        .nth(item.decl)
        .expect("item decl index valid")
}

/// Signature-and-type lowering context, shared by [`build_sigs`] and
/// the body checker (`let` annotations, casts, closure params).
pub(crate) struct Lower<'a> {
    pub pkg: &'a Package,
    pub table: TypeTable,
    /// Alias-expansion cycle guard: (module, item name).
    alias_stack: Vec<(usize, String)>,
    /// Error-set alias expansion cycle guard (wolf-lang#357,
    /// `[type.err.alias.cycle]`): (module, item name). Separate from
    /// `alias_stack` — a type alias and an error set are different
    /// namespaces of thing, and a cycle in one is not a cycle in the
    /// other.
    err_alias_stack: Vec<(usize, String)>,
    /// The error-alias loops already reported, each as the set of its
    /// members (wolf-lang#1064, `[type.err.alias.cycle]`: one report per
    /// loop, wherever the walk meets it again).
    err_alias_loops: BTreeSet<Vec<(usize, String)>>,
    /// Their reports, kept apart from `diags` so that an expansion's quiet
    /// re-reading of an alias's row cannot drop them. [`build_sigs`] adds
    /// them to its diagnostics; a body's lowering meets only loops the
    /// declarations already reported, and drops them.
    err_alias_loop_diags: Vec<Diagnostic>,
    pub(crate) diags: Vec<Diagnostic>,
}

impl<'a> Lower<'a> {
    pub fn new(pkg: &'a Package, table: TypeTable) -> Lower<'a> {
        Lower {
            pkg,
            table,
            alias_stack: Vec::new(),
            err_alias_stack: Vec::new(),
            err_alias_loops: BTreeSet::new(),
            err_alias_loop_diags: Vec::new(),
            diags: Vec::new(),
        }
    }

    fn text(&self, file: usize, span: Span) -> String {
        let src = &self.pkg.files[file].raw.src;
        String::from_utf8_lossy(&src[span.lo as usize..span.hi as usize]).into_owned()
    }

    fn item_sig(&mut self, module: usize, item: &crate::graph::Item) -> ItemSig {
        let node = item_node(self.pkg, item);
        let file = item.file;
        match node.kind {
            SyntaxKind::FnDecl => ItemSig::Fn(self.fn_sig_core(
                module,
                file,
                node,
                item.name_span,
                &[],
                Some(&item.name),
            )),
            SyntaxKind::StructDecl => {
                let d = StructDecl::cast(node).expect("kind");
                let generics = generic_names(self, file, node);
                let fields = d
                    .fields()
                    .map(|f| FieldSig {
                        name: f
                            .name()
                            .map(|t| self.text(file, t.span))
                            .unwrap_or_default(),
                        ty: f
                            .ty()
                            .map(|t| self.lower_type(module, file, &generics, t))
                            .unwrap_or_else(|| self.table.error()),
                        span: f.name().map(|t| t.span).unwrap_or(node.span),
                    })
                    .collect();
                let repr = repr_attr(node, |sp| self.text(file, sp));
                ItemSig::Struct(StructSig {
                    generic: !generics.is_empty(),
                    generics,
                    fields,
                    name_span: item.name_span,
                    repr_c: repr.c,
                    packed: repr.packed,
                    align: repr.align,
                })
            }
            SyntaxKind::EnumDecl => {
                let generics = generic_names(self, file, node);
                let variants = EnumDecl::cast(node)
                    .map(|d| self.variant_sigs(module, file, &generics, d.variants()))
                    .unwrap_or_default();
                ItemSig::Enum {
                    generic: !generics.is_empty(),
                    generics,
                    name_span: item.name_span,
                    variants,
                }
            }
            SyntaxKind::TypeDecl => {
                let d = TypeDecl::cast(node).expect("kind");
                let generic = d.generics().is_some_and(|g| g.params().next().is_some());
                // `type X = distinct T` — the adapter form: a
                // nominal type of its own with a recorded base (the
                // layout-identity fact for c05).
                if !generic
                    && let Some(def) = d.def()
                    && is_distinct_def(def)
                {
                    let base = self.lower_inner(module, file, &[], def);
                    return ItemSig::Distinct {
                        base,
                        name_span: item.name_span,
                    };
                }
                match d.def().map(|def| def.kind) {
                    Some(SyntaxKind::StructDef) => {
                        let generics = generic_names(self, file, node);
                        let fields = d
                            .def()
                            .into_iter()
                            .flat_map(|def| def.nodes().filter_map(wolf_ast::StructField::cast))
                            .map(|f| FieldSig {
                                name: f
                                    .name()
                                    .map(|t| self.text(file, t.span))
                                    .unwrap_or_default(),
                                ty: f
                                    .ty()
                                    .map(|t| self.lower_type(module, file, &generics, t))
                                    .unwrap_or_else(|| self.table.error()),
                                span: f.name().map(|t| t.span).unwrap_or(node.span),
                            })
                            .collect();
                        let repr = repr_attr(node, |sp| self.text(file, sp));
                        ItemSig::Struct(StructSig {
                            generic,
                            generics,
                            fields,
                            name_span: item.name_span,
                            repr_c: repr.c,
                            packed: repr.packed,
                            align: repr.align,
                        })
                    }
                    Some(SyntaxKind::EnumDef) => {
                        let generics = generic_names(self, file, node);
                        let variants = d
                            .def()
                            .map(|def| {
                                self.variant_sigs(
                                    module,
                                    file,
                                    &generics,
                                    def.nodes().filter_map(wolf_ast::EnumVariant::cast),
                                )
                            })
                            .unwrap_or_default();
                        ItemSig::Enum {
                            generic,
                            generics,
                            name_span: item.name_span,
                            variants,
                        }
                    }
                    _ => ItemSig::Alias { generic },
                }
            }
            SyntaxKind::TraitDecl => ItemSig::Trait,
            SyntaxKind::ErrorDecl => ItemSig::ErrorSet {
                name_span: item.name_span,
            },
            SyntaxKind::ConstDecl => {
                let d = ConstDecl::cast(node).expect("kind");
                let ty = d.ty().map(|t| self.lower_type(module, file, &[], t));
                if ty.is_none() {
                    self.missing_annotation(item, node, ItemKind::Const);
                }
                ItemSig::Global(GlobalSig {
                    kind: GlobalKind::Const,
                    ty,
                    name_span: item.name_span,
                    let_kw: None,
                })
            }
            SyntaxKind::LetDecl | SyntaxKind::VarDecl => {
                // The binder that declares THIS name — a comma group
                // carries several, each with its own ascription;
                // a flat declaration is its own single binder.
                let binders = wolf_ast::binding_binders(node);
                let owner = binders
                    .iter()
                    .find(|b| {
                        b.node.span.lo <= item.name_span.lo && item.name_span.hi <= b.node.span.hi
                    })
                    .or(binders.first());
                let ty = owner
                    .and_then(|b| b.ty)
                    .map(|t| self.lower_type(module, file, &[], t));
                if ty.is_none() {
                    self.missing_annotation(item, node, item.kind);
                }
                let let_kw = (node.kind == SyntaxKind::LetDecl)
                    .then(|| node.tokens().find(|t| t.kind == SyntaxKind::LetKw))
                    .flatten()
                    .map(|t| t.span);
                let kind = if wolf_ast::is_extern_binding(node) {
                    GlobalKind::Extern
                } else if node.kind == SyntaxKind::VarDecl {
                    GlobalKind::Var
                } else {
                    GlobalKind::Let
                };
                // E0821 (wolf-lang#576, `[abi.link.extern]`): the symbol's value
                // is its address, so the type is a raw pointer. The
                // other E0821 shapes (an initializer, a `var`, a body
                // position) are `attrs::check`'s, read from the syntax.
                if kind == GlobalKind::Extern
                    && node.kind == SyntaxKind::LetDecl
                    && let Some(t) = ty
                    && !matches!(self.table.kind(t), TyKind::Ptr(_) | TyKind::Error)
                {
                    let span = owner
                        .and_then(|b| b.ty)
                        .map(|n| n.span)
                        .unwrap_or(node.span);
                    self.diags.push(
                        Diagnostic::error(
                            codes::E0821,
                            span,
                            format!(
                                "`extern \"c\" let {}` names a link-time symbol, so its type is a \
                                 raw pointer — its value is the symbol's address",
                                item.name
                            ),
                        )
                        .with_label("not a raw pointer type")
                        .with_note(
                            "write `extern \"c\" let NAME: *T` and read the value through the \
                             pointer inside `unsafe` ([abi.link.extern])."
                                .to_string(),
                        ),
                    );
                }
                ItemSig::Global(GlobalSig {
                    kind,
                    ty,
                    name_span: item.name_span,
                    let_kw,
                })
            }
            _ => ItemSig::Trait,
        }
    }

    /// E0407: an item without its full signature ("the compiler
    /// knows but makes you write it").
    fn missing_annotation(&mut self, item: &crate::graph::Item, node: &GreenNode, kind: ItemKind) {
        // Fix-it: insert `: <type>` right after the declared name.
        let insert_at = Span::new(item.name_span.file, item.name_span.hi, item.name_span.hi);
        let hint = literal_type_hint(node);
        let mut d = Diagnostic::error(
            codes::E0407,
            item.name_span,
            format!(
                "the {} `{}` is an item, so it must declare its type",
                kind.keyword(),
                item.name
            ),
        )
        .with_label("no `: type` annotation")
        .with_note(
            "items are the typing firewall (D27): types are inferred inside \
             function bodies, never across item boundaries.",
        );
        match hint {
            Some(t) => {
                d = d.with_suggestion(Suggestion::new(
                    format!("the initializer makes it `{t}` — write that down"),
                    vec![(insert_at, format!(": {t}"))],
                    Applicability::Maybe,
                ));
            }
            None => {
                d = d.with_suggestion(Suggestion::new(
                    "annotate the declared type",
                    vec![(insert_at, ": <type>".to_string())],
                    Applicability::HasPlaceholders,
                ));
            }
        }
        self.diags.push(d);
    }

    /// Elaborate a fn signature with `outer` rigid names already in scope
    /// (an impl's generics + `Self` when elaborating members). Member
    /// signatures never carry inferred-row markers: a trait/impl
    /// member's bare `-> !T` is the empty row (conformance compares
    /// these types structurally).
    pub(crate) fn fn_sig_in(
        &mut self,
        module: usize,
        file: usize,
        node: &GreenNode,
        name_span: Span,
        outer: &[String],
    ) -> FnSig {
        self.fn_sig_core(module, file, node, name_span, outer, None)
    }

    /// The shared elaboration. `owner` is `Some(item name)` for
    /// module-level fn items — the only position where a bare `-> !T`
    /// is an *inferred* row (marked here, sealed by [`crate::rows`]).
    pub(crate) fn fn_sig_core(
        &mut self,
        module: usize,
        file: usize,
        node: &GreenNode,
        name_span: Span,
        outer: &[String],
        owner: Option<&str>,
    ) -> FnSig {
        let d = FnDecl::cast(node).expect("kind");
        let own = self.generic_defs(module, file, node);
        let mut generics: Vec<String> = outer.to_vec();
        generics.extend(own.iter().map(|g| g.name.clone()));
        let mut params = Vec::new();
        if let Some(list) = d.params() {
            for p in list.params() {
                if p.is_self() {
                    // Inside a trait/impl (where `Self` is in scope),
                    // a receiver elaborates as a leading `Self`-typed
                    // parameter — qualified calls pass it explicitly
                    // (receiver *syntax* is the checker's). Free items never
                    // take `self`.
                    if generics.iter().any(|g| g == "Self") {
                        let ty = self.table.intern(TyKind::Rigid("Self".to_string()));
                        let view = p.view_set().map(|vs| {
                            vs.fields()
                                .map(|t| self.text(file, t.span))
                                .collect::<Vec<_>>()
                        });
                        params.push(ParamSig {
                            name: "self".to_string(),
                            ty,
                            span: p.syntax().span,
                            mode: p.mode(),
                            view,
                            store: false,
                        });
                    }
                    continue;
                }
                let pname = p
                    .name()
                    .map(|t| self.text(file, t.span))
                    .unwrap_or_default();
                let span = p.name().map(|t| t.span).unwrap_or(p.syntax().span);
                let ty = match p.ty() {
                    Some(t) => self.lower_type(module, file, &generics, t),
                    None => {
                        self.param_missing_annotation(&pname, span);
                        self.table.error()
                    }
                };
                params.push(ParamSig {
                    name: pname,
                    ty,
                    span,
                    mode: p.mode(),
                    view: None,
                    store: false,
                });
            }
        }
        let (ret, ret_span, row_span) = match d.ret_ty() {
            Some(r) => {
                let base = r
                    .ty()
                    .map(|t| self.lower_type(module, file, &generics, t))
                    .unwrap_or_else(|| self.table.error());
                match r.error_row() {
                    // Explicit `T ! {row}` — the stated row.
                    // Additional `! {row}` tails FLATTEN into the same
                    // union (#34): one row, tags merged; the
                    // extend-the-row fix-it site is the LAST row's
                    // closing brace.
                    Some(_) => {
                        let mut row_span = None;
                        let ty = r.error_rows().fold(base, |acc, row| {
                            row_span = Some(row.syntax().span);
                            let row_ty = self.lower_row(module, file, &generics, row);
                            self.err_union_flat(file, acc, row_ty, Some(&row), row.syntax().span)
                        });
                        (ty, Some(r.syntax().span), row_span)
                    }
                    None => {
                        // Bare `-> !T` on a module fn item is an
                        // *inferred* row: mark it for sealing (it is
                        // the Zig-trap fix). Everywhere else the bare
                        // form is the empty row.
                        let ty = match (owner, self.table.kind(base).clone()) {
                            (Some(name), TyKind::ErrUnion(inner, _)) => {
                                let marker = self.table.intern(TyKind::InferredRow {
                                    module: module as u32,
                                    name: name.to_string(),
                                });
                                self.table.err_union(inner, marker)
                            }
                            _ => base,
                        };
                        (ty, Some(r.syntax().span), None)
                    }
                }
            }
            None => (self.table.unit(), None, None),
        };
        let consttime = self.consttime_attr(file, node, &params);
        FnSig {
            params,
            ret,
            name_span,
            ret_span,
            row_span,
            generics: own,
            comptime: d.is_comptime(),
            trusted: trusted_attr(node, |sp| self.text(file, sp)),
            consttime,
            membrane: Membrane::of(d),
            variadic: d.is_variadic(),
        }
    }

    /// The `#[consttime]` / `#[consttime(public(a, b))]` attribute on
    /// a fn item (c28, spec/09 `[ct.attr]`). Parses through the
    /// ordinary attribute grammar; every argument must be `public(…)`
    /// over this function's declared parameter names, and anything
    /// else is E1607 HERE — the alternative is a secret-by-default
    /// parameter the author believes is public, refused later with a
    /// message about a branch they think is licensed.
    fn consttime_attr(
        &mut self,
        file: usize,
        node: &GreenNode,
        params: &[ParamSig],
    ) -> Option<CtSig> {
        let mut found: Option<CtSig> = None;
        for attr in node.nodes().filter_map(wolf_ast::Attribute::cast) {
            for item in attr.items() {
                let Some(path) = item.path() else { continue };
                let span = path.syntax().span;
                if self.text(file, span).trim() != "consttime" {
                    continue;
                }
                let mut ct = CtSig {
                    public: Vec::new(),
                    span,
                };
                if let Some(input) = item.input() {
                    let mut args = 0usize;
                    for arg in input.nodes().filter_map(wolf_ast::AttrItem::cast) {
                        args += 1;
                        let aspan = arg.syntax().span;
                        let aname = arg
                            .path()
                            .map(|p| self.text(file, p.syntax().span))
                            .unwrap_or_default();
                        if aname.trim() != "public" {
                            self.ct_malformed(
                                aspan,
                                format!(
                                    "`{}` is not a consttime argument — the only form is \
                                     `public(…)`",
                                    aname.trim()
                                ),
                            );
                            continue;
                        }
                        let Some(pubin) = arg.input() else {
                            self.ct_malformed(
                                aspan,
                                "`public` needs a parameter list: `public(name, …)`".to_string(),
                            );
                            continue;
                        };
                        let mut names = 0usize;
                        for name_item in pubin.nodes().filter_map(wolf_ast::AttrItem::cast) {
                            names += 1;
                            let nspan = name_item.syntax().span;
                            let nm = name_item
                                .path()
                                .map(|p| self.text(file, p.syntax().span))
                                .unwrap_or_default();
                            let nm = nm.trim().to_string();
                            if nm.is_empty() || name_item.input().is_some() {
                                self.ct_malformed(
                                    nspan,
                                    "`public(…)` takes bare parameter names".to_string(),
                                );
                                continue;
                            }
                            if !params.iter().any(|p| p.name == nm) {
                                self.ct_malformed(
                                    nspan,
                                    format!("`public({nm})` names no parameter of this function"),
                                );
                                continue;
                            }
                            if !ct.public.contains(&nm) {
                                ct.public.push(nm);
                            }
                        }
                        if names == 0 {
                            self.ct_malformed(
                                aspan,
                                "`public` needs a parameter list: `public(name, …)`".to_string(),
                            );
                        }
                    }
                    if args == 0 {
                        // `#[consttime = "…"]` and other non-list
                        // inputs: no attr-shaped argument at all.
                        self.ct_malformed(
                            span,
                            "the only consttime argument form is `public(…)`".to_string(),
                        );
                    }
                }
                if found.is_none() {
                    found = Some(ct);
                }
            }
        }
        found
    }

    /// E1607 — the consttime attribute's argument does not elaborate
    /// against this function ([ct.attr.public]).
    fn ct_malformed(&mut self, span: Span, what: String) {
        self.diags
            .push(Diagnostic::error(codes::E1607, span, what).with_note(
                "a parameter `public(…)` fails to name stays secret — refusing the \
                 attribute here beats refusing a branch the author believes is licensed",
            ));
    }

    /// Elaborate an enum's variant table: names + payload types.
    fn variant_sigs<'n>(
        &mut self,
        module: usize,
        file: usize,
        generics: &[String],
        variants: impl Iterator<Item = wolf_ast::EnumVariant<'n>>,
    ) -> Vec<VariantSig> {
        variants
            .map(|v| {
                let name = v
                    .name()
                    .map(|t| self.text(file, t.span))
                    .unwrap_or_default();
                let span = v.name().map(|t| t.span).unwrap_or(v.syntax().span);
                let payload: Vec<TyId> = v
                    .payload()
                    .map(|t| self.lower_type(module, file, generics, t))
                    .collect();
                VariantSig {
                    name,
                    payload,
                    span,
                }
            })
            .collect()
    }

    /// Elaborate an explicit `! {…}` row. Tags are a *set*:
    /// duplicate labels are E0601. A payload-less entry naming a
    /// generic parameter in scope is the row's polymorphic tail (the
    /// HOF `rethrows` answer); a second tail is E0601. A row ending in
    /// `..` is *open*: it declares at least the listed tags,
    /// admits raises of new ones, and forces rest-arm matching
    /// downstream ([`TyKind::OpenTail`]).
    pub(crate) fn lower_row(
        &mut self,
        module: usize,
        file: usize,
        generics: &[String],
        row: wolf_ast::ErrorRow<'_>,
    ) -> TyId {
        let (tags, tail) = self.lower_row_parts(module, file, generics, row);
        self.table.row(tags, tail)
    }

    /// Find the error-set alias named `name` in `module`, and its row
    /// syntax (wolf-lang#357, `[type.err.alias]`). The shape mirrors
    /// [`Lower::alias_bound_of`]: the alias is read from the item's own
    /// syntax at every use, so there is one source of truth for its
    /// tags and no elaborated copy to keep in step.
    fn error_alias_row<'n>(
        &self,
        module: usize,
        name: &str,
    ) -> Option<(usize, wolf_ast::ErrorRow<'n>)>
    where
        'a: 'n,
    {
        let item = self.pkg.tables[module].get(name)?;
        if item.kind != crate::graph::ItemKind::Error {
            return None;
        }
        let node = item_node(self.pkg, item);
        let d = wolf_ast::ErrorDecl::cast(node)?;
        Some((item.file, d.row()?))
    }

    /// Check the error-set alias `name`'s own row where the alias is
    /// declared (wolf-lang#1064, `[type.err.alias.cycle]`): the row is
    /// elaborated once with the alias on the expansion stack, so a loop
    /// through it is E0610 at the entry that closes it, and its own
    /// repeated tags (E0601) and its layers' payload conflicts (E0609) are
    /// reported here, used or not. The tags are not kept: a row that names
    /// the alias expands it again from its syntax, quietly.
    fn check_error_alias(&mut self, module: usize, name: &str) {
        let Some((file, row)) = self.error_alias_row(module, name) else {
            return;
        };
        self.err_alias_stack.push((module, name.to_string()));
        let _ = self.lower_row_parts(module, file, &[], row);
        self.err_alias_stack.pop();
    }

    /// The tags and tail of one `! {…}` row, with error-set aliases
    /// expanded in place (`[type.err.alias.union]`).
    fn lower_row_parts(
        &mut self,
        module: usize,
        file: usize,
        generics: &[String],
        row: wolf_ast::ErrorRow<'_>,
    ) -> (Vec<(String, Vec<TyId>)>, Option<TyId>) {
        let mut tags: Vec<(String, Vec<TyId>)> = Vec::new();
        // The tags this row's own entries spell (`[gram.type.row.dup]`),
        // with each entry's span, and, parallel to `tags`, the alias each
        // tag came from (`None`: the row spelled it).
        let mut own: Vec<String> = Vec::new();
        let mut own_spans: Vec<(String, Span)> = Vec::new();
        let mut from: Vec<Option<String>> = Vec::new();
        let mut tail: Option<TyId> = if row.is_open() {
            Some(self.table.intern(TyKind::OpenTail))
        } else {
            None
        };
        for entry in row.entries() {
            let Some(path) = entry.path() else { continue };
            let segs: Vec<String> = path.segments().map(|t| self.text(file, t.span)).collect();
            let name = segs.join(".");
            let span = path.syntax().span;
            let payload: Vec<TyId> = entry
                .payload()
                .map(|t| self.lower_type(module, file, generics, t))
                .collect();
            // A payload-less single segment naming a generic in scope
            // is a row variable, not a tag.
            if payload.is_empty() && segs.len() == 1 && generics.contains(&name) {
                if tail.is_some() {
                    self.diags.push(
                        Diagnostic::error(
                            codes::E0601,
                            span,
                            format!("this row already has a row variable, so `{name}` cannot be a second one"),
                        )
                        .with_label("second row variable")
                        .with_note(
                            "a row extends exactly one tail; merge the two type \
                             parameters, or spell one side's tags out.",
                        ),
                    );
                    continue;
                }
                tail = Some(self.table.intern(TyKind::Rigid(name)));
                continue;
            }
            // wolf-lang#357 — an error-set alias entry
            // (`[type.err.alias.union]`): a path naming an `error` item
            // contributes that alias's tags, not a tag of its own.
            // Resolution decides, in one step: everything else here is
            // a tag. The path resolves exactly as a type path does —
            // this module's items, a `use m.Alias` binding, or
            // `m.Alias` through a module binding (wolf-lang#440, wolf-lang#434,
            // `[type.err.alias.qualified]`): until then only the first
            // form was looked up, so `fs.IoErrors` was accepted as a
            // spelling and contributed no tags at all.
            let alias_target: Option<(usize, String)> =
                crate::resolve::alias_target(self.pkg, module, file, &segs);
            if let Some((amod, aname)) = &alias_target
                && *amod != module
                && let Some(item) = self.pkg.tables[*amod].get(aname)
                && item.vis == crate::graph::Vis::Private
            {
                // The resolver's E0304, in the one position it does not
                // walk (row entries defer to typing as candidate tags).
                let mod_name = self.pkg.modules[*amod].display_name();
                self.diags.push(
                    Diagnostic::error(
                        codes::E0304,
                        span,
                        format!("`{aname}` exists in {mod_name}, but it is private"),
                    )
                    .with_label("not visible from here")
                    .with_secondary(item.name_span, "defined here, without `pub`")
                    .with_note(
                        "mark the error alias `pub` to export it from the module, or \
                         `pub(pkg)` to share it within this package — `pub(pkg)` \
                         is enough for this use.",
                    ),
                );
                // Refused, and still expanded: the row keeps the tags
                // the alias spells so the one root cause reports once
                // (VOICE rule 5), not as E0304 plus an E0602 for every
                // `?` under an empty row.
            }
            if let Some((amod, aname)) = alias_target
                && let Some((afile, arow)) = self.error_alias_row(amod, &aname)
            {
                if !payload.is_empty() {
                    self.diags.push(
                        Diagnostic::error(
                            codes::E0601,
                            span,
                            format!("the error-set alias `{name}` cannot carry a payload"),
                        )
                        .with_label("an alias entry names tags, it does not declare one")
                        .with_note(
                            "an alias is a spelling for the tags it lists, and \
                             each of those already declares what it carries \
                             ([type.err.alias]). Drop the payload.",
                        ),
                    );
                    continue;
                }
                let key = (amod, aname.clone());
                if self.err_alias_stack.contains(&key) {
                    // One report per loop (`[type.err.alias.cycle]`): the
                    // walk at each declaration meets a loop once from each
                    // member, and a row that names one meets it again.
                    let mut members: Vec<(usize, String)> = self
                        .err_alias_stack
                        .iter()
                        .skip_while(|k| **k != key)
                        .cloned()
                        .collect();
                    members.sort();
                    if !self.err_alias_loops.insert(members) {
                        continue;
                    }
                    let loop_text: Vec<String> = self
                        .err_alias_stack
                        .iter()
                        .skip_while(|k| **k != key)
                        .map(|(_, n)| n.clone())
                        .chain(std::iter::once(name.clone()))
                        .collect();
                    self.err_alias_loop_diags.push(
                        Diagnostic::error(
                            codes::E0610,
                            span,
                            format!("the error-set alias `{name}` names itself"),
                        )
                        .with_label("this alias expands to itself")
                        .with_note(format!(
                            "the loop is {} — an alias is a spelling for a set \
                             of tags, so the set has to be writable without it \
                             ([type.err.alias.cycle]). Name tags, or a shorter \
                             alias.",
                            loop_text.join(" -> ")
                        )),
                    );
                    continue;
                }
                self.err_alias_stack.push(key);
                // The alias's own row was checked where the alias is
                // declared (wolf-lang#1064, `check_error_alias`), so what
                // its expansion finds there again is not reported again;
                // a loop's one report is kept by `err_alias_loops`.
                let mark = self.diags.len();
                let (inner, inner_tail) = self.lower_row_parts(amod, afile, generics, arow);
                self.diags.truncate(mark);
                self.err_alias_stack.pop();
                if inner_tail.is_some() && tail.is_none() {
                    tail = inner_tail;
                }
                for (n, p) in inner {
                    match tags.iter().position(|(m, _)| *m == n) {
                        None => {
                            tags.push((n, p));
                            from.push(Some(name.clone()));
                        }
                        // The same tag from two sources with the same
                        // payload is ONE tag — set union, exactly
                        // `[gram.type.row.flatten]`'s silent merge.
                        Some(i) if tags[i].1 == p => {}
                        Some(i) => {
                            let have = tags[i].1.clone();
                            match from[i].clone() {
                                // The row spelled it first: reported at that
                                // spelling (`[type.err.alias.union]`).
                                None => {
                                    let at = own_spans
                                        .iter()
                                        .find(|(m, _)| *m == n)
                                        .map_or(span, |(_, s)| *s);
                                    let src = format!("from the alias `{name}`");
                                    self.alias_payload_conflict(&n, at, &have, None, &p, &src);
                                }
                                // Two aliases: reported at the later entry.
                                Some(first) => {
                                    let here = format!("from the alias `{name}`");
                                    let src = format!("from the alias `{first}`");
                                    self.alias_payload_conflict(
                                        &n,
                                        span,
                                        &p,
                                        Some(&here),
                                        &have,
                                        &src,
                                    );
                                }
                            }
                        }
                    }
                }
                continue;
            }
            // `[gram.type.row.dup]` (wolf-lang#1065): the entries this row
            // spells itself name each tag once. A tag an alias brought is
            // not one of them: it meets the flatten merge in either order
            // (`[type.err.alias.union]`), and a payload that disagrees is
            // E0609 at this, the row's own spelling.
            if own.contains(&name) {
                self.diags.push(
                    Diagnostic::error(
                        codes::E0601,
                        span,
                        format!("the tag `{name}` appears twice in this error row"),
                    )
                    .with_label("second appearance")
                    .with_note(
                        "an error row is a set of tags, not a list — each tag \
                         appears once (its payload is part of that one entry); \
                         delete the duplicate.",
                    ),
                );
                continue;
            }
            own.push(name.clone());
            let entry_span = entry.syntax().span;
            own_spans.push((name.clone(), entry_span));
            match tags.iter().position(|(n, _)| *n == name) {
                None => {
                    tags.push((name, payload));
                    from.push(None);
                }
                Some(i) if tags[i].1 == payload => {}
                Some(i) => {
                    let have = tags[i].1.clone();
                    let src = match &from[i] {
                        Some(alias) => format!("from the alias `{alias}`"),
                        None => "from this row".to_string(),
                    };
                    self.alias_payload_conflict(&name, entry_span, &payload, None, &have, &src);
                }
            }
        }
        (tags, tail)
    }

    /// E0609 where an error-set alias meets the row it is named in, or
    /// another alias there (`[type.err.alias.union]`, wolf-lang#1065): one
    /// tag reaches the row with two payloads. `at` is the row's own spelling
    /// of the tag when it has one (`here` is `None`, and the wrapper fix
    /// rewrites that spelling), else the later alias entry.
    fn alias_payload_conflict(
        &mut self,
        tag: &str,
        at: Span,
        here_payload: &[TyId],
        here: Option<&str>,
        other_payload: &[TyId],
        other: &str,
    ) {
        let no_vars = |_: u32| -> Result<TyId, &'static str> { Err("_") };
        let here_r = crate::types::render_tag(&self.table, tag, here_payload, &no_vars);
        let other_r = crate::types::render_tag(&self.table, tag, other_payload, &no_vars);
        let mut d = Diagnostic::error(
            codes::E0609,
            at,
            format!("the tag `{tag}` reaches this error row with two different payloads"),
        )
        .with_label(format!(
            "`{here_r}` {}, `{other_r}` {other}",
            here.unwrap_or("here")
        ))
        .with_note(
            "an error-set alias is one more layer of the row it is named in \
             ([type.err.alias.union]), so its tags meet the row's own and every \
             other alias's as one set, and one tag carries one payload shape \
             ([gram.type.row.flatten]). Give one of the two tags another name, or \
             wrap one payload in a nominal type of its own.",
        );
        if here.is_none() {
            let payload_r: Vec<String> = here_payload
                .iter()
                .map(|t| crate::types::render(&self.table, *t, &no_vars))
                .collect();
            d = d.with_suggestion(Suggestion::new(
                format!(
                    "wrap this spelling's payload in a nominal type of its own \
                     (`type {tag}Wrapped = distinct {}`)",
                    payload_r.join(", ")
                ),
                vec![(at, format!("{tag}({tag}Wrapped)"))],
                Applicability::HasPlaceholders,
            ));
        }
        self.diags.push(d);
    }

    /// #34: a nested error row FLATTENS: `T ! {a} ! {b}` means
    /// `T ! {a ∪ b}`, one union with the tags merged. When `base` is
    /// already an error union, `row` unions into its row; otherwise
    /// the plain `base ! row` forms. A tag spelled in both layers with
    /// the same payload types is one tag (set union); CONFLICTING
    /// payload types cannot flatten — E0609, with the wrapper-type
    /// fix-it (layering that must stay separable is a nominal
    /// wrapper, per the ruling). `row_ast` (the outer row's syntax,
    /// when the caller has it) sharpens the diagnostic to the exact
    /// entry; `span` is the fallback site.
    fn err_union_flat(
        &mut self,
        file: usize,
        base: TyId,
        row: TyId,
        row_ast: Option<&wolf_ast::ErrorRow<'_>>,
        span: Span,
    ) -> TyId {
        let TyKind::ErrUnion(ok, inner_row) = self.table.kind(base).clone() else {
            return self.table.err_union(base, row);
        };
        let (
            TyKind::Row {
                tags: inner_tags,
                tail: inner_tail,
            },
            TyKind::Row {
                tags: outer_tags,
                tail: outer_tail,
            },
        ) = (
            self.table.kind(inner_row).clone(),
            self.table.kind(row).clone(),
        )
        else {
            // A non-concrete layer (an inferred-row marker never meets
            // an explicit row; defensive): keep the outer spelling.
            return self.table.err_union(ok, row);
        };
        let mut tags = inner_tags;
        for (name, payload) in outer_tags {
            match tags.iter().find(|(n, _)| *n == name) {
                None => tags.push((name, payload)),
                // The same tag in both layers with the same payload is
                // ONE tag — union semantics, the silent merge.
                Some((_, have)) if *have == payload => {}
                Some((_, have)) => {
                    let have = have.clone();
                    self.layer_payload_conflict(file, &name, &have, &payload, row_ast, span);
                }
            }
        }
        let tail = match (inner_tail, outer_tail) {
            (None, t) | (t, None) => t,
            (Some(a), Some(b)) if a == b => Some(a),
            (Some(a), Some(_)) => {
                // Two different tails (two row variables, or a row
                // variable against `..`): a row extends exactly one
                // tail — the single-row rule (E0601), held across
                // layers. The first layer's tail stands.
                self.diags.push(
                    Diagnostic::error(
                        codes::E0601,
                        span,
                        "the layers of this nested error row extend different tails",
                    )
                    .with_label("a row extends exactly one tail")
                    .with_note(
                        "a nested error row flattens to one union \
                         ([gram.type.row.flatten]), so its layers share one \
                         tail; merge the two type parameters, or spell one \
                         side's tags out.",
                    ),
                );
                Some(a)
            }
        };
        let merged = self.table.row(tags, tail);
        self.table.err_union(ok, merged)
    }

    /// The E0609 report behind [`Lower::err_union_flat`]: one tag,
    /// two layers, two payload shapes — the one thing flattening
    /// cannot hold.
    fn layer_payload_conflict(
        &mut self,
        file: usize,
        tag: &str,
        inner_payload: &[TyId],
        outer_payload: &[TyId],
        row_ast: Option<&wolf_ast::ErrorRow<'_>>,
        span: Span,
    ) {
        let no_vars = |_: u32| -> Result<TyId, &'static str> { Err("_") };
        let inner_r = crate::types::render_tag(&self.table, tag, inner_payload, &no_vars);
        let outer_r = crate::types::render_tag(&self.table, tag, outer_payload, &no_vars);
        // The exact entry in the outer row, when its syntax is at hand.
        let entry_span = row_ast
            .and_then(|r| {
                r.entries().find_map(|e| {
                    let p = e.path()?;
                    let name: Vec<String> = p
                        .segments()
                        .map(|t| self.text(file, t.span))
                        .collect::<Vec<_>>();
                    (name.join(".") == tag).then_some(e.syntax().span)
                })
            })
            .unwrap_or(span);
        let payload_r: Vec<String> = outer_payload
            .iter()
            .map(|t| crate::types::render(&self.table, *t, &no_vars))
            .collect();
        self.diags.push(
            Diagnostic::error(
                codes::E0609,
                entry_span,
                format!(
                    "the tag `{tag}` appears in both layers of this nested \
                     error row with different payloads"
                ),
            )
            .with_label(format!("`{outer_r}` here, `{inner_r}` in the inner layer"))
            .with_note(
                "a nested error row flattens to one union \
                 ([gram.type.row.flatten]): tag names are structural, so the \
                 same name in two layers is the same tag, and one tag carries \
                 one payload shape. Layers that must stay separable are a \
                 nominal wrapper type — wrap one payload and the tags stop \
                 colliding.",
            )
            .with_suggestion(Suggestion::new(
                format!(
                    "wrap this layer's payload in a nominal type of its own \
                     (`type {tag}Wrapped = distinct {}`)",
                    payload_r.join(", ")
                ),
                vec![(entry_span, format!("{tag}({tag}Wrapped)"))],
                Applicability::HasPlaceholders,
            )),
        );
    }

    /// Elaborate an item's generic parameter list into [`GenericSig`]s
    /// with resolved trait bounds. A bound naming anything but a
    /// trait — or a trait with its own input parameters, which the
    /// bound surface cannot apply yet — is E0503. A bound naming an
    /// alias bound (`trait Num = Add + Sub`, wolf-lang#328) elaborates as the
    /// alias's own list, so every consumer of the bounds sees traits
    /// only.
    pub(crate) fn generic_defs(
        &mut self,
        module: usize,
        file: usize,
        node: &GreenNode,
    ) -> Vec<GenericSig> {
        let Some(list) = node.nodes().find_map(wolf_ast::GenericParamList::cast) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for p in list.params() {
            let Some(name_tok) = p.name() else { continue };
            let name = self.text(file, name_tok.span);
            let mut bounds = Vec::new();
            if let Some(bound) = p.bound() {
                let mut stack = Vec::new();
                self.resolve_bounds(module, file, bound, name_tok.span, &mut stack, &mut bounds);
            }
            out.push(GenericSig {
                name,
                span: name_tok.span,
                bounds,
            });
        }
        out
    }

    /// Resolve one `A + B + …` bound list into trait references,
    /// expanding alias bounds (`trait Num = Add + Sub`) through their
    /// own lists — `stack` guards a cycle (`trait A = B`, `trait B =
    /// A`), which resolves to nothing and is reported once at the
    /// alias. The span of an expanded bound is the ALIAS's mention at
    /// the use site, so E0501/E0502 provenance points where the user
    /// wrote `Num`, never inside std.
    pub(crate) fn resolve_bounds(
        &mut self,
        module: usize,
        file: usize,
        bound: wolf_ast::TypeBound<'_>,
        fallback_span: Span,
        stack: &mut Vec<(usize, String)>,
        out: &mut Vec<BoundRef>,
    ) {
        for path in bound.paths() {
            let segs: Vec<(String, Span)> = path
                .segments()
                .map(|t| (self.text(file, t.span), t.span))
                .collect();
            let span = segs
                .first()
                .map(|(_, s)| segs.iter().fold(*s, |a, (_, b)| a.join(*b)))
                .unwrap_or(fallback_span);
            match self.resolve_type_head(module, file, &segs) {
                TypeHead::Item {
                    module: tm,
                    name: tn,
                } => match self.trait_bound_check(tm, &tn) {
                    BoundCheck::Ok => {
                        if let Some((afile, alias)) = self.alias_bound_of(tm, &tn) {
                            let key = (tm, tn.clone());
                            if stack.contains(&key) {
                                self.diags.push(
                                    Diagnostic::error(
                                        codes::E0503,
                                        span,
                                        format!("the alias bound `{tn}` names itself"),
                                    )
                                    .with_label("this alias is cyclic")
                                    .with_note(
                                        "`trait A = B` lists the traits a `[T: A]` bound \
                                         means, so the list cannot contain `A` again — \
                                         name traits with members.",
                                    ),
                                );
                                continue;
                            }
                            stack.push(key);
                            let mut inner = Vec::new();
                            self.resolve_bounds(tm, afile, alias, span, stack, &mut inner);
                            stack.pop();
                            for mut b in inner {
                                b.span = span;
                                if !out.iter().any(|o| o.module == b.module && o.name == b.name) {
                                    out.push(b);
                                }
                            }
                        } else if !out.iter().any(|o| o.module == tm && o.name == tn) {
                            out.push(BoundRef {
                                module: tm,
                                name: tn,
                                span,
                            });
                        }
                    }
                    BoundCheck::NotATrait(kind) => {
                        self.diags.push(
                            Diagnostic::error(
                                codes::E0503,
                                span,
                                format!("`{tn}` is a {kind}, and only traits can be bounds"),
                            )
                            .with_label("not a trait")
                            .with_note(
                                "a bound promises capabilities, and only a `trait` \
                                 declares a capability set — check the name, or \
                                 write the trait you meant.",
                            ),
                        );
                    }
                    BoundCheck::Parameterized => {
                        self.diags.push(
                            Diagnostic::error(
                                codes::E0503,
                                span,
                                format!(
                                    "the trait `{tn}` takes input parameters, which \
                                     a bound cannot apply"
                                ),
                            )
                            .with_label("this trait is parameterized")
                            .with_note(
                                "bounds are written `T: Trait` with no arguments; \
                                 applying trait inputs inside a bound has no surface \
                                 syntax yet — use a trait without input parameters.",
                            ),
                        );
                    }
                },
                // Unresolved bound paths were already reported
                // by name resolution (E0301); poisoned imports
                // stay silent.
                TypeHead::Unknown | TypeHead::Poisoned => {}
            }
        }
    }

    /// The alias form's bound list of the trait at (module, name),
    /// with the file it is declared in; `None` for a brace-form
    /// trait.
    pub(crate) fn alias_bound_of<'n>(
        &self,
        module: usize,
        name: &str,
    ) -> Option<(usize, wolf_ast::TypeBound<'n>)>
    where
        'a: 'n,
    {
        let item = self.pkg.tables[module].get(name)?;
        let node = item_node(self.pkg, item);
        let d = wolf_ast::TraitDecl::cast(node)?;
        Some((item.file, d.alias_bound()?))
    }

    /// Is the item at (module, name) a bindable trait bound?
    fn trait_bound_check(&self, module: usize, name: &str) -> BoundCheck {
        let Some(item) = self.pkg.tables[module].get(name) else {
            return BoundCheck::NotATrait("missing item");
        };
        let node = item_node(self.pkg, item);
        if node.kind != SyntaxKind::TraitDecl {
            return BoundCheck::NotATrait(item.kind.keyword());
        }
        let parameterized = wolf_ast::TraitDecl::cast(node)
            .and_then(|d| d.generics())
            .is_some_and(|g| g.params().next().is_some());
        if parameterized {
            BoundCheck::Parameterized
        } else {
            BoundCheck::Ok
        }
    }

    fn param_missing_annotation(&mut self, name: &str, span: Span) {
        let insert_at = Span::new(span.file, span.hi, span.hi);
        self.diags.push(
            Diagnostic::error(
                codes::E0407,
                span,
                format!("the parameter `{name}` needs a type annotation"),
            )
            .with_label("no `: type` here")
            .with_note(
                "function signatures are the typing firewall (D27): parameters \
                 always state their types; only closure parameters may take \
                 theirs from context.",
            )
            .with_suggestion(Suggestion::new(
                "annotate the parameter",
                vec![(insert_at, ": <type>".to_string())],
                Applicability::HasPlaceholders,
            )),
        );
    }

    /// Lower an AST type node to an interned type. `generics` are the
    /// rigid names in scope.
    pub(crate) fn lower_type(
        &mut self,
        module: usize,
        file: usize,
        generics: &[String],
        node: &GreenNode,
    ) -> TyId {
        match node.kind {
            SyntaxKind::PathType => self.lower_path_type(module, file, generics, node),
            SyntaxKind::ErrorUnionType => {
                let inner = node
                    .nodes()
                    .find(|n| is_type_kind(n.kind))
                    .map(|t| self.lower_type(module, file, generics, t))
                    .unwrap_or_else(|| self.table.error());
                // Postfix `T ! {row}` (#3) spells its row right here.
                // Bare prefix `!T` outside a fn item's return position
                // has no body to infer a row from: it is the empty
                // row. Item returns replace this with the inferred-row
                // marker ([`Lower::fn_sig_core`]).
                let row_ast = node.nodes().find_map(wolf_ast::ErrorRow::cast);
                let row = match row_ast {
                    Some(r) => self.lower_row(module, file, generics, r),
                    None => self.table.empty_row(),
                };
                // A union whose ok side is itself a union —
                // `T ! {a} ! {b}` (postfix, #34) or `!T ! {a}` —
                // FLATTENS: one union, tags merged.
                self.err_union_flat(file, inner, row, row_ast.as_ref(), node.span)
            }
            SyntaxKind::TupleType => {
                let elems: Vec<TyId> = node
                    .nodes()
                    .filter(|n| is_type_kind(n.kind))
                    .map(|t| self.lower_type(module, file, generics, t))
                    .collect();
                match elems.len() {
                    0 => self.table.unit(),
                    1 => elems[0], // `(T)` is grouping
                    _ => self.table.intern(TyKind::Tuple(elems)),
                }
            }
            SyntaxKind::FnType => {
                let params: Vec<TyId> = node
                    .nodes()
                    .filter(|n| is_type_kind(n.kind))
                    .map(|t| self.lower_type(module, file, generics, t))
                    .collect();
                let ret = match node.nodes().find_map(wolf_ast::RetType::cast) {
                    Some(r) => {
                        let base = r
                            .ty()
                            .map(|t| self.lower_type(module, file, generics, t))
                            .unwrap_or_else(|| self.table.error());
                        // Every `! {row}` tail folds into ONE union —
                        // nested return rows flatten (#34).
                        r.error_rows().fold(base, |acc, row| {
                            let row_ty = self.lower_row(module, file, generics, row);
                            self.err_union_flat(file, acc, row_ty, Some(&row), row.syntax().span)
                        })
                    }
                    None => self.table.unit(),
                };
                self.table.intern(TyKind::Fn(params, ret))
            }
            SyntaxKind::PtrType => {
                let inner = self.lower_inner(module, file, generics, node);
                self.table.intern(TyKind::Ptr(inner))
            }
            SyntaxKind::PrefixType => {
                let inner = self.lower_inner(module, file, generics, node);
                let kw = node.tokens().next().map(|t| t.kind);
                let kind = match kw {
                    Some(SyntaxKind::SharedKw) => TyKind::Shared(inner),
                    Some(SyntaxKind::HandleKw) => TyKind::Handle(inner),
                    Some(SyntaxKind::WeakKw) => TyKind::Weak(inner),
                    Some(SyntaxKind::DistinctKw) => TyKind::Distinct(inner),
                    _ => TyKind::Error,
                };
                self.table.intern(kind)
            }
            SyntaxKind::DynType => {
                let Some(pnode) = node.child_node(SyntaxKind::Path) else {
                    return self.table.error();
                };
                let segs: Vec<(String, Span)> = pnode
                    .tokens()
                    .filter(|t| t.kind == SyntaxKind::Ident)
                    .map(|t| (self.text(file, t.span), t.span))
                    .collect();
                if segs.is_empty() {
                    return self.table.error();
                }
                match self.resolve_type_head(module, file, &segs) {
                    TypeHead::Item { module: tm, name }
                        if self.pkg.tables[tm].get(&name).is_some_and(|i| {
                            item_node(self.pkg, i).kind == SyntaxKind::TraitDecl
                        }) =>
                    {
                        self.table.intern(TyKind::Dyn {
                            module: tm as u32,
                            name,
                        })
                    }
                    // Non-traits and unresolved paths: the dyn-safety
                    // pass / resolution already own the report.
                    _ => self.opaque(file, node),
                }
            }
            SyntaxKind::RegionType => self.table.intern(TyKind::RegionTy),
            SyntaxKind::TypeType => self.table.intern(TyKind::TypeTy),
            _ => self.table.error(),
        }
    }

    pub(crate) fn lower_inner(
        &mut self,
        module: usize,
        file: usize,
        generics: &[String],
        node: &GreenNode,
    ) -> TyId {
        node.nodes()
            .find(|n| is_type_kind(n.kind))
            .map(|t| self.lower_type(module, file, generics, t))
            .unwrap_or_else(|| self.table.error())
    }

    fn lower_path_type(
        &mut self,
        module: usize,
        file: usize,
        generics: &[String],
        node: &GreenNode,
    ) -> TyId {
        let d = PathType::cast(node).expect("kind");
        let segs: Vec<(String, Span)> = d
            .path()
            .map(|p| {
                p.segments()
                    .map(|t| (self.text(file, t.span), t.span))
                    .collect()
            })
            .unwrap_or_default();
        let Some((first, _)) = segs.first().cloned() else {
            return self.table.error();
        };
        let has_args = d.args().is_some_and(|a| a.args().next().is_some());

        // `wrapping[uN]` — the one builtin type constructor (X3).
        if first == "wrapping" && segs.len() == 1 {
            if let Some(args) = d.args() {
                let arg_tys: Vec<TyId> = args
                    .args()
                    .filter(|a| is_type_kind(a.kind))
                    .map(|a| self.lower_type(module, file, generics, a))
                    .collect();
                if arg_tys.len() == 1
                    && matches!(self.table.kind(arg_tys[0]), TyKind::Prim(p) if p.is_integer())
                {
                    return self.table.intern(TyKind::Wrapping(arg_tys[0]));
                }
            }
            return self.opaque(file, node);
        }

        if generics.contains(&first) {
            if has_args {
                // The no-HKP ceiling: a parameter names one
                // complete type, never a constructor.
                self.diags.push(
                    Diagnostic::error(
                        codes::E0511,
                        node.span,
                        format!(
                            "`{first}` is a generic parameter, so it cannot take type arguments"
                        ),
                    )
                    .with_label("applied here")
                    .with_note(
                        "wolf generics are rank-1 over complete types (no higher-kinded \
                         parameters, D28); accept the applied type as its own parameter \
                         and let the caller pass it whole.",
                    ),
                );
                return self.table.error();
            }
            if segs.len() == 1 {
                return self.table.intern(TyKind::Rigid(first));
            }
            if segs.len() == 2 {
                // `T.Item` — an associated-type projection through the
                // parameter's bounds (provability checked by the trait engine's
                // archetype validation).
                let base = self.table.intern(TyKind::Rigid(first));
                return self.table.intern(TyKind::Proj(base, segs[1].0.clone()));
            }
            return self.opaque(file, node);
        }
        if segs.len() == 1
            && !has_args
            && let Some(p) = Prim::from_name(&first)
        {
            return self.table.prim(p);
        }
        // `bc173bf` (wolf-lang#572, `[type.fn.never]`, ruling owed): the
        // bottom type's name — a fn declared `-> never` never returns.
        if segs.len() == 1 && !has_args && first == "never" {
            return self.table.never();
        }

        // Resolve the head: imports first (file-scoped), then module
        // items — mirroring the resolver's order.
        let target = self.resolve_type_head(module, file, &segs);
        match target {
            TypeHead::Item { module: tm, name } => {
                if has_args {
                    // `2c6980a`: an APPLIED user nominal (`Map[str, int]`)
                    // elaborates to `Nominal { args }` when every
                    // argument is a type and the arity matches the
                    // declaration. Anything else — const-generic
                    // value arguments (`Buf[2 + 2]`), arity errors,
                    // generic aliases — stays opaque, exactly the
                    // pre-s94 rendering, so nothing downstream
                    // changes for the shapes `2c6980a` does not claim.
                    if let Some(t) = self.applied_item_type(tm, &name, module, file, generics, &d) {
                        return t;
                    }
                    return self.opaque(file, node);
                }
                self.named_item_type(tm, &name, file, node)
            }
            TypeHead::Unknown => {
                if generics.contains(&first) || Prim::from_name(&first).is_some() {
                    // qualified/applied builtin form — not a checkable type
                    self.opaque(file, node)
                } else if segs.len() == 1
                    && matches!(
                        first.as_str(),
                        "List" | "Pool" | "channel" | "Map" | "range" | "Scope" | "Proc" | "VaList"
                    )
                {
                    // The two prelude containers the Tier-2 corpus
                    // rests on: typed as builtins so `handle`
                    // pools and the region litmuses check. Every other
                    // prelude generic stays opaque until s16/`01ab40c` —
                    // except `channel[T]` (wolf-lang#272, wolf-lang#268): a
                    // channel in a SIGNATURE position (a parameter, a
                    // field) is the same `TyKind::Chan` the expression
                    // `channel[T](n)` mints, so `for v in ch` over a
                    // parameter drives the drained-close loop
                    // ([conc.chan.close]) exactly as it does over a
                    // local. Opaque until now, which is why seven of
                    // the book's proc programs refused at the `for`
                    // with "the iteration protocol" as the reason.
                    let arg_nodes: Vec<&GreenNode> = d
                        .args()
                        .into_iter()
                        .flat_map(|a| a.args())
                        .filter(|a| is_type_kind(a.kind))
                        .collect();
                    let arg_tys: Vec<TyId> = arg_nodes
                        .iter()
                        .map(|a| self.lower_type(module, file, generics, a))
                        .collect();
                    match (first.as_str(), arg_tys.as_slice()) {
                        ("List", &[elem]) => self.table.intern(TyKind::List(elem)),
                        // wolf-lang#357 (`[type.range.name]`, wolf-lang#24):
                        // `range[int]` / `range[char]` in a signature
                        // position is the same `TyKind::Range` the
                        // expression `a..b` mints — the type wolf has
                        // always PRINTED for a range and never let a
                        // program spell, which is why three of
                        // std.range's four functions were unwritable
                        // (wolf-std F-0030). The family is closed at
                        // the two element types `..` iterates.
                        ("range", &[elem]) => {
                            if !matches!(
                                self.table.kind(elem),
                                TyKind::Prim(Prim::Int | Prim::Char) | TyKind::Rigid(_)
                            ) {
                                let shown = render(&self.table, elem, &|_| Err("_"));
                                self.diags.push(
                                    Diagnostic::error(
                                        codes::E0401,
                                        arg_nodes[0].span,
                                        format!("`range[{shown}]` is not a range type"),
                                    )
                                    .with_label("only `int` and `char` range")
                                    .with_note(
                                        "a range is the closed builtin family `a..b` \
                                         iterates ([mem.iter.range]), so its element \
                                         type is one of the two the language steps \
                                         by one: `range[int]` or `range[char]` \
                                         ([type.range.name]).",
                                    ),
                                );
                                return self.table.error();
                            }
                            self.table.intern(TyKind::Range(elem))
                        }
                        ("Pool", &[elem]) => self.table.intern(TyKind::Pool(elem)),
                        ("channel", &[elem]) => self.table.intern(TyKind::Chan(elem)),
                        // wolf-lang#324 (`[type.map]`): `Map[K, V]` in a
                        // signature position — a parameter, a field, a
                        // return — is the same `TyKind::Map` the
                        // expression `Map[K, V]()` mints. The key is
                        // checked where it is spelled (E0418,
                        // `[type.map.key]`); a rigid `K` passes and its
                        // instantiations are checked at their own
                        // spellings.
                        ("Map", &[k, v]) => {
                            if !crate::types::map_key_admitted(self.table.kind(k)) {
                                let shown = render(&self.table, k, &|_| Err("_"));
                                let nominal = matches!(self.table.kind(k), TyKind::Nominal { .. });
                                let d = map_key_refusal(&shown, nominal, arg_nodes[0].span);
                                self.diags.push(d);
                            }
                            self.table.intern(TyKind::Map(k, v))
                        }
                        // wolf-lang#430 (wolf-lang#316, ruled by B21): the two
                        // concurrency handle types in signature
                        // position. `Scope` takes no argument — a
                        // scope handle is one thing, and the rule
                        // "scope handles are ordinary values, so a
                        // function that spawns into its caller's
                        // scope takes the handle as a parameter"
                        // ([conc.task.scope]) had no spelling at all
                        // before this. `Proc[T]` carries the
                        // completion value its `join` collects
                        // (wolf-lang#110's ruled shape), so the
                        // argument is not decoration: it is what
                        // makes the handle useful.
                        ("Scope", &[]) => self.table.intern(TyKind::TaskScope),
                        ("VaList", &[]) => {
                            if let Some(d) = crate::attrs::variadic_target_diagnostic(
                                &crate::attrs::build_target(),
                                node.span,
                            ) {
                                self.diags.push(d);
                            }
                            self.table.intern(TyKind::VaList)
                        }
                        ("VaList", _) => {
                            self.diags.push(Diagnostic::error(
                                codes::E0812,
                                node.span,
                                "`VaList` is one C-layout record and takes no type arguments",
                            ));
                            self.table.error()
                        }
                        ("Proc", &[val]) => self.table.intern(TyKind::Proc(val)),
                        ("Scope" | "Proc", _) => {
                            self.diags.push(conc_handle_arity_refusal(
                                &first,
                                arg_tys.len(),
                                node.span,
                            ));
                            self.table.error()
                        }
                        _ => self.opaque(file, node),
                    }
                } else {
                    // Resolution already reported unresolved names; a
                    // prelude collection name lands here too.
                    self.opaque(file, node)
                }
            }
            TypeHead::Poisoned => self.table.error(),
        }
    }

    pub(crate) fn resolve_type_head(
        &self,
        module: usize,
        file: usize,
        segs: &[(String, Span)],
    ) -> TypeHead {
        let first = &segs[0].0;
        for b in bindings_for(self.pkg, module, file) {
            if b.name == *first {
                return match &b.target {
                    BindTarget::PkgModule(m) => match segs.get(1) {
                        Some((member, _)) if segs.len() == 2 => TypeHead::Item {
                            module: *m,
                            name: member.clone(),
                        },
                        _ => TypeHead::Unknown,
                    },
                    BindTarget::Item { module, name } if segs.len() == 1 => TypeHead::Item {
                        module: *module,
                        name: name.clone(),
                    },
                    BindTarget::Poisoned => TypeHead::Poisoned,
                    _ => TypeHead::Unknown,
                };
            }
        }
        if segs.len() == 1 && self.pkg.tables[module].get(first).is_some() {
            return TypeHead::Item {
                module,
                name: first.clone(),
            };
        }
        TypeHead::Unknown
    }

    /// A path that resolved to a module item used as a type.
    pub(crate) fn named_item_type(
        &mut self,
        module: usize,
        name: &str,
        file: usize,
        node: &GreenNode,
    ) -> TyId {
        let Some(item) = self.pkg.tables[module].get(name) else {
            return self.table.error();
        };
        let inode = item_node(self.pkg, item);
        match inode.kind {
            SyntaxKind::StructDecl | SyntaxKind::EnumDecl => self.table.intern(TyKind::Nominal {
                module: module as u32,
                name: name.to_string(),
                args: Vec::new(),
            }),
            SyntaxKind::TypeDecl => {
                let d = TypeDecl::cast(inode).expect("kind");
                let generic = d.generics().is_some_and(|g| g.params().next().is_some());
                match d.def() {
                    Some(def)
                        if matches!(def.kind, SyntaxKind::StructDef | SyntaxKind::EnumDef) =>
                    {
                        self.table.intern(TyKind::Nominal {
                            module: module as u32,
                            name: name.to_string(),
                            args: Vec::new(),
                        })
                    }
                    // An adapter (`type X = distinct T`) is a nominal
                    // type of its own — never alias-expanded.
                    Some(def) if !generic && is_distinct_def(def) => {
                        self.table.intern(TyKind::Nominal {
                            module: module as u32,
                            name: name.to_string(),
                            args: Vec::new(),
                        })
                    }
                    Some(def) if !generic => {
                        // Alias expansion, in the alias's own context,
                        // with a cycle guard.
                        let key = (module, name.to_string());
                        if self.alias_stack.contains(&key) {
                            return self.table.error();
                        }
                        self.alias_stack.push(key);
                        let t = self.lower_type(module, item.file, &[], def);
                        self.alias_stack.pop();
                        t
                    }
                    _ => self.opaque(file, node),
                }
            }
            _ => self.opaque(file, node),
        }
    }

    /// `2c6980a`: elaborate `Name[args…]` against a generic struct/enum
    /// declaration. `None` means "not a shape `2c6980a` elaborates" — the
    /// caller falls back to the opaque rendering.
    #[allow(clippy::too_many_arguments)]
    fn applied_item_type(
        &mut self,
        tm: usize,
        name: &str,
        module: usize,
        file: usize,
        generics: &[String],
        d: &PathType<'_>,
    ) -> Option<TyId> {
        let item = self.pkg.tables[tm].get(name)?;
        let inode = item_node(self.pkg, item);
        // Struct/enum declarations and `type X[…] = struct/enum` defs;
        // generic aliases and everything else keep the opaque path.
        let is_adt = match inode.kind {
            SyntaxKind::StructDecl | SyntaxKind::EnumDecl => true,
            SyntaxKind::TypeDecl => TypeDecl::cast(inode)
                .and_then(|td| td.def())
                .is_some_and(|def| matches!(def.kind, SyntaxKind::StructDef | SyntaxKind::EnumDef)),
            _ => false,
        };
        if !is_adt {
            return None;
        }
        let params = generic_names(self, item.file, inode);
        if params.is_empty() {
            return None;
        }
        let arg_nodes: Vec<&GreenNode> = d.args().into_iter().flat_map(|a| a.args()).collect();
        // Every argument must BE a type: a value argument (`Buf[2 + 2]`)
        // is const-generic surface, which has no home in the table yet.
        if arg_nodes.len() != params.len() || !arg_nodes.iter().all(|a| is_type_kind(a.kind)) {
            return None;
        }
        let args: Vec<TyId> = arg_nodes
            .iter()
            .map(|a| self.lower_type(module, file, generics, a))
            .collect();
        Some(self.table.intern(TyKind::Nominal {
            module: tm as u32,
            name: name.to_string(),
            args,
        }))
    }

    /// The opaque fallback: keep the source rendering (whitespace
    /// normalized) so identical spellings stay equal and every
    /// operation on the value is NotYetCheckable.
    pub(crate) fn opaque(&mut self, file: usize, node: &GreenNode) -> TyId {
        let text = self.text(file, node.span);
        let norm = text.split_whitespace().collect::<Vec<_>>().join(" ");
        self.table.intern(TyKind::Unsupported(norm))
    }
}

/// E0418 — a type `[type.map.key]` does not admit as a `Map` key
/// (wolf-lang#324). One builder for both spellings — the signature position
/// (`fn f(m: Map[Point, int])`) and the constructor (`Map[Point,
/// int]()`) — so the two sites answer word for word.
pub(crate) fn map_key_refusal(shown: &str, nominal: bool, span: Span) -> Diagnostic {
    let d = Diagnostic::error(
        codes::E0418,
        span,
        format!("`{shown}` cannot be a `Map` key"),
    )
    .with_label("a `Map` key is `str`, `int`, `char` or `bool`")
    .with_note(
        "a `Map[K, V]` admits the four key types whose equality the language itself \
         defines ([type.map.key]); a struct key waits on derived equality, and a \
         float or a container has no key equality at all."
            .to_string(),
    );
    if nominal {
        d.with_note(format!(
            "key the map by one of the four — an `int` id, a `str` name — or build a \
             `str` from `{shown}`'s fields."
        ))
    } else {
        d.with_note("key the map by one of the four — an `int` id, a `str` name.".to_string())
    }
}

/// E1102 — a type that cannot be a channel's payload ([conc.chan.type]).
/// One builder for the constructor and for a call that picks a generic
/// function's payload type, so both say the same; each adds its own label.
/// `list` is `Some` for a `List`, and `Some(true)` for a `List[byte]`.
pub(crate) fn payload_refusal(shown: &str, list: Option<bool>, span: Span) -> Diagnostic {
    let mut d = Diagnostic::error(
        codes::E1102,
        span,
        format!("`{shown}` cannot be sent through a channel"),
    )
    .with_note(
        "Send `Copy` data or a `sync` value, or share frozen data by passing it \
         to a proc. To transfer a closed, disconnected region, send `move r` \
         on `channel[region]`. A region travels alone, never inside a struct, \
         enum or tuple ([conc.chan.type], [conc.chan.payload]).",
    );
    if list.is_some() {
        d = d.with_note(
            "Taking a list moves the binding, not its region. Freezing the region \
             does not change the list's type. A region gives the receiver no way \
             to find the list by itself ([mem.region.root]).",
        );
    }
    if list == Some(true) {
        d = d.with_note(
            "Use `channel[byte]` to send the bytes one at a time and build a new \
             list on receipt. See `corpus/conc/chan_bytes_after_join.lu`.",
        );
    }
    d
}

/// E0401 — a concurrency handle type written with the wrong number of
/// arguments (wolf-lang#430, wolf-lang#316). The two spellings are fixed and
/// they are not symmetric: `Scope` names one thing, `Proc[T]` names a
/// handle *and* the completion value its `join` collects
/// ([conc.proc.exit]'s `normal(value)`), so a bare `Proc` is an
/// incomplete type rather than a second one. Sibling of
/// [`map_key_refusal`]: one builder, so every site says it the same
/// way.
pub(crate) fn conc_handle_arity_refusal(name: &str, found: usize, span: Span) -> Diagnostic {
    let (headline, want, why) = if name == "Scope" {
        (
            "`Scope` does not take type arguments".to_string(),
            "Scope",
            "a scope handle is one thing — the block's name, bound as an ordinary value \
             (D16, [conc.task.scope]) — so there is nothing for an argument to say.",
        )
    } else if found == 0 {
        (
            "`Proc` needs the type its `join` collects".to_string(),
            "Proc[T]",
            "a proc that completes exits `normal(value)` ([conc.proc.exit]) and \
             `p.join()` hands that value back ([conc.proc.join]), so the handle names \
             its type: `Proc[int]` for a proc whose callee returns an `int`.",
        )
    } else {
        (
            format!("`Proc` takes one type argument, not {found}"),
            "Proc[T]",
            "a proc handle names exactly one completion type — the value `p.join()` \
             collects ([conc.proc.join]).",
        )
    };
    Diagnostic::error(codes::E0401, span, headline)
        .with_label(format!("write `{want}`"))
        .with_note(why.to_string())
}

pub(crate) enum TypeHead {
    Item { module: usize, name: String },
    Unknown,
    Poisoned,
}

enum BoundCheck {
    Ok,
    NotATrait(&'static str),
    Parameterized,
}

/// Is this TypeDecl right-hand side the `distinct T` prefix form?
pub(crate) fn is_distinct_def(def: &GreenNode) -> bool {
    def.kind == SyntaxKind::PrefixType
        && def
            .tokens()
            .next()
            .is_some_and(|t| t.kind == SyntaxKind::DistinctKw)
}

/// A literal-initializer type for the E0407 hint ("the compiler knows").
fn literal_type_hint(node: &GreenNode) -> Option<&'static str> {
    let init = node.nodes().find(|n| wolf_ast::is_expr_kind(n.kind))?;
    match init.kind {
        SyntaxKind::StringExpr => Some("str"),
        SyntaxKind::LiteralExpr => {
            let t = init.tokens().next()?;
            match t.kind {
                SyntaxKind::Int => Some("int"),
                SyntaxKind::Float => Some("f64"),
                SyntaxKind::TrueKw | SyntaxKind::FalseKw => Some("bool"),
                _ => None,
            }
        }
        _ => None,
    }
}

/// Generic parameter names of an item node (empty if none).
fn generic_names(lower: &Lower<'_>, file: usize, node: &GreenNode) -> Vec<String> {
    node.nodes()
        .find_map(wolf_ast::GenericParamList::cast)
        .map(|g| {
            g.params()
                .filter_map(|p| p.name().map(|t| lower.text(file, t.span)))
                .collect()
        })
        .unwrap_or_default()
}

/// The `#[trusted]` / `#[trusted("obligation")]` attribute on an item
/// node (unsafe-tier ring 2). Returns the declared obligation text —
/// empty for the bare form — or `None` when the item is not trusted.
/// Shared by signature elaboration, the `wolfi` roster, and the audit
/// surface, so the three never disagree.
/// What `#[repr(…)]` on an item says (wolf-lang#549 read `c`; wolf-lang#573 adds
/// `packed` and `align(N)`). attrs.rs has already refused every other
/// representation and every shape that cannot be laid out (E0817,
/// E0820), so a program that reaches lowering only ever carries the
/// three shapes `[abi.layout]` defines.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReprAttr {
    pub c: bool,
    pub packed: bool,
    pub align: Option<u64>,
}

/// Every `repr` argument on `node`, across all its `repr` attributes,
/// as (name, the argument item).
pub(crate) fn repr_args<'a>(
    node: &'a GreenNode,
    text: &impl Fn(Span) -> String,
) -> Vec<(String, wolf_ast::AttrItem<'a>)> {
    node.nodes()
        .filter_map(wolf_ast::Attribute::cast)
        .flat_map(|attr| attr.items())
        .filter(|item| {
            item.path()
                .is_some_and(|p| text(p.syntax().span).trim() == "repr")
        })
        .flat_map(|item| {
            item.input()
                .filter(|inp| inp.child_token(SyntaxKind::LParen).is_some())
                .map(|inp| {
                    inp.nodes()
                        .filter_map(wolf_ast::AttrItem::cast)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default()
        })
        .map(|a| {
            let name = a
                .path()
                .map(|p| text(p.syntax().span).trim().to_string())
                .unwrap_or_default();
            (name, a)
        })
        .collect()
}

/// The integer an `align(N)` argument carries, if it carries exactly
/// one integer literal (decimal, `0x`, `0o`, `0b`, `_` separators).
pub(crate) fn align_arg(
    item: &wolf_ast::AttrItem<'_>,
    text: &impl Fn(Span) -> String,
) -> Option<u64> {
    let inp = item.input()?;
    inp.child_token(SyntaxKind::LParen)?;
    if inp.nodes().next().is_some() {
        return None;
    }
    let ints: Vec<_> = inp.tokens().filter(|t| t.kind == SyntaxKind::Int).collect();
    let [one] = ints[..] else { return None };
    let raw = text(one.span).replace('_', "");
    let raw = raw.trim();
    let (digits, radix) = if let Some(h) = raw.strip_prefix("0x") {
        (h, 16)
    } else if let Some(o) = raw.strip_prefix("0o") {
        (o, 8)
    } else if let Some(b) = raw.strip_prefix("0b") {
        (b, 2)
    } else {
        (raw, 10)
    };
    u64::from_str_radix(digits, radix).ok()
}

pub(crate) fn repr_attr(node: &GreenNode, text: impl Fn(Span) -> String) -> ReprAttr {
    let mut r = ReprAttr::default();
    for (name, item) in repr_args(node, &text) {
        match name.as_str() {
            "c" if item.input().is_none() => r.c = true,
            "packed" if item.input().is_none() => r.packed = true,
            "align" => r.align = align_arg(&item, &text),
            _ => {}
        }
    }
    r
}

pub(crate) fn trusted_attr(node: &GreenNode, text: impl Fn(Span) -> String) -> Option<String> {
    for attr in node.nodes().filter_map(wolf_ast::Attribute::cast) {
        for item in attr.items() {
            let named = item
                .path()
                .map(|p| text(p.syntax().span))
                .is_some_and(|n| n.trim() == "trusted");
            if !named {
                continue;
            }
            let obligation = item
                .input()
                .map(|input| {
                    let raw = text(input.span);
                    let inner = raw
                        .trim()
                        .trim_start_matches('(')
                        .trim_end_matches(')')
                        .trim();
                    inner.trim_matches('"').to_string()
                })
                .unwrap_or_default();
            return Some(obligation);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::{AliasTable, MemoryLoader, load_package};
    use crate::types::render;

    fn pkg(files: &[(&[&str], &str, &str)]) -> Package {
        let mut ml = MemoryLoader::new("t");
        for (m, n, s) in files {
            ml.add_file(m, n, s);
        }
        load_package(&mut ml, &AliasTable::default()).expect("loads")
    }

    fn no_vars(_: u32) -> Result<TyId, &'static str> {
        Err("_")
    }

    #[test]
    fn fn_signatures_elaborate_to_interned_types() {
        let p = pkg(&[(
            &[],
            "main.lu",
            "fn area(w: int, h: int) -> int { w * h }\nfn main() -> !int { area(2, 3) }\n",
        )]);
        let sigs = build_sigs(&p);
        let ItemSig::Fn(f) = sigs.get(0, "area").expect("area") else {
            panic!("fn sig")
        };
        assert_eq!(f.params.len(), 2);
        assert_eq!(render(&sigs.table, f.ret, &no_vars), "int");
        let ItemSig::Fn(m) = sigs.get(0, "main").expect("main") else {
            panic!("fn sig")
        };
        assert_eq!(render(&sigs.table, m.ret, &no_vars), "!int");
        assert!(sigs.diagnostics.is_empty(), "{:?}", sigs.diagnostics);
    }

    #[test]
    fn cross_module_types_are_nominal_and_shared() {
        let p = pkg(&[
            (
                &[],
                "main.lu",
                "use geometry\nfn go(c: geometry.Circle) -> f64 { 0.0 }\nfn main() -> !int { 0 }\n",
            ),
            (
                &["geometry"],
                "shapes.lu",
                "pub struct Circle { pub r: f64 }\n",
            ),
        ]);
        let sigs = build_sigs(&p);
        let ItemSig::Fn(f) = sigs.get(0, "go").expect("go") else {
            panic!("fn sig")
        };
        assert!(matches!(
            sigs.table.kind(f.params[0].ty),
            TyKind::Nominal { .. }
        ));
    }

    #[test]
    fn generic_instantiations_elaborate() {
        // `2c6980a` (the reversal of an early pin): an applied DECLARED
        // generic nominal elaborates to `Nominal { args }` — two args,
        // both typed. An UNDECLARED head still goes opaque (resolution
        // owns that report), and a const-generic application (`Buf[2 +
        // 2]`) stays opaque until value arguments exist in the table.
        let p = pkg(&[(
            &[],
            "main.lu",
            "struct Map[K, V] { key: K, val: V }\n\
             struct Big { data: Map[str, int] }\n\
             struct Buf[N: type] { len: int }\n\
             struct Holds { b: Buf[2 + 2] }\n\
             struct Bare { m: Mip[str, int] }\n\
             fn main() -> !int { 0 }\n",
        )]);
        let sigs = build_sigs(&p);
        let ItemSig::Struct(s) = sigs.get(0, "Big").expect("Big") else {
            panic!("struct sig")
        };
        let TyKind::Nominal { name, args, .. } = sigs.table.kind(s.fields[0].ty) else {
            panic!(
                "Map[str, int] should elaborate, got {:?}",
                sigs.table.kind(s.fields[0].ty)
            )
        };
        assert_eq!(name, "Map");
        assert_eq!(args.len(), 2);
        assert!(matches!(sigs.table.kind(args[0]), TyKind::Prim(Prim::Str)));
        assert!(matches!(sigs.table.kind(args[1]), TyKind::Prim(p) if p.is_integer()));
        // The Map declaration itself carries its parameter names.
        let ItemSig::Struct(m) = sigs.get(0, "Map").expect("Map") else {
            panic!("Map sig")
        };
        assert_eq!(m.generics, vec!["K".to_string(), "V".to_string()]);
        assert!(matches!(
            sigs.table.kind(m.fields[0].ty),
            TyKind::Rigid(r) if r == "K"
        ));
        // Const-generic application: opaque, exactly as before `2c6980a`.
        let ItemSig::Struct(h) = sigs.get(0, "Holds").expect("Holds") else {
            panic!("Holds sig")
        };
        assert!(matches!(
            sigs.table.kind(h.fields[0].ty),
            TyKind::Unsupported(t) if t == "Buf[2 + 2]"
        ));
        // Undeclared head: opaque.
        let ItemSig::Struct(b) = sigs.get(0, "Bare").expect("Bare") else {
            panic!("Bare sig")
        };
        assert!(matches!(
            sigs.table.kind(b.fields[0].ty),
            TyKind::Unsupported(t) if t == "Mip[str, int]"
        ));
    }

    #[test]
    fn prelude_containers_lower_as_builtins() {
        // The two Tier-2 prelude containers are structural types
        // now — `List[int]` and `Pool[Node]` fields elaborate, and the
        // element type is reachable (the E1006 walk needs the edges).
        let p = pkg(&[(
            &[],
            "main.lu",
            "struct Node { value: int }\n\
             struct Big { xs: List[int], pool: Pool[Node], hs: List[handle Node] }\n\
             fn main() -> !int { 0 }\n",
        )]);
        let sigs = build_sigs(&p);
        let ItemSig::Struct(s) = sigs.get(0, "Big").expect("Big") else {
            panic!("struct sig")
        };
        assert!(matches!(sigs.table.kind(s.fields[0].ty), TyKind::List(_)));
        assert!(matches!(sigs.table.kind(s.fields[1].ty), TyKind::Pool(_)));
        let TyKind::List(inner) = sigs.table.kind(s.fields[2].ty) else {
            panic!("List[handle Node]")
        };
        assert!(matches!(sigs.table.kind(*inner), TyKind::Handle(_)));
    }

    #[test]
    fn missing_global_annotation_is_e0407_with_fixit() {
        let p = pkg(&[(
            &[],
            "main.lu",
            "let banner = \"hi\"\nfn main() -> !int { 0 }\n",
        )]);
        let sigs = build_sigs(&p);
        assert_eq!(sigs.diagnostics.len(), 1);
        let d = &sigs.diagnostics[0];
        assert_eq!(d.code, codes::E0407);
        assert!(d.suggestions[0].message.contains("str"), "{d:?}");
    }

    #[test]
    fn wrapping_is_a_builtin_integer_constructor() {
        let p = pkg(&[(
            &[],
            "main.lu",
            "fn spin(h: wrapping[u32]) -> wrapping[u32] { h }\nfn main() -> !int { 0 }\n",
        )]);
        let sigs = build_sigs(&p);
        let ItemSig::Fn(f) = sigs.get(0, "spin").expect("spin") else {
            panic!("fn sig")
        };
        assert!(matches!(
            sigs.table.kind(f.params[0].ty),
            TyKind::Wrapping(_)
        ));
        assert!(sigs.diagnostics.is_empty());
    }

    #[test]
    fn alias_expansion_and_cycle_guard() {
        let p = pkg(&[(
            &[],
            "main.lu",
            "type Meters = f64\ntype A = B\ntype B = A\nfn len(m: Meters) -> f64 { m }\nfn spin(a: A) -> int { 0 }\nfn main() -> !int { 0 }\n",
        )]);
        let sigs = build_sigs(&p);
        let ItemSig::Fn(f) = sigs.get(0, "len").expect("len") else {
            panic!("fn sig")
        };
        assert_eq!(render(&sigs.table, f.params[0].ty, &no_vars), "f64");
        let ItemSig::Fn(s) = sigs.get(0, "spin").expect("spin") else {
            panic!("fn sig")
        };
        assert!(matches!(sigs.table.kind(s.params[0].ty), TyKind::Error));
    }
}
