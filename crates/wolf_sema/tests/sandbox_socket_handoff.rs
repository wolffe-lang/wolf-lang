//! `[os.proc.adopt.stream]`, `[os.net.pair]`: the comptime sandbox
//! category of the two calls, which is also the capability a package is
//! charged for reaching them, and their signatures.

use wolf_sema::ctfe::SandboxCategory;
use wolf_sema::ctfe::intrinsics::{host_stub, pure_builtin};

#[test]
fn each_socket_handoff_builtin_is_net() {
    for (name, cat) in [
        ("net_adopt_stream", SandboxCategory::Net),
        ("net_pair", SandboxCategory::Net),
        // The neighbours they join, unchanged.
        ("net_adopt_listener", SandboxCategory::Net),
        ("fs_adopt", SandboxCategory::Fs),
        ("os_spawn_fds", SandboxCategory::Exec),
    ] {
        assert_eq!(host_stub(name), Some(cat), "{name}");
        assert!(!pure_builtin(name), "{name} is not on the pure shelf");
    }
}

/// Each is a host builtin with a signature of its arity: the table the
/// spec's host-table block is rendered from knows it.
#[test]
fn each_socket_handoff_builtin_has_a_signature() {
    let mut table = wolf_sema::TypeTable::new();
    for (name, arity) in [("net_adopt_stream", 1), ("net_pair", 0)] {
        let (params, _) = wolf_sema::check::host_builtin_sig(&mut table, name)
            .unwrap_or_else(|| panic!("{name} has a signature"));
        assert_eq!(params.len(), arity, "{name}");
    }
}
