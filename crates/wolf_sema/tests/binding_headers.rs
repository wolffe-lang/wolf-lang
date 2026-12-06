//! Scope, ordinary declaration rules, and boolean-action diagnostics.

use wolf_diag::{Diagnostic, Severity};
use wolf_sema::{AliasTable, MemoryLoader, resolve_package_with, typecheck_package_with};

fn diagnostics(src: &str) -> Vec<Diagnostic> {
    let mut loader = MemoryLoader::new("headers");
    loader.add_file(&[], "main.lu", src);
    let res = resolve_package_with(&mut loader, &AliasTable::default(), true).unwrap();
    if res
        .diagnostics
        .iter()
        .any(|d| d.severity == Severity::Error)
    {
        return res.diagnostics;
    }
    let tc = typecheck_package_with(&res.package, true);
    assert!(tc.not_yet.is_empty(), "{:?}", tc.not_yet);
    res.diagnostics.into_iter().chain(tc.diagnostics).collect()
}

fn clean(src: &str) {
    let ds = diagnostics(src);
    assert!(!ds.iter().any(|d| d.severity == Severity::Error), "{ds:?}");
}

fn error_at(src: &str, code: &str, site: usize) -> Diagnostic {
    let ds = diagnostics(src);
    let errors: Vec<_> = ds
        .into_iter()
        .filter(|d| d.severity == Severity::Error)
        .collect();
    assert_eq!(errors.len(), 1, "{errors:?}");
    let d = errors.into_iter().next().unwrap();
    assert_eq!(d.code.as_str(), code, "{d:?}");
    assert_eq!(d.span().lo as usize, site, "{d:?}");
    d
}

#[test]
fn header_nested_shadow() {
    clean(
        "fn choose() -> int { let n = 7; let answer = if let n = n + 1; n > 0 { n } else if let n = n + 2; n > 1 { n } else { n }; answer + n }\n",
    );
}

#[test]
fn refuse_after_chain() {
    let src = "fn f() -> int { if let scoped = 1; scoped > 0 { let _ = scoped } else if scoped == 0 { let _ = scoped } else { let _ = scoped }; scoped }\n";
    error_at(src, "E0301", src.rfind("scoped").unwrap());
}

#[test]
fn header_after_while() {
    let src = "fn f() -> int { while let scoped = 1; scoped < 0 { let _ = scoped }; scoped }\n";
    error_at(src, "E0301", src.rfind("scoped").unwrap());
}

#[test]
fn header_let_field_write() {
    let src = "struct P { x: int }\nfn f() { if let p = P { x: 1 }; p.x > 0 { p.x = 2 } }\n";
    let d = error_at(src, "E0410", src.rfind("p.x").unwrap());
    assert!(!d.secondary.is_empty(), "declaration location: {d:?}");
    clean(&src.replace("if let", "if var"));
}

#[test]
fn header_refutable_pattern() {
    let src = "fn f() { if let 1 = 1; true {} }\n";
    error_at(src, "E0806", src.find("1 =").unwrap());
    let src = "enum Mode { on, off }\nfn f() { if let Mode.on = Mode.on; true {} }\n";
    error_at(src, "E0806", src.find("Mode.on =").unwrap());
    let src = "fn f() { if let 1 | 2 = 1; true {} }\n";
    error_at(src, "E0806", src.find("1 | 2").unwrap());
    let src = "fn f() { if let (n, n) = (1, 2); true { let _ = n } }\n";
    let d = error_at(src, "E0827", src.find(", n)").unwrap() + 2);
    assert!(!d.secondary.is_empty(), "first binding location: {d:?}");
}

#[test]
fn header_bool_condition() {
    let src = "fn f() { if let n = 1; n {} }\n";
    error_at(src, "E0401", src.find("n {}").unwrap());
    let src = "fn f() { while let n = 1; n {} }\n";
    error_at(src, "E0401", src.find("n {}").unwrap());
}

#[test]
fn while_header_jumps() {
    clean(
        "fn next() -> int ! {missing} { missing }\nfn f() -> int { var n = 0; while let x = next() else { n += 1; if n < 3 { continue }; break }; x > 0 { return x }; 0 }\n",
    );
}

#[test]
fn header_annotations_and_mutability() {
    clean(
        "fn f() -> int { if var n: i32 = 1; n > 0 { n += 2; n as int } else { n = 4; n as int } }\n",
    );
    let src = "fn f() { while let n = 1; n > 0 { n = 2 } }\n";
    error_at(src, "E0410", src.find("n = 2").unwrap());
}

#[test]
fn logic_unit_operand() {
    for (op, guard) in [
        ("&&", "if cond then action()"),
        ("||", "if !cond then action()"),
    ] {
        for lhs in ["true", "false"] {
            let src = format!("fn action() {{}}\nfn f() {{ let _ = {lhs} {op} action() }}\n");
            let d = error_at(&src, "E0409", src.rfind("action()").unwrap());
            assert!(d.notes.iter().any(|n| n.contains(guard)), "{d:?}");
        }
    }
}

#[test]
fn logic_row_operand() {
    for op in ["&&", "||"] {
        for expression in [
            format!("false {op} action()"),
            format!("action() {op} true"),
        ] {
            let src = format!(
                "fn action() -> bool ! {{missing}} {{ true }}\nfn f() {{ let _ = {expression} }}\n"
            );
            error_at(&src, "E0409", src.rfind("action()").unwrap());
        }
    }
}

#[test]
fn logic_tail_and_discard() {
    for suffix in ["", ";"] {
        let src = format!("fn f() {{ true && false{suffix} }}\n");
        let ds = diagnostics(&src);
        assert!(ds.iter().any(|d| d.code.as_str() == "E0401"), "{ds:?}");
    }
    clean("fn f() { let _ = true && false }\n");
    clean("fn f() { true || false; {} }\n");
}
