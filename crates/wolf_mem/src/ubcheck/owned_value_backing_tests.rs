//! #1577: distinguish sharing, separate owned backing, and real retirement.

use std::mem::size_of;

use super::shadow_retirement_tests::with_machine;
use super::{BudgetKind, Machine, Stop, Value};

const TEXT: &str = r#"
fn make(n: int) -> str { "wolf-{n}" }
fn main() {}
"#;

// These witnesses do not grow the shadow tables. The test-only ceiling
// reserves its remaining headroom for the value backing being exercised.
fn occupied(m: &Machine<'_>) -> u64 {
    m.shadow.occupied() + m.owned_backing.occupied()
}

fn set_ceiling(m: &mut Machine<'_>, bytes: u64) {
    m.owned_backing.set_ceiling(bytes - m.shadow.occupied());
}

fn run(m: &mut Machine<'_>, name: &str, args: Vec<Value>) -> Result<Value, Stop> {
    m.call_body(m.find_entry(name).expect("test entry"), args)
}

fn text(value: &Value) -> &str {
    let Value::Str(s) = value else {
        panic!("expected checked text, got {value:?}");
    };
    s.as_str()
}

#[test]
fn a_language_text_copy_shares_backing() {
    with_machine(
        r#"
fn pair(n: int) -> (str, str) {
    let value = "wolf-{n}"
    (value, value)
}
fn main() {}
"#,
        |m| {
            let pair = run(m, "pair", vec![Value::Int(7)]).expect("build text pair");
            let Value::Struct { fields } = &pair else {
                panic!("expected a pair");
            };
            let left = text(&fields[0].1);
            let right = text(&fields[1].1);
            assert_eq!((left, right), ("wolf-7", "wolf-7"));
            assert_eq!(left.as_ptr(), right.as_ptr(), "text aliases share backing");
        },
    );
}

#[test]
fn a_text_slice_points_into_the_retained_text() {
    with_machine(
        r#"
fn pair(n: int) -> (str, str) {
    let whole = "abcdef-{n}"
    let view = whole[2..5]
    (whole, view)
}
fn main() {}
"#,
        |m| {
            let pair = run(m, "pair", vec![Value::Int(7)]).expect("build text and view");
            let Value::Struct { fields } = &pair else {
                panic!("expected a pair");
            };
            let whole = text(&fields[0].1);
            let view = text(&fields[1].1);
            assert_eq!((whole, view), ("abcdef-7", "cde"));
            assert_eq!(
                view.as_ptr(),
                whole.as_ptr().wrapping_add(2),
                "slicing keeps a view of the original backing"
            );
        },
    );
}

#[test]
fn a_shared_text_charge_lives_until_its_last_owner() {
    with_machine(TEXT, |m| {
        let before = occupied(m);
        let first = run(m, "make", vec![Value::Int(7)]).expect("make text");
        assert_eq!(text(&first), "wolf-7");
        let held = occupied(m);
        assert!(held >= before + 6, "owned text must charge backing");
        let alias = first.clone();
        assert_eq!(occupied(m), held, "a shared owner adds no second backing");
        drop(first);
        assert_eq!(text(&alias), "wolf-7");
        assert_eq!(occupied(m), held, "the alias keeps the backing live");
        drop(alias);
        assert_eq!(occupied(m), before, "the last owner retires its backing");
    });
}

#[test]
fn separately_built_text_is_charged_for_each_backing() {
    with_machine(TEXT, |m| {
        let before = occupied(m);
        let a = run(m, "make", vec![Value::Int(7)]).expect("make first text");
        let one = occupied(m);
        let b = run(m, "make", vec![Value::Int(8)]).expect("make second text");
        assert_eq!((text(&a), text(&b)), ("wolf-7", "wolf-8"));
        assert_ne!(text(&a).as_ptr(), text(&b).as_ptr());
        let two = occupied(m);
        assert!(
            one > before && two > one,
            "distinct text backings both count"
        );
        assert_eq!(two - one, one - before, "equal layouts cost equally");
        drop(a);
        assert_eq!(occupied(m), one);
        drop(b);
        assert_eq!(occupied(m), before);
    });
}

#[test]
fn aggregate_slots_count_until_the_aggregate_is_dropped() {
    with_machine(
        "fn make() -> (int, int, int) { (10, 20, 30) }\nfn main() {}",
        |m| {
            let before = occupied(m);
            let tuple = run(m, "make", Vec::new()).expect("build tuple");
            let Value::Struct { fields } = &tuple else {
                panic!("expected a tuple");
            };
            assert!(matches!(fields[0].1, Value::Int(10)));
            assert!(matches!(fields[1].1, Value::Int(20)));
            assert!(matches!(fields[2].1, Value::Int(30)));
            let slots = u64::try_from(fields.capacity() * size_of::<Value>()).unwrap();
            assert!(slots > 0);
            assert!(
                occupied(m) >= before + slots,
                "the live aggregate must charge its owned slots"
            );
            drop(tuple);
            assert_eq!(occupied(m), before);
        },
    );
}

const EXPANSION: &str = r#"
fn make() -> str {
    let source = "aaaaaaaaaaaaaaaa"
    source.replace("a", "0123456789abcdef0123456789abcdef")
}
fn main() {}
"#;

#[test]
fn expanding_text_is_refused_when_the_backing_does_not_fit() {
    with_machine(EXPANSION, |m| {
        let before = occupied(m);
        set_ceiling(m, before + 384);
        let answer = run(m, "make", Vec::new());
        let Err(Stop::Refuse(why)) = answer else {
            panic!("replace must refuse a result that cannot fit the private backing ceiling");
        };
        assert!(why.construct.contains("test ceiling exhausted"));
        let at = EXPANSION.find("source.replace").expect("replace location");
        assert_eq!(why.span.lo as usize, at, "refuse at the growing expression");
        assert_eq!(occupied(m), before, "no reservation survives refusal");
    });
}

#[test]
fn expanding_text_runs_with_room_for_its_backing() {
    with_machine(EXPANSION, |m| {
        let before = occupied(m);
        set_ceiling(m, before + 4096);
        let value = run(m, "make", Vec::new()).expect("roomy expansion");
        assert_eq!(text(&value), "0123456789abcdef".repeat(32));
    });
}

#[test]
fn consuming_a_byte_view_does_not_mint_a_list() {
    with_machine(
        r#"
fn first(n: int) -> int {
    let s = "wolf-{n}"
    s.bytes()[0] as int
}
fn main() {}
"#,
        |m| {
            let before = occupied(m);
            let count = m.lists.len();
            assert!(matches!(
                run(m, "first", vec![Value::Int(7)]),
                Ok(Value::Int(119))
            ));
            assert_eq!(m.lists.len(), count);
            assert_eq!(occupied(m), before);
        },
    );
}

#[test]
fn the_public_cumulative_guard_still_refuses_text() {
    with_machine(TEXT, |m| {
        m.budget.mem_bytes = Some(0);
        let Err(Stop::Budget(stop)) = run(m, "make", vec![Value::Int(7)]) else {
            panic!("expected the unchanged public budget refusal");
        };
        assert_eq!(stop.kind, BudgetKind::Allocation);
        assert_eq!(stop.limits.mem_bytes, Some(0));
        assert_eq!(stop.allocation_bytes_used, 0);
        assert_eq!(stop.requested_bytes, Some(6));
    });
}

#[cfg(feature = "payload-observe")]
#[test]
fn sharing_text_does_not_copy_bytes_in_the_payload_observer() {
    with_machine(TEXT, |m| {
        let value = run(m, "make", vec![Value::Int(7)]).expect("make text");
        let (alias, counts) = crate::payload_observer::observe(|| value.clone());
        assert_eq!(text(&alias), text(&value));
        assert_eq!(counts.allocations, 0, "sharing text allocates no backing");
        assert_eq!(counts.copied_elements, 0, "sharing text copies no bytes");
    });
}
