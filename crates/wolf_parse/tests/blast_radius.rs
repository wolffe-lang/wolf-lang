//! The D22 bet as a machine-checked property: for single-token
//! mutations of corpus files, (a) the parser emits at most 3
//! diagnostics — 5 for *structural* mutations (delimiters unbalanced,
//! or a declaration keyword inserted/removed), since those shift every
//! delimiter after them or re-key the statement structure, and each
//! enclosing tier legitimately reports once — and (b) every
//! declaration whose token range is untouched by the mutation still
//! parses without error nodes or missing markers (possibly re-parented
//! — deleting a `}` may nest a following declaration, but it must nest
//! *cleanly*), with one designed exception (wolf-lang#283): a mutation
//! that starts a line with `else` withdraws the terminator above it
//! (`[gram.lex.newline]`, #276), and the one statement that terminator
//! closed may take the `else` in — it stays a node of its own kind at
//! its own start, and nothing else moves.
//!
//! Mutations are token-level: delete / duplicate / swap-adjacent /
//! replace-from-pool, applied to the token core spans of the original
//! source. String-episode tokens are not mutation targets here: their
//! balance is the *lexer's* recovery domain (fuzzed by the s07 `lex`
//! target and the `parse_mutated` target, which mutate freely); this
//! property pins the parser tier's containment.
//!
//! The bounds count WRECK SITES, not diagnostics (ruling #27,
//! wolf-lang#367, 2026-10-02): one mutation that breaks two separate
//! places is two problems, not a cascade. The rule, exactly
//! ([`wreck_sites`]): order the added cascade diagnostics by offset;
//! two consecutive ones belong to different sites when the MUTATED tree
//! holds an intact construct — a declaration, a statement or a match /
//! select arm, with no error node and no missing token anywhere inside
//! it — lying wholly between them. An intact construct is the parser
//! proving it had the thread back: it read real source correctly after
//! the first break and before the second. Each site is held to the
//! bound (3, or 5 when structural); the bounds do not move. A cascade —
//! the parser reporting one confusion again and again, or reading the
//! wreckage as new broken constructs — has no intact construct between
//! its reports, so it stays one site and still fails.
//!
//! Budget: `MUTATE_BUDGET` mutations per corpus file (default 3 for PR
//! speed; nightly runs crank it up). Deterministic per (file, index):
//! failures reproduce. Every violation in the run is collected and
//! reported together: asserting on the first one hid #367 behind #360
//! for a release.

use std::path::{Path, PathBuf};
use wolf_ast::{Child, GreenNode};
use wolf_lex::TokenKind;

// ------------------------------------------------------- tiny PRNG ------

/// xorshift64* — deterministic, seedable, no deps.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Rng {
        Rng(seed.max(1))
    }

    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

fn fnv(bytes: &[u8]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x100_0000_01b3);
    }
    h
}

// ------------------------------------------------------- the harness ----

const REPLACEMENT_POOL: &[&str] = &[
    "}", ")", "(", "{", "[", "]", ",", ";", "fn", "let", "else", "=>", "=", "+", ".", "1", "x",
    "mut", "match",
];

/// Is this token a string-episode piece (excluded as a mutation target
/// — see the module docs)?
fn is_string_piece(k: TokenKind) -> bool {
    matches!(
        k,
        TokenKind::StrBegin(_)
            | TokenKind::StrFragment
            | TokenKind::InterpOpen
            | TokenKind::InterpClose
            | TokenKind::FormatSpecBegin
            | TokenKind::StrEnd { .. }
    )
}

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

fn has_damage(node: &GreenNode) -> bool {
    if node.kind == wolf_ast::SyntaxKind::ErrorNode {
        return true;
    }
    for c in &node.children {
        match c {
            Child::Node(n) => {
                if has_damage(n) {
                    return true;
                }
            }
            Child::Token(t) => {
                if t.kind == wolf_ast::SyntaxKind::Missing {
                    return true;
                }
            }
        }
    }
    false
}

/// Find a node of `kind` starting at `lo` and ending at `hi` (or one
/// byte short — a mutation elsewhere can suppress the declaration's
/// trailing inserted terminator without touching its tokens), anywhere
/// in the tree (an untouched declaration may have been re-parented).
fn find_span(node: &GreenNode, kind: wolf_ast::SyntaxKind, lo: u32, hi: u32) -> Option<&GreenNode> {
    if node.kind == kind && node.span.lo == lo && (node.span.hi == hi || node.span.hi + 1 == hi) {
        return Some(node);
    }
    for n in node.nodes() {
        if let Some(found) = find_span(n, kind, lo, hi) {
            return Some(found);
        }
    }
    None
}

/// Find a node of `kind` that STARTS at `lo`, whatever its extent.
fn find_start(node: &GreenNode, kind: wolf_ast::SyntaxKind, lo: u32) -> Option<&GreenNode> {
    if node.kind == kind && node.span.lo == lo {
        return Some(node);
    }
    node.nodes().find_map(|n| find_start(n, kind, lo))
}

/// The one designed reach-back (wolf-lang#283): `[gram.lex.newline]`
/// inserts no terminator at a newline whose next token is `else`, so
/// a mutation that puts `else` at the start of a line WITHDRAWS the
/// terminator that closed the statement above it, and that statement
/// — only that one; the lexer withholds exactly one terminator — may
/// re-parse with the `else` inside it. Returns the withheld
/// terminator's original span: the last original token before the
/// mutation site was a newline-spanning `Term`, and the mutated
/// stream has no `Term` there any more. Nothing else in the lexer
/// withholds a terminator on what FOLLOWS (the delimiter rule reads
/// the enclosing opener, the attribute rule the previous token), so a
/// withheld terminator is always the `else` lookahead — asserted at
/// the use site.
fn withheld_terminator(
    orig: &[wolf_lex::Token],
    mutated: &[wolf_lex::Token],
    src: &[u8],
    lo: u32,
) -> Option<wolf_span::Span> {
    let before = orig
        .iter()
        .rev()
        .find(|t| t.span.hi <= lo && !t.span.is_empty())?;
    if before.kind != TokenKind::Term
        || !src[before.span.lo as usize..before.span.hi as usize].contains(&b'\n')
    {
        return None;
    }
    // It precedes the splice, so its position is unshifted.
    let still = mutated
        .iter()
        .any(|t| t.kind == TokenKind::Term && t.span.lo == before.span.lo);
    (!still).then_some(before.span)
}

// ------------------------------------------------------- wreck sites ----

/// The constructs whose intact presence between two diagnostics proves
/// the parser resynchronized: declarations, statements, and arms — the
/// units recovery resumes at. Smaller nodes (a name, a type, a pattern)
/// survive inside a cascade and prove nothing.
fn is_resync_construct(kind: wolf_ast::SyntaxKind) -> bool {
    use wolf_ast::SyntaxKind as K;
    kind.is_item()
        || matches!(
            kind,
            K::ExprStmt | K::AssignStmt | K::DeferStmt | K::AssumeStmt | K::MatchArm | K::SelectArm
        )
}

/// The first intact construct lying wholly in `lo..hi`, if any.
fn intact_between(node: &GreenNode, lo: u32, hi: u32) -> Option<&GreenNode> {
    if node.span.hi <= lo || node.span.lo >= hi {
        return None;
    }
    if is_resync_construct(node.kind)
        && !node.span.is_empty()
        && node.span.lo >= lo
        && node.span.hi <= hi
        && !has_damage(node)
    {
        return Some(node);
    }
    node.nodes().find_map(|n| intact_between(n, lo, hi))
}

/// Ruling #27's partition (module docs): the added cascade diagnostics,
/// ordered by offset, cut wherever an intact construct lies wholly
/// between the end of the site so far and the next diagnostic.
fn wreck_sites<'d>(
    root: &GreenNode,
    added: &[&'d wolf_diag::Diagnostic],
) -> Vec<Vec<&'d wolf_diag::Diagnostic>> {
    let mut sorted = added.to_vec();
    sorted.sort_by_key(|d| (d.primary.span.lo, d.primary.span.hi));
    let mut sites: Vec<Vec<&wolf_diag::Diagnostic>> = Vec::new();
    let mut reach = 0u32;
    for d in sorted {
        let span = d.primary.span;
        match sites.last_mut() {
            Some(site) if intact_between(root, reach, span.lo).is_none() => site.push(d),
            _ => sites.push(vec![d]),
        }
        reach = reach.max(span.hi);
    }
    sites
}

/// The mutated parse's diagnostics that the baseline does not account
/// for. A baseline diagnostic (the corpus counter-example files) is
/// matched by code at its span moved by the splice; one the wreck moved
/// or recoded pays for the nearest remaining diagnostic of its kind
/// (boundary or cascade) — so the count is exactly the count-based
/// subtraction this replaced, and only WHICH ones are added is new.
fn added_diagnostics<'d>(
    original: &[wolf_diag::Diagnostic],
    mutated: &'d [wolf_diag::Diagnostic],
    m: &Mutation,
) -> Vec<&'d wolf_diag::Diagnostic> {
    let delta = m.text.len() as i64 - (m.hi - m.lo) as i64;
    let boundary = |c: wolf_diag::Code| c == wolf_parse::codes::UNCLOSED_DELIMITER;
    let mut left: Vec<&wolf_diag::Diagnostic> = mutated.iter().collect();
    let mut unmatched: Vec<(wolf_diag::Code, u32)> = Vec::new();
    for b in original {
        let s = b.primary.span;
        let moved = if s.hi <= m.lo {
            Some((s.lo, s.hi))
        } else if s.lo >= m.hi {
            Some(((s.lo as i64 + delta) as u32, (s.hi as i64 + delta) as u32))
        } else {
            None
        };
        let at = moved.and_then(|(lo, hi)| {
            left.iter().position(|d| {
                d.code == b.code && d.primary.span.lo == lo && d.primary.span.hi == hi
            })
        });
        match at {
            Some(i) => {
                left.remove(i);
            }
            None => unmatched.push((b.code, moved.map_or(m.lo, |(lo, _)| lo))),
        }
    }
    for (code, near) in unmatched {
        let pick = left
            .iter()
            .enumerate()
            .filter(|(_, d)| boundary(d.code) == boundary(code))
            .min_by_key(|(_, d)| (d.code != code, d.primary.span.lo.abs_diff(near)))
            .map(|(i, _)| i);
        if let Some(i) = pick {
            left.remove(i);
        }
    }
    left
}

fn render_sites(sites: &[Vec<&wolf_diag::Diagnostic>]) -> String {
    sites
        .iter()
        .enumerate()
        .map(|(i, s)| {
            let ds: Vec<String> = s
                .iter()
                .map(|d| {
                    format!(
                        "{} {}..{} {}",
                        d.code, d.primary.span.lo, d.primary.span.hi, d.message
                    )
                })
                .collect();
            format!("site {} ({}): [{}]", i + 1, s.len(), ds.join("; "))
        })
        .collect::<Vec<_>>()
        .join("\n    ")
}

/// One mutation: replace byte range `lo..hi` with `text`.
struct Mutation {
    lo: u32,
    hi: u32,
    text: Vec<u8>,
    describe: String,
}

fn pick_mutation(rng: &mut Rng, src: &[u8], tokens: &[wolf_lex::Token]) -> Option<Mutation> {
    // Candidate targets: real tokens — no Eof, no string pieces, and no
    // newline-spanning terminators (splicing a line break out lets a
    // preceding `//` comment swallow the next line: a lexical effect,
    // not a parser-recovery scenario; explicit `;` terminators remain
    // fair game).
    let targets: Vec<usize> = (0..tokens.len().saturating_sub(1))
        .filter(|&i| {
            let t = &tokens[i];
            !is_string_piece(t.kind)
                && !t.span.is_empty()
                && !(t.kind == TokenKind::Term
                    && src[t.span.lo as usize..t.span.hi as usize].contains(&b'\n'))
        })
        .collect();
    if targets.is_empty() {
        return None;
    }
    let i = targets[rng.below(targets.len())];
    let span = tokens[i].span;
    let text = |s: wolf_span::Span| src[s.lo as usize..s.hi as usize].to_vec();
    // All splices are space-padded so a mutation never *glues* two
    // neighboring tokens into a new one — that would mutate tokens
    // outside the chosen range and void the untouched-declaration
    // bookkeeping.
    Some(match rng.below(4) {
        0 => Mutation {
            lo: span.lo,
            hi: span.hi,
            text: b" ".to_vec(),
            describe: format!("delete token {i} at {}..{}", span.lo, span.hi),
        },
        1 => {
            let mut t = b" ".to_vec();
            t.extend_from_slice(&text(span));
            t.push(b' ');
            t.extend_from_slice(&text(span));
            t.push(b' ');
            Mutation {
                lo: span.lo,
                hi: span.hi,
                text: t,
                describe: format!("duplicate token {i} at {}..{}", span.lo, span.hi),
            }
        }
        2 => {
            // Swap strictly adjacent tokens (same line — crossing a
            // terminator would be two wreck sites, not one mutation).
            let j = i + 1;
            if j >= tokens.len() - 1
                || is_string_piece(tokens[j].kind)
                || tokens[j].span.is_empty()
                || tokens[j].kind == TokenKind::Term
                || tokens[i].kind == TokenKind::Term
            {
                return None;
            }
            let (a, b) = (tokens[i].span, tokens[j].span);
            let mut t = b" ".to_vec();
            t.extend_from_slice(&text(b));
            t.extend_from_slice(&src[a.hi as usize..b.lo as usize]);
            t.extend_from_slice(&text(a));
            t.push(b' ');
            Mutation {
                lo: a.lo,
                hi: b.hi,
                text: t,
                describe: format!("swap tokens {i}/{j} at {}..{}", a.lo, b.hi),
            }
        }
        _ => {
            let repl = REPLACEMENT_POOL[rng.below(REPLACEMENT_POOL.len())];
            let mut t = b" ".to_vec();
            t.extend_from_slice(repl.as_bytes());
            t.push(b' ');
            Mutation {
                lo: span.lo,
                hi: span.hi,
                text: t,
                describe: format!(
                    "replace token {i} at {}..{} with `{repl}`",
                    span.lo, span.hi
                ),
            }
        }
    })
}

/// The exact #20 counter-example, pinned deterministically (no seed):
/// replacing the `:` of `fn sneak[N: type]` in
/// `corpus/comptime/norm_witness.lu` with `1` draws four parser
/// diagnostics — one per enclosing recovery tier. A `:` mutation
/// re-keys binding structure, so it is STRUCTURAL (max 5); before #20
/// it was misclassified into the tight bound and only checkout-path-
/// dependent seeding kept CI from seeing it.
#[test]
fn colon_mutation_in_generics_is_structural() {
    let f = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../corpus/comptime/norm_witness.lu");
    let src = std::fs::read(&f).expect("read norm_witness.lu");
    let colon = b"fn sneak[N: type]";
    let start = src
        .windows(colon.len())
        .position(|w| w == colon)
        .expect("norm_witness.lu still declares `fn sneak[N: type]`")
        + b"fn sneak[N".len();
    let mut mutated = src.clone();
    mutated.splice(start..start + 1, b" 1 ".iter().copied());

    let mut sm = wolf_span::SourceMap::new();
    let baseline = wolf_parse::parse_tokens(&wolf_lex::lex(sm.intern(&f), &src), &src);
    let mfile = sm.intern(&f.with_extension("mut_colon"));
    let parse = wolf_parse::parse_tokens(&wolf_lex::lex(mfile, &mutated), &mutated);
    wolf_ast::verify(&parse.root, &mutated).expect("verifier clean");
    let added = parse
        .diagnostics
        .len()
        .saturating_sub(baseline.diagnostics.len());
    assert!(
        added <= 5,
        "#20 regression: {added} added parser diagnostics (max 5): {:?}",
        parse.diagnostics
    );
}

/// The exact #109 counter-example, pinned deterministically (no
/// seed): swapping `match op` to `op match` in
/// `corpus/strings/match_str_dispatch.lu` used to draw FOUR cascade
/// diagnostics — the statement boundary, then the arm list swallowed
/// whole as a block-expression *scrutinee* (three more inside and
/// after it). [gram.amb.structlit] says a `{` in scrutinee position
/// begins the construct's block, never an expression; with the parser
/// honoring that, the wreck is two reports: the statement boundary
/// and the missing scrutinee, and the arms parse clean.
#[test]
fn swapped_match_keyword_keeps_the_tight_bound() {
    let f =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../corpus/strings/match_str_dispatch.lu");
    let src = std::fs::read(&f).expect("read match_str_dispatch.lu");
    let probe = b"match op {";
    let start = src
        .windows(probe.len())
        .position(|w| w == probe)
        .expect("match_str_dispatch.lu still spells `match op {`");
    let mut mutated = src.clone();
    mutated.splice(
        start..start + b"match op".len(),
        b" op match ".iter().copied(),
    );

    let mut sm = wolf_span::SourceMap::new();
    let baseline = wolf_parse::parse_tokens(&wolf_lex::lex(sm.intern(&f), &src), &src);
    let mfile = sm.intern(&f.with_extension("mut_swap"));
    let parse = wolf_parse::parse_tokens(&wolf_lex::lex(mfile, &mutated), &mutated);
    wolf_ast::verify(&parse.root, &mutated).expect("verifier clean");
    let added = parse
        .diagnostics
        .len()
        .saturating_sub(baseline.diagnostics.len());
    assert!(
        added <= 3,
        "#109 regression: {added} added parser diagnostics (max 3): {:?}",
        parse.diagnostics
    );
}

/// The exact #243 counter-example, pinned deterministically (no
/// seed): replacing the `=` of `let a = net_listen_with("127.0.0.1:0",
/// true, 16) else |e| match e {` in `corpus/net/reuse_port.lu` with
/// `fn` — the nightly's `[replace token 35 at 1999..2000 with \`fn\`]`
/// — drew SIX cascade diagnostics against the structural bound of
/// five. Reduced to the smallest program that produces six:
///
/// ```text
/// fn main() -> !int {
///     let a fn f("s", true, 16) else |e| match e {
///         x => {
///             0
///         },
///     }
///     0
/// }
/// ```
///
/// and read one by one: (1) the binding has no value — the mutation
/// site, honest; (2) `"s"` is not a parameter — the argument list read
/// as a header, one report for the run of non-parameters; (3) `true`
/// is a reserved keyword and cannot name a parameter; (4) expected `:`
/// after the parameter name — ON THE SAME TOKEN as (3), one line after
/// saying it is not a name; (5) expected `{` after the header, at
/// `else`; (6) expected the line to end, at the arm's `=>` inside the
/// `{` the phantom function took as its body. Five and six are
/// independent confusions (the header's end, then the body's
/// contents); three and four are one confusion reported twice. The
/// recovery is fixed there — a keyword-named parameter with no `:`
/// following is one report — and the count is five: one per enclosing
/// tier (binding, parameter run, parameter, header, body), which is
/// exactly the module doc's rationale for the structural bound. The
/// bound itself does not move.
#[test]
fn keyword_named_parameter_keeps_the_structural_bound() {
    let f = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../corpus/net/reuse_port.lu");
    let src = std::fs::read(&f).expect("read reuse_port.lu");
    let probe = b"let a = net_listen_with(";
    let start = src
        .windows(probe.len())
        .position(|w| w == probe)
        .expect("reuse_port.lu still spells `let a = net_listen_with(`")
        + b"let a ".len();
    assert_eq!(src[start], b'=');
    let mut mutated = src.clone();
    mutated.splice(start..start + 1, b" fn ".iter().copied());

    let mut sm = wolf_span::SourceMap::new();
    let baseline = wolf_parse::parse_tokens(&wolf_lex::lex(sm.intern(&f), &src), &src);
    let mfile = sm.intern(&f.with_extension("mut_fn"));
    let parse = wolf_parse::parse_tokens(&wolf_lex::lex(mfile, &mutated), &mutated);
    wolf_ast::verify(&parse.root, &mutated).expect("verifier clean");
    let cascade = |ds: &[wolf_diag::Diagnostic]| {
        ds.iter()
            .filter(|d| d.code != wolf_parse::codes::UNCLOSED_DELIMITER)
            .count()
    };
    let added = cascade(&parse.diagnostics).saturating_sub(cascade(&baseline.diagnostics));
    assert!(
        added <= 5,
        "#243 regression: {added} added cascade diagnostics (max 5): {:?}",
        parse.diagnostics
    );
    // And the reading above stays true: `true` is reported exactly
    // once, as the name.
    assert_eq!(
        parse
            .diagnostics
            .iter()
            .filter(|d| d.code == wolf_parse::codes::KEYWORD_AS_IDENT)
            .count(),
        1,
        "the keyword-named parameter is one report"
    );
}

/// The exact #285 counter-example, pinned deterministically: replacing
/// the `{` of the spawned closure's `let v = ch.recv() else |_| {
/// return }` in `corpus/typecheck/closure_return.lu` with `fn` — the
/// nightly's `[replace token 168 at 1183..1184 with \`fn\`]` — drew
/// SIX cascade diagnostics against the structural bound of five.
///
/// The wreck is one: `main`'s body spills to the top level. Five of
/// the six read as the #243 tiers do (the `else` operand, the phantom
/// `fn return`, its parameter list, the `s.spawn(` argument list it
/// closed, and the stray-line fold). The sixth was the SAME fold
/// reported twice, because the spilled body contains a nested
/// `fn clamp(…)` between the two stray runs, and an unambiguous item
/// keyword ended the fold on token identity alone.
///
/// Indentation already says which it is: `fn clamp` sits four columns
/// past the column real declarations sit in, so it is nested inside
/// the wreck, not a sibling of it. The fold looks through it now, and
/// the two runs are one report — the #243 reading (one wreck, one
/// report), applied to the fold instead of to a token. The bound does
/// not move.
#[test]
fn nested_item_inside_a_spilled_body_is_one_stray_run() {
    let f = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../corpus/typecheck/closure_return.lu");
    let src = std::fs::read(&f).expect("read closure_return.lu");
    let probe = b"let v = ch.recv() else |_| {";
    let at = src
        .windows(probe.len())
        .rposition(|w| w == probe)
        .expect("closure_return.lu still spells the spawned closure's `else |_| {`")
        + probe.len()
        - 1;
    assert_eq!(src[at], b'{');
    let mut mutated = src.clone();
    mutated.splice(at..at + 1, b"fn".iter().copied());

    let mut sm = wolf_span::SourceMap::new();
    let baseline = wolf_parse::parse_tokens(&wolf_lex::lex(sm.intern(&f), &src), &src);
    let mfile = sm.intern(&f.with_extension("mut_fn"));
    let parse = wolf_parse::parse_tokens(&wolf_lex::lex(mfile, &mutated), &mutated);
    wolf_ast::verify(&parse.root, &mutated).expect("verifier clean");
    let cascade = |ds: &[wolf_diag::Diagnostic]| {
        ds.iter()
            .filter(|d| d.code != wolf_parse::codes::UNCLOSED_DELIMITER)
            .count()
    };
    let added = cascade(&parse.diagnostics).saturating_sub(cascade(&baseline.diagnostics));
    assert!(
        added <= 5,
        "#285 regression: {added} added cascade diagnostics (max 5): {:?}",
        parse.diagnostics
    );
    // And the reading above stays true: the spilled body is ONE
    // stray-line run, however many nested items sit inside it.
    assert_eq!(
        parse
            .diagnostics
            .iter()
            .filter(|d| d.code == wolf_parse::codes::UNEXPECTED_TOPLEVEL)
            .count(),
        1,
        "a spilled body with a nested `fn` inside it is one report"
    );
}

/// A damaged construct may announce its own extent — one E0202 per
/// opener left unclosed, so the ceiling is how deep the delimiters nest
/// at the damage, not how much damage there is.
///
/// Three is measured, not chosen: over 85 198 mutations the corpus tops
/// out at a `[` inserted inside a call inside a block, which leaves
/// exactly `[`, `(` and `{` open and reports each once. 82% of
/// mutations add no boundary at all, and only 6 reach three. A corpus
/// file that nests deeper is a deliberate ratchet of this number, the
/// way the lane floors work — not a licence to raise it when a wreck
/// gets noisier.
const MAX_BOUNDARY: usize = 3;

/// One corpus file, read and parsed once for every mutation of it.
struct Subject {
    path: PathBuf,
    /// Corpus-relative, `/`-separated: the seed's input.
    rel: String,
    src: Vec<u8>,
    lexed: wolf_lex::Lexed,
    original: wolf_parse::Parse,
    /// The untouched-declaration ledger: top-level items and their
    /// spans in the original parse. Items that are damaged in the
    /// *baseline* (the corpus counter-example files) are exempt — the
    /// property tracks clean declarations staying clean.
    items: Vec<(wolf_ast::SyntaxKind, u32, u32)>,
}

fn corpus_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../corpus")
}

fn subject(f: &Path, sm: &mut wolf_span::SourceMap) -> Subject {
    let root = corpus_root();
    let src = std::fs::read(f).unwrap_or_else(|e| panic!("read {}: {e}", f.display()));
    let lexed = wolf_lex::lex(sm.intern(f), &src);
    let original = wolf_parse::parse_tokens(&lexed, &src);
    let items = original
        .root
        .nodes()
        .filter(|n| n.kind.is_item() && !has_damage(n))
        .map(|n| (n.kind, n.span.lo, n.span.hi))
        .collect();
    let rel = f.strip_prefix(&root).unwrap_or(f);
    Subject {
        path: f.to_path_buf(),
        rel: rel.to_string_lossy().replace('\\', "/"),
        src,
        lexed,
        original,
        items,
    }
}

/// The `iteration`-th mutation of a file. Seed from the CORPUS-RELATIVE
/// path (separators normalized): the explored mutation set must be
/// identical on every platform AND in every checkout location. Seeding
/// from the absolute path made CI and local runs explore different
/// mutations — a red `cargo test --workspace` at a green-CI sha (#20).
fn mutation_of(s: &Subject, iteration: usize) -> Option<Mutation> {
    let seed = fnv(s.rel.as_bytes()) ^ (iteration as u64).wrapping_mul(0x9e37);
    let mut rng = Rng::new(seed);
    pick_mutation(&mut rng, &s.src, &s.lexed.tokens)
}

/// Every invariant one mutation breaks, as messages (empty when it
/// holds), and the mutated source.
fn violations(
    s: &Subject,
    m: &Mutation,
    iteration: usize,
    sm: &mut wolf_span::SourceMap,
) -> (Vec<String>, Vec<u8>) {
    let mut mutated = Vec::with_capacity(s.src.len() + 8);
    mutated.extend_from_slice(&s.src[..m.lo as usize]);
    mutated.extend_from_slice(&m.text);
    mutated.extend_from_slice(&s.src[m.hi as usize..]);
    let delta = m.text.len() as i64 - (m.hi - m.lo) as i64;

    let mfile = sm.intern(&s.path.with_extension(format!("mut{iteration}")));
    let mlexed = wolf_lex::lex(mfile, &mutated);
    let parse = wolf_parse::parse_tokens(&mlexed, &mutated);
    let ctx = || format!("{} [{}]", s.path.display(), m.describe);
    let mut failures: Vec<String> = Vec::new();

    // Invariant 0: complete lossless tree, verifier clean.
    if let Err(e) = wolf_ast::verify(&parse.root, &mutated) {
        failures.push(format!("verifier failed for {}: {e}", ctx()));
        return (failures, mutated);
    }

    // Invariant 1: the parser emits at most 3 diagnostics (5
    // when the mutation unbalances delimiters — see module
    // docs).
    let delims = |bytes: &[u8]| -> Vec<u8> {
        bytes
            .iter()
            .copied()
            .filter(|b| matches!(b, b'(' | b')' | b'[' | b']' | b'{' | b'}'))
            .collect()
    };
    let decl_kw = |bytes: &[u8]| -> Vec<String> {
        let s = String::from_utf8_lossy(bytes).into_owned();
        s.split_whitespace()
            .filter(|w| {
                [
                    "fn", "let", "var", "const", "type", "struct", "enum", "trait", "impl", "use",
                    "import", "pub", "extern", "export", "comptime",
                ]
                .contains(w)
            })
            .map(str::to_owned)
            .collect()
    };
    let removed = &s.src[m.lo as usize..m.hi as usize];
    // Structural: the mutation touches the delimiter skeleton,
    // a declaration keyword, a `;`, an `=`/`=>`, or a `:` —
    // the constructs that key nesting, statement, and binding
    // structure (moving or changing any of them shifts
    // everything downstream; `:` keys `name: type` in params,
    // generic params, fields and lets — losing it inside
    // `fn f[N: type]` legitimately draws one report per
    // enclosing tier, the #20 finding). Everything else must
    // stay within the tight bound.
    let keyed = |bytes: &[u8]| {
        !delims(bytes).is_empty()
            || !decl_kw(bytes).is_empty()
            || bytes.contains(&b';')
            || bytes.contains(&b'=')
            || bytes.contains(&b':')
    };
    // Damage INSIDE a generic parameter list re-keys the whole
    // declaration header (`fn f[N: type](…) -> …`): parameter
    // name, bracket balance, parameter list and return type
    // each report once — one per enclosing tier, the module-doc
    // allowance. Classified structurally by the ORIGINAL tree,
    // not by mutation bytes (#20: deleting the bare `N` is as
    // structural as replacing the `:`).
    let in_generics = |node: &GreenNode| {
        fn hit(n: &GreenNode, lo: u32, hi: u32) -> bool {
            if n.kind == wolf_ast::SyntaxKind::GenericParamList && lo < n.span.hi && hi > n.span.lo
            {
                return true;
            }
            n.nodes().any(|c| hit(c, lo, hi))
        }
        hit(node, m.lo, m.hi)
    };
    let structural = keyed(removed) || keyed(&m.text) || in_generics(&s.original.root);
    let max = if structural { 5 } else { 3 };
    // Baseline diagnostics (the corpus counter-example files)
    // are pre-existing; the property bounds the *added* ones.
    //
    // Two kinds of added diagnostic, counted apart, because they
    // answer different questions and one pays for the other.
    //
    // CASCADE is what this property exists to bound: the parser
    // losing the thread and reporting the same wreck again and
    // again, or misreading the wreckage as new constructs.
    //
    // A BOUNDARY diagnostic (E0202, `this `{` is never closed`)
    // is the opposite. It is the parser saying exactly where the
    // damage ends, once per unclosed opener, and it is the thing
    // that STOPS the wreck from swallowing what follows. Charged
    // to the mutation it made recovery self-defeating: closing a
    // damaged block costs a diagnostic, so a fix for the
    // untouched-declarations invariant below (a block that ends
    // at a sibling-level item keyword) paid for itself by
    // breaking this one — measured, one case fixed for one case
    // broken, a net of zero. The bound was a cap on how well the
    // parser was allowed to recover.
    //
    // Their own budget keeps the teeth: boundaries are bounded
    // per unclosed opener, so a storm of them still fails, and
    // nesting depth in the corpus is what sets the number.
    //
    // Cascade is counted per WRECK SITE (ruling #27, module docs
    // and [`wreck_sites`]); boundaries stay per mutation — they
    // are per unclosed opener already.
    let added = added_diagnostics(&s.original.diagnostics, &parse.diagnostics, m);
    let (bounds, cascade): (Vec<_>, Vec<_>) = added
        .into_iter()
        .partition(|d| d.code == wolf_parse::codes::UNCLOSED_DELIMITER);
    let sites = wreck_sites(&parse.root, &cascade);
    if let Some(worst) = sites.iter().map(Vec::len).max().filter(|&n| n > max) {
        failures.push(format!(
            "{}: {worst} added cascade diagnostics at one wreck site (max {max}; {} \
             site(s), {} in all):\n    {}",
            ctx(),
            sites.len(),
            cascade.len(),
            render_sites(&sites)
        ));
    }
    if bounds.len() > MAX_BOUNDARY {
        failures.push(format!(
            "{}: {} added recovery-boundary diagnostics (max {MAX_BOUNDARY}): {:?}",
            ctx(),
            bounds.len(),
            parse.diagnostics
        ));
    }

    // Invariant 2: untouched declarations parse without error
    // nodes or missing markers (wherever they re-parented) —
    // with the one designed exception, wolf-lang#283: a
    // mutation that puts `else` at the start of a line withdraws
    // the terminator above it (`[gram.lex.newline]`'s lookahead,
    // #276), and the statement that terminator closed may take
    // the `else` in. The reach is one statement by construction
    // (one terminator withheld), and the property asserts
    // exactly that: the token after the withheld terminator IS
    // `else`; at most the ONE item ending at that terminator is
    // exempt; and even that item is still a node of its own
    // kind starting where it started — it grew, it did not
    // vanish. Every other untouched declaration holds as before.
    let withheld = withheld_terminator(&s.lexed.tokens, &mlexed.tokens, &s.src, m.lo);
    if let Some(term) = withheld {
        let next = mlexed
            .tokens
            .iter()
            .find(|t| t.span.lo >= term.hi && !t.span.is_empty())
            .map(|t| t.kind);
        if next != Some(TokenKind::Kw(wolf_lex::Keyword::Else)) {
            failures.push(format!(
                "{}: a terminator was withheld at {}..{} and the next token is not \
                 `else` ({next:?})",
                ctx(),
                term.lo,
                term.hi
            ));
        }
    }
    let exempt = withheld.and_then(|t| {
        s.items
            .iter()
            .position(|&(_, _, hi)| hi == t.hi || hi == t.lo)
    });
    for (idx, &(kind, lo, hi)) in s.items.iter().enumerate() {
        let (mlo, mhi) = if hi <= m.lo {
            (lo, hi)
        } else if lo >= m.hi {
            ((lo as i64 + delta) as u32, (hi as i64 + delta) as u32)
        } else {
            continue; // touched by the mutation
        };
        match find_span(&parse.root, kind, mlo, mhi) {
            Some(node) if !has_damage(node) => {}
            _ if Some(idx) == exempt => {
                if find_start(&parse.root, kind, mlo).is_none() {
                    failures.push(format!(
                        "{}: the statement before a line-leading `else` is no longer a \
                         {kind:?} starting at {mlo}",
                        ctx()
                    ));
                }
            }
            Some(_) => failures.push(format!(
                "{}: untouched {kind:?} at {mlo}..{mhi} contains error nodes",
                ctx()
            )),
            None => failures.push(format!(
                "{}: untouched {kind:?} {lo}..{hi} not found at {mlo}..{mhi}",
                ctx()
            )),
        }
    }
    (failures, mutated)
}

#[test]
fn single_token_mutations_have_bounded_blast_radius() {
    let budget: usize = std::env::var("MUTATE_BUDGET")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(3);
    let root = corpus_root();
    let mut files = Vec::new();
    collect(&root, &mut files);
    files.sort();
    assert!(!files.is_empty(), "corpus not found at {}", root.display());

    let mut sm = wolf_span::SourceMap::new();
    let mut failures: Vec<String> = Vec::new();
    let mut mutations = 0usize;
    for f in &files {
        let s = subject(f, &mut sm);
        for iteration in 0..budget {
            let Some(m) = mutation_of(&s, iteration) else {
                continue;
            };
            mutations += 1;
            let (found, mutated) = violations(&s, &m, iteration, &mut sm);
            // `BLAST_DUMP=<dir>` writes each violating mutation's source,
            // named for its file and iteration, so a nightly red is one
            // `tree_dump` away from its tree.
            if !found.is_empty()
                && let Some(dir) = std::env::var_os("BLAST_DUMP")
            {
                let name = s.rel.replace('/', "__");
                let out = Path::new(&dir).join(format!("{name}.mut{iteration}.lu"));
                std::fs::write(&out, &mutated).expect("write BLAST_DUMP file");
            }
            failures.extend(found);
        }
    }
    eprintln!(
        "blast radius: {} corpus files, {mutations} mutations at budget {budget}, {} violation(s)",
        files.len(),
        failures.len()
    );
    assert!(
        failures.is_empty(),
        "{} violation(s) of the blast-radius property:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

/// The budget-1000 sweep's violations, pinned by (file, iteration) so
/// the PR gauntlet holds them, not only a 1000-budget run nobody
/// schedules. Before s203 the sweep asserted on its FIRST violation, so
/// at 1000 it stopped at #367 and never reported these; collecting
/// every violation found seventeen more (s203's `BLAST_DUMP` run at
/// `d3648d6a`). Each was a recovery path, fixed in the parser; none
/// moved a bound. A corpus edit to one of these files re-rolls its
/// mutations, so a row that stops reproducing its shape is re-derived
/// from a sweep, not deleted.
const SWEEP_1000: &[(&str, usize)] = &[
    ("conc/proc_cap_fault_join.lu", 451),
    ("conc/proc_cap_fault_join.lu", 897),
    ("ct/membrane.lu", 909),
    // s211's budget-1000 sweep at trunk `a3465f87`: `const LIMIT: int
    // = 5` with its `=` replaced by `{` (two iterations roll the same
    // mutation) let the const's recovery eat the NEXT item's column-0
    // `#[link_section(…)]` under the `{` shield.
    ("grammar/attr_section.lu", 498),
    ("grammar/attr_section.lu", 930),
    ("grammar/index_origin_bad.lu", 642),
    ("grammar/index_origin_closure.lu", 367),
    ("grammar/match_arm_at_binding.lu", 442),
    ("grammar/struct_pattern_match_arm.lu", 804),
    ("grammar/struct_pattern_unknown_field.lu", 607),
    ("kernels/ct_tag_compare.lu", 789),
    ("memory/recv_claim_arg_closure.lu", 305),
    ("memory/recv_claim_arg_closure.lu", 808),
    // Rebased onto s202's corpus (trunk `ebba7574`), budget 300 found
    // one more: `pub struct Ring {` with `{` and `pub` swapped reads the
    // field lines as a stray block's broken statements.
    ("memory/versioned_loop_cross_module/ring/ring.lu", 83),
    // wolf-lang#589, the nightly's budget-300 red since kw09 added the
    // file: the `1` of `let A: int = B + 1` replaced with `.` let the
    // dangling `.` take the next line's `let` as a member name and
    // swallow `let B: int = A * 2` whole.
    ("memory/static_init_cycle.lu", 219),
    ("net/inherit_listener.lu", 361),
    ("rows/negative/error_alias_cycle.lu", 976),
    ("typecheck/cast_set.lu", 344),
    ("typecheck/cast_set.lu", 543),
    ("typecheck/cast_set.lu", 876),
    ("typecheck/method_scope/p.lu", 954),
];

#[test]
fn the_budget_1000_sweep_cases_hold() {
    let mut sm = wolf_span::SourceMap::new();
    let mut failures = Vec::new();
    for &(rel, iteration) in SWEEP_1000 {
        let s = subject(&corpus_root().join(rel), &mut sm);
        let m = mutation_of(&s, iteration)
            .unwrap_or_else(|| panic!("{rel} mutation {iteration} no longer picks a target"));
        failures.extend(violations(&s, &m, iteration, &mut sm).0);
    }
    assert!(
        failures.is_empty(),
        "{} of the pinned budget-1000 cases fail:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

/// A pinned case: splice `text` over the `len` bytes that start `skip`
/// bytes into the first `probe` in `src` (named `name`), and return the
/// mutated parse with its wreck sites (cascade only; boundaries counted
/// apart, as in the property).
fn sites_of(
    name: &Path,
    src: &[u8],
    probe: &[u8],
    skip: usize,
    len: usize,
    text: &[u8],
) -> (wolf_parse::Parse, Vec<Vec<wolf_diag::Diagnostic>>) {
    let lo = src
        .windows(probe.len())
        .position(|w| w == probe)
        .unwrap_or_else(|| {
            panic!(
                "{} still spells {:?}",
                name.display(),
                String::from_utf8_lossy(probe)
            )
        })
        + skip;
    let m = Mutation {
        lo: lo as u32,
        hi: (lo + len) as u32,
        text: text.to_vec(),
        describe: String::new(),
    };
    let mut mutated = src.to_vec();
    mutated.splice(lo..lo + len, text.iter().copied());
    let mut sm = wolf_span::SourceMap::new();
    let baseline = wolf_parse::parse_tokens(&wolf_lex::lex(sm.intern(name), src), src);
    let mfile = sm.intern(&name.with_extension("pinned"));
    let parse = wolf_parse::parse_tokens(&wolf_lex::lex(mfile, &mutated), &mutated);
    wolf_ast::verify(&parse.root, &mutated).expect("verifier clean");
    let cascade: Vec<&wolf_diag::Diagnostic> =
        added_diagnostics(&baseline.diagnostics, &parse.diagnostics, &m)
            .into_iter()
            .filter(|d| d.code != wolf_parse::codes::UNCLOSED_DELIMITER)
            .collect();
    let sites = wreck_sites(&parse.root, &cascade)
        .into_iter()
        .map(|s| s.into_iter().cloned().collect())
        .collect();
    (parse, sites)
}

/// [`sites_of`] over a corpus file.
fn pinned_case(
    rel: &str,
    probe: &[u8],
    skip: usize,
    len: usize,
    text: &[u8],
) -> (wolf_parse::Parse, Vec<Vec<wolf_diag::Diagnostic>>) {
    let f = corpus_root().join(rel);
    let src = std::fs::read(&f).unwrap_or_else(|e| panic!("read {rel}: {e}"));
    sites_of(&f, &src, probe, skip, len, text)
}

/// The construct that separates two consecutive sites.
fn separator<'t>(
    root: &'t GreenNode,
    sites: &[Vec<wolf_diag::Diagnostic>],
    i: usize,
) -> &'t GreenNode {
    let reach = sites[i].iter().map(|d| d.primary.span.hi).max().unwrap();
    let next = sites[i + 1][0].primary.span.lo;
    intact_between(root, reach, next).expect("an intact construct between the sites")
}

/// wolf-lang#367, the nightly's budget-1000 `conc/capture_mut_arg.lu
/// [replace token 30 at 520..525 with \`match\`]`, pinned: `scope s {`
/// becomes `match s {`, and each of the two `s.spawn(fn() { … })` lines
/// is read as a match arm. At trunk `12a56b22` that was four cascade
/// diagnostics against the tight bound of three — `spawn` as a path
/// segment (E0008) and the `=>` missing at the `fn` (E0201), at each
/// line.
///
/// Ruling #27: two separate places, two problems. The tree says they
/// are separate, which is the rule's whole test: the first arm's body is
/// the closure `fn() { bump(mut n) }`, read cleanly, and its statement
/// `bump(mut n)` is an intact construct lying wholly between the two
/// sites.
///
/// The issue read the arm BETWEEN the two as intact, and the arm fold's
/// reset as the design working; neither held. That arm is the stray `)`
/// as an arm — an error node whose report the fold swallowed — and the
/// fold counted its silence as health and reset. s203 resets the fold on
/// a clean arm only, so the second line's missing `=>` folds into the
/// first's: three diagnostics, still two sites (E0008 and E0201, then
/// E0008). The rule is load-bearing on the three-line shape below.
#[test]
fn scope_read_as_match_is_two_wreck_sites() {
    let (parse, sites) = pinned_case(
        "conc/capture_mut_arg.lu",
        b"scope s {",
        0,
        b"scope".len(),
        b" match ",
    );
    let shape: Vec<Vec<&str>> = sites
        .iter()
        .map(|s| s.iter().map(|d| d.code.as_str()).collect())
        .collect();
    assert_eq!(
        shape,
        [vec!["E0008", "E0201"], vec!["E0008"]],
        "two wreck sites: {:?}",
        parse.diagnostics
    );
    assert_eq!(
        separator(&parse.root, &sites, 0).kind,
        wolf_ast::SyntaxKind::ExprStmt,
        "it is `bump(mut n)`"
    );
}

/// The ruling's rule where it decides the answer: the #367 shape with a
/// third spawn line. Four cascade diagnostics in all — over the tight
/// bound of three, so a count of diagnostics fails it — at three
/// separate places, each one statement of the original, each site
/// separated from the next by the closure body it read intact. Three
/// problems, three sites, each within the bound.
#[test]
fn three_separate_breaks_are_three_sites_not_a_cascade() {
    let src = b"fn bump(mut k: int) {\n    k = k + 1\n}\n\nfn main() -> !int {\n    var n = 0\n    scope s {\n        s.spawn(fn() { bump(mut n) })\n        s.spawn(fn() { bump(mut n) })\n        s.spawn(fn() { bump(mut n) })\n    }\n    0\n}\n";
    let (parse, sites) = sites_of(
        Path::new("three_spawns.lu"),
        src,
        b"scope s {",
        0,
        b"scope".len(),
        b" match ",
    );
    let total: usize = sites.iter().map(Vec::len).sum();
    assert!(
        total > 3,
        "over the tight bound by count: {:?}",
        parse.diagnostics
    );
    assert_eq!(sites.len(), 3, "three sites: {sites:?}");
    assert!(sites.iter().all(|s| s.len() <= 3), "each within the bound");
    for i in 0..2 {
        assert_eq!(
            separator(&parse.root, &sites, i).kind,
            wolf_ast::SyntaxKind::ExprStmt
        );
    }
}

/// wolf-lang#544, the nightly red since `abf4e5cf`: `memory/
/// recv_view_arg_outside_write.lu [replace token 2 at 644..645 with
/// \`let\`]`, pinned. The struct's `{` becomes `let`: `struct V` has no
/// body (E0201), and the body is read as ONE `let` with three valueless
/// binders, `let x: int, y: int, z: int,`, then the closing `}`.
///
/// Under ruling #27 this is ONE site, and that is the rule having
/// teeth: nothing between any two of its reports is an intact construct
/// (binders are not statements, and each one carries a missing
/// initializer). At trunk it was six against five: one report per
/// valueless binder (D63's letter), and the `}` reported twice on one
/// token — E0207 for the binder the trailing comma promised, E0203 for
/// the same `}` as a stray top-level line. The parser now says one
/// thing per token, and the group's valueless binders once, every one
/// labelled: three, one site.
#[test]
fn struct_body_read_as_let_is_one_wreck_site_within_the_bound() {
    let (parse, sites) = pinned_case(
        "memory/recv_view_arg_outside_write.lu",
        b"struct V {",
        b"struct V ".len(),
        1,
        b" let ",
    );
    assert_eq!(sites.len(), 1, "one wreck site, not several: {sites:?}");
    assert!(
        sites[0].len() <= 5,
        "#544 regression: {} cascade diagnostics at one site (max 5, structural): {:?}",
        sites[0].len(),
        parse.diagnostics
    );
    // And the reading above stays true: the closing `}` is one report,
    // and the three binders are one report naming all three.
    let brace = sites[0].iter().map(|d| d.primary.span.lo).max().unwrap();
    assert_eq!(
        parse
            .diagnostics
            .iter()
            .filter(|d| d.primary.span.lo == brace)
            .count(),
        1,
        "the stray `}}` is reported once: {:?}",
        parse.diagnostics
    );
    let group: Vec<_> = parse
        .diagnostics
        .iter()
        .filter(|d| d.message.starts_with("this binding has no value"))
        .collect();
    assert_eq!(
        group.len(),
        1,
        "the valueless group is one report: {group:?}"
    );
    assert_eq!(group[0].secondary.len(), 2, "naming the other two binders");
}

/// The nightly's budget-300 red at trunk `b333b9da` (2026-11-13 to
/// 11-15), pinned by its (file, iteration):
/// `grammar/match_nested_bare_variant_guard.lu [swap tokens 82/83 at
/// 704..708]`, four cascade diagnostics at one site against the tight
/// bound of three. The swap is in `main`'s header, not in the match the
/// file is about: `fn main() -> !int {` becomes `fn main() -> int! {`,
/// and the `!` left after the return type reads the body's `{` as an
/// error row.
///
/// The row reads `print` as a row entry and the call's arguments,
/// `(say(W.K(Kind.Food, 5)))`, as the entry's payload, a type list. A
/// payload that is not a type ends the row: one report, then the escape
/// (`5c965297`). But a call nested in a call is a tuple type nested in a
/// tuple type, and each list kept its own one-report latch (#420), so the
/// one payload reported three times: the `(` after `say`, the `(` after
/// `W.K`, and the `5`. The fourth was the body's next line, spilled to the
/// top level as a stray run.
///
/// A list nested inside one that has already reported is that list's
/// wreck, as a nested argument list is. The payload is one report and the
/// spilled body one more: two, at one site.
#[test]
fn a_call_read_as_an_error_row_payload_is_one_report() {
    const FILE: &str = "grammar/match_nested_bare_variant_guard.lu";
    const ITERATION: usize = 167;
    // The property's own mutation, so the failure reads as the nightly's.
    let mut sm = wolf_span::SourceMap::new();
    let s = subject(&corpus_root().join(FILE), &mut sm);
    let m = mutation_of(&s, ITERATION)
        .unwrap_or_else(|| panic!("{FILE} mutation {ITERATION} no longer picks a target"));
    assert_eq!(
        m.describe, "swap tokens 82/83 at 704..708",
        "{FILE} mutation {ITERATION} no longer rolls the nightly's swap"
    );
    let (found, _) = violations(&s, &m, ITERATION, &mut sm);
    assert!(found.is_empty(), "{}", found.join("\n"));

    // And the reading above, spelled as the splice.
    let (parse, sites) = pinned_case(
        FILE,
        b"fn main() -> !int {",
        b"fn main() -> ".len(),
        b"!int".len(),
        b" int! ",
    );
    let shape: Vec<Vec<&str>> = sites
        .iter()
        .map(|s| s.iter().map(|d| d.code.as_str()).collect())
        .collect();
    assert_eq!(
        shape,
        [vec!["E0201", "E0203"]],
        "the payload once and the spilled body once: {:?}",
        parse.diagnostics
    );
}

/// The exact #283 counter-example, pinned deterministically (no
/// seed) so it runs in the ordinary gauntlet, not only the nightly:
/// replacing the `fn` of `fn main` in
/// `corpus/lints/ancestor_import/main.lu` with `else` — the nightly's
/// `[replace token 8 at 311..313 with \`else\`]`. Before #276 the
/// `else` was an orphan reported where it stood; with
/// `[gram.lex.newline]`'s lookahead, the newline after `use
/// outer.inner` inserts no terminator, so that declaration continues
/// into the `else` and takes the wreck in as its own error node.
/// Disposition (a) of #283: the property admits exactly this — the
/// terminator withheld is the one before the `else`, the ONE
/// declaration it closed is the only one that moves, and it is still
/// a `UseDecl` beginning at the same byte. The declaration above it
/// (`use outer`) parses clean at its original span, and the wreck is
/// one diagnostic. (b) — narrowing the lookahead to `else` followed by
/// `{` or `if` — was declined: it would buy the property nothing a
/// reader wants (a bare `else` on its own line is an error either way,
/// reported once either way) at the price of one more layout rule in
/// the clause and a divergence from wolf-interp's mirror (#75), which
/// copied the wide form.
#[test]
fn line_leading_else_reaches_exactly_one_statement_back() {
    let f =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../corpus/lints/ancestor_import/main.lu");
    let src = std::fs::read(&f).expect("read ancestor_import/main.lu");
    let probe = b"\n\nfn main()";
    let start = src
        .windows(probe.len())
        .position(|w| w == probe)
        .expect("ancestor_import/main.lu still spells `fn main()` after a blank line")
        + 2;
    assert_eq!(&src[start..start + 2], b"fn");
    let mut mutated = src.clone();
    mutated.splice(start..start + 2, b" else ".iter().copied());

    let mut sm = wolf_span::SourceMap::new();
    let lexed = wolf_lex::lex(sm.intern(&f), &src);
    let baseline = wolf_parse::parse_tokens(&lexed, &src);
    let items: Vec<(wolf_ast::SyntaxKind, u32, u32)> = baseline
        .root
        .nodes()
        .filter(|n| n.kind.is_item() && !has_damage(n))
        .map(|n| (n.kind, n.span.lo, n.span.hi))
        .collect();
    let uses: Vec<_> = items
        .iter()
        .filter(|(k, _, _)| *k == wolf_ast::SyntaxKind::UseDecl)
        .collect();
    assert_eq!(uses.len(), 2, "the file declares its two `use` items");

    let mfile = sm.intern(&f.with_extension("mut_else"));
    let mlexed = wolf_lex::lex(mfile, &mutated);
    let parse = wolf_parse::parse_tokens(&mlexed, &mutated);
    wolf_ast::verify(&parse.root, &mutated).expect("verifier clean");
    let added = parse
        .diagnostics
        .len()
        .saturating_sub(baseline.diagnostics.len());
    assert!(
        added <= 5,
        "#283 regression: {added} added parser diagnostics (max 5, structural): {:?}",
        parse.diagnostics
    );

    // The terminator withheld is the one right before the `else`, and
    // it closed the second `use`.
    let term = withheld_terminator(&lexed.tokens, &mlexed.tokens, &src, start as u32)
        .expect("the newline before the mutated `else` no longer inserts a terminator");
    let &(kind2, lo2, hi2) = uses[1];
    assert!(
        term.hi == hi2 || term.lo == hi2,
        "the withheld terminator ends `use outer.inner`"
    );
    // The first `use` is untouched and clean at its own span.
    let &(kind1, lo1, hi1) = uses[0];
    let first = find_span(&parse.root, kind1, lo1, hi1).expect("`use outer` still at its span");
    assert!(!has_damage(first), "`use outer` parses clean");
    // The second took the `else` in: no longer clean at its old
    // extent, still a `UseDecl` starting at the same byte.
    let old = find_span(&parse.root, kind2, lo2, hi2);
    assert!(
        old.is_none_or(has_damage),
        "the reach-back is real: `use outer.inner` is not clean at its old extent"
    );
    let grown = find_start(&parse.root, kind2, lo2)
        .expect("`use outer.inner` is still a UseDecl starting where it started");
    assert!(
        has_damage(grown),
        "the wreck is inside the declaration that took the `else`"
    );
    assert!(
        grown.span.hi > start as u32,
        "the declaration grew to absorb the `else`, not the other way round"
    );
}

/// A nightly mutation pinned by its splice: `new` over the `old` that
/// starts `prefix.len()` bytes into `probe`. The wreck stays within the
/// tight bound; past that, it is one report, at the splice, and the
/// statement after it (`next`: its kind, and the text it starts with in
/// the original file) is read clean where the splice moved it.
fn assert_nightly_case(
    rel: &str,
    probe: &[u8],
    prefix: &[u8],
    old: &[u8],
    new: &[u8],
    next: (wolf_ast::SyntaxKind, &[u8]),
) {
    let f = corpus_root().join(rel);
    let src = std::fs::read(&f).unwrap_or_else(|e| panic!("read {rel}: {e}"));
    let (parse, sites) = sites_of(&f, &src, probe, prefix.len(), old.len(), new);
    assert!(
        !sites.is_empty(),
        "{rel}: the mutation must still be diagnosed"
    );
    let worst = sites.iter().map(Vec::len).max().unwrap();
    assert!(
        worst <= 3,
        "{rel}: {worst} added cascade diagnostics at one wreck site (max 3): {:?}",
        parse.diagnostics
    );
    let splice = src.windows(probe.len()).position(|w| w == probe).unwrap() + prefix.len();
    let report = &sites[0][0].primary.span;
    assert!(
        sites.len() == 1
            && sites[0].len() == 1
            && report.lo as usize >= splice
            && report.hi as usize <= splice + new.len(),
        "{rel}: one report, at the splice: {:?}",
        parse.diagnostics
    );
    let (kind, text) = next;
    let at = src
        .windows(text.len())
        .position(|w| w == text)
        .unwrap_or_else(|| panic!("{rel} still spells {:?}", String::from_utf8_lossy(text)));
    assert!(at >= splice + old.len(), "{rel}: `next` follows the splice");
    let moved = (at + new.len() - old.len()) as u32;
    let stmt = find_start(&parse.root, kind, moved)
        .unwrap_or_else(|| panic!("{rel}: no {kind:?} starts at {moved} after the wreck"));
    assert!(
        !has_damage(stmt),
        "{rel}: the {kind:?} after the wreck is read clean"
    );
}

// Nightly budget 300: without the newline terminator after the stray
// comma, the next statement's call arguments look like group binders.
#[test]
fn nightly_missing_var_value_does_not_rekey_next_call() {
    assert_nightly_case(
        "fs/set_times_fd.lu",
        b"var valid_handle = false",
        b"var valid_handle = ",
        b"false",
        b" , ",
        (
            wolf_ast::SyntaxKind::ExprStmt,
            b"fs_set_times_fd(999999, 0, -1,",
        ),
    );
}

// #1231: with `in` replaced by `match`, the body of the for loop
// gets read as arms of a match expression in the iterable slot.
#[test]
fn nightly_missing_in_does_not_rekey_for_body() {
    assert_nightly_case(
        "memory/for_binding_store_map.lu",
        b"for m in maps",
        b"for m ",
        b"in",
        b" match ",
        (wolf_ast::SyntaxKind::AssignStmt, b"m[\"k\"] = 9"),
    );
}

// #1231: replacing the callee with a comma makes the parenthesized
// arguments look like another binder, rather than a broken initializer.
#[test]
fn nightly_missing_callee_does_not_rekey_arguments() {
    assert_nightly_case(
        "net/connect_within_invalid.lu",
        b"let b = tag(",
        b"let b = ",
        b"tag",
        b" , ",
        (wolf_ast::SyntaxKind::ExprStmt, b"print(\"{a} {b}\")"),
    );
}

/// What a reader of `source` is told, the lexer's reports first: each code
/// with the character it points at.
fn reports(source: &str) -> Vec<String> {
    let mut sm = wolf_span::SourceMap::new();
    let file = sm.intern(Path::new("hole.lu"));
    let lexed = wolf_lex::lex(file, source.as_bytes());
    let parse = wolf_parse::parse_tokens(&lexed, source.as_bytes());
    wolf_ast::verify(&parse.root, source.as_bytes()).expect("verifier clean");
    let said = |d: &wolf_diag::Diagnostic| {
        let at = source[d.primary.span.lo as usize..].chars().next();
        format!("{} {}", d.code, at.unwrap_or(' '))
    };
    let lexer = lexed.diagnostics.iter().map(said);
    lexer.chain(parse.diagnostics.iter().map(said)).collect()
}

// Nightly budget 300: a `{` in place of the value in the first of six
// holes keeps that hole open, so the rest of the string is read as code
// and each later `{x:e}` as a block with a broken statement.
#[test]
fn nightly_a_hole_that_stays_open_is_one_wreck() {
    let (parse, sites) = pinned_case(
        "strings/float_nonfinite_text.lu",
        b"{x:.2}|{x:e}|{x:E}",
        1,
        1,
        b" { ",
    );
    assert_eq!(sites.len(), 1, "{:?}", parse.diagnostics);
    assert_eq!(sites[0].len(), 1, "{:?}", parse.diagnostics);
}

/// A hole that stays open takes the string's end and the `)` with it. The
/// lexer says that the string never closes, and the same of its last quote,
/// which opens another. The parser says where the hole went wrong and that
/// the `(` is open: once each, however many holes follow, and nothing about
/// the next line.
#[test]
fn a_broken_hole_reports_once_however_long_the_string_is() {
    for holes in [0, 1, 6, 40] {
        let text = "|{x:e}".repeat(holes);
        let source = format!("fn f(x: f64) {{\n    print(\"{{ {{ :.2}}{text}\")\n    g(x)\n}}\n");
        assert_eq!(
            reports(&source),
            ["E0102 \"", "E0102 \"", "E0201 :", "E0202 ("],
            "{holes} holes: {source}"
        );
    }
}

/// Mistakes in separate statements of one hole, in separate holes, and in
/// the statement after the string are separate reports.
#[test]
fn separate_mistakes_round_a_hole_each_report() {
    for source in [
        "fn f() {\n    print(\"{ { a b; c d } }\")\n}\n",
        "fn f() {\n    print(\"\"\"\n        { {\n            a b\n            c d\n        } }\n        \"\"\")\n}\n",
        "fn f() {\n    print(\"{ { a b } } {g} { { c d } }\")\n}\n",
        "fn f() {\n    print(\"{ { a b } }\")\n    c d\n}\n",
    ] {
        assert_eq!(reports(source), ["E0201 b", "E0201 d"], "{source}");
    }
}

/// The other reading of a `match` after a missing `in`: when the brace
/// after its scrutinee holds arms, the `match` is the iterable of a loop
/// that only lost its `in`, and the loop's own brace follows it. The
/// #1231 recovery leaves only a statement-shaped brace to the loop.
#[test]
fn a_match_iterable_keeps_its_arms_when_the_in_is_missing() {
    let source = b"fn f() {\n    for n in match x { _ => [1], } { n }\n}\n";
    let (parse, sites) = sites_of(
        Path::new("match_iterable.lu"),
        source,
        b"for n in match",
        b"for n ".len(),
        b"in".len(),
        b" ",
    );
    assert!(
        sites.len() == 1 && sites[0].len() == 1,
        "only the missing `in` is reported: {:?}",
        parse.diagnostics
    );
    // The splice keeps every offset.
    let at = source.windows(3).position(|w| w == b"for").unwrap() as u32;
    let looped = find_start(&parse.root, wolf_ast::SyntaxKind::ForExpr, at).expect("the for loop");
    let iterable = looped
        .child_node(wolf_ast::SyntaxKind::MatchExpr)
        .expect("the match is the loop's iterable");
    assert!(
        iterable
            .child_node(wolf_ast::SyntaxKind::MatchArm)
            .is_some()
            && !has_damage(iterable),
        "the match keeps its arm, read clean"
    );
    let body = looped
        .child_node(wolf_ast::SyntaxKind::Block)
        .expect("the loop keeps its body");
    assert!(!has_damage(body), "the loop's body is read clean");
}

/// The comma after a missing value still continues a binder group when
/// a plain binder follows it: `let a = , b = 2` reports the missing
/// value once and keeps `b = 2` in the group, so `b` is still declared.
/// After such a comma only a plain `name =` or `name:` keeps the group
/// going; anything else, a destructuring binder included, is skipped
/// with the rest of the line under the missing value's one report.
#[test]
fn a_binder_after_a_missing_value_stays_in_the_group() {
    let source = b"fn f() -> int {\n    let a = 1, b = 2\n    b\n}\n";
    let (parse, sites) = sites_of(
        Path::new("group_missing_value.lu"),
        source,
        b"let a = 1",
        b"let a = ".len(),
        b"1".len(),
        b" ",
    );
    assert!(
        sites.len() == 1 && sites[0].len() == 1,
        "only the missing value is reported: {:?}",
        parse.diagnostics
    );
    // The splice keeps every offset.
    let at = source.windows(5).position(|w| w == b"b = 2").unwrap() as u32;
    let binder = find_start(&parse.root, wolf_ast::SyntaxKind::Binder, at)
        .expect("`b = 2` is a binder of the group");
    assert!(!has_damage(binder), "`b = 2` is read clean");
}
