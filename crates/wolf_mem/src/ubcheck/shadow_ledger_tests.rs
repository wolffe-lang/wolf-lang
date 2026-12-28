//! #1577 private ledger: compare the accounted change with the owning Vecs.
//!
//! Use deltas so the fixed root bootstrap need not be priced as guest work.

use std::mem::size_of;

use super::shadow_retirement_tests::with_machine;
use super::{Allocation, DynRegion, Machine, Tag, Value};

// Only this test seam sets a ceiling; the public budget still uses its
// existing cumulative counter, not the shadow ledger.
fn observed(m: &Machine<'_>) -> u64 {
    m.shadow.occupied()
}

fn set_ceiling(m: &mut Machine<'_>, bytes: u64) {
    m.shadow.set_ceiling(bytes);
}

fn slots<T>(capacity: usize) -> u64 {
    u64::try_from(capacity * size_of::<T>()).expect("small witness capacity")
}

fn owned(m: &Machine<'_>) -> u64 {
    slots::<Allocation>(m.allocs.capacity())
        + slots::<DynRegion>(m.regions.capacity())
        + m.allocs
            .iter()
            .map(|a| {
                slots::<u8>(a.bytes.capacity())
                    + slots::<bool>(a.init.capacity())
                    + slots::<Tag>(a.tags.capacity())
            })
            .sum::<u64>()
}

fn snapshot(m: &Machine<'_>) -> (u64, u64) {
    (observed(m), owned(m))
}

fn assert_delta(m: &Machine<'_>, before: (u64, u64), why: &str) {
    assert_eq!(
        i128::from(observed(m)) - i128::from(before.0),
        i128::from(owned(m)) - i128::from(before.1),
        "{why}"
    );
}

#[test]
fn shadow_ledger_accounts_for_payload_init_and_slots() {
    with_machine("fn main() {}", |m| {
        let before = snapshot(m);
        let span = m.regions[0].span;
        m.new_alloc(16, 0, false, true, false, span)
            .expect("small Wolf allocation");
        assert_delta(m, before, "payload, init and slot capacity must count");
    });
}

#[test]
fn shadow_ledger_refunds_only_released_wolf_buffers() {
    with_machine("fn main() {}", |m| {
        let span = m.regions[0].span;
        let region = m.new_region(span, None).expect("small region");
        let wolf = m
            .new_alloc(16, region, false, true, false, span)
            .expect("small Wolf allocation");
        let c = m
            .new_alloc(16, region, true, true, true, span)
            .expect("small C allocation");
        let before = snapshot(m);
        assert_eq!(m.regions[region].charged, 16);
        m.free_region(region);
        assert!(!m.allocs[wolf].live && m.allocs[c].live);
        assert!(m.allocs[c].bytes.capacity() >= 16);
        assert!(!m.allocs[wolf].tags.is_empty());
        assert_eq!(m.regions[region].charged, 16, "keep the regional ledger");
        assert!(owned(m) < before.1);
        assert_delta(
            m,
            before,
            "refund the Wolf buffers, not the C or tag backing",
        );
    });
}

#[test]
fn shadow_ledger_refunds_c_buffers_only_at_c_free() {
    with_machine(
        r#"import c "stdlib.h"
fn hold() -> u64 {
    var kept: u64 = 0
    region turn {
        // # Safety: keep the address of the C allocation to free later.
        kept = unsafe { c.calloc(512, 1) as u64 }
    }
    kept
}
fn drop_block(kept: u64) {
    // # Safety: kept is the live C allocation returned by hold.
    unsafe { c.free(kept as *u8) }
}
fn main() {}
"#,
        |m| {
            let hold = m.find_entry("hold").expect("hold entry");
            let releaser = m.find_entry("drop_block").expect("release entry");
            let held = m.call_body(hold, Vec::new()).expect("allocate C block");
            assert_eq!(m.allocs.len(), 1);
            assert!(m.allocs[0].live && !m.regions[m.allocs[0].region].live);
            let before = snapshot(m);
            let freed = m.call_body(releaser, vec![held]).expect("free C block");
            assert!(matches!(freed, Value::Unit));
            assert!(!m.allocs[0].live && m.allocs[0].bytes.capacity() == 0);
            assert!(owned(m) < before.1);
            assert_delta(m, before, "refund C backing only when c.free retires it");
        },
    );
}

#[test]
fn shadow_ledger_charges_empty_region_metadata() {
    with_machine(
        "fn main() {\n    var i = 0\n    while i < 32 {\n        region r {}\n        i += 1\n    }\n}",
        |m| {
            let before = snapshot(m);
            let main = m.find_entry("main").expect("main entry");
            m.call_body(main, Vec::new()).expect("empty regions");
            assert_eq!(m.regions.len(), 33);
            assert!(m.allocs.is_empty());
            assert!(owned(m) > before.1);
            assert_delta(
                m,
                before,
                "zero-payload region records still occupy capacity",
            );
        },
    );
}

#[test]
fn shadow_ledger_charges_exposure_tag_growth() {
    with_machine("fn main() {}", |m| {
        let span = m.regions[0].span;
        let a = m
            .new_alloc(16, 0, true, true, true, span)
            .expect("small C allocation");
        let before = snapshot(m);
        for _ in 0..32 {
            m.resolve_exposed(Allocation::base_addr(a), span)
                .expect("create exposure tag");
        }
        assert_eq!(m.allocs[a].tags.len(), 33);
        assert!(owned(m) > before.1);
        assert_delta(
            m,
            before,
            "retained exposure tags increase occupied backing",
        );
    });
}

#[test]
fn shadow_ledger_denies_backing_when_nominal_size_fits() {
    with_machine("fn main() {}", |m| {
        let before = snapshot(m);
        let span = m.regions[0].span;
        set_ceiling(m, before.0 + 1);
        assert!(
            m.new_alloc(1, 0, true, true, true, span).is_err(),
            "one nominal byte is not a one-byte backing reservation"
        );
        assert_eq!(snapshot(m), before, "refusal must not change occupancy");
        assert_eq!(m.mem_used, 0, "the public guard was not charged");
        assert!(m.allocs.is_empty(), "no partially published record");
        assert!(m.new_alloc(1, 0, false, true, false, span).is_err());
        assert_eq!(m.regions[0].charged, 0, "the region was not charged");
        assert_eq!(m.mem_used, 0);
        assert_eq!(snapshot(m), before);
    });
}

#[test]
fn shadow_ledger_admits_exact_backing_capacity() {
    let mut request = 0;
    with_machine("fn main() {}", |m| {
        let before = owned(m);
        let span = m.regions[0].span;
        m.new_alloc(1, 0, true, true, true, span)
            .expect("measure one small allocation");
        request = owned(m) - before;
        assert!(request > 1);
    });
    with_machine("fn main() {}", |m| {
        let before = snapshot(m);
        let span = m.regions[0].span;
        set_ceiling(m, before.0 + request);
        m.new_alloc(1, 0, true, true, true, span)
            .expect("the exact backing capacity fits");
        assert_eq!(owned(m) - before.1, request);
    });
}
