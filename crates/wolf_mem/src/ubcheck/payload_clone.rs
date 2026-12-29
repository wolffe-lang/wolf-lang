//! Preserve derived-clone behavior while exposing owned payload duplication.
//! Only the test observer feature compiles this implementation; ordinary
//! compiler builds retain Value's derived Clone. Metadata names are excluded.
use super::Value;
use crate::payload_observer::{boxed, buffer_with_capacity, clone_slice, clone_string, copying};

impl Clone for Value {
    fn clone(&self) -> Self {
        match self {
            Self::Unit => Self::Unit,
            Self::Int(v) => Self::Int(*v),
            Self::Bool(v) => Self::Bool(*v),
            Self::Char(v) => Self::Char(*v),
            Self::Byte(v) => Self::Byte(*v),
            Self::F64(v) => Self::F64(*v),
            Self::Str(v) => Self::Str(v.clone()),
            Self::Range { start, end, chars } => Self::Range {
                start: *start,
                end: *end,
                chars: *chars,
            },
            Self::Struct { fields } => {
                if !fields.is_empty() {
                    copying(fields.len());
                }
                let mut copied = buffer_with_capacity(fields.len());
                for (name, value) in fields {
                    copied.push((name.clone(), value.clone()));
                }
                Self::Struct {
                    fields: copied.into(),
                }
            }
            Self::Fn(v) => Self::Fn(*v),
            Self::Dyn { concrete, inner } => {
                copying(1);
                let copied = inner.as_ref().clone();
                Self::Dyn {
                    concrete: concrete.clone(),
                    inner: boxed(copied),
                }
            }
            Self::Enum { variant, payload } => Self::Enum {
                variant: variant.clone(),
                payload: clone_slice(payload),
            },
            Self::List(v) => Self::List(*v),
            Self::Map(v) => Self::Map(*v),
            Self::Pool(v) => Self::Pool(*v),
            Self::Chan(v) => Self::Chan(*v),
            Self::Handle { index, generation } => Self::Handle {
                index: *index,
                generation: *generation,
            },
            Self::Shared(v) => Self::Shared(*v),
            Self::Weak(v) => Self::Weak(*v),
            Self::Region(v) => Self::Region(*v),
            Self::Closure(v) => Self::Closure(*v),
            Self::Mutex(v) => Self::Mutex(*v),
            Self::TaskScope(v) => Self::TaskScope(*v),
            Self::Proc(v) => Self::Proc(*v),
            Self::Ptr(v) => Self::Ptr(*v),
            Self::ErrTag { tag, payload } => Self::ErrTag {
                tag: tag.clone(),
                payload: clone_slice(payload),
            },
            Self::Ref(place) => Self::Ref(place.clone()),
            Self::Moved => Self::Moved,
            Self::Uninit => Self::Uninit,
        }
    }
}

impl Clone for super::MapKey {
    fn clone(&self) -> Self {
        match self {
            Self::Int(value) => Self::Int(*value),
            Self::Char(value) => Self::Char(*value),
            Self::Bool(value) => Self::Bool(*value),
            Self::Str(value) => Self::Str(clone_string(value)),
        }
    }
}

impl Clone for super::Place {
    fn clone(&self) -> Self {
        crate::payload_observer::without_events(|| Self {
            frame: self.frame,
            local: self.local,
            path: self.path.clone(),
        })
    }
}

impl Clone for super::PStep {
    fn clone(&self) -> Self {
        crate::payload_observer::without_events(|| match self {
            Self::Field(name) => Self::Field(name.clone()),
            Self::ListIdx { index, span } => Self::ListIdx {
                index: *index,
                span: *span,
            },
            Self::MapKey { key, span } => Self::MapKey {
                key: key.clone(),
                span: *span,
            },
            Self::PoolIdx {
                index,
                generation,
                span,
            } => Self::PoolIdx {
                index: *index,
                generation: *generation,
                span: *span,
            },
        })
    }
}
