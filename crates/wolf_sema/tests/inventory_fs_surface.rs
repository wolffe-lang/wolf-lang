//! Each inventory builtin must resolve with its reviewed arity and remain an
//! fs operation at capability and comptime boundaries. Separate tests ensure a
//! missing first registration does not conceal the other five missing names.

use wolf_sema::ctfe::SandboxCategory;
use wolf_sema::ctfe::intrinsics::{host_stub, pure_builtin};

macro_rules! inventory_surface {
    ($signature:ident, $capability:ident, $name:literal, $arity:literal) => {
        #[test]
        fn $signature() {
            let mut table = wolf_sema::TypeTable::new();
            let Some((params, _)) = wolf_sema::check::host_builtin_sig(&mut table, $name) else {
                eprintln!(
                    "FAIL {} missing signature {}",
                    stringify!($signature),
                    $name
                );
                panic!("missing inventory signature");
            };
            if params.len() != $arity {
                eprintln!("FAIL {} wrong arity {}", stringify!($signature), $name);
                panic!("wrong inventory arity");
            }
            eprintln!("PASS {}", stringify!($signature));
        }

        #[test]
        fn $capability() {
            if host_stub($name) != Some(SandboxCategory::Fs) || pure_builtin($name) {
                eprintln!(
                    "FAIL {} wrong host boundary {}",
                    stringify!($capability),
                    $name
                );
                panic!("inventory call must be an fs host operation");
            }
            eprintln!("PASS {}", stringify!($capability));
        }
    };
}

inventory_surface!(
    inventory_cursor_open_signature,
    inventory_cursor_open_capability_comptime,
    "fs_dir_cursor_open",
    5
);
inventory_surface!(
    inventory_cursor_next_signature,
    inventory_cursor_next_capability_comptime,
    "fs_dir_cursor_next",
    1
);
inventory_surface!(
    inventory_cursor_close_signature,
    inventory_cursor_close_capability_comptime,
    "fs_dir_cursor_close",
    1
);
inventory_surface!(
    inventory_lstat_component_signature,
    inventory_lstat_component_capability_comptime,
    "fs_lstat_component",
    2
);
inventory_surface!(
    inventory_open_component_signature,
    inventory_open_component_capability_comptime,
    "fs_open_component",
    5
);
inventory_surface!(
    inventory_read_link_component_signature,
    inventory_read_link_component_capability_comptime,
    "fs_read_link_component",
    5
);
