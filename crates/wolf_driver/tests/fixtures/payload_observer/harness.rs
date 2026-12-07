//! Linked only into the emitted-code observation fixture, never the runtime.
use std::cell::{Cell, RefCell};
use wolf_rt::payload_observer::{Counts, Window};

thread_local! {
    static ACTIVE: RefCell<Option<Window>> = const { RefCell::new(None) };
    static LAST: Cell<Option<Counts>> = const { Cell::new(None) };
}

#[unsafe(no_mangle)]
pub extern "C" fn payload_mark_begin() {
    LAST.with(|slot| slot.set(None));
    ACTIVE.with(|slot| {
        let mut slot = slot.borrow_mut();
        assert!(slot.is_none(), "fixture opened a nested interval");
        *slot = Some(Window::start());
    });
}

#[unsafe(no_mangle)]
pub extern "C" fn payload_mark_end() {
    let counts = ACTIVE.with(|slot| {
        slot.borrow_mut()
            .take()
            .expect("fixture closes an active interval")
            .finish()
    });
    LAST.with(|slot| slot.set(Some(counts)));
}

unsafe extern "C" {
    fn payload_case(n: i64, repeats: i64, copying: bool) -> i64;
}

#[unsafe(no_mangle)]
pub extern "C" fn payload_harness() -> i32 {
    for n in [4, 64, 4096] {
        for repeats in [1, 128] {
            for copying in [false, true] {
                // SAFETY: the fixture has this exported C signature; n/repeats
                // are positive and small enough for every source operation.
                let got = unsafe { payload_case(n, repeats, copying) };
                let expected = repeats * (n * (n - 1) / 2 + if copying { 7 } else { 0 });
                if got != expected {
                    eprintln!(
                        "FAIL emitted_payload_values n={n} repeats={repeats} copy={copying}: got {got}, expected {expected}"
                    );
                    return 1;
                }
                let counts = LAST.with(Cell::take).expect("both markers executed");
                let wanted = if copying {
                    Counts {
                        allocations: 2,
                        copy_calls: 1,
                        copied_elements: n as u64,
                    }
                } else {
                    Counts::default()
                };
                let row = if copying {
                    "emitted_payload_copy_control"
                } else {
                    "emitted_payload_read_zero"
                };
                if counts != wanted {
                    eprintln!(
                        "FAIL {row} n={n} repeats={repeats}: got {counts:?}, expected {wanted:?}"
                    );
                    return 1;
                }
                println!("PASS {row} n={n} repeats={repeats} counts={counts:?}");
            }
        }
    }
    0
}
