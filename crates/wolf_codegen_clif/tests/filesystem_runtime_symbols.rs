//! The six filesystem shims have one unique declaration with the native
//! scalar/out-slot arity. Their count also participates in the full runtime
//! symbol census; adding an entry must update that contract together.

use std::collections::BTreeSet;
use wolf_codegen_clif::RT_SYMBOLS;

#[test]
fn filesystem_runtime_symbol_census() {
    let names: BTreeSet<_> = RT_SYMBOLS.iter().map(|entry| entry.0).collect();
    assert_eq!(names.len(), RT_SYMBOLS.len(), "duplicate runtime symbol");
    for (symbol, arity) in [
        ("__wolf_rt_fs_dir_stream_open", 3),
        ("__wolf_rt_fs_dir_stream_next", 2),
        ("__wolf_rt_fs_dir_stream_close", 1),
        ("__wolf_rt_fs_set_times_fd", 5),
        ("__wolf_rt_fs_open_regular", 10),
        ("__wolf_rt_fs_rename_noreplace", 4),
    ] {
        let entry = RT_SYMBOLS
            .iter()
            .find(|entry| entry.0 == symbol)
            .unwrap_or_else(|| panic!("missing runtime symbol {symbol}"));
        assert_eq!(entry.1, arity, "runtime arity for {symbol}");
        assert!(entry.2, "{symbol} must return its value/error code");
    }
    eprintln!(
        "PASS filesystem-runtime-symbol-census symbols={}",
        RT_SYMBOLS.len()
    );
}
