//! Execution identity after coherence. A declaration span identifies a body
//! within this package, never a persistent symbol. An erased receiver must
//! carry its defining module even after the type table has gone away.
use crate::traits::{ImplDef, ImplMethod, TraitDef, TraitRef};
use crate::{BodyRef, Package, Prim, SigTables, TyKind};
use std::collections::{HashMap, HashSet};
use wolf_span::Span;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Subject {
    Primitive(Prim),
    Nominal { module: u32, name: String },
}

impl Subject {
    pub fn of(kind: &TyKind) -> Option<Self> {
        match kind {
            TyKind::Nominal { module, name, .. } => Some(Self::Nominal {
                module: *module,
                name: name.clone(),
            }),
            TyKind::Prim(p) => Some(Self::Primitive(*p)),
            _ => None,
        }
    }

    pub fn matches(&self, kind: &TyKind) -> bool {
        match (self, kind) {
            (Self::Primitive(p), TyKind::Prim(q)) => p == q,
            (
                Self::Nominal { module, name },
                TyKind::Nominal {
                    module: m, name: n, ..
                },
            ) => module == m && name == n,
            _ => false,
        }
    }

    pub fn name(&self) -> &str {
        match self {
            Self::Primitive(p) => p.name(),
            Self::Nominal { name, .. } => name,
        }
    }
}

/// A method body belongs to a trait declaration or an implementation.
#[derive(Clone, Copy)]
pub enum Owner<'a> {
    Default(&'a TraitRef, &'a TraitDef),
    Impl(&'a ImplDef),
}

/// Inherent calls already select an exact method at type checking. Trait
/// calls can only finish selection after `Self` is bound. Never pick the
/// first impl if its head is insufficient to distinguish disjoint impls.
pub struct Members<'a> {
    owners: HashMap<(usize, usize), Owner<'a>>,
    inherent: HashMap<Span, (&'a ImplDef, &'a ImplMethod)>,
    /// Methods whose head and name another inherent impl repeats, for other
    /// arguments of the same type. Those need the arguments in their names.
    repeated: HashSet<Span>,
    implementations: HashMap<Subject, HashMap<&'a TraitRef, Option<&'a ImplDef>>>,
}

impl SigTables {
    pub fn members(&self, pkg: &Package) -> Members<'_> {
        let mut index = Members {
            owners: HashMap::new(),
            inherent: HashMap::new(),
            repeated: HashSet::new(),
            implementations: HashMap::new(),
        };
        let mut first = HashMap::new();
        for (tr, def) in &self.traits {
            if let Some(item) = pkg.tables[tr.module].get(&tr.name) {
                index
                    .owners
                    .insert((item.file, item.decl), Owner::Default(tr, def));
            }
        }
        for imp in &self.impls {
            index.owners.insert((imp.file, imp.decl), Owner::Impl(imp));
            if let Some(tr) = &imp.trait_ref {
                if let Some(head) = Subject::of(self.table.kind(imp.self_ty)) {
                    index
                        .implementations
                        .entry(head)
                        .or_default()
                        .entry(tr)
                        .and_modify(|slot| *slot = None)
                        .or_insert(Some(imp));
                }
            } else {
                for m in &imp.methods {
                    index.inherent.insert(m.name_span, (imp, m));
                    let TyKind::Nominal { module, name, .. } = self.table.kind(imp.self_ty) else {
                        continue;
                    };
                    let earlier = *first
                        .entry((*module, name.as_str(), m.name.as_str()))
                        .or_insert(m.name_span);
                    if earlier != m.name_span {
                        index.repeated.extend([earlier, m.name_span]);
                    }
                }
            }
        }
        index
    }
}

impl<'a> Members<'a> {
    pub fn owner(&self, body: &BodyRef) -> Option<Owner<'a>> {
        self.owners.get(&(body.file, body.decl)).copied()
    }

    pub fn inherent(&self, decl: Option<Span>) -> Option<(&'a ImplDef, &'a ImplMethod)> {
        self.inherent.get(&decl?).copied()
    }

    /// Whether the head and the method name alone fail to name this body.
    pub fn needs_arguments(&self, method: &ImplMethod) -> bool {
        self.repeated.contains(&method.name_span)
    }

    pub fn implementation(&self, subject: &Subject, tr: &TraitRef) -> Option<&'a ImplDef> {
        *self.implementations.get(subject)?.get(tr)?
    }
}
