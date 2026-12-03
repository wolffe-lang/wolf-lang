//! The streamed filesystem surface belongs to fs on every capability and
//! comptime boundary. Prediction: all six signatures resolve with their exact
//! arity, and no new operation becomes pure or reaches comptime host state.

use wolf_sema::ctfe::SandboxCategory;
use wolf_sema::ctfe::intrinsics::{host_stub, pure_builtin};

const BUILTINS: [(&str, usize); 6] = [
    ("fs_dir_stream_open", 1),
    ("fs_dir_stream_next", 1),
    ("fs_dir_stream_close", 1),
    ("fs_set_times_fd", 5),
    ("fs_open_regular", 9),
    ("fs_rename_noreplace", 2),
];

#[test]
fn new_filesystem_capability_refusal() {
    for (name, _) in BUILTINS {
        assert_eq!(
            host_stub(name),
            Some(SandboxCategory::Fs),
            "FAIL new-filesystem-capability-refusal {name}"
        );
        assert!(
            !pure_builtin(name),
            "FAIL new-filesystem-comptime-refusal {name}"
        );
    }
}

#[test]
fn new_filesystem_symbol_and_prelude_census() {
    let mut table = wolf_sema::TypeTable::new();
    for (name, arity) in BUILTINS {
        let (params, _) = wolf_sema::check::host_builtin_sig(&mut table, name)
            .unwrap_or_else(|| panic!("FAIL new-filesystem-symbol-and-prelude-census {name}"));
        assert_eq!(
            params.len(),
            arity,
            "FAIL new-filesystem-symbol-and-prelude-census {name}"
        );
    }
}
