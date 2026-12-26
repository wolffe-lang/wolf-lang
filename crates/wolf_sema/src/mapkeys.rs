//! The closed Map key rule at generic instantiations. Bodies still check
//! once against rigids. Finite sets of required key parameters flow through
//! nominal fields and generic calls; no body is rechecked or monomorphized.
//!
//! A trait method call instantiates whichever body its `Self` selects: the
//! coherent impl's own method, or the trait's default when the impl writes
//! none (the route both machines take). A generic `Self` defers that choice
//! to the caller that binds it; a trait object made it at its `as dyn` cast.
//!
//! The closed set of channel payloads (`[conc.chan.type]`, wolf-lang#1512)
//! follows the same calls. A `channel[P](n)` asks something of each
//! parameter `P` names, and the call that picks a type it may not carry is
//! E1102, as writing that type in the constructor is.
use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use wolf_ast::{FnDecl, GreenNode, SyntaxKind, is_type_kind};
use wolf_diag::Diagnostic;
use wolf_span::Span;

use crate::check::{BodyResult, Callee, CastKind, TypedBody};
use crate::graph::Package;
use crate::sig::{FnSig, ItemSig, SigTables, map_key_refusal, payload_refusal};
use crate::traits::TraitRef;
use crate::typecheck::BodyOutcome;
use crate::types::{PayloadKind, TyId, TyKind, TypeTable, map_key_admitted, payload_kind, render};

type Required = BTreeSet<String>;
type Nominals = BTreeMap<(u32, String), (Vec<String>, Required)>;
/// What each struct and enum asks of its own parameters as a payload.
type Sends = BTreeMap<(u32, String), (Vec<String>, Payload)>;

/// Where a payload names a parameter. A region may be the whole payload and
/// nothing else (`[conc.chan.payload]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Place {
    Whole,
    Inside,
}

/// What a type asks, as a payload, of the parameters it names.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Payload {
    /// No choice of parameters makes it sendable.
    Refused,
    /// Sendable when each of these parameters is, in its place.
    Needs(BTreeSet<(String, Place)>),
}

impl Payload {
    fn sent() -> Payload {
        Payload::Needs(BTreeSet::new())
    }

    fn and(self, other: Payload) -> Payload {
        match (self, other) {
            (Payload::Needs(mut a), Payload::Needs(b)) => {
                a.extend(b);
                Payload::Needs(a)
            }
            _ => Payload::Refused,
        }
    }

    fn region(place: Place) -> Payload {
        match place {
            Place::Whole => Payload::sent(),
            Place::Inside => Payload::Refused,
        }
    }

    fn param(name: &str, place: Place) -> Payload {
        Payload::Needs([(name.to_string(), place)].into())
    }

    /// A struct or an enum, given what its `i`th argument asks inside it.
    fn nominal(
        sends: &Sends,
        module: u32,
        name: &str,
        argument: impl Fn(usize) -> Option<Payload>,
    ) -> Payload {
        let Some((generics, Payload::Needs(needs))) = sends.get(&(module, name.to_string())) else {
            return Payload::Refused;
        };
        needs
            .iter()
            .filter_map(|(need, _)| argument(generics.iter().position(|g| g == need)?))
            .fold(Payload::sent(), Payload::and)
    }

    /// The checker's own question (`Checker::sendable`), with the answer
    /// left open where the type names a parameter.
    fn of(table: &TypeTable, ty: TyId, place: Place, sends: &Sends) -> Payload {
        let kind = table.kind(ty);
        match (payload_kind(kind), kind) {
            (PayloadKind::Sent, _) => Payload::sent(),
            (PayloadKind::Region, _) => Payload::region(place),
            (PayloadKind::Param(name), _) => Payload::param(&name, place),
            (PayloadKind::Parts(parts), _) => parts
                .into_iter()
                .map(|part| Payload::of(table, part, Place::Inside, sends))
                .fold(Payload::sent(), Payload::and),
            (PayloadKind::Nominal, TyKind::Nominal { module, name, args }) => {
                Payload::nominal(sends, *module, name, |i| {
                    let arg = *args.get(i)?;
                    Some(Payload::of(table, arg, Place::Inside, sends))
                })
            }
            (PayloadKind::Nominal | PayloadKind::Never, _) => Payload::Refused,
        }
    }
}

/// A type as an instantiation carries it, independent of any one body's
/// table so a callee's summary can be restated in each caller's terms.
/// Rigid names belong to the function whose summary or body holds it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Shape {
    Rigid(String),
    Nominal {
        module: u32,
        name: String,
        args: Vec<Shape>,
    },
    /// A trait object; its implementation was chosen at its cast.
    Dyn(String),
    /// Any other type, already judged against the closed key set, and what
    /// it asks inside a channel's payload. `unsent` is the type a caller
    /// bound that made it unsendable, for the refusal to name.
    Other {
        admitted: bool,
        shown: String,
        send: Payload,
        unsent: Option<String>,
        region: bool,
    },
}

/// Nominal nesting kept through substitution. Polymorphic recursion can
/// grow an argument without end; a deeper part is never one of the four
/// keys, so it is kept as a refused key that selects no impl of its own.
const SHAPE_DEPTH: usize = 8;

impl Shape {
    fn of(table: &TypeTable, ty: TyId, sends: &Sends) -> Shape {
        fn whole(table: &TypeTable, ty: TyId, sends: &Sends) -> Shape {
            match table.kind(ty) {
                TyKind::Rigid(name) => Shape::Rigid(name.clone()),
                TyKind::Nominal { module, name, args } => Shape::Nominal {
                    module: *module,
                    name: name.clone(),
                    args: args.iter().map(|a| whole(table, *a, sends)).collect(),
                },
                TyKind::Dyn { .. } => Shape::Dyn(render(table, ty, &|_| Err("_"))),
                kind => Shape::Other {
                    admitted: map_key_admitted(kind),
                    shown: render(table, ty, &|_| Err("_")),
                    send: Payload::of(table, ty, Place::Inside, sends),
                    unsent: None,
                    region: matches!(kind, TyKind::RegionTy),
                },
            }
        }
        whole(table, ty, sends).bounded(0, sends)
    }

    /// What this type asks as a payload, or inside one.
    fn payload(&self, place: Place, sends: &Sends) -> Payload {
        match self {
            Shape::Rigid(name) => Payload::param(name, place),
            Shape::Nominal { module, name, args } => Payload::nominal(sends, *module, name, |i| {
                Some(args.get(i)?.payload(Place::Inside, sends))
            }),
            Shape::Dyn(_) => Payload::Refused,
            Shape::Other { region: true, .. } => Payload::region(place),
            Shape::Other { send, .. } => send.clone(),
        }
    }

    fn bounded(self, depth: usize, sends: &Sends) -> Shape {
        match self {
            Shape::Nominal { .. } if depth >= SHAPE_DEPTH => Shape::Other {
                admitted: false,
                shown: "_".to_string(),
                send: self.payload(Place::Inside, sends),
                unsent: None,
                region: false,
            },
            Shape::Nominal { module, name, args } => Shape::Nominal {
                module,
                name,
                args: args
                    .into_iter()
                    .map(|a| a.bounded(depth + 1, sends))
                    .collect(),
            },
            other => other,
        }
    }

    /// Restate in the caller's terms. A name the caller did not bind is
    /// one no call reaches (every instantiation binds all of its callee's
    /// parameters), like an unsolved variable.
    fn substitute(&self, map: &BTreeMap<String, Shape>, sends: &Sends) -> Shape {
        match self {
            Shape::Rigid(name) => map.get(name).cloned().unwrap_or(Shape::Other {
                admitted: true,
                shown: name.clone(),
                send: Payload::sent(),
                unsent: None,
                region: false,
            }),
            Shape::Nominal { module, name, args } => Shape::Nominal {
                module: *module,
                name: name.clone(),
                args: args.iter().map(|a| a.substitute(map, sends)).collect(),
            },
            Shape::Other {
                admitted,
                shown,
                send: Payload::Needs(needs),
                region,
                ..
            } => {
                let mut send = Payload::sent();
                let mut unsent = None;
                for (name, place) in needs {
                    let Some(bound) = map.get(name) else {
                        continue;
                    };
                    let asked = match bound.payload(*place, sends) {
                        Payload::Refused => Payload::sent(),
                        needs => needs,
                    };
                    if asked == Payload::Refused && unsent.is_none() {
                        unsent = Some(bound.unsent());
                    }
                    send = send.and(asked);
                }
                Shape::Other {
                    admitted: *admitted,
                    shown: shown.clone(),
                    send,
                    unsent,
                    region: *region,
                }
            }
            other => other.clone(),
        }
    }

    /// The type a payload refusal names: this one, or the part of it a
    /// caller bound.
    fn unsent(&self) -> String {
        match self {
            Shape::Other {
                unsent: Some(shown),
                ..
            } => shown.clone(),
            other => other.shown(),
        }
    }

    fn shown(&self) -> String {
        match self {
            Shape::Rigid(name) => name.clone(),
            Shape::Nominal { name, args, .. } if args.is_empty() => name.clone(),
            Shape::Nominal { name, args, .. } => {
                let parts: Vec<String> = args.iter().map(Shape::shown).collect();
                format!("{name}[{}]", parts.join(", "))
            }
            Shape::Dyn(shown) | Shape::Other { shown, .. } => shown.clone(),
        }
    }
}

/// What one function demands of its own generic parameters: those that
/// must be keys, those a channel it makes carries (each with the
/// constructor's span), and trait calls whose body its callers' `Self`
/// selects.
#[derive(Debug, Default, Clone)]
struct Summary {
    keys: Required,
    sends: BTreeMap<(String, Place), Span>,
    deferred: BTreeSet<Deferred>,
}

/// A trait call on a rigid `Self`, kept until a caller binds it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Deferred {
    trait_ref: TraitRef,
    method: String,
    arguments: BTreeMap<String, Shape>,
}

struct Edge {
    callee: Callee,
    span: Span,
    arguments: BTreeMap<String, Shape>,
}

/// The instantiations one checked body makes. A cast to `dyn Trait` is
/// where a trait object's implementation is chosen, so it instantiates
/// every method a later call through the object may reach.
fn edges(sigs: &SigTables, tb: &TypedBody, sends: &Sends) -> Vec<Edge> {
    let mut out: Vec<Edge> = tb
        .instantiations
        .iter()
        .map(|inst| Edge {
            callee: inst.callee.clone(),
            span: inst.span,
            arguments: inst
                .arguments
                .iter()
                .map(|(name, ty)| (name.clone(), Shape::of(&tb.table, *ty, sends)))
                .collect(),
        })
        .collect();
    for &(span, source, target, kind) in &tb.casts {
        if kind != CastKind::Unsize {
            continue;
        }
        let TyKind::Dyn { module, name } = tb.table.kind(target) else {
            continue;
        };
        let trait_ref = TraitRef {
            module: *module as usize,
            name: name.clone(),
        };
        let Some(td) = sigs.traits.get(&trait_ref) else {
            continue;
        };
        let source = Shape::of(&tb.table, source, sends);
        for m in td.methods.iter().filter(|m| m.has_self) {
            out.push(Edge {
                callee: Callee::Trait {
                    trait_ref: trait_ref.clone(),
                    method: m.name.clone(),
                },
                span,
                arguments: [("Self".to_string(), source.clone())].into(),
            });
        }
    }
    out
}

/// Bind an impl header's parameters against a concrete `Self`.
fn header_matches(
    table: &TypeTable,
    pattern: TyId,
    generics: &[String],
    shape: &Shape,
    bound: &mut BTreeMap<String, Shape>,
) -> bool {
    match (table.kind(pattern), shape) {
        (TyKind::Rigid(name), _) if generics.contains(name) => match bound.get(name) {
            Some(seen) => seen == shape,
            None => {
                bound.insert(name.clone(), shape.clone());
                true
            }
        },
        (
            TyKind::Nominal { module, name, args },
            Shape::Nominal {
                module: m,
                name: n,
                args: a,
            },
        ) => {
            module == m
                && name == n
                && args.len() == a.len()
                && args
                    .iter()
                    .zip(a)
                    .all(|(p, s)| header_matches(table, *p, generics, s, bound))
        }
        (TyKind::Nominal { .. }, _) => false,
        (_, Shape::Other { shown, .. }) => render(table, pattern, &|_| Err("_")) == *shown,
        _ => false,
    }
}

/// The body a trait call on a concrete `Self` runs, with its parameters
/// bound: the coherent impl's own method, else the trait's default.
fn select(
    sigs: &SigTables,
    trait_ref: &TraitRef,
    method: &str,
    arguments: &BTreeMap<String, Shape>,
) -> Option<(Span, BTreeMap<String, Shape>)> {
    let declared = sigs.traits.get(trait_ref)?.method(method)?;
    let this = arguments.get("Self")?;
    for imp in &sigs.impls {
        if imp.trait_ref.as_ref() != Some(trait_ref) {
            continue;
        }
        let generics: Vec<String> = imp.generics.iter().map(|g| g.name.clone()).collect();
        let mut bound = BTreeMap::new();
        if !header_matches(&sigs.table, imp.self_ty, &generics, this, &mut bound) {
            continue;
        }
        let Some(own) = imp.methods.iter().find(|m| m.name == method) else {
            break;
        };
        // The impl may rename the method's own parameters; they match
        // the trait's by position.
        for (theirs, ours) in declared.sig.generics.iter().zip(&own.sig.generics) {
            if let Some(arg) = arguments.get(&theirs.name) {
                bound.insert(ours.name.clone(), arg.clone());
            }
        }
        bound.insert("Self".to_string(), this.clone());
        return Some((own.name_span, bound));
    }
    declared
        .has_default
        .then(|| (declared.name_span, arguments.clone()))
}

struct Resolver<'a> {
    pkg: &'a Package,
    sigs: &'a SigTables,
    sends: &'a Sends,
    functions: HashMap<Span, Summary>,
    diagnostics: Vec<Diagnostic>,
    reported: HashSet<(Span, String)>,
    /// The payload refusals made, by call and type.
    unsent: HashSet<(Span, String)>,
    changed: bool,
}

impl Resolver<'_> {
    fn refuse(&mut self, key: &Shape, site: Span) {
        let shown = key.shown();
        let span = key_span(self.pkg, site, &shown);
        if self.reported.insert((span, shown.clone())) {
            self.diagnostics.push(map_key_refusal(
                &shown,
                matches!(key, Shape::Nominal { .. }),
                span,
            ));
        }
    }

    /// The call at `site` picks `payload` for a channel made at `made`.
    fn refuse_payload(&mut self, payload: &Shape, site: Span, made: Span) {
        let shown = payload.unsent();
        if !self.unsent.insert((site, shown.clone())) {
            return;
        }
        let list = shown.strip_prefix("List[").map(|elem| elem == "byte]");
        let region = matches!(payload, Shape::Other { region: true, .. });
        let label = if region {
            "this call puts the region inside a channel's payload"
        } else {
            "this call makes a channel that would carry it"
        };
        self.diagnostics.push(
            payload_refusal(&shown, list, site)
                .with_label(label)
                .with_secondary(made, "the channel is made here"),
        );
    }

    fn call(
        &mut self,
        owner: Option<Span>,
        callee: &Callee,
        arguments: &BTreeMap<String, Shape>,
        site: Span,
        visited: &mut HashSet<(Span, BTreeMap<String, Shape>)>,
    ) {
        match callee {
            Callee::Declared(declaration) => {
                self.apply(owner, *declaration, arguments, site, visited)
            }
            Callee::Trait { trait_ref, method } => match arguments.get("Self") {
                Some(Shape::Rigid(_)) => {
                    let Some(owner) = owner else { return };
                    self.changed |=
                        self.functions
                            .entry(owner)
                            .or_default()
                            .deferred
                            .insert(Deferred {
                                trait_ref: trait_ref.clone(),
                                method: method.clone(),
                                arguments: arguments.clone(),
                            });
                }
                Some(Shape::Dyn(_)) | None => {}
                Some(_) => {
                    if let Some((body, bound)) = select(self.sigs, trait_ref, method, arguments) {
                        self.apply(owner, body, &bound, site, visited);
                    }
                }
            },
        }
    }

    /// Restate `callee`'s summary under `arguments` for the caller `owner`.
    fn apply(
        &mut self,
        owner: Option<Span>,
        callee: Span,
        arguments: &BTreeMap<String, Shape>,
        site: Span,
        visited: &mut HashSet<(Span, BTreeMap<String, Shape>)>,
    ) {
        if !visited.insert((callee, arguments.clone())) {
            return;
        }
        let Some(summary) = self.functions.get(&callee).cloned() else {
            return;
        };
        for name in &summary.keys {
            match arguments.get(name) {
                Some(Shape::Rigid(own)) => {
                    if let Some(owner) = owner {
                        self.changed |= self
                            .functions
                            .entry(owner)
                            .or_default()
                            .keys
                            .insert(own.clone());
                    }
                }
                Some(Shape::Other { admitted: true, .. }) | None => {}
                Some(key) => self.refuse(key, site),
            }
        }
        for ((name, place), made) in &summary.sends {
            let Some(argument) = arguments.get(name) else {
                continue;
            };
            match argument.payload(*place, self.sends) {
                Payload::Refused => self.refuse_payload(argument, site, *made),
                Payload::Needs(needs) => {
                    let Some(owner) = owner else { continue };
                    let own = &mut self.functions.entry(owner).or_default().sends;
                    for need in needs {
                        if let Entry::Vacant(slot) = own.entry(need) {
                            slot.insert(*made);
                            self.changed = true;
                        }
                    }
                }
            }
        }
        for d in &summary.deferred {
            let restated: BTreeMap<String, Shape> = d
                .arguments
                .iter()
                .map(|(name, shape)| {
                    let shape = shape.substitute(arguments, self.sends);
                    (name.clone(), shape.bounded(0, self.sends))
                })
                .collect();
            let callee = Callee::Trait {
                trait_ref: d.trait_ref.clone(),
                method: d.method.clone(),
            };
            self.call(owner, &callee, &restated, site, visited);
        }
    }
}

/// Keys reachable through a structural type. Nominal requirements are
/// summaries, not recursive field expansion: even a growing recursive type
/// has a finite set of parameter requirements.
fn keys(table: &TypeTable, ty: TyId, nominals: &Nominals) -> BTreeSet<TyId> {
    let mut pending = vec![ty];
    let mut seen = BTreeSet::new();
    let mut found = BTreeSet::new();
    while let Some(ty) = pending.pop() {
        if !seen.insert(ty) {
            continue;
        }
        match table.kind(ty) {
            TyKind::Map(k, v) => {
                found.insert(*k);
                pending.extend([*k, *v]);
            }
            TyKind::Nominal { module, name, args } => {
                pending.extend(args);
                if let Some((generics, required)) = nominals.get(&(*module, name.clone())) {
                    for (generic, arg) in generics.iter().zip(args) {
                        if required.contains(generic) {
                            found.insert(*arg);
                        }
                    }
                }
            }
            TyKind::Tuple(es) => pending.extend(es),
            TyKind::Fn(ps, ret) => {
                pending.extend(ps);
                pending.push(*ret);
            }
            TyKind::Row { tags, tail } => {
                pending.extend(tags.iter().flat_map(|(_, ps)| ps));
                pending.extend(tail);
            }
            TyKind::ErrUnion(a, b) => pending.extend([*a, *b]),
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
            | TyKind::Mutex(t)
            | TyKind::Proc(t)
            | TyKind::Proj(t, _) => pending.push(*t),
            _ => {}
        }
    }
    found
}

fn rigid_requirements(table: &TypeTable, keys: &BTreeSet<TyId>) -> Required {
    keys.iter()
        .filter_map(|k| match table.kind(*k) {
            TyKind::Rigid(name) => Some(name.clone()),
            _ => None,
        })
        .collect()
}

struct Root {
    owner: Option<Span>,
    ty: TyId,
    span: Span,
}

fn function_roots(roots: &mut Vec<Root>, sig: &FnSig) {
    for p in &sig.params {
        roots.push(Root {
            owner: Some(sig.name_span),
            ty: p.ty,
            span: p.span,
        });
    }
    roots.push(Root {
        owner: Some(sig.name_span),
        ty: sig.ret,
        span: sig.ret_span.unwrap_or(sig.name_span),
    });
}

/// Prefer a written key type in the enclosing annotation. Inferred
/// instantiations have no such spelling and keep the call/expression span.
fn key_span(pkg: &Package, span: Span, shown: &str) -> Span {
    fn spelling(node: &GreenNode, source: &[u8], shown: &str) -> Option<Span> {
        if is_type_kind(node.kind)
            && &source[node.span.lo as usize..node.span.hi as usize] == shown.as_bytes()
        {
            return Some(node.span);
        }
        node.nodes().find_map(|n| spelling(n, source, shown))
    }
    fn annotation(node: &GreenNode, source: &[u8], span: Span, shown: &str) -> Option<Span> {
        if node.span.lo > span.lo || node.span.hi < span.hi {
            return None;
        }
        if let Some(found) = node
            .nodes()
            .find_map(|n| annotation(n, source, span, shown))
        {
            return Some(found);
        }
        if matches!(
            node.kind,
            SyntaxKind::Param
                | SyntaxKind::RetType
                | SyntaxKind::StructField
                | SyntaxKind::LetDecl
                | SyntaxKind::VarDecl
                | SyntaxKind::ConstDecl
        ) {
            return spelling(node, source, shown);
        }
        None
    }
    let Some(unit) = pkg.files.iter().find(|u| u.raw.file == span.file) else {
        return span;
    };
    annotation(&unit.parse.root, &unit.raw.src, span, shown).unwrap_or(span)
}

pub(crate) fn check(pkg: &Package, sigs: &SigTables, bodies: &[BodyOutcome]) -> Vec<Diagnostic> {
    let mut nominals = Nominals::new();
    let mut sends = Sends::new();
    let mut fields = Vec::new();
    let mut roots = Vec::new();
    for (module, items) in sigs.modules.iter().enumerate() {
        for (name, sig) in items {
            let id = (module as u32, name.clone());
            match sig {
                ItemSig::Struct(s) => {
                    nominals.insert(id.clone(), (s.generics.clone(), Required::new()));
                    sends.insert(id.clone(), (s.generics.clone(), Payload::Refused));
                    for f in &s.fields {
                        fields.push((id.clone(), f.ty));
                        roots.push(Root {
                            owner: None,
                            ty: f.ty,
                            span: f.span,
                        });
                    }
                }
                ItemSig::Enum {
                    generics, variants, ..
                } => {
                    nominals.insert(id.clone(), (generics.clone(), Required::new()));
                    sends.insert(id.clone(), (generics.clone(), Payload::Refused));
                    for v in variants {
                        for ty in &v.payload {
                            fields.push((id.clone(), *ty));
                            roots.push(Root {
                                owner: None,
                                ty: *ty,
                                span: v.span,
                            });
                        }
                    }
                }
                ItemSig::Fn(f) => function_roots(&mut roots, f),
                ItemSig::Global(g) => {
                    if let Some(ty) = g.ty {
                        roots.push(Root {
                            owner: None,
                            ty,
                            span: g.name_span,
                        });
                    }
                }
                ItemSig::Distinct { base, name_span } => {
                    roots.push(Root {
                        owner: None,
                        ty: *base,
                        span: *name_span,
                    });
                }
                _ => {}
            }
        }
    }
    for i in &sigs.impls {
        roots.push(Root {
            owner: None,
            ty: i.self_ty,
            span: i.span,
        });
        for m in &i.methods {
            function_roots(&mut roots, &m.sig);
        }
    }
    for t in sigs.traits.values() {
        for m in &t.methods {
            function_roots(&mut roots, &m.sig);
        }
    }
    loop {
        let mut changed = false;
        for (id, ty) in &fields {
            let needed = rigid_requirements(&sigs.table, &keys(&sigs.table, *ty, &nominals));
            let required = &mut nominals.get_mut(id).expect("declared nominal").1;
            let before = required.len();
            required.extend(needed);
            changed |= before != required.len();
        }
        if !changed {
            break;
        }
    }

    // Each struct and enum starts refused and is answered once its fields
    // are, so one that contains itself by value stays refused, as it is for
    // the constructor.
    loop {
        let mut next: Sends = sends
            .iter()
            .map(|(id, (generics, _))| (id.clone(), (generics.clone(), Payload::sent())))
            .collect();
        for (id, ty) in &fields {
            let known = &mut next.get_mut(id).expect("declared nominal").1;
            let asked = Payload::of(&sigs.table, *ty, Place::Inside, &sends);
            *known = std::mem::replace(known, Payload::Refused).and(asked);
        }
        if next == sends {
            break;
        }
        sends = next;
    }

    let mut functions: HashMap<Span, Summary> = HashMap::new();
    let mut diagnostics = Vec::new();
    let mut reported = HashSet::new();
    let mut inspect = |table: &TypeTable, ty: TyId, span: Span| {
        let keys = keys(table, ty, &nominals);
        for key in &keys {
            let kind = table.kind(*key);
            if !map_key_admitted(kind) {
                let shown = render(table, *key, &|_| Err("_"));
                let span = key_span(pkg, span, &shown);
                if reported.insert((span, shown.clone())) {
                    diagnostics.push(map_key_refusal(
                        &shown,
                        matches!(kind, TyKind::Nominal { .. }),
                        span,
                    ));
                }
            }
        }
        rigid_requirements(table, &keys)
    };
    for root in roots {
        let needed = inspect(&sigs.table, root.ty, root.span);
        if let Some(owner) = root.owner {
            functions.entry(owner).or_default().keys.extend(needed);
        }
    }
    let checked: Vec<_> = bodies
        .iter()
        .filter_map(|outcome| {
            let BodyResult::Checked(tb) = &outcome.result else {
                return None;
            };
            let b = &outcome.body;
            let outer = pkg.files[b.file]
                .parse
                .root
                .nodes()
                .filter(|n| n.kind.is_item())
                .nth(b.decl)
                .expect("body declaration");
            let node = b.member.map_or(outer, |m| {
                outer
                    .nodes()
                    .filter(|n| n.kind.is_item())
                    .nth(m)
                    .expect("body member")
            });
            let owner = FnDecl::cast(node).and_then(|f| f.name()).map(|n| n.span);
            Some((owner, tb))
        })
        .collect();
    for (owner, tb) in &checked {
        for (span, ty) in tb
            .exprs
            .iter()
            .copied()
            .chain(tb.locals.iter().map(|(_, span, ty)| (*span, *ty)))
        {
            let needed = inspect(&tb.table, ty, span);
            if let Some(owner) = owner {
                functions.entry(*owner).or_default().keys.extend(needed);
            }
        }
    }
    for (owner, tb) in &checked {
        let Some(owner) = owner else { continue };
        for &(made, ty) in &tb.channel_payloads {
            if let Payload::Needs(needs) = Payload::of(&tb.table, ty, Place::Whole, &sends) {
                let own = &mut functions.entry(*owner).or_default().sends;
                for need in needs {
                    own.entry(need).or_insert(made);
                }
            }
        }
    }
    // Key and payload requirements are rigid names, and a deferred trait call
    // keeps a rigid `Self` with arguments of bounded depth, so every summary
    // draws from a finite set and the fixpoint ends; `visited` ends each chain
    // of selections, even a default that dispatches back to itself.
    let calls: Vec<(Option<Span>, Vec<Edge>)> = checked
        .iter()
        .map(|(owner, tb)| (*owner, edges(sigs, tb, &sends)))
        .collect();
    let mut resolver = Resolver {
        pkg,
        sigs,
        sends: &sends,
        functions,
        diagnostics,
        reported,
        unsent: HashSet::new(),
        changed: false,
    };
    loop {
        resolver.changed = false;
        for (owner, edges) in &calls {
            for edge in edges {
                let mut visited = HashSet::new();
                resolver.call(
                    *owner,
                    &edge.callee,
                    &edge.arguments,
                    edge.span,
                    &mut visited,
                );
            }
        }
        if !resolver.changed {
            break;
        }
    }
    resolver.diagnostics
}
