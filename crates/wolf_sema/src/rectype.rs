//! `[type.rec]` (wolf-lang#1079, wolf-lang#1062): a type may contain itself only
//! through storage that is not inline.
//!
//! A struct's fields, an enum's payloads and a tuple's elements are laid
//! out inline (`[abi.native.enum]`: "an enum value is its variant tag,
//! then its payload slots"), and so are the ok type and the tag payloads
//! of an error union, `wrapping[T]`, a `distinct` type's base and a range
//! type's bounds. A type that reaches itself through those alone would be
//! a value with no finite size, so it is E0404 ("this would be an infinite
//! type"), once per cycle, at the member through which the cycle's first
//! declared type reaches itself, the cycle named in full. `List`, `Map`, `Pool`, `handle`, `weak`, raw pointers, channels,
//! mutexes, function types and `shared` hold their element elsewhere, so a
//! cycle through one of them is no cycle here; a strong `shared` cycle is
//! E1006 (`[mem.shared.rc.2]`), checked at `mem`.
//!
//! A generic struct or enum is walked at its arguments: its field types
//! are substituted (`struct Box[T] { v: T }` makes `Box[L]` hold an `L`
//! inline, and `struct Bag[T] { items: List[T] }` does not), and a type is
//! on the cycle when the same instantiation recurs. A recursion that grows
//! its arguments (`L[T]` holding `L[(T, T)]`, wolf-lang#1081) never recurs
//! exactly, so the declarations are read first: a type whose own
//! declaration reaches another value of itself inline, at any arguments,
//! holds one at every instantiation, and a second instance of it on the
//! walk is a cycle. A type nested in its own argument (`Box[Box[int]]`)
//! reaches the inner one through the argument, not its declaration, and
//! is no cycle. Each member's walk visits a type once, so a large
//! argument is walked in the size of its spelling, not of its expansion.

use std::collections::{BTreeMap, BTreeSet};

use wolf_diag::{Diagnostic, codes};
use wolf_span::Span;

use crate::graph::Package;
use crate::sig::{ItemSig, SigTables};
use crate::types::{TyId, TyKind, TypeTable, subst};

/// The deepest chain of inline nominal members the walk follows.
const DEPTH: usize = 32;

/// One frame of the walk: the nominal type being expanded, its display
/// name, and the member (field or variant) whose type is being walked.
struct Frame {
    ty: TyId,
    node: (usize, String),
    member: Span,
    /// The types this member's walk has visited: a second visit, with the
    /// same stack below it, would find the same cycles.
    seen: BTreeSet<TyId>,
}

struct Walk<'a> {
    sigs: &'a SigTables,
    table: TypeTable,
    stack: Vec<Frame>,
    reported: BTreeSet<Vec<(usize, String)>>,
    out: Vec<Diagnostic>,
    /// The types whose own declaration reaches another value of the same
    /// type inline ([`self_reaching`]).
    growing: BTreeSet<(usize, String)>,
}

/// E0404 for every by-value cycle among the package's struct, enum and
/// `distinct` types (`[type.rec]`), walked from each declaration in
/// declaration order.
pub(crate) fn check(pkg: &Package, sigs: &SigTables) -> Vec<Diagnostic> {
    let mut w = Walk {
        sigs,
        table: sigs.table.clone(),
        stack: Vec::new(),
        reported: BTreeSet::new(),
        out: Vec::new(),
        growing: self_reaching(pkg, sigs),
    };
    for &m in &pkg.topo {
        for item in &pkg.tables[m].items {
            let generics = match sigs.get(m, &item.name) {
                Some(ItemSig::Struct(ss)) => ss.generics.clone(),
                Some(ItemSig::Enum { generics, .. }) => generics.clone(),
                Some(ItemSig::Distinct { .. }) => Vec::new(),
                _ => continue,
            };
            let args: Vec<TyId> = generics
                .into_iter()
                .map(|g| w.table.intern(TyKind::Rigid(g)))
                .collect();
            let ty = w.table.intern(TyKind::Nominal {
                module: m as u32,
                name: item.name.clone(),
                args,
            });
            w.nominal(ty, m, &item.name);
        }
    }
    w.out
}

impl Walk<'_> {
    /// Expand the nominal `ty` (`module.name` at its arguments): each member
    /// type walked with this type on the stack.
    fn nominal(&mut self, ty: TyId, module: usize, name: &str) {
        if let Some(at) = self.stack.iter().position(|f| f.ty == ty) {
            self.report(at);
            return;
        }
        // wolf-lang#1081: a type whose declaration reaches itself inline
        // holds another instance of itself at any arguments, so meeting it
        // again is a cycle unless the walk reached it through the nearer
        // instance's own arguments (`Box[Box[int]]`).
        if self.growing.contains(&(module, name.to_string()))
            && let Some(at) = self
                .stack
                .iter()
                .rposition(|f| f.node.0 == module && f.node.1 == name)
            && !in_args(&self.table, self.stack[at].ty, ty)
        {
            self.report(at);
            return;
        }
        if self.stack.len() >= DEPTH {
            return;
        }
        let args: Vec<TyId> = match self.table.kind(ty) {
            TyKind::Nominal { args, .. } => args.clone(),
            _ => Vec::new(),
        };
        let members: Vec<(Span, Vec<TyId>, Vec<String>)> = match self.sigs.get(module, name) {
            Some(ItemSig::Struct(ss)) => ss
                .fields
                .iter()
                .map(|f| (f.span, vec![f.ty], ss.generics.clone()))
                .collect(),
            Some(ItemSig::Enum {
                variants, generics, ..
            }) => variants
                .iter()
                .map(|v| (v.span, v.payload.clone(), generics.clone()))
                .collect(),
            Some(ItemSig::Distinct { base, name_span }) => {
                vec![(*name_span, vec![*base], Vec::new())]
            }
            _ => return,
        };
        for (span, tys, generics) in members {
            let map: BTreeMap<String, TyId> =
                generics.into_iter().zip(args.iter().copied()).collect();
            self.stack.push(Frame {
                ty,
                node: (module, name.to_string()),
                member: span,
                seen: BTreeSet::new(),
            });
            for t in tys {
                let t = if map.is_empty() {
                    t
                } else {
                    subst(&mut self.table, t, &map)
                };
                self.inline(t);
            }
            self.stack.pop();
        }
    }

    /// Walk what a type holds inline.
    fn inline(&mut self, ty: TyId) {
        if let Some(top) = self.stack.last_mut()
            && !top.seen.insert(ty)
        {
            return;
        }
        match self.table.kind(ty).clone() {
            TyKind::Nominal { module, name, .. } => self.nominal(ty, module as usize, &name),
            TyKind::Tuple(ts) => {
                for t in ts {
                    self.inline(t);
                }
            }
            TyKind::ErrUnion(ok, row) => {
                self.inline(ok);
                self.inline(row);
            }
            TyKind::Row { tags, .. } => {
                for (_, payload) in tags {
                    for t in payload {
                        self.inline(t);
                    }
                }
            }
            TyKind::Wrapping(t) | TyKind::Distinct(t) | TyKind::Range(t) => self.inline(t),
            // Everything else holds its element elsewhere, or holds none.
            _ => {}
        }
    }

    /// The stack from `at` up is one cycle: one E0404 for it, the first
    /// time it is met.
    fn report(&mut self, at: usize) {
        let mut members: Vec<(usize, String)> =
            self.stack[at..].iter().map(|f| f.node.clone()).collect();
        let names: Vec<String> = self.stack[at..]
            .iter()
            .map(|f| f.node.1.clone())
            .chain(std::iter::once(self.stack[at].node.1.clone()))
            .collect();
        members.sort();
        members.dedup();
        if !self.reported.insert(members) {
            return;
        }
        // Reported at the member through which the cycle's first type, the
        // one the walk started from, reaches itself: inside a generic
        // struct's own definition (`v` of `Box[T]`) no cycle is visible.
        let member = self.stack[at].member;
        let head = &self.stack[at].node.1;
        let cycle = names.join(" -> ");
        self.out.push(
            Diagnostic::error(
                codes::E0404,
                member,
                format!("`{head}` contains itself by value, so it would have no finite size"),
            )
            .with_label(format!("`{head}` reaches itself through here: {cycle}"))
            .with_note(format!(
                "a struct's fields, an enum's payloads and a tuple's elements are laid \
                 out inline, so a type that reaches itself through them alone would be \
                 a value with no finite size ([type.rec]). Recurse through a container \
                 that holds its element elsewhere: `List[{head}]`, `Map[K, {head}]`, or \
                 a `handle {head}` into a pool."
            )),
        );
    }
}

/// The inline children of `ty`, as [`Walk::inline`] walks them, with a
/// nominal's arguments where `params` says which of them it holds inline
/// (`None`: all of them).
fn inline_children(
    table: &TypeTable,
    ty: TyId,
    params: impl Fn(usize, &str) -> Option<BTreeSet<usize>>,
) -> Vec<TyId> {
    match table.kind(ty) {
        TyKind::Nominal { module, name, args } => match params(*module as usize, name) {
            Some(held) => held.iter().filter_map(|&i| args.get(i).copied()).collect(),
            None => args.clone(),
        },
        TyKind::Tuple(ts) => ts.clone(),
        TyKind::ErrUnion(ok, row) => vec![*ok, *row],
        TyKind::Row { tags, .. } => tags.iter().flat_map(|(_, p)| p.iter().copied()).collect(),
        TyKind::Wrapping(t) | TyKind::Distinct(t) | TyKind::Range(t) => vec![*t],
        _ => Vec::new(),
    }
}

/// Does `inner` occur in one of `outer`'s arguments, through the inline
/// steps and nominal arguments? Then the walk reached it through
/// `outer`'s arguments (`Box[int]` inside `Box[Box[int]]`).
fn in_args(table: &TypeTable, outer: TyId, inner: TyId) -> bool {
    let mut todo = match table.kind(outer) {
        TyKind::Nominal { args, .. } => args.clone(),
        _ => return false,
    };
    let mut seen = BTreeSet::new();
    while let Some(t) = todo.pop() {
        if t == inner {
            return true;
        }
        if seen.insert(t) {
            todo.extend(inline_children(table, t, |_, _| None));
        }
    }
    false
}

/// wolf-lang#1081: the struct, enum and `distinct` types whose own
/// declaration reaches another value of the same type inline, at any
/// arguments: `enum L[T] { Nil, Cons(T, L[(T, T)]) }`, or `L` holding a
/// `Box[L[T]]` with `struct Box[T] { v: T }`. Read from the declarations
/// alone: first which parameters each generic type holds inline (`Box`
/// holds its `T`, `struct Bag[T] { items: List[T] }` does not), then the
/// types each declaration reaches inline, through those parameters too.
/// Such a type holds another instance of itself at every instantiation,
/// so none has a finite size.
fn self_reaching(pkg: &Package, sigs: &SigTables) -> BTreeSet<(usize, String)> {
    type Key = (usize, String);
    let table = &sigs.table;
    // Each declaration's parameters and member types.
    let mut decls: BTreeMap<Key, (Vec<String>, Vec<TyId>)> = BTreeMap::new();
    for &m in &pkg.topo {
        for item in &pkg.tables[m].items {
            let decl = match sigs.get(m, &item.name) {
                Some(ItemSig::Struct(ss)) => (
                    ss.generics.clone(),
                    ss.fields.iter().map(|f| f.ty).collect(),
                ),
                Some(ItemSig::Enum {
                    variants, generics, ..
                }) => (
                    generics.clone(),
                    variants
                        .iter()
                        .flat_map(|v| v.payload.iter().copied())
                        .collect(),
                ),
                Some(ItemSig::Distinct { base, .. }) => (Vec::new(), vec![*base]),
                _ => continue,
            };
            decls.insert((m, item.name.clone()), decl);
        }
    }
    // The parameters each declaration holds inline: a least fixpoint, as a
    // parameter is held through another type only where that type holds
    // its own.
    let mut held: BTreeMap<Key, BTreeSet<usize>> = BTreeMap::new();
    loop {
        let mut changed = false;
        for (key, (generics, members)) in &decls {
            if generics.is_empty() {
                continue;
            }
            let mut todo = members.clone();
            let mut seen = BTreeSet::new();
            let mut found = BTreeSet::new();
            while let Some(t) = todo.pop() {
                if !seen.insert(t) {
                    continue;
                }
                if let TyKind::Rigid(r) = table.kind(t)
                    && let Some(i) = generics.iter().position(|g| g == r)
                {
                    found.insert(i);
                }
                todo.extend(inline_children(table, t, |m, n| {
                    Some(held.get(&(m, n.to_string())).cloned().unwrap_or_default())
                }));
            }
            let entry = held.entry(key.clone()).or_default();
            for i in found {
                changed |= entry.insert(i);
            }
        }
        if !changed {
            break;
        }
    }
    // The types each declaration reaches inline.
    let mut reach: BTreeMap<&Key, BTreeSet<Key>> = BTreeMap::new();
    for (key, (_, members)) in &decls {
        let mut todo = members.clone();
        let mut seen = BTreeSet::new();
        let mut heads = BTreeSet::new();
        while let Some(t) = todo.pop() {
            if !seen.insert(t) {
                continue;
            }
            if let TyKind::Nominal { module, name, .. } = table.kind(t) {
                heads.insert((*module as usize, name.clone()));
            }
            todo.extend(inline_children(table, t, |m, n| {
                Some(held.get(&(m, n.to_string())).cloned().unwrap_or_default())
            }));
        }
        reach.insert(key, heads);
    }
    // A declaration on a cycle of that relation reaches itself.
    let mut out = BTreeSet::new();
    for key in decls.keys() {
        let mut todo: Vec<&Key> = reach.get(key).into_iter().flatten().collect();
        let mut seen = BTreeSet::new();
        while let Some(k) = todo.pop() {
            if k == key {
                out.insert(key.clone());
                break;
            }
            if seen.insert(k) {
                todo.extend(reach.get(k).into_iter().flatten());
            }
        }
    }
    out
}
