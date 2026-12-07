//! The observation profile must name every builtin and String surface.
use std::collections::BTreeSet;

fn inventory(category: &str) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    for line in include_str!("fixtures/payload_observer/coverage.tsv").lines() {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let columns: Vec<_> = line.splitn(4, '\t').collect();
        assert_eq!(columns.len(), 4, "coverage row: {line}");
        assert!(matches!(columns[2], "observed" | "out_of_scope"), "{line}");
        assert!(!columns[3].is_empty(), "a scope needs its reason: {line}");
        if columns[0] == category {
            assert!(
                names.insert(columns[1].to_owned()),
                "duplicate coverage name: {line}"
            );
        }
    }
    names
}

#[test]
fn payload_inventory_names_every_prelude_entry() {
    let prelude: serde_json::Value =
        serde_json::from_str(include_str!("../../../spec/prelude.json")).unwrap();
    let expected: BTreeSet<String> = prelude["names"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["name"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        inventory("prelude"),
        expected,
        "prelude coverage key sets must agree in both directions"
    );
    let expected: BTreeSet<String> = prelude["marks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["name"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        inventory("mark"),
        expected,
        "mark coverage key sets must agree in both directions"
    );
}

#[test]
fn payload_inventory_names_every_string_method() {
    let source = include_str!("../src/ubcheck.rs");
    let begin = source.find("    fn eval_method(").unwrap();
    let end = source[begin..].find("    fn eval_c_call(").unwrap() + begin;
    let method = &source[begin..end];
    let string = &method[method.find("Some(TyKind::Prim(Prim::Str)) => {").unwrap()..];
    let mut expected = BTreeSet::new();
    for line in string.lines() {
        if line.starts_with("                    \"")
            && let Some((pattern, _)) = line.split_once("=>")
        {
            expected.extend(pattern.split('"').skip(1).step_by(2).map(str::to_owned));
        }
    }
    assert!(
        expected.len() >= 20,
        "the String dispatch extractor must see its method table"
    );
    assert_eq!(
        inventory("str-method"),
        expected,
        "String coverage key sets must agree in both directions"
    );
}

#[test]
fn payload_inventory_names_worker_and_task_boundaries() {
    let expected = BTreeSet::from(
        [
            "checked-root-worker",
            "closure-construction",
            "scope",
            "scope.spawn",
            "spawn-proc",
            "par",
            "select",
            "when",
            "channel",
            "mutex",
            "shared-cell",
            "raw-C",
            "str-slice",
            "enum-construction",
            "error-construction",
            "folded-string",
        ]
        .map(str::to_owned),
    );
    assert_eq!(
        inventory("execution"),
        expected,
        "execution boundaries need explicit scope"
    );
}
