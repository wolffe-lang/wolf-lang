//! wolf-lang#1377 (`[mem.list.copy-within]`): the runtime's range copy,
//! `__wolf_rt_list32_copy_block`, against a model.
//!
//! Every element size compiled code hands it (1, 2, 3, 4, 8, 16, 24 and
//! 40 bytes, so odd strides and the 24-byte terminal cell among them),
//! every list length up to 12, every source range `lo..hi` inside the
//! list and every destination `to` the domain admits: the list after the
//! call is the model's (a copy through a temporary), byte for byte, and
//! its length is unchanged. Then every call outside the domain, the
//! extremes of `i64` among them: the list is unchanged, byte for byte,
//! and so is the spare capacity past its end. The domain is lowering's to
//! trap on; the runtime's own refusal is what makes a direct call safe.

use wolf_rt::list::{
    __wolf_rt_list_len, __wolf_rt_list32_copy_block, __wolf_rt_list32_new, __wolf_rt_list32_push,
    __wolf_rt_list32_read, __wolf_rt_list32_reserve,
};

const SIZES: [i64; 8] = [1, 2, 3, 4, 8, 16, 24, 40];

/// A list of `n` elements of `elem` bytes, element `i`'s byte `j` being
/// `(i * 41 + j * 7 + 1) % 251`, so no two elements of one list agree.
fn list(n: i64, elem: i64) -> i64 {
    let xs = __wolf_rt_list32_new(elem);
    for i in 0..n {
        let bytes: Vec<u8> = (0..elem)
            .map(|j| ((i * 41 + j * 7 + 1) % 251) as u8)
            .collect();
        // SAFETY: `xs` has `elem`-byte elements and `bytes` holds `elem`.
        unsafe { __wolf_rt_list32_push(xs, elem, bytes.as_ptr() as i64) };
    }
    xs
}

/// Every element of `xs`, read back through the runtime.
fn elements(xs: i64, elem: i64) -> Vec<Vec<u8>> {
    // SAFETY: helpers only receive live lists.
    let n = unsafe { __wolf_rt_list_len(xs) };
    (0..n)
        .map(|i| {
            let mut out = vec![0u8; elem as usize];
            // SAFETY: `i < len` and `out` holds `elem` bytes.
            assert_eq!(
                unsafe { __wolf_rt_list32_read(xs, i, elem, out.as_mut_ptr() as i64) },
                1
            );
            out
        })
        .collect()
}

/// The model: a copy through a temporary list.
fn model(mut xs: Vec<Vec<u8>>, lo: usize, hi: usize, to: usize) -> Vec<Vec<u8>> {
    let tmp: Vec<Vec<u8>> = xs[lo..hi].to_vec();
    for (k, v) in tmp.into_iter().enumerate() {
        xs[to + k] = v;
    }
    xs
}

#[test]
fn every_range_and_destination_in_the_domain_matches_the_model() {
    let mut calls = 0u64;
    for elem in SIZES {
        for len in 0..=12i64 {
            for lo in 0..=len {
                for hi in lo..=len {
                    for to in 0..=(len - (hi - lo)) {
                        let xs = list(len, elem);
                        let want = model(elements(xs, elem), lo as usize, hi as usize, to as usize);
                        // SAFETY: `xs` is a live list of `elem`-byte elements.
                        unsafe { __wolf_rt_list32_copy_block(xs, lo, hi, to, elem) };
                        assert_eq!(
                            elements(xs, elem),
                            want,
                            "elem {elem}, len {len}: {lo}..{hi} to {to}"
                        );
                        // SAFETY: as above.
                        assert_eq!(unsafe { __wolf_rt_list_len(xs) }, len);
                        calls += 1;
                    }
                }
            }
        }
    }
    assert!(calls > 10_000, "the sweep ran ({calls} calls)");
}

#[test]
fn a_call_outside_the_domain_changes_nothing() {
    let len = 10i64;
    let bad: [(i64, i64, i64); 12] = [
        (0, 11, 0),
        (11, 11, 0),
        (5, 3, 0),
        (-1, 2, 0),
        (0, 2, -1),
        (0, 3, 8),
        (0, 0, 11),
        (0, 10, 1),
        (i64::MIN, 2, 0),
        (0, i64::MAX, 0),
        (0, 2, i64::MAX),
        (0, 2, i64::MIN),
    ];
    for elem in SIZES {
        for (lo, hi, to) in bad {
            let xs = list(len, elem);
            // Spare capacity past the end, holding a known pattern: a
            // write past `len` would show in it.
            // SAFETY: `xs` is a live list of `elem`-byte elements.
            unsafe { __wolf_rt_list32_reserve(xs, 2 * len, elem) };
            let guard = vec![0xA5u8; elem as usize];
            for _ in 0..len {
                // SAFETY: as above.
                unsafe { __wolf_rt_list32_push(xs, elem, guard.as_ptr() as i64) };
            }
            let full = elements(xs, elem);
            // Back to `len` elements; the guards stay in the buffer.
            for _ in 0..len {
                let mut out = vec![0u8; elem as usize];
                // SAFETY: `out` holds `elem` bytes.
                unsafe { wolf_rt::list::__wolf_rt_list32_pop(xs, elem, out.as_mut_ptr() as i64) };
            }
            // SAFETY: as above.
            unsafe { __wolf_rt_list32_copy_block(xs, lo, hi, to, elem) };
            assert_eq!(
                elements(xs, elem),
                full[..len as usize].to_vec(),
                "elem {elem}: {lo}..{hi} to {to} changed the list"
            );
            // The spare slots past `len` are read through the buffer
            // itself. SAFETY: the header's first word is the buffer
            // pointer (`wolf_rt::list::DEBUG_LAYOUT`), and the buffer
            // holds `2 * len` elements, the last `len` of them the guards
            // `pop` left in place.
            assert_eq!(wolf_rt::list::DEBUG_LAYOUT.fields[0].name, "data");
            assert_eq!(wolf_rt::list::DEBUG_LAYOUT.fields[0].offset, 0);
            let data = unsafe { *(xs as *const *const u8) };
            let spare = unsafe {
                std::slice::from_raw_parts(data.add((len * elem) as usize), (len * elem) as usize)
            };
            assert!(
                spare.iter().all(|b| *b == 0xA5),
                "elem {elem}: {lo}..{hi} to {to} wrote past the end"
            );
        }
    }
}
