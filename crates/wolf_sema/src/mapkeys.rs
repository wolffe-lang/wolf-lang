//! The closed Map key rule at generic instantiations. Bodies still check
//! once against rigids. Finite sets of required key parameters flow through
//! nominal fields and generic calls; no body is rechecked or monomorphized.
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use wolf_ast::{FnDecl, GreenNode, SyntaxKind, is_type_kind};
use wolf_diag::Diagnostic;
use wolf_span::Span;

use crate::check::BodyResult;
use crate::graph::Package;
use crate::sig::{FnSig, ItemSig, SigTables, map_key_refusal};
use crate::typecheck::BodyOutcome;
use crate::types::{TyId, TyKind, TypeTable, map_key_admitted, render};

type Required = BTreeSet<String>;
type Nominals = BTreeMap<(u32, String), (Vec<String>, Required)>;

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
    let mut fields = Vec::new();
    let mut roots = Vec::new();
    for (module, items) in sigs.modules.iter().enumerate() {
        for (name, sig) in items {
            let id = (module as u32, name.clone());
            match sig {
                ItemSig::Struct(s) => {
                    nominals.insert(id.clone(), (s.generics.clone(), Required::new()));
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

    let mut functions: HashMap<Span, Required> = HashMap::new();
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
            functions.entry(owner).or_default().extend(needed);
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
                functions.entry(*owner).or_default().extend(needed);
            }
        }
    }
    // Only rigid names propagate. The universe is the finite collection
    // of generic parameters, so recursive and mutually recursive calls
    // terminate without a depth rail that could silently admit a key.
    loop {
        let mut changed = false;
        for (owner, tb) in &checked {
            for inst in &tb.instantiations {
                let required = functions
                    .get(&inst.declaration)
                    .cloned()
                    .unwrap_or_default();
                for name in required {
                    let Some(ty) = inst.arguments.get(&name).copied() else {
                        continue;
                    };
                    let kind = tb.table.kind(ty);
                    if let (Some(owner), TyKind::Rigid(name)) = (owner, kind) {
                        changed |= functions.entry(*owner).or_default().insert(name.clone());
                    } else if !map_key_admitted(kind) {
                        let shown = render(&tb.table, ty, &|_| Err("_"));
                        let span = key_span(pkg, inst.span, &shown);
                        if reported.insert((span, shown.clone())) {
                            diagnostics.push(map_key_refusal(
                                &shown,
                                matches!(kind, TyKind::Nominal { .. }),
                                span,
                            ));
                        }
                    }
                }
            }
        }
        if !changed {
            break;
        }
    }
    diagnostics
}
