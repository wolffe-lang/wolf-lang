//! The headline: every corpus file with a pass-tier expectation
//! parses with **zero diagnostics and zero error nodes**, and every
//! syntax-tier counter-example (`check: fail(E0xxx)`) fails with
//! exactly its expected code — nothing more, nothing less.
//!
//! Expectations come from the corpus directive headers (`//! check:`).
//! E0822 is the C-membrane ellipsis position check, emitted by parsing.
//! Other codes E0300+ are post-parse tiers (resolution, sema, memory,
//! runtime): those files must *parse* cleanly here; their failure
//! belongs to later phases.

use std::path::{Path, PathBuf};
use wolf_ast::{Child, GreenNode, SyntaxKind};

fn collect(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("read corpus dir") {
        let p = entry.expect("dir entry").path();
        if p.is_dir() {
            collect(&p, out);
        } else if p.extension().is_some_and(|e| e == "lu") {
            out.push(p);
        }
    }
}

/// The `fail(EXXXX)` code from the `//! check:` header, if the failure
/// is syntax-tier (E0001–E0299 — E03xx is resolution's family).
/// One numbering quirk: E0004 (`1.e5` float-exponent member access)
/// carries a spec/01 §9 number but fires at *typecheck* — the parse
/// tree is a legal member access (c02 closeout; typecheck implements it).
fn expected_parse_failure(src: &str) -> Option<String> {
    let line = src.lines().find(|l| l.starts_with("//! check:"))?;
    let rest = line.split("fail(").nth(1)?;
    let code = rest.split(')').next()?.trim();
    if code == "E0004" {
        return None;
    }
    let num: u32 = code.strip_prefix('E')?.parse().ok()?;
    (num < 300 || code == "E0822").then(|| code.to_string())
}

/// The `.lu` files directly in `dir` (no recursion — a module is one
/// directory).
fn collect_flat(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("read module dir") {
        let p = entry.expect("dir entry").path();
        if p.is_file() && p.extension().is_some_and(|e| e == "lu") {
            out.push(p);
        }
    }
}

fn count_error_nodes(node: &GreenNode) -> usize {
    let mut n = usize::from(node.kind == SyntaxKind::ErrorNode);
    for c in &node.children {
        if let Child::Node(child) = c {
            n += count_error_nodes(child);
        }
    }
    n
}

fn count_missing(node: &GreenNode) -> usize {
    let mut n = 0;
    for c in &node.children {
        match c {
            Child::Node(child) => n += count_missing(child),
            Child::Token(t) => n += usize::from(t.kind == SyntaxKind::Missing),
        }
    }
    n
}

#[test]
fn corpus_parse_expectations() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../corpus");
    let mut files = Vec::new();
    collect(&root, &mut files);
    files.sort();
    assert!(!files.is_empty(), "corpus not found at {}", root.display());
    let mut sm = wolf_span::SourceMap::new();
    let mut pass = 0usize;
    let mut fail = 0usize;
    let mut member_fail = 0usize;
    for f in &files {
        let bytes = std::fs::read(f).expect("read corpus file");
        let src = String::from_utf8_lossy(&bytes).into_owned();
        let file = sm.intern(f);
        let parse = wolf_parse::parse_file(file, &bytes);
        wolf_ast::verify(&parse.root, &bytes)
            .unwrap_or_else(|e| panic!("verifier failed for {}: {e}", f.display()));
        match expected_parse_failure(&src) {
            Some(code) if parse.diagnostics.is_empty() => {
                // directory = module: an entry may pin a
                // parse-family code that fires in a MEMBER SIBLING
                // rather than in its own bytes — the corpus witness
                // for the once-silent unparseable sibling
                // (corpus/resolve/broken_sibling). The pin is honest
                // only if some sibling really fails with that code.
                member_fail += 1;
                let dir = f.parent().expect("corpus file has a directory");
                let mut sibling_files = Vec::new();
                collect_flat(dir, &mut sibling_files);
                let sibling_fails = sibling_files.iter().any(|sib| {
                    if sib == f {
                        return false;
                    }
                    let bytes = std::fs::read(sib).expect("read sibling");
                    let sib_file = sm.intern(sib);
                    let p = wolf_parse::parse_file(sib_file, &bytes);
                    p.diagnostics.iter().any(|d| d.code.as_str() == code)
                });
                assert!(
                    sibling_fails,
                    "{} pins {code} but neither it nor a sibling fails with it",
                    f.display()
                );
            }
            Some(code)
                if src.lines().any(|l| {
                    l.starts_with("//! conforms:") && l.contains("proto.record.first")
                }) =>
            {
                // A `[proto.record.first]` witness (wolf-lang#546) may
                // carry several diagnostics by construction — the clause
                // is about which of them is first. Its pin is the FIRST,
                // in the clause's order; the rest are what it competes
                // with.
                fail += 1;
                let first = wolf_diag::first_error(&parse.diagnostics)
                    .unwrap_or_else(|| panic!("{} has no error", f.display()));
                assert_eq!(
                    first.code.as_str(),
                    code,
                    "{}'s first diagnostic ([proto.record.first]) must be {code}; got {:?}",
                    f.display(),
                    parse.diagnostics
                );
            }
            Some(code) => {
                fail += 1;
                for d in &parse.diagnostics {
                    assert_eq!(
                        d.code.as_str(),
                        code,
                        "{} must fail with exactly {code}; got {:?}",
                        f.display(),
                        parse.diagnostics
                    );
                }
            }
            None if !parse.diagnostics.is_empty() => {
                // The mirror of the member-sibling case: a bare MEMBER
                // file (no directives) may be deliberately
                // unparseable when a sibling entry pins its failure —
                // the broken_sibling witness itself.
                member_fail += 1;
                let dir = f.parent().expect("corpus file has a directory");
                let mut sibling_files = Vec::new();
                collect_flat(dir, &mut sibling_files);
                let pinned = sibling_files.iter().any(|sib| {
                    if sib == f {
                        return false;
                    }
                    let src = std::fs::read_to_string(sib).unwrap_or_default();
                    expected_parse_failure(&src).is_some_and(|code| {
                        parse.diagnostics.iter().any(|d| d.code.as_str() == code)
                    })
                });
                assert!(
                    pinned,
                    "{} fails to parse and no sibling entry pins it: {:?}",
                    f.display(),
                    parse.diagnostics
                );
            }
            None => {
                pass += 1;
                assert_eq!(
                    count_error_nodes(&parse.root),
                    0,
                    "{} must parse with zero error nodes",
                    f.display()
                );
                assert_eq!(
                    count_missing(&parse.root),
                    0,
                    "{} must parse with zero missing markers",
                    f.display()
                );
            }
        }
    }
    // The ledger: 17 own-file syntax-tier counter-examples exist today
    // (E0001, E0002, E0006, E0008, E0210, `ba5dcf8`'s E0201 bare `..` —
    // wolf-lang#88 — `c1ca543`'s E0211 misplaced `#![…]`, s128's two
    // group refusal teach-notes: E0201 one-initializer-many-names and
    // E0201 bare-tuple, both `[gram.item.let]`, r04's E0101
    // seven-digit `\u{…}` — wolf-lang#189, the digit bound the
    // production now spells — and r05's STRING twin of it, the same
    // E0101 seven digits inside `"…"` — wolf-lang#198, where the
    // bound was asserted in prose over a `STR_PART` that derived no
    // escape at all — and wolf-lang#202's three separator pins:
    // E0201 comma-less `..`, comma-less struct fields, comma-less
    // tuple elements — wolf-lang#190, the production is the law —
    // and wolf-lang#204's two separator pins: E0201 comma-less literal
    // fields and comma-less closure params — the same law,
    // family-wide; the NEWLINE-separated literal refusal is pinned in
    // decl_grammar::expr_list_separators_are_required instead, because
    // the formatter's canonical multi-line layout regenerates the
    // separator and a corpus file must fully format), and r06's E0101
    // UNKNOWN escape inside a multiline — wolf-lang#215, the first
    // entry to pin `\q` anywhere, which is how it turned up #225's
    // code divergence — plus 1 member-sibling case (`de9593b`'s
    // broken_sibling); plus wolf-lang#236's five string-layout
    // witnesses (grammar/multiline_open_shares_line and
    // multiline_close_shares_line — E0103, multiline_short_margin —
    // E0104, multiline_mixed_margin — E0105, str_bare_brace — E0102;
    // wolf-lang#230); plus wolf-lang#294 and #295's E0201 open range in pattern position
    // (grammar/match_range_open — `10..` refused at its missing high
    // end with the note that names the range form, `[gram.pat.range]`,
    // wolf-lang#287); plus wolf-lang#317's three E0201 refusals of the bare `if`
    // (grammar/if_then_missing — neither `{` nor `then` after the
    // condition, if_then_mixed — a bare `then` branch with a braced
    // `else`, if_then_let_body — a `let` in a bare branch; each with
    // the note that names both spellings, `[gram.expr.if]`,
    // wolf-lang#307); plus wolf-lang#358's `${` witness (grammar/str_dollar_brace
    // — E0102, the `$`+`{` pair that opens an interpolation nobody
    // asked for, wolf-lang#134); plus wolf-lang#357's one E0201 refusal of an
    // OPEN error-set alias (rows/negative/error_alias_open — `error
    // Loose = {none, ..}`: an alias is a spelling for the tags it
    // lists, and "these tags and any others" is not a set a name can
    // stand for, `[gram.item.error]`, wolf-lang#36); everything else
    // must pass. wolf-lang#357's other two refusals are NOT syntax-tier —
    // `E0419` (an empty list literal with no context) and `E0610` (an
    // error-set alias cycle) are the checker's, and parse them clean.
    // Plus wolf-lang#399's E0206 keyword in type position
    // (grammar/type_position_keyword — `p: proc`, a token that cannot
    // begin a type, `[gram.type.start]`, wolf-lang#320). Plus wolf-lang#546's
    // six `[proto.record.first]` witnesses (rows/negative/first_*.lu,
    // the report order), pinned by their first diagnostic. Plus wolf-lang#824's two
    // by-design refusals with a fix-it: grammar/if_brace_next_line
    // (E0201, a header's `{` on the next line, wolf-lang#822) and
    // typecheck/int_not_tilde (E0107, `~` for wolf's `!`, wolf-lang#800).
    // Plus wolf-lang#1071's signed literal pattern
    // (grammar/match_pattern_signed_literal — E0207 at each signed
    // literal, which a pattern cannot be, `[gram.pat.lit]`,
    // wolf-lang#1058).
    // Scoped binding headers add three E0201 cases: an extra binder,
    // a missing literal separator, and a bare branch.
    assert_eq!(fail, 42, "syntax-tier fail-file count drifted");
    assert_eq!(
        member_fail, 2,
        "member-sibling fail-file count drifted (the broken_sibling \
         entry + its deliberately unparseable member)"
    );
    assert!(pass > 40, "expected the full corpus, saw {pass} pass files");
}
