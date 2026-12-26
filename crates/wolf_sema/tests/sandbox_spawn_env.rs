//! wolf-lang#863 (`[os.proc.env]`): `os_spawn_env` is a spawn, so compile
//! time refuses it as `exec`, which is also the capability a package is
//! charged for it: giving a child a variable reads and writes nothing of
//! this program's own environment, so `env` is not charged.

use wolf_sema::ctfe::SandboxCategory;
use wolf_sema::ctfe::intrinsics::{host_stub, pure_builtin};

#[test]
fn a_spawn_with_an_environment_is_process_control() {
    assert_eq!(host_stub("os_spawn_env"), Some(SandboxCategory::Exec));
    assert!(!pure_builtin("os_spawn_env"));
}

#[test]
fn it_has_a_signature_of_nine_parameters() {
    let mut table = wolf_sema::TypeTable::new();
    let (params, _) = wolf_sema::check::host_builtin_sig(&mut table, "os_spawn_env")
        .expect("os_spawn_env has a signature");
    assert_eq!(params.len(), 9);
}
