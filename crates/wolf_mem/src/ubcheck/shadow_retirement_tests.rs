//! #1577: inspect shadow backing after its lifetime ends, before Machine drops.

use wolf_sema::{AliasTable, MemoryLoader, resolve_package_with, typecheck_package_with};

use super::{Allocation, BudgetKind, DeadReason, DynRegion, Machine, PtrVal, Stop, UbRow, Value};

pub(super) fn with_machine(src: &str, check: impl FnOnce(&mut Machine<'_>)) {
    let mut loader = MemoryLoader::new("row");
    loader.add_file(&[], "main.lu", src);
    let resolved =
        resolve_package_with(&mut loader, &AliasTable::default(), true).expect("root loads");
    let checked = typecheck_package_with(&resolved.package, true);
    let mut machine = Machine::new(&resolved.package, &checked);
    check(&mut machine);
}

fn enter(m: &mut Machine<'_>) -> Result<Value, Stop> {
    let main = m.find_entry("main").expect("the row has a main");
    m.call_body(main, Vec::new())
}

#[test]
fn shadow_region_retirement_releases_payload_and_init_capacity() {
    with_machine(
        include_str!("../../../../corpus/memory/region_copyout_raw_ub.lu"),
        |m| {
            let root_span = m.regions[0].span;
            let root = m
                .region_backing(0, root_span)
                .expect("live root shadow block");
            let Err(Stop::Ub(finding)) = enter(m) else {
                panic!("the escaped pointer must still report use after region teardown");
            };
            assert_eq!(finding.row, UbRow::P4);
            let (id, dead) = m
                .allocs
                .iter()
                .enumerate()
                .find(|(_, a)| {
                    a.dead == Some(DeadReason::RegionFreed)
                        && a.owner()
                            .is_some_and(|rid| m.regions[rid].span == finding.tag_span)
                })
                .expect("the scratch region's shadow record survives");
            let owner = dead.owner().expect("Wolf-owned backing");
            assert_eq!(finding.tag_span, m.regions[owner].span);
            assert!(!m.regions[owner].live);
            let past_end = PtrVal {
                alloc: Some(id),
                offset: i64::try_from(dead.size).expect("small shadow block"),
                tag: 0,
                addr: Allocation::base_addr(id) + dead.size,
            };
            let capacities = (dead.bytes.capacity(), dead.init.capacity());
            let live = &m.allocs[root.alloc.expect("real allocation")];
            assert!(live.live && live.bytes.capacity() > 0 && live.init.capacity() > 0);
            let Err(Stop::Ub(finding)) =
                m.mem_access(past_end, 1, false, finding.span, "out-of-bounds control")
            else {
                panic!("the same dead allocation still rejects an out-of-bounds read");
            };
            assert_eq!(finding.row, UbRow::P3, "bounds precede region death");
            assert_eq!(
                capacities,
                (0, 0),
                "retired Wolf backing still owns capacity"
            );
        },
    );
}

#[test]
fn shadow_c_retirement_keeps_c_backing_through_region_end_until_free() {
    with_machine(
        include_str!("../../../../corpus/memory/c_block_outlives_region.lu"),
        |m| {
            assert!(matches!(enter(m), Ok(Value::Unit)));
            assert_eq!(m.stdout.as_slice(), b"0 7\n", "C bytes survived region end");
            let c = m
                .allocs
                .iter()
                .find(|a| a.dead == Some(DeadReason::CFree))
                .expect("successful c.free records its own reason");
            assert!(c.owner().is_none());
            assert!(
                !m.regions[c.region].live,
                "the allocation region already ended"
            );
            assert_eq!(
                (c.bytes.capacity(), c.init.capacity()),
                (0, 0),
                "retired C backing still owns capacity"
            );
        },
    );
}

#[test]
fn shadow_c_use_after_free_keeps_p1_and_its_origin() {
    with_machine(
        include_str!("../../../../corpus/memory/c_block_read_after_free.lu"),
        |m| {
            let Err(Stop::Ub(finding)) = enter(m) else {
                panic!("reading freed C bytes must still be UB");
            };
            assert_eq!(finding.row, UbRow::P1);
            assert!(finding.message.contains("freed by `c.free`"));
            let c = m
                .allocs
                .iter()
                .find(|a| a.dead == Some(DeadReason::CFree))
                .expect("C tombstone");
            assert_eq!(finding.tag_span, c.tags[0].origin);
        },
    );
}

#[test]
fn shadow_free_does_not_refund_the_public_cumulative_limit() {
    with_machine(
        r#"import c "stdlib.h"
fn main() {
    // # Safety: both frees use their original live allocation base.
    unsafe {
        let p = c.calloc(16, 1) as *u8
        c.free(p)
        let q = c.calloc(16, 1) as *u8
        c.free(q)
    }
}
"#,
        |m| {
            m.budget.mem_bytes = Some(16);
            let Err(Stop::Budget(stop)) = enter(m) else {
                panic!("the second allocation must exceed the unchanged public budget");
            };
            assert_eq!(stop.kind, BudgetKind::Allocation);
            assert_eq!(stop.allocation_bytes_used, 16);
            assert_eq!(stop.limits.mem_bytes, Some(16));
            assert_eq!(stop.requested_bytes, Some(16));
            assert_eq!(
                m.allocs.len(),
                1,
                "the denied allocation never materialized"
            );
        },
    );
}

#[test]
fn shadow_frozen_region_keeps_its_backing_and_read_permissions() {
    with_machine("fn main() {}", |m| {
        let span = m.regions[0].span;
        let rid = m.regions.len();
        m.regions.push(DynRegion {
            live: true,
            frozen: false,
            backing: None,
            span,
            charged: 0,
            cap: None,
        });
        let ptr = m
            .region_backing(rid, span)
            .expect("allocate region backing");
        m.freeze_region(rid);
        m.end_unowned_region(&Value::Region(rid));
        let backing = &m.allocs[ptr.alloc.expect("real allocation")];
        assert!(backing.live && backing.bytes.capacity() > 0 && backing.init.capacity() > 0);
        assert!(m.mem_access(ptr, 1, false, span, "frozen read").is_ok());
        let Err(Stop::Ub(finding)) = m.mem_access(ptr, 1, true, span, "frozen write") else {
            panic!("the frozen allocation is not writable");
        };
        assert_eq!(finding.row, UbRow::P2);
    });
}
