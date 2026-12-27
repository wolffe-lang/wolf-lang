//! `[os.clock.cpu]`: the comptime sandbox category of the three readings of
//! processor time, and their signatures. The category is the Clock, which a
//! manifest charges nothing for.

use wolf_sema::ctfe::SandboxCategory;
use wolf_sema::ctfe::intrinsics::{host_stub, pure_builtin};

const NAMES: [&str; 3] = ["os_cpu_self", "os_cpu_children", "os_cpu_thread"];

#[test]
fn each_reading_is_the_clock() {
    for name in NAMES {
        assert_eq!(host_stub(name), Some(SandboxCategory::Clock), "{name}");
        assert!(!pure_builtin(name), "{name} is not on the pure shelf");
    }
}

#[test]
fn each_reading_takes_nothing() {
    let mut table = wolf_sema::TypeTable::new();
    for name in NAMES {
        let (params, _) = wolf_sema::check::host_builtin_sig(&mut table, name)
            .unwrap_or_else(|| panic!("{name} has a signature"));
        assert!(params.is_empty(), "{name}");
    }
}
