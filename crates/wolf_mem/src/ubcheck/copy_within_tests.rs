//! wolf-lang#1377 (`[mem.list.copy-within]`): a range copy outside its
//! domain traps `bounds` before any element changes.
//!
//! No program can observe that. A trap never unwinds
//! (`[abi.native.nounwind]`), a trap contained at a proc boundary frees
//! the proc's regions before its exit reason is delivered
//! (`[conc.proc.exit]`), and module state cannot hold a `List`
//! (`[mem.static.3]`). So the witness is this machine's own memory: each
//! corpus trap row runs to its trap, and the one list it built is read
//! back from the machine's list store, unchanged.

use std::path::Path;

use wolf_sema::{AliasTable, MemoryLoader, resolve_package_with, typecheck_package_with};

use super::{Machine, Stop, Value};

const ROWS: [&str; 4] = [
    "list_copy_within_bounds_end",
    "list_copy_within_bounds_to",
    "list_copy_within_bounds_reversed",
    "list_copy_within_bounds_negative",
];

#[test]
fn a_range_copy_outside_its_domain_traps_before_any_element_changes() {
    for row in ROWS {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../corpus/memory")
            .join(format!("{row}.lu"));
        let src = std::fs::read_to_string(&path).expect("the corpus row exists");
        let mut ml = MemoryLoader::new("row");
        ml.add_file(&[], "main.lu", &src);
        let res = resolve_package_with(&mut ml, &AliasTable::default(), true).expect("root loads");
        let tc = typecheck_package_with(&res.package, true);
        let mut m = Machine::new(&res.package, &tc);
        let main = m.find_entry("main").expect("the row has a main");
        match m.call_body(main, Vec::new()) {
            Err(Stop::Trap(t)) => assert_eq!(t.kind, "bounds", "{row}: the trap's kind"),
            Err(_) => panic!("{row}: stopped other than by a trap"),
            Ok(_) => panic!("{row}: ran to its end"),
        }
        let lists: Vec<Vec<i64>> = m
            .lists
            .iter()
            .filter(|l| l.len() == 10)
            .map(|l| {
                l.iter()
                    .map(|v| match v {
                        Value::Int(i) => *i,
                        other => panic!("{row}: a non-int element {other:?}"),
                    })
                    .collect()
            })
            .collect();
        assert_eq!(
            lists,
            vec![(0..10).collect::<Vec<i64>>()],
            "{row}: the list as the trap left it"
        );
        assert_eq!(
            String::from_utf8_lossy(&m.stdout),
            "before 0 9\n",
            "{row}: the trap is at the call, before the line after it"
        );
    }
}
