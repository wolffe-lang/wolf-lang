//! The formatter must preserve checked meaning, not just its own round trip.

// Read exactly the same entry/member and fixture-std rules as the corpus gate.
#[allow(dead_code)]
#[path = "../../../xtask/src/corpus.rs"]
mod corpus;
mod lane_exit;

use serde_json::Value;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};
use wolf_ast::{Child, GreenNode, SyntaxKind as K};
use wolf_sema::check::{BodyResult, TypedBody};
use wolf_sema::types::{TyId, TyKind};
use wolf_span::Span;

const ISSUE: &str = include_str!("../../../corpus/memory/fmt_region_value.lu");
const SUGAR: &str =
    "fn main() -> int {\n    region r {\n        print(\"inside\")\n    }\n    0\n}\n";
const RELATIVES: &[(&str, &str)] = &[
    (
        "block_value",
        include_str!("fixtures/fmt_region/block_value.lu"),
    ),
    (
        "block_value_scalar",
        include_str!("fixtures/fmt_region/block_value_scalar.lu"),
    ),
    (
        "data_read_last",
        include_str!("fixtures/fmt_region/data_read_last.lu"),
    ),
    (
        "if_value_data",
        include_str!("fixtures/fmt_region/if_value_data.lu"),
    ),
    (
        "match_value_data",
        include_str!("fixtures/fmt_region/match_value_data.lu"),
    ),
    (
        "sent_number_elem",
        include_str!("fixtures/fmt_region/sent_number_elem.lu"),
    ),
    (
        "waiting_legal",
        include_str!("fixtures/fmt_region/waiting_legal.lu"),
    ),
];

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let parent = Path::new(env!("CARGO_TARGET_TMPDIR"));
        fs::create_dir_all(parent).expect("target test directory");
        let root = parent.join(format!(
            "fmt-meaning-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root).expect("fresh test directory");
        Self(root)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn wolf(dir: &Path) -> Command {
    let mut cmd = Command::new(lane_exit::wolf());
    cmd.current_dir(dir)
        .env("SHELL", "/bin/sh")
        .env("WOLF_SEMA_SINGLE_THREAD", "1")
        .env_remove("WOLF_NATIVE")
        .env_remove("WOLF_RELEASE")
        .env_remove("WOLF_STD");
    cmd
}

fn run(cmd: &mut Command) -> Output {
    cmd.output().unwrap_or_else(|e| panic!("{cmd:?}: {e}"))
}

fn absolute_std() -> Option<PathBuf> {
    // The full test is explicitly placed with a pinned external std. The
    // focused region examples need only the prelude if none is supplied.
    std::env::var_os("WOLF_STD").map(|p| fs::canonicalize(p).expect("explicit std root"))
}

#[derive(Debug, PartialEq, Eq)]
struct Observation {
    phase: String,
    verdict: String,
    codes: Vec<(String, String)>,
    stdout_inline: Value,
    stdout_sha256: Value,
    refusal_construct: Value,
    refusal_code: Value,
}

fn observe(root: &Path, entry: &Path, phase: &str, std: Option<&Path>) -> Observation {
    let mut cmd = wolf(root);
    cmd.args(["conform-run", "--json", "--checked", "--seed=1"])
        .arg(format!("--phase={phase}"))
        .arg(entry);
    if let Some(std) = std {
        cmd.arg("--std-root").arg(std);
    }
    let out = run(&mut cmd);
    assert!(
        out.status.success(),
        "{cmd:?}: {}: {}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    let rec: Value = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("{cmd:?}: {e}: {:?}", String::from_utf8_lossy(&out.stdout)));
    let text = |key: &str| {
        rec[key]
            .as_str()
            .unwrap_or_else(|| panic!("{cmd:?} missing {key}: {rec}"))
            .to_owned()
    };
    let mut codes: Vec<_> = rec["diagnostics"]
        .as_array()
        .expect("observation diagnostics")
        .iter()
        .map(|d| {
            (
                d["code"].as_str().expect("diagnostic code").to_owned(),
                d["severity"]
                    .as_str()
                    .expect("diagnostic severity")
                    .to_owned(),
            )
        })
        .collect();
    codes.sort_unstable();
    Observation {
        phase: text("phase_reached"),
        verdict: text("verdict"),
        codes,
        stdout_inline: rec["stdout_inline"].clone(),
        stdout_sha256: rec["stdout_sha256"].clone(),
        refusal_construct: rec["x-unsupported-construct"].clone(),
        refusal_code: rec["x-unsupported-code"].clone(),
    }
}

fn record_source(root: &Path, src: &str) -> Observation {
    let entry = Path::new("main.lu");
    fs::write(root.join(entry), src).unwrap();
    observe(root, entry, "run", absolute_std().as_deref())
}

fn output_text(src: &str) -> String {
    let out = wolf_fmt::format_text(src.as_bytes());
    assert!(!out.fell_back, "formatter fell back on a witness");
    String::from_utf8(out.text).expect("UTF-8 output")
}

#[test]
fn region_value_issue_keeps_checked_output() {
    let scratch = Scratch::new();
    let before = record_source(&scratch.0, ISSUE);
    assert_eq!(before.phase, "run");
    assert_eq!(before.verdict, "exit(0)");
    assert_eq!(before.stdout_inline, "answer 7\n");
    assert_eq!(record_source(&scratch.0, &output_text(ISSUE)), before);
}

#[test]
fn region_value_issue_is_already_canonical() {
    let scratch = Scratch::new();
    let file = scratch.0.join("main.lu");
    fs::write(&file, ISSUE).unwrap();
    let out = run(wolf(&scratch.0).args(["fmt", "--check"]).arg("main.lu"));
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let unformatted = ISSUE.replace("    let r = region()", "  let r=region()");
    assert_ne!(unformatted, ISSUE);
    assert_eq!(output_text(&unformatted), ISSUE);
    fs::write(&file, unformatted).unwrap();
    let out = run(wolf(&scratch.0).args(["fmt", "main.lu"]));
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(fs::read_to_string(&file).unwrap(), ISSUE);
}

#[test]
fn region_sugar_has_its_own_lifetime() {
    let scratch = Scratch::new();
    let sugar = ISSUE.replace(
        "    let r = region()\n    let inside = in r",
        "    let inside = region r",
    );
    let before = record_source(&scratch.0, &sugar);
    assert_eq!(before.phase, "mem");
    assert_eq!(before.verdict, "fail(E1010)");
    assert_eq!(record_source(&scratch.0, &output_text(&sugar)), before);
    let lexical = record_source(&scratch.0, &output_text(SUGAR));
    assert_eq!(lexical.verdict, "exit(0)");
    assert_eq!(lexical.stdout_inline, "inside\n");
}

#[test]
fn region_value_relatives_keep_spelling_and_observation() {
    let scratch = Scratch::new();
    let mut failures = Vec::new();
    for (name, src) in RELATIVES {
        let written = |s: &str| s.matches("= region()").count();
        let before = record_source(&scratch.0, src);
        let formatted = output_text(src);
        let after = record_source(&scratch.0, &formatted);
        if written(src) != written(&formatted) || before != after {
            failures.push(format!("{name}: {before:?} -> {after:?}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// An independently projected type-annotated syntax tree. The formatter's
/// normalizer is not used: in particular it cannot bless a scope or lifetime
/// change by teaching the renderer and both comparison operands the same rule.
#[derive(Debug, PartialEq, Eq)]
enum TypedTree {
    Node(K, Vec<String>, Vec<TypedTree>),
    Token(K, Vec<u8>),
}

fn typed_node(node: &GreenNode, src: &[u8], types: &HashMap<Span, Vec<String>>) -> TypedTree {
    if node.kind == K::ParenExpr
        && !node
            .tokens()
            .any(|t| matches!(t.kind, K::MutKw | K::TakeKw))
        && let Some(inner) = node.nodes().next()
    {
        // This unwrap does not alter the parsed operator tree, and leaves
        // the inner expression's own type annotation behind.
        return typed_node(inner, src, types);
    }
    let children = node
        .children
        .iter()
        .filter_map(|child| match child {
            Child::Node(n) => Some(typed_node(n, src, types)),
            Child::Token(t) if matches!(t.kind, K::Term | K::Comma | K::ThenKw) => None,
            Child::Token(t) if node.kind == K::Block && matches!(t.kind, K::LBrace | K::RBrace) => {
                None
            }
            Child::Token(t) => Some(TypedTree::Token(t.kind, t.text(src).to_vec())),
        })
        .collect();
    // A bare-if branch's synthetic Block and ExprStmt can share the
    // tail's exact span; neither is another occurrence of that typed
    // expression. Bracing the branch must not lose type annotations.
    let annotations = if wolf_ast::is_expr_kind(node.kind)
        && !(node.kind == K::Block && node.child_token(K::LBrace).is_none())
    {
        types.get(&node.span).cloned().unwrap_or_default()
    } else {
        Vec::new()
    };
    TypedTree::Node(node.kind, annotations, children)
}

#[test]
fn region_value_typed_projection_ignores_bare_branch_frame() {
    fn literal(node: &GreenNode, src: &[u8]) -> Option<Span> {
        if node.kind == K::LiteralExpr && node.tokens().any(|t| t.text(src) == b"111") {
            return Some(node.span);
        }
        node.nodes().find_map(|n| literal(n, src))
    }
    let project = |src: &[u8], ty: &str| {
        let mut sm = wolf_span::SourceMap::new();
        let id = sm.intern(Path::new("branch.lu"));
        let parse = wolf_parse::parse_file(id, src);
        assert!(parse.diagnostics.is_empty());
        let span = literal(&parse.root, src).expect("typed expression");
        typed_node(
            &parse.root,
            src,
            &HashMap::from([(span, vec![ty.to_owned()])]),
        )
    };
    let bare = b"fn main() -> int { if true then 111 else 222 }\n";
    let braced = b"fn main() -> int { if true { 111 } else { 222 } }\n";
    assert_eq!(project(bare, "int"), project(braced, "int"));
    assert_ne!(project(bare, "int"), project(braced, "bool"));
}

fn type_text(ty: TyId, body: &TypedBody, pkg: &wolf_sema::graph::Package) -> String {
    // Distinguish a nominal type's home even if two modules use the same
    // item name. Other nested types use the checker's user-facing spelling.
    let rendered = wolf_sema::types::render(&body.table, ty, &|_| Err("_"));
    match body.table.kind(ty) {
        TyKind::Nominal { module, args, .. } => format!(
            "{}::{rendered}<{:?}>",
            pkg.modules[*module as usize].path.join("."),
            args.iter()
                .map(|t| type_text(*t, body, pkg))
                .collect::<Vec<_>>()
        ),
        TyKind::Dyn { module, .. } => format!(
            "{}::{rendered}",
            pkg.modules[*module as usize].path.join(".")
        ),
        _ => rendered,
    }
}

type TypedPackage = Vec<(
    (String, String, Option<usize>),
    TypedTree,
    Vec<(String, String)>,
)>;

fn checked_trees(entry: &Path, std: Option<&Path>) -> Option<TypedPackage> {
    let mut sm = wolf_span::SourceMap::new();
    let mut loader = wolf_sema::DiskLoader::from_entry(entry, &mut sm)
        .expect("load checked entry")
        .with_std_root(std.map(Path::to_path_buf));
    let res = wolf_sema::resolve_package(&mut loader, &wolf_sema::AliasTable::default())
        .expect("resolve checked entry for typed comparison");
    let pkg = &res.package;
    let checked = wolf_sema::typecheck_package_with(pkg, true);
    if !checked.fully_checked() {
        return None;
    }
    let mut out = Vec::new();
    for outcome in &checked.bodies {
        let BodyResult::Checked(body) = &outcome.result else {
            continue;
        };
        let rf = &outcome.body;
        let unit = &pkg.files[rf.file];
        let root = unit
            .parse
            .root
            .nodes()
            .filter(|n| n.kind.is_item())
            .nth(rf.decl)
            .expect("typed body points to its declaration");
        let mut types: HashMap<Span, Vec<String>> = HashMap::new();
        for (span, ty) in &body.exprs {
            types
                .entry(*span)
                .or_default()
                .push(type_text(*ty, body, pkg));
        }
        let locals = body
            .locals
            .iter()
            .map(|(name, _, ty)| (name.clone(), type_text(*ty, body, pkg)))
            .collect();
        let file = Path::new(&unit.raw.display)
            .strip_prefix(entry.parent().unwrap())
            .unwrap_or(Path::new(&unit.raw.display));
        let key = (
            format!(
                "{}:{}",
                pkg.modules[rf.module].path.join("."),
                file.display()
            ),
            rf.name.clone(),
            rf.member,
        );
        out.push((key, typed_node(root, &unit.raw.src, &types), locals));
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Some(out)
}

fn walk(src: &Path, dir: &Path, files: &mut Vec<PathBuf>) {
    for ent in fs::read_dir(src.join(dir)).expect("corpus directory") {
        let ent = ent.expect("read corpus entry");
        let relative = dir.join(ent.file_name());
        let kind = ent.file_type().unwrap();
        if kind.is_dir() {
            walk(src, &relative, files);
        } else {
            assert!(kind.is_file(), "unsupported corpus path {relative:?}");
            files.push(relative);
        }
    }
}

/// Run explicitly in an isolated Linux container: the corpus includes OS and
/// process programs, and a routine developer `cargo test` is not isolation.
#[test]
#[ignore = "runs the whole corpus, including OS programs; run in an isolated container"]
fn corpus_formatting_keeps_checked_programs() {
    let scratch = Scratch::new();
    let before = scratch.0.join("before");
    let after = scratch.0.join("after");
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../corpus");
    let std = absolute_std();
    let mut files = Vec::new();
    walk(&src, Path::new(""), &mut files);
    files.sort();
    let mut count = 0;
    let mut relaid = 0;
    let mut changed = 0;
    let mut cases = Vec::new();
    for path in files {
        let bytes = fs::read(src.join(&path)).unwrap();
        let dest = |root: &Path| {
            let dest = root.join(&path);
            fs::create_dir_all(dest.parent().unwrap()).unwrap();
            dest
        };
        fs::write(dest(&before), &bytes).unwrap();
        if path.extension().is_none_or(|e| e != "lu") {
            fs::write(dest(&after), bytes).unwrap();
            continue;
        }
        count += 1;
        let formatted = wolf_fmt::format_text(&bytes);
        assert!(!formatted.fell_back, "{path:?}: formatter fell back");
        let directives = |src: &[u8]| {
            corpus::parse_directives(std::str::from_utf8(src).unwrap()).expect("corpus directives")
        };
        let d = directives(&bytes);
        assert_eq!(
            d,
            directives(&formatted.text),
            "{path:?}: directives changed"
        );
        relaid += usize::from(d.relaid);
        changed += usize::from(formatted.text != bytes);
        fs::write(dest(&after), formatted.text).unwrap();
        cases.push((path, d));
    }
    assert!(count >= 1499, "corpus enumeration shrank to {count}");
    assert!(relaid > 0, "the sweep needs noncanonical inputs");

    let mut members = 0;
    let mut ran = 0;
    let mut unsupported = 0;
    let mut typed = 0;
    let mut failures = Vec::new();
    for (path, d) in cases {
        let phase = if d.is_member() {
            members += 1;
            // The member is also compiled through any owning entry. It
            // has no independent package verdict; compare its own parse.
            "parse"
        } else {
            d.phase.as_deref().expect("corpus entry phase")
        };
        let root =
            |tree: &Path| corpus::fixture_std_root(&tree.join(&path)).or_else(|| std.clone());
        let a = observe(&before, &path, phase, root(&before).as_deref());
        let b = observe(&after, &path, phase, root(&after).as_deref());
        ran += usize::from(a.phase == "run");
        unsupported += usize::from(a.verdict == "unsupported");
        if a != b {
            failures.push(format!("{path:?}: {a:?} -> {b:?}"));
        }
        let has_types = |o: &Observation| {
            matches!(o.phase.as_str(), "typecheck" | "mem" | "wir" | "run")
                && !(o.phase == "typecheck" && o.verdict != "pass")
        };
        if has_types(&a) && has_types(&b) {
            let a_tree = checked_trees(&before.join(&path), root(&before).as_deref());
            let b_tree = checked_trees(&after.join(&path), root(&after).as_deref());
            if a_tree.is_some() && b_tree.is_some() {
                typed += 1;
            }
            if a_tree != b_tree {
                failures.push(format!("{path:?}: type-annotated syntax differs"));
            }
        }
    }
    println!(
        "compared {count} sources ({members} module members; {relaid} relaid; {changed} changed); {ran} runs, {unsupported} unsupported, {typed} typed comparisons"
    );
    assert!(ran > 0 && typed > 0, "no checked runs or typed comparisons");
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
