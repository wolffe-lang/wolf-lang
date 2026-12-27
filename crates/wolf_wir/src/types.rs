//! WIR types v0: machine scalars, `ptr` (provenance rides in
//! facts), the `mem`/`io` effect-token types, and small aggregates
//! by value list. In-crate interner; sema types map onto these in the builder.

use crate::entity::{PrimaryMap, entity_id};
use std::collections::HashMap;

entity_id!(
    /// An interned WIR type.
    pub struct TypeId, "ty"
);

entity_id!(
    /// A function-scoped region identity. `mem.r0` is the effect token
    /// for region r0; real region semantics land with the memory lowering — the data model carries
    /// the identity so tokens and region facts name the same thing.
    pub struct RegionId, "r"
);

/// The structure of a WIR type.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub enum TypeData {
    /// 8-bit signed integer.
    I8,
    /// 16-bit signed integer.
    I16,
    /// 32-bit signed integer.
    I32,
    /// 64-bit signed integer.
    I64,
    /// 32-bit IEEE-754 float.
    F32,
    /// 64-bit IEEE-754 float.
    F64,
    /// Boolean (compare results, branch conditions).
    Bool,
    /// An untyped pointer. Aliasing, dereferenceability and region
    /// provenance are FACTS about ptr values, never part of the type.
    Ptr,
    /// The memory effect token for one region: loads read it, stores
    /// and calls consume it and produce a successor. The token chain
    /// is a spine, not a DAG (verified: linear consumption).
    Mem(RegionId),
    /// The external-effect token (I/O, FFI). Same linearity as `Mem`.
    Io,
    /// A small aggregate passed by value list (field types in order).
    Agg(Vec<TypeId>),
    /// An error union `!T`: a two-value pair — an `i64` tag
    /// (0 = ok; nonzero = a module-interned error tag) plus the ok
    /// payload, with optional error-payload slots. Never a heap box;
    /// c06's ABI expands it to the register-pair contract
    /// (`[abi.err.repr]`). Built and split ONLY by the `eu.*` ops.
    Eu {
        /// The ok payload's type; `None` when the ok half is unit.
        ok: Option<TypeId>,
        /// Error-payload slots, position-unified across the row's
        /// tags (payload-free rows have none).
        slots: Vec<TypeId>,
    },
    /// A union slot (wolf-lang#870, `[abi.native.enum]`): one enum or row
    /// payload position whose types DISAGREE across the variants or
    /// tags. The members are the distinct types that share the slot,
    /// sorted by id so one set interns to one type. Storage is the
    /// largest member at the strictest member alignment; a variant
    /// writes and reads its own member at offset 0 through `union.make`
    /// / `union.view`, and the bytes a member does not cover are
    /// unspecified. Never a scalar: it moves as a blob (`load.union`,
    /// `store.union`, block params, call units) like an aggregate.
    Union(Vec<TypeId>),
}

/// Deduplicating type interner. Scalars are pre-interned so their
/// `TypeId`s are compile-time constants.
#[derive(Clone, Debug)]
pub struct TypeInterner {
    types: PrimaryMap<TypeId, TypeData>,
    dedup: HashMap<TypeData, TypeId>,
}

/// Pre-interned scalar `TypeId`s (order fixed by `TypeInterner::new`).
pub const I8: TypeId = TypeId::from_const(0);
pub const I16: TypeId = TypeId::from_const(1);
pub const I32: TypeId = TypeId::from_const(2);
pub const I64: TypeId = TypeId::from_const(3);
pub const F32: TypeId = TypeId::from_const(4);
pub const F64: TypeId = TypeId::from_const(5);
pub const BOOL: TypeId = TypeId::from_const(6);
pub const PTR: TypeId = TypeId::from_const(7);
pub const IO: TypeId = TypeId::from_const(8);

impl TypeId {
    const fn from_const(i: u32) -> TypeId {
        TypeId(i)
    }
}

impl Default for TypeInterner {
    fn default() -> Self {
        Self::new()
    }
}

impl TypeInterner {
    pub fn new() -> Self {
        let mut it = TypeInterner {
            types: PrimaryMap::new(),
            dedup: HashMap::new(),
        };
        for t in [
            TypeData::I8,
            TypeData::I16,
            TypeData::I32,
            TypeData::I64,
            TypeData::F32,
            TypeData::F64,
            TypeData::Bool,
            TypeData::Ptr,
            TypeData::Io,
        ] {
            it.intern(t);
        }
        debug_assert_eq!(it.dedup[&TypeData::Io], IO);
        it
    }

    pub fn intern(&mut self, data: TypeData) -> TypeId {
        if let Some(&id) = self.dedup.get(&data) {
            return id;
        }
        let id = self.types.push(data.clone());
        self.dedup.insert(data, id);
        id
    }

    /// Intern the `mem.rN` token type for a region.
    pub fn mem(&mut self, region: RegionId) -> TypeId {
        self.intern(TypeData::Mem(region))
    }

    /// Intern an error-union type.
    pub fn eu(&mut self, ok: Option<TypeId>, slots: Vec<TypeId>) -> TypeId {
        self.intern(TypeData::Eu { ok, slots })
    }

    /// Intern the union slot over `members` (wolf-lang#870): the distinct
    /// member types sorted by id. One member is no union — the type
    /// itself comes back, so a slot every variant agrees on keeps its
    /// plain layout. A member that is itself a union is flattened.
    pub fn union_of(&mut self, members: &[TypeId]) -> TypeId {
        let mut flat: Vec<TypeId> = Vec::with_capacity(members.len());
        for &m in members {
            match self.get(m) {
                TypeData::Union(inner) => flat.extend(inner.iter().copied()),
                _ => flat.push(m),
            }
        }
        flat.sort_by_key(|t| t.0);
        flat.dedup();
        match flat.as_slice() {
            [one] => *one,
            _ => self.intern(TypeData::Union(flat)),
        }
    }

    /// True for a union slot.
    pub fn is_union(&self, id: TypeId) -> bool {
        matches!(self.get(id), TypeData::Union(_))
    }

    /// The members of a union slot, or `None` for any other type.
    pub fn union_members(&self, id: TypeId) -> Option<&[TypeId]> {
        match self.get(id) {
            TypeData::Union(ms) => Some(ms),
            _ => None,
        }
    }

    pub fn get(&self, id: TypeId) -> &TypeData {
        &self.types[id]
    }

    /// True for `i8/i16/i32/i64`.
    pub fn is_int(&self, id: TypeId) -> bool {
        matches!(
            self.get(id),
            TypeData::I8 | TypeData::I16 | TypeData::I32 | TypeData::I64
        )
    }

    /// True for `f32/f64`.
    pub fn is_float(&self, id: TypeId) -> bool {
        matches!(self.get(id), TypeData::F32 | TypeData::F64)
    }

    /// True for `mem.rN` and `io` — the linearly-consumed effect tokens.
    pub fn is_token(&self, id: TypeId) -> bool {
        matches!(self.get(id), TypeData::Mem(_) | TypeData::Io)
    }

    /// Bit width of an integer type.
    pub fn int_bits(&self, id: TypeId) -> Option<u32> {
        match self.get(id) {
            TypeData::I8 => Some(8),
            TypeData::I16 => Some(16),
            TypeData::I32 => Some(32),
            TypeData::I64 => Some(64),
            _ => None,
        }
    }

    /// Inclusive value bounds of an integer type (signed).
    pub fn int_bounds(&self, id: TypeId) -> Option<(i128, i128)> {
        let bits = self.int_bits(id)?;
        let half = 1i128 << (bits - 1);
        Some((-half, half - 1))
    }

    /// Write the canonical textual name (`i64`, `mem.r0`, `{f64, i64}`, …)
    /// directly into `w` without intermediate allocations.
    pub fn write_display(&self, w: &mut impl std::fmt::Write, id: TypeId) -> std::fmt::Result {
        match self.get(id) {
            TypeData::I8 => w.write_str("i8"),
            TypeData::I16 => w.write_str("i16"),
            TypeData::I32 => w.write_str("i32"),
            TypeData::I64 => w.write_str("i64"),
            TypeData::F32 => w.write_str("f32"),
            TypeData::F64 => w.write_str("f64"),
            TypeData::Bool => w.write_str("bool"),
            TypeData::Ptr => w.write_str("ptr"),
            TypeData::Mem(r) => write!(w, "mem.{r}"),
            TypeData::Io => w.write_str("io"),
            TypeData::Agg(fields) => {
                w.write_str("{")?;
                for (i, &f) in fields.iter().enumerate() {
                    if i > 0 {
                        w.write_str(", ")?;
                    }
                    self.write_display(w, f)?;
                }
                w.write_str("}")
            }
            TypeData::Eu { ok, slots } => {
                w.write_str("eu{")?;
                match ok {
                    Some(t) => self.write_display(w, *t)?,
                    None => w.write_str("unit")?,
                }
                for &s in slots {
                    w.write_str(", ")?;
                    self.write_display(w, s)?;
                }
                w.write_str("}")
            }
            TypeData::Union(members) => {
                w.write_str("union{")?;
                for (i, &f) in members.iter().enumerate() {
                    if i > 0 {
                        w.write_str(", ")?;
                    }
                    self.write_display(w, f)?;
                }
                w.write_str("}")
            }
        }
    }

    /// Canonical textual name (`i64`, `mem.r0`, `{f64, i64}`, …).
    pub fn display(&self, id: TypeId) -> String {
        let mut s = String::new();
        let _ = self.write_display(&mut s, id);
        s
    }
}

/// The f64 boundary pair for a float→int trapping conversion
/// (`[type.numlit.cast.trunc]`): the caller traps when
/// `f <= lo || f >= hi || f is NaN`, otherwise truncates toward zero.
/// The bounds sit just OUTSIDE the target's representable range, so an
/// in-range input never traps and an out-of-range one always does.
/// `HI+1` is a power of two (exact in f64); `LO-1` is exact for widths
/// below 64 and taken as the next f64 below `LO` for i64 (whose `LO-1`
/// is not representable, and nothing representable lies between). Lives
/// here so both codegen tiers share ONE boundary and their trap edges
/// agree byte-for-byte. `bits` is the target integer width; `signed`
/// its signedness.
pub fn ftoi_bounds(signed: bool, bits: u32) -> (f64, f64) {
    let hi = if signed {
        2f64.powi(bits as i32 - 1) // HI = 2^(bits-1) - 1  →  HI+1 = 2^(bits-1)
    } else {
        2f64.powi(bits as i32) // HI = 2^bits - 1  →  HI+1 = 2^bits
    };
    let lo = if !signed {
        -1.0
    } else if bits < 64 {
        -(2f64.powi(bits as i32 - 1)) - 1.0 // LO-1, exactly representable
    } else {
        -(2f64.powi(63)) - 2048.0 // i64: the next f64 below -2^63
    };
    (lo, hi)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entity::EntityRef;

    #[test]
    fn scalars_are_pre_interned() {
        let mut it = TypeInterner::new();
        assert_eq!(it.intern(TypeData::I64), I64);
        assert_eq!(it.intern(TypeData::Ptr), PTR);
        assert_eq!(it.display(I64), "i64");
        assert_eq!(it.int_bounds(I8), Some((-128, 127)));
        assert!(it.is_token(IO));
    }

    #[test]
    fn mem_and_agg_dedup() {
        let mut it = TypeInterner::new();
        let m0 = it.mem(RegionId::new(0));
        assert_eq!(it.mem(RegionId::new(0)), m0);
        assert_ne!(it.mem(RegionId::new(1)), m0);
        assert_eq!(it.display(m0), "mem.r0");
        let a = it.intern(TypeData::Agg(vec![F64, I64]));
        assert_eq!(it.intern(TypeData::Agg(vec![F64, I64])), a);
        assert_eq!(it.display(a), "{f64, i64}");
        assert!(it.is_token(m0));
        assert!(!it.is_token(a));
    }

    #[test]
    fn union_interns_one_set_once() {
        let mut it = TypeInterner::new();
        let s = it.intern(TypeData::Agg(vec![PTR, I64]));
        let u = it.union_of(&[I64, s]);
        assert_eq!(it.union_of(&[s, I64, I64]), u);
        assert_eq!(it.display(u), "union{i64, {ptr, i64}}");
        assert!(it.is_union(u));
        assert_eq!(it.union_members(u), Some(&[I64, s][..]));
        // One member is the member itself; a nested union flattens.
        assert_eq!(it.union_of(&[F64]), F64);
        let w = it.union_of(&[u, F64]);
        assert_eq!(it.union_members(w), Some(&[I64, F64, s][..]));
        assert!(!it.is_union(s));
    }
}
