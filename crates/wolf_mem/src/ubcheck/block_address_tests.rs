//! Where the machine puts a block, and how it finds one by address
//! (wolf-lang#1524).

use super::shadow_retirement_tests::with_machine;
use super::{DeadReason, Machine, Stop, UbRow};

/// Sizes on both sides of every edge of the 65,536-byte alignment.
const SIZES: [u64; 12] = [
    0, 1, 16, 65_533, 65_534, 65_535, 65_536, 65_537, 131_070, 131_072, 200_000, 4_320_000,
];

fn block(m: &mut Machine<'_>, size: u64) -> usize {
    let span = m.regions[0].span;
    m.new_alloc(size, 0, true, true, true, span)
        .expect("a block that fits")
}

/// The block at `addr` and the offset in it.
fn at(m: &mut Machine<'_>, addr: u64) -> Option<(usize, i64)> {
    let span = m.regions[0].span;
    let p = m.resolve_exposed(addr, span).expect("a lookup");
    assert_eq!(p.addr, addr, "the pointer keeps its address");
    p.alloc.map(|id| (id, p.offset))
}

#[test]
fn each_block_starts_at_the_first_aligned_address_past_a_gap() {
    with_machine("fn main() {}", |m| {
        let mut free = 1_u64;
        for size in SIZES.into_iter().chain(SIZES.into_iter().rev()) {
            let id = block(m, size);
            let base = m.allocs[id].base;
            assert_eq!(base, free.next_multiple_of(65_536), "{size}");
            // One address for the end, and at least one that is nobody's.
            free = base + size + 2;
        }
    });
}

#[test]
fn an_address_is_found_in_its_own_block_only() {
    with_machine("fn main() {}", |m| {
        for size in SIZES {
            block(m, size);
        }
        assert_eq!(at(m, 0), None);
        assert_eq!(at(m, 65_535), None);
        for (id, size) in SIZES.into_iter().enumerate() {
            let base = m.allocs[id].base;
            for offset in [0, size / 2, size.saturating_sub(1), size] {
                let want = Some((id, offset as i64));
                assert_eq!(at(m, base + offset), want, "{offset} of {size}");
            }
            assert_eq!(at(m, base + size + 1), None, "the gap after {size}");
            assert_eq!(at(m, base - 1), None, "the gap before {size}");
        }
        assert_eq!(at(m, u64::MAX), None);
    });
}

#[test]
fn a_freed_blocks_addresses_stay_its_own() {
    with_machine("fn main() {}", |m| {
        let first = block(m, 200_000);
        let base = m.allocs[first].base;
        m.allocs[first].retire(DeadReason::CFree);
        let second = block(m, 200_000);
        assert!(m.allocs[second].base > base + 200_001, "never reused");
        for offset in [0, 65_536, 199_999, 200_000] {
            assert_eq!(at(m, base + offset), None, "{offset}");
        }
    });
}

#[test]
fn a_lookup_among_4096_blocks_reads_at_most_13() {
    with_machine("fn main() {}", |m| {
        for _ in 0..4096 {
            block(m, 16);
        }
        let mut most = 0;
        for id in 0..4096 {
            let addr = m.allocs[id].base + 1;
            m.address_probes = 0;
            assert_eq!(at(m, addr), Some((id, 1)));
            most = most.max(m.address_probes);
        }
        assert!((1..=13).contains(&most), "{most} blocks read");
        // Nobody's addresses: before the first block, in a gap, after the last.
        let last = m.allocs[4095].base;
        for addr in [1, m.allocs[2047].base + 18, last + 18, u64::MAX] {
            m.address_probes = 0;
            assert_eq!(at(m, addr), None);
            assert!(m.address_probes <= 13, "{} for none", m.address_probes);
        }
    });
}

#[test]
fn only_the_end_of_the_address_space_refuses_a_block() {
    with_machine("fn main() {}", |m| {
        let span = m.regions[0].span;
        let first = block(m, 16);
        m.allocs[first].base = 0xffff_ffff_fffe_0000;
        for size in [65_536, 200_000] {
            let before = (m.shadow.occupied(), m.mem_used, m.regions[0].charged);
            let Err(Stop::Refuse(why)) = m.new_alloc(size, 0, false, true, false, span) else {
                panic!("{size} bytes do not fit below the last address");
            };
            assert_eq!(why.construct, "checked address space is exhausted");
            let after = (m.shadow.occupied(), m.mem_used, m.regions[0].charged);
            assert_eq!(after, before, "a refusal records nothing");
            assert_eq!(m.allocs.len(), 1);
        }
        // The end of this one is the last address there is.
        let last = block(m, 65_535);
        assert_eq!(m.allocs[last].base, 0xffff_ffff_ffff_0000);
        assert_eq!(at(m, u64::MAX), Some((last, 65_535)));
        let p = m.resolve_exposed(u64::MAX, span).expect("a lookup");
        let Err(Stop::Ub(finding)) = m.mem_access(p, 1, false, span, "a read") else {
            panic!("the end of a block is not readable");
        };
        assert_eq!(finding.row, UbRow::P3);
        assert!(m.new_alloc(0, 0, true, true, true, span).is_err());
        assert_eq!(m.allocs.len(), 2);
    });
}
