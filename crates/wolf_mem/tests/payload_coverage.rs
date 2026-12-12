//! The observation profile must name every builtin, method and emitted target.
use std::collections::BTreeSet;

const COVERAGE: &str = include_str!("fixtures/payload_observer/coverage.tsv");

fn status(category: &str, name: &str) -> Option<&'static str> {
    COVERAGE.lines().find_map(|line| {
        let columns: Vec<_> = line.splitn(4, '\t').collect();
        (columns.len() == 4 && columns[0] == category && columns[1] == name).then_some(columns[2])
    })
}

/// The receiver-typed builtin arms of the checked method dispatch.
const CONTAINER_ARMS: [(&str, &str); 5] = [
    ("list-method", "            Some(TyKind::List(_)) => {"),
    ("map-method", "            Some(TyKind::Map(..)) => {"),
    ("pool-method", "            Some(TyKind::Pool(_)) => {"),
    ("shared-method", "            Some(TyKind::Shared(_)) => {"),
    ("weak-method", "            Some(TyKind::Weak(_)) => {"),
];

fn dispatched_methods(arm: &str) -> BTreeSet<String> {
    let source = include_str!("../src/ubcheck.rs");
    let begin = source.find("    fn eval_method(").unwrap();
    let end = source[begin..].find("    fn eval_c_call(").unwrap() + begin;
    let method = &source[begin..end];
    let start = method
        .find(arm)
        .unwrap_or_else(|| panic!("the dispatch arm `{}` moved", arm.trim()))
        + arm.len();
    let body = &method[start..];
    let indent = "\n            ";
    let stop = body
        .match_indices(indent)
        .map(|(at, _)| at)
        .find(|at| {
            let next = &body[at + indent.len()..];
            next.starts_with("Some(") || next.starts_with("_ =>")
        })
        .expect("the next dispatch arm");
    let mut names = BTreeSet::new();
    for line in body[..stop].lines() {
        if line.starts_with("                    \"")
            && let Some((pattern, _)) = line.split_once("=>")
        {
            names.extend(pattern.split('"').skip(1).step_by(2).map(str::to_owned));
        }
        // wolf-lang#1377: an arm spelled by the method's one constant.
        if line.starts_with("                    wolf_sema::prelude::LIST_COPY_WITHIN =>") {
            names.insert(wolf_sema::prelude::LIST_COPY_WITHIN.to_owned());
        }
    }
    names
}

fn inventory(category: &str) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    for line in COVERAGE.lines() {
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

#[test]
fn payload_inventory_names_every_container_method() {
    for (category, arm) in CONTAINER_ARMS {
        let expected = dispatched_methods(arm);
        assert!(
            !expected.is_empty(),
            "the {category} extractor must see its method table"
        );
        assert_eq!(
            inventory(category),
            expected,
            "{category} coverage key sets must agree in both directions"
        );
    }
}

#[test]
fn payload_inventory_declares_emitted_targets() {
    // The hosted families the emitted-program harness can run on, and the
    // freestanding target the compiler also emits objects for.
    let expected = BTreeSet::from(["unix", "windows", "x86_64-unknown-none"].map(str::to_owned));
    assert_eq!(
        inventory("emitted"),
        expected,
        "emitted targets need explicit scope"
    );
    assert_eq!(status("emitted", "unix"), Some("observed"));
    assert_eq!(status("emitted", "windows"), Some("out_of_scope"));
}

#[test]
fn payload_inventory_keeps_freestanding_unobserved() {
    // The freestanding runtime compiles the shared List source and its copy
    // seam, but has no observer state: its programs cannot report a zero.
    let runtime = include_str!("../../wolf_rt_none/src/lib.rs");
    assert!(
        runtime.contains("pub(crate) fn observe_payload_copy(_elements: u64) {}"),
        "the freestanding copy seam must stay empty until it has an observer"
    );
    let manifest = include_str!("../../wolf_rt_none/Cargo.toml");
    assert!(
        !manifest.contains("payload-observe"),
        "a freestanding observer feature needs its own controls first"
    );
    assert_eq!(
        status("emitted", "x86_64-unknown-none"),
        Some("out_of_scope")
    );
}
