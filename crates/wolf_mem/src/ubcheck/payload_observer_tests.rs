//! The checked representation must expose copies that bypass deep_copy().
use super::Value;
use crate::payload_observer::{Counts, observe};

#[test]
fn checked_string_clone_count() {
    for n in [4, 64, 4096] {
        let source = Value::Str("x".repeat(n));
        let (copied, counts) = observe(|| {
            let mut copied = source.clone();
            let Value::Str(copy) = &mut copied else {
                panic!("string clone")
            };
            copy.replace_range(0..1, "y");
            std::hint::black_box(&mut copied);
            copied
        });
        let Value::Str(original) = &source else {
            panic!("string source")
        };
        let Value::Str(copy) = &copied else {
            panic!("string clone")
        };
        assert_eq!(original.len(), n);
        assert!(original.bytes().all(|byte| byte == b'x'));
        assert_eq!(copy.len(), n);
        assert!(copy.starts_with('y') && copy.as_bytes()[1..].iter().all(|byte| *byte == b'x'));
        assert_eq!(
            counts,
            Counts {
                allocations: 1,
                copy_calls: 1,
                copied_elements: n as u64
            }
        );
    }
}

#[test]
fn checked_struct_clone_count() {
    let source = Value::Struct {
        fields: vec![("metadata field name".into(), Value::Int(7))],
    };
    let (mut copied, counts) = observe(|| source.clone());
    assert_eq!(format!("{source:?}"), format!("{copied:?}"));
    let Value::Struct { fields } = &mut copied else {
        panic!("struct clone")
    };
    fields[0].1 = Value::Int(9);
    let Value::Struct { fields } = &source else {
        panic!("struct source")
    };
    assert!(matches!(fields[0].1, Value::Int(7)));
    assert_eq!(
        counts,
        Counts {
            allocations: 1,
            copy_calls: 1,
            copied_elements: 1
        }
    );
}

#[test]
fn checked_enum_clone_count() {
    let source = Value::Enum {
        variant: "metadata variant name".into(),
        payload: vec![Value::Int(1), Value::Int(2)],
    };
    let (copied, counts) = observe(|| source.clone());
    assert_eq!(format!("{source:?}"), format!("{copied:?}"));
    assert_eq!(
        counts,
        Counts {
            allocations: 1,
            copy_calls: 1,
            copied_elements: 2
        }
    );
}

#[test]
fn checked_error_clone_count() {
    let source = Value::ErrTag {
        tag: "metadata error tag".into(),
        payload: vec![Value::Str("data".into())],
    };
    let (copied, counts) = observe(|| source.clone());
    assert_eq!(format!("{source:?}"), format!("{copied:?}"));
    assert_eq!(
        counts,
        Counts {
            allocations: 2,
            copy_calls: 2,
            copied_elements: 5
        }
    );
}

#[test]
fn checked_dyn_clone_count() {
    let source = Value::Dyn {
        concrete: "metadata type name".into(),
        inner: Box::new(Value::Int(7)),
    };
    let (copied, counts) = observe(|| source.clone());
    assert_eq!(format!("{source:?}"), format!("{copied:?}"));
    assert_eq!(
        counts,
        Counts {
            allocations: 1,
            copy_calls: 1,
            copied_elements: 1
        }
    );
}

#[test]
fn checked_handle_clone_zero() {
    let source = [
        Value::Unit,
        Value::Int(7),
        Value::Bool(true),
        Value::Char('x'),
        Value::Byte(3),
        Value::F64(1.5),
        Value::List(1),
        Value::Map(2),
        Value::Pool(3),
        Value::Shared(4),
        Value::Chan(5),
        Value::Fn(6),
        Value::Weak(7),
        Value::Region(8),
        Value::Closure(9),
        Value::Mutex(10),
        Value::TaskScope(11),
        Value::Proc(12),
        Value::Handle {
            index: 13,
            generation: 14,
        },
        Value::Range {
            start: 1,
            end: 3,
            chars: false,
        },
        Value::Moved,
        Value::Uninit,
    ];
    let (copied, counts) = observe(|| source.map(|v| v.clone()));
    assert_eq!(copied.len(), 22);
    assert_eq!(counts, Counts::default());
}

#[test]
fn checked_backing_vector_clone_count() {
    for n in [4, 64, 4096] {
        let source: Vec<_> = (0..n).map(Value::Int).collect();
        let (mut copied, counts) = observe(|| crate::payload_observer::clone_slice(&source));
        assert_eq!(format!("{source:?}"), format!("{copied:?}"));
        copied[0] = Value::Int(7);
        assert!(matches!(source[0], Value::Int(0)));
        assert_eq!(
            counts,
            Counts {
                allocations: 1,
                copy_calls: 1,
                copied_elements: n as u64
            }
        );
    }
}

#[test]
fn checked_map_key_clone_count() {
    let source = super::MapKey::Str("data".into());
    let (copied, counts) = observe(|| source.clone());
    assert_eq!(source, copied);
    assert_eq!(
        counts,
        Counts {
            allocations: 1,
            copy_calls: 1,
            copied_elements: 4
        }
    );
}

#[test]
fn checked_map_key_materialization_count() {
    let source = Value::Str("data".into());
    let (key, counts) = observe(|| super::MapKey::of(&source).unwrap());
    assert_eq!(key, super::MapKey::Str("data".into()));
    assert_eq!(
        counts,
        Counts {
            allocations: 1,
            copy_calls: 1,
            copied_elements: 4
        }
    );
}

#[test]
fn checked_map_key_value_count() {
    let key = super::MapKey::Str("data".into());
    let (value, counts) = observe(|| key.value());
    assert!(matches!(value, Value::Str(ref s) if s == "data"));
    assert_eq!(
        counts,
        Counts {
            allocations: 1,
            copy_calls: 1,
            copied_elements: 4
        }
    );
}

#[test]
fn checked_payload_allocator_records_allocations() {
    let (mut bytes, counts) = observe(|| {
        crate::payload_observer::allocating(|| Vec::<u8>::with_capacity(std::hint::black_box(64)))
    });
    bytes.push(7);
    assert_eq!(std::hint::black_box(&bytes)[0], 7);
    assert_eq!(
        counts,
        Counts {
            allocations: 1,
            ..Counts::default()
        }
    );
}

#[test]
fn checked_payload_allocator_records_reallocations() {
    let mut bytes = Vec::<u8>::with_capacity(1);
    bytes.push(7);
    let (_, counts) = observe(|| {
        crate::payload_observer::allocating(|| bytes.reserve_exact(std::hint::black_box(4096)))
    });
    assert!(bytes.capacity() >= 4097);
    assert_eq!(std::hint::black_box(&bytes)[0], 7);
    assert_eq!(
        counts,
        Counts {
            allocations: 1,
            ..Counts::default()
        }
    );
}

#[test]
fn checked_payload_scopes_restore_nesting() {
    use crate::payload_observer::allocating;
    let (buffers, counts) = observe(|| {
        allocating(|| {
            let a = Vec::<u8>::with_capacity(std::hint::black_box(16));
            let b = allocating(|| Vec::<u8>::with_capacity(std::hint::black_box(32)));
            let c = Vec::<u8>::with_capacity(std::hint::black_box(64));
            (a, b, c)
        })
    });
    assert!(std::hint::black_box(&buffers).2.capacity() >= 64);
    assert_eq!(
        counts,
        Counts {
            allocations: 3,
            ..Counts::default()
        }
    );
}

#[test]
fn checked_host_allocations_are_excluded() {
    let (buffer, counts) = observe(|| Vec::<u8>::with_capacity(std::hint::black_box(4096)));
    assert!(std::hint::black_box(&buffer).capacity() >= 4096);
    assert_eq!(counts, Counts::default());
}

#[test]
fn checked_place_metadata_is_excluded() {
    let mut sources = wolf_span::SourceMap::new();
    let file = sources.intern(std::path::Path::new("metadata.lu"));
    let source = Value::Ref(super::Place {
        frame: 0,
        local: 0,
        path: vec![super::PStep::MapKey {
            key: super::MapKey::Str("metadata".into()),
            span: wolf_span::Span::new(file, 0, 0),
        }],
    });
    let (copied, counts) = observe(|| source.clone());
    assert_eq!(format!("{source:?}"), format!("{copied:?}"));
    assert_eq!(counts, Counts::default());
}

#[test]
fn container_method_scope_refuses_excluded_and_unclassified() {
    use crate::payload_observer::enter_container_method;
    let ((), counts) = observe(|| enter_container_method("list-method", "len"));
    assert_eq!(counts, Counts::default());
    for (category, name, surface) in [
        ("list-method", "par", "list-method:par"),
        ("map-method", "unlisted", "map-method:unclassified"),
    ] {
        let failed =
            std::panic::catch_unwind(|| observe(|| enter_container_method(category, name)))
                .expect_err("an excluded method must not return a usable observation");
        let message = failed.downcast_ref::<String>().map_or("", String::as_str);
        assert!(
            message.contains(&format!("unobserved payload surface {surface}")),
            "wrong refusal for {category}:{name}: {message}"
        );
    }
}
