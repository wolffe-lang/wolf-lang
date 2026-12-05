//! Corpus header directives.
//!
//! A corpus file's leading `//!` block carries at most four directive keys:
//!
//! ```text
//! //! check: pass | fail(E0312) | run(exit=0) | run(exit=nonzero) | run(exit=trap)
//! //! phase: none|lex|parse|resolve|typecheck|mem|wir|run
//! //! conforms: mem.region.freeze, err.row.union
//! //! warns: E0802, W1301
//! //! forward: borrow expressions are not implemented
//! ```
//!
//! Non-directive `//!` lines are prose and ignored. The directive language
//! stays tiny — extend only under review (`warns:` added by `5fb500e`,
//! `forward:` by `04daf40`).
//!
//! `warns:` is the warning ledger (`5fb500e`): the exact set of warning codes
//! this file is expected to fire. A file without the directive must run
//! warning-clean — the repo's own `--deny-warnings` posture, enforced by
//! `cargo xtask corpus` — and a file *with* it must fire exactly the
//! declared codes (a reviewed-allow is a visible header, never a silent
//! suppression).
//!
//! `forward:` is the intention marker (`04daf40`). Its value names the
//! unimplemented construct the compiler stops on, and it declares that
//! this file's `check:` pins behaviour wolfgang does not implement yet:
//! the file is an *intention*, not an enforced rule, and every count
//! that separates the two reads this directive. It is load-bearing in
//! both directions, enforced by `cargo xtask corpus` — a `fail(CODE)`
//! file the compiler declines must carry it, and a file carrying it
//! that the compiler no longer declines is a stale marker over a pin
//! that has landed. `cargo xtask diag-catalog --check` reads it too:
//! it is the only way a corpus file may pin a code the catalog has
//! never heard of.
use std::path::{Path, PathBuf};

use std::collections::BTreeSet;

/// Canonical phase ladder. Order matters: later phases include earlier.
pub const PHASES: [&str; 8] = [
    "none",
    "lex",
    "parse",
    "resolve",
    "typecheck",
    "mem",
    "wir",
    "run",
];

/// The `check:` expectation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Check {
    /// Compiles clean through its declared phase.
    Pass,
    /// Rejected with this diagnostic code (e.g. `E0312`).
    Fail(String),
    /// Runs to completion with this outcome.
    Run(RunExpect),
}

/// Expected run outcome for `check: run(...)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunExpect {
    /// `exit=N`, `exit=nonzero`, or `exit=trap` (deterministic fault per
    /// the trap vocabulary).
    pub exit: ExitExpect,
    /// Optional `stdout="..."` exact match.
    pub stdout: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExitExpect {
    Code(i32),
    /// `exit=nonzero` (wolf-lang#399, wolf-lang#371): the program was built, ran,
    /// and exited with a status other than 0 — the outcome CLASS, never
    /// the number, for the places the spec leaves the number
    /// implementation-specified (`[conc.proc.root]`). Matches an
    /// `exit(N)` verdict with N != 0 only: a trap is its own outcome
    /// class with its own spelling, and a program that did not compile
    /// is credited no run claim at all (`[conf.directive.check]`).
    Nonzero,
    /// `exit=trap` (any kind) or `exit=trap(kind)` with a kind from the
    /// closed vocabulary (overflow, div-zero, bounds, use-after-move,
    /// exclusivity, region-fault, stale-handle, alloc-contract, assert,
    /// race, ub, deadlock).
    Trap(Option<String>),
}

impl ExitExpect {
    /// Does an observation record's `verdict` satisfy this expectation?
    /// A `fail(..)` or `unsupported` verdict satisfies none of them.
    pub fn matches(&self, verdict: &str) -> bool {
        match self {
            ExitExpect::Code(n) => verdict == format!("exit({n})"),
            ExitExpect::Nonzero => verdict
                .strip_prefix("exit(")
                .and_then(|v| v.strip_suffix(')'))
                .and_then(|v| v.parse::<i64>().ok())
                .is_some_and(|n| n != 0),
            ExitExpect::Trap(None) => verdict.starts_with("trap("),
            ExitExpect::Trap(Some(kind)) => verdict == format!("trap({kind})"),
        }
    }
}

/// The closed trap-kind vocabulary (spec 02 §7 assigns them;
/// `deadlock` added by the spec/03 amendment `[conc.deadlock.trap]` —
/// the deliberate `[conf.trap.set]` revision, `f0da6e6` aligning the
/// harness with spec/05's 12-kind set).
pub const TRAP_KINDS: [&str; 14] = [
    "overflow",
    "div-zero",
    "bounds",
    "use-after-move",
    "exclusivity",
    "region-fault",
    "stale-handle",
    "alloc-contract",
    "assert",
    "race",
    "ub",
    "deadlock",
    "stack-overflow",
    "argument-utf8",
];

/// Parsed header block of one corpus file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Directives {
    pub check: Option<Check>,
    pub phase: Option<String>,
    pub conforms: Vec<String>,
    /// `warns: E0802, W1301` — the exact warning codes this file is
    /// expected to fire (sorted, deduped). Empty = must be
    /// warning-clean (the `5fb500e` `--deny-warnings` posture).
    pub warns: Vec<String>,
    /// `member:` as written: `Some(true)` / `Some(false)`, `None` when
    /// the key is absent. Membership itself is answered by
    /// [`is_member`](Self::is_member) (plain files are members).
    pub member: Option<bool>,
    /// `forward: <reason>` — this file's `check:` pins behaviour that is
    /// not implemented yet, and the reason names the construct the
    /// compiler stops on (`04daf40`). An intention, not an enforced rule; the
    /// counts keep the two apart on the strength of this field.
    pub forward: Option<String>,
    /// `fmt: relaid` — this file pins a source layout the formatter
    /// re-lays (`[gram.fmt.canon]`'s one exception, wolf-lang#276): the
    /// canon gates (`xtask fmt-lu`, wolf_fmt's stability property) read
    /// past it; every other gate treats it as any entry.
    pub relaid: bool,
}

impl Directives {
    /// Every diagnostic code this header pins: the `check: fail(CODE)`
    /// rejection first, then each `warns:` code. What a reader of the
    /// corpus is entitled to look up in the catalog.
    /// Is this file a member of its directory's module — compiled
    /// through its entry, never conform-run directly — rather than a
    /// runnable entry? An explicit `member:` decides; otherwise a file
    /// with no entry machinery at all (neither `check:` nor `phase:`)
    /// is a member by default (`[conf.directive.standalone]`).
    pub fn is_member(&self) -> bool {
        match self.member {
            Some(v) => v,
            None => self.check.is_none() && self.phase.is_none(),
        }
    }

    pub fn pinned_codes(&self) -> Vec<&str> {
        let mut out = Vec::new();
        if let Some(Check::Fail(code)) = &self.check {
            out.push(code.as_str());
        }
        out.extend(self.warns.iter().map(String::as_str));
        out
    }
}

/// Parse the leading `//!` block of `src`. Errors are human-readable and
/// name the offending line (1-based).
pub fn parse_directives(src: &str) -> Result<Directives, String> {
    let mut d = Directives::default();
    // wolf-lang#236: a leading byte order mark is stripped, as the lexer
    // and the module-membership scan strip it — the header block
    // starts behind it (`corpus/grammar/bom_at_start.lu`).
    let src = src.strip_prefix('\u{feff}').unwrap_or(src);
    for (i, line) in src.lines().enumerate() {
        let line = line.trim_start();
        // wolf-lang#79: an executable script opens with `#!`, which the lexer
        // takes as trivia at byte 0. The header block starts after it.
        if i == 0 && line.starts_with("#!") {
            continue;
        }
        let Some(rest) = line.strip_prefix("//!") else {
            break; // header block ends at the first non-`//!` line
        };
        let rest = rest.trim();
        let lineno = i + 1;
        if let Some(v) = rest.strip_prefix("check:") {
            if d.check.is_some() {
                return Err(format!("line {lineno}: duplicate `check:` directive"));
            }
            d.check = Some(parse_check(v.trim()).map_err(|e| format!("line {lineno}: {e}"))?);
        } else if let Some(v) = rest.strip_prefix("phase:") {
            let v = v.trim();
            if !PHASES.contains(&v) {
                return Err(format!(
                    "line {lineno}: unknown phase `{v}` (canonical: {})",
                    PHASES.join(", ")
                ));
            }
            if d.phase.is_some() {
                return Err(format!("line {lineno}: duplicate `phase:` directive"));
            }
            d.phase = Some(v.to_string());
        } else if let Some(v) = rest.strip_prefix("conforms:") {
            d.conforms.extend(
                v.split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty()),
            );
        } else if let Some(v) = rest.strip_prefix("warns:") {
            for code in v.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                let b = code.as_bytes();
                let shaped = b.len() == 5
                    && matches!(b[0], b'E' | b'W')
                    && b[1..].iter().all(u8::is_ascii_digit);
                if !shaped {
                    return Err(format!(
                        "line {lineno}: bad `warns:` code `{code}` (codes look like W1301)"
                    ));
                }
                d.warns.push(code.to_string());
            }
            d.warns.sort();
            d.warns.dedup();
        } else if let Some(v) = rest.strip_prefix("forward:") {
            let v = v.trim();
            if v.is_empty() {
                return Err(format!(
                    "line {lineno}: `forward:` needs a reason — name the construct that is not \
                     implemented yet"
                ));
            }
            if d.forward.is_some() {
                return Err(format!("line {lineno}: duplicate `forward:` directive"));
            }
            d.forward = Some(v.to_string());
        } else if let Some(v) = rest.strip_prefix("fmt:") {
            match v.trim() {
                "relaid" => d.relaid = true,
                other => {
                    return Err(format!(
                        "line {lineno}: bad `fmt:` value `{other}` (the one value is `relaid`: \
                         a layout the formatter re-lays, [gram.fmt.canon])"
                    ));
                }
            }
        } else if let Some(v) = rest.strip_prefix("member:") {
            if d.member.is_some() {
                return Err(format!("line {lineno}: duplicate `member:` directive"));
            }
            match v.trim() {
                "true" => d.member = Some(true),
                "false" => d.member = Some(false),
                other => return Err(format!("line {lineno}: bad member value `{other}`")),
            }
        }
        // any other `//!` line is prose
    }
    // [conf.directive.member]: a member file carries neither `check:`
    // nor `phase:` — a marked member with entry machinery is a
    // contradiction, not a preference.
    if d.member == Some(true) && (d.check.is_some() || d.phase.is_some()) {
        return Err(
            "`member: true` contradicts `check:`/`phase:` — a member file carries neither              ([conf.directive.member])"
                .to_string(),
        );
    }
    Ok(d)
}

fn parse_check(v: &str) -> Result<Check, String> {
    if v == "pass" {
        return Ok(Check::Pass);
    }
    if let Some(code) = v.strip_prefix("fail(").and_then(|s| s.strip_suffix(')')) {
        let code = code.trim();
        if code.is_empty() {
            return Err("`fail(...)` needs a diagnostic code".into());
        }
        return Ok(Check::Fail(code.to_string()));
    }
    if let Some(args) = v.strip_prefix("run(").and_then(|s| s.strip_suffix(')')) {
        return parse_run(args).map(Check::Run);
    }
    Err(format!(
        "bad `check:` value `{v}` (expected pass | fail(CODE) | run(exit=..))"
    ))
}

fn parse_run(args: &str) -> Result<RunExpect, String> {
    let mut exit = None;
    let mut stdout = None;
    for part in split_args(args) {
        let part = part.trim();
        if let Some(v) = part.strip_prefix("exit=") {
            exit = Some(if v == "trap" {
                ExitExpect::Trap(None)
            } else if v == "nonzero" {
                ExitExpect::Nonzero
            } else if let Some(kind) = v.strip_prefix("trap(").and_then(|s| s.strip_suffix(')')) {
                let kind = kind.trim();
                if !TRAP_KINDS.contains(&kind) {
                    return Err(format!(
                        "unknown trap kind `{kind}` (closed set: {})",
                        TRAP_KINDS.join(", ")
                    ));
                }
                ExitExpect::Trap(Some(kind.to_string()))
            } else {
                ExitExpect::Code(
                    v.parse::<i32>()
                        .map_err(|_| format!("bad exit value `{v}`"))?,
                )
            });
        } else if let Some(v) = part.strip_prefix("stdout=") {
            let v = v
                .strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
                .ok_or_else(|| format!("stdout value must be quoted, got `{v}`"))?;
            stdout = Some(unescape_stdout(v));
        } else if !part.is_empty() {
            return Err(format!("unknown run() argument `{part}`"));
        }
    }
    let exit = exit.ok_or("run() requires exit=")?;
    Ok(RunExpect { exit, stdout })
}

/// Decode the escape set of a `stdout="…"` directive value (`5be3dd2` —
/// multi-print expectations need real newlines): `\n`, `\r`, `\t`,
/// `\\`, `\"` (`\r` added by `21b129e`, wolf-lang#128 — protocol corpora
/// assert CRLF). Anything else keeps the backslash literally (the
/// directive language stays small).
fn unescape_stdout(v: &str) -> String {
    let mut out = String::with_capacity(v.len());
    let mut chars = v.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some('t') => out.push('\t'),
            Some('\\') => out.push('\\'),
            Some('"') => out.push('"'),
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
}

/// Split run() args on commas that are outside double quotes.
fn split_args(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut depth_quote = false;
    let mut start = 0;
    for (i, c) in s.char_indices() {
        match c {
            '"' => depth_quote = !depth_quote,
            ',' if !depth_quote => {
                out.push(&s[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    out.push(&s[start..]);
    out
}

/// Position of a phase on the canonical ladder.
pub fn phase_rank(phase: &str) -> Option<usize> {
    PHASES.iter().position(|p| *p == phase)
}

/// One diagnostic code a corpus file pins, carrying the forward-pin
/// marking of the file that pins it (`04daf40`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pin {
    pub code: String,
    pub file: String,
    pub forward: Option<String>,
}

/// The corpus half of the catalog gate (`04daf40`): a code the corpus pins
/// must be one the compiler can emit, or a declared forward pin.
///
/// The catalog gate used to run in one direction only — registry to
/// docs — so a corpus file could depend on a code that existed nowhere
/// and the gate stayed green. It did: from the day it was written,
/// `fail(E1003)` was pinned against a code no catalog entry described
/// and no code path produced, and every count that read the corpus
/// treated it as a rule the compiler enforces.
///
/// Returns `(forward, unbacked)`: `forward` is the pins on undocumented
/// codes whose file says, in its header, that this is behaviour we
/// intend rather than behaviour we enforce — publishable, and honest;
/// `unbacked` is the pins on undocumented codes that claim nothing, and
/// each one is a gate failure.
pub fn audit_pins<'a>(
    pins: &'a [Pin],
    documented: &BTreeSet<String>,
) -> (Vec<&'a Pin>, Vec<&'a Pin>) {
    let mut forward = Vec::new();
    let mut unbacked = Vec::new();
    for pin in pins {
        if documented.contains(&pin.code) {
            continue;
        }
        if pin.forward.is_some() {
            forward.push(pin);
        } else {
            unbacked.push(pin);
        }
    }
    (forward, unbacked)
}

/// wolf-lang#409 (`[type.method.root]`): a corpus entry whose directory holds a
/// `std/` tree runs against it as the std root — the fixture the
/// method-surface witnesses under `corpus/methods/` carry. Every
/// `conform-run` the corpus tooling issues passes it as `--std-root`,
/// so a hand run reproduces the verdict with the same flag.
pub fn fixture_std_root(entry: &Path) -> Option<PathBuf> {
    entry.parent().map(|d| d.join("std")).filter(|d| d.is_dir())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_header_parses() {
        let src = "//! check: run(exit=0, stdout=\"hi, wolf\")\n\
                   //! phase: run\n\
                   //! conforms: str.interp, mem.region.freeze\n\
                   //! prose lines are ignored\n\
                   fn main() {}\n";
        let d = parse_directives(src).unwrap();
        assert_eq!(
            d.check,
            Some(Check::Run(RunExpect {
                exit: ExitExpect::Code(0),
                stdout: Some("hi, wolf".into()),
            }))
        );
        assert_eq!(d.phase.as_deref(), Some("run"));
        assert_eq!(d.conforms, vec!["str.interp", "mem.region.freeze"]);
    }

    #[test]
    fn trap_and_fail_forms() {
        let d = parse_directives("//! check: run(exit=trap)\n").unwrap();
        assert_eq!(
            d.check,
            Some(Check::Run(RunExpect {
                exit: ExitExpect::Trap(None),
                stdout: None
            }))
        );
        let d = parse_directives("//! check: fail(E0312)\n").unwrap();
        assert_eq!(d.check, Some(Check::Fail("E0312".into())));
    }

    #[test]
    fn nonzero_form() {
        let d = parse_directives("//! check: run(exit=nonzero)\n").unwrap();
        assert_eq!(
            d.check,
            Some(Check::Run(RunExpect {
                exit: ExitExpect::Nonzero,
                stdout: None
            }))
        );
        let d = parse_directives("//! check: run(exit=nonzero, stdout=\"a\")\n").unwrap();
        assert_eq!(
            d.check,
            Some(Check::Run(RunExpect {
                exit: ExitExpect::Nonzero,
                stdout: Some("a".into())
            }))
        );
        // The word is exact: no sign, no case folding, no near-miss.
        for bad in ["Nonzero", "non-zero", "nonzero(1)", "!0"] {
            assert!(
                parse_directives(&format!("//! check: run(exit={bad})\n")).is_err(),
                "`exit={bad}` must not parse"
            );
        }
    }

    #[test]
    fn exit_matches_verdict() {
        use ExitExpect::*;
        let cases: &[(ExitExpect, &str, bool)] = &[
            (Code(0), "exit(0)", true),
            (Code(0), "exit(1)", false),
            (Nonzero, "exit(1)", true),
            (Nonzero, "exit(121)", true),
            (Nonzero, "exit(-1)", true),
            (Nonzero, "exit(0)", false),
            (Nonzero, "trap(assert)", false),
            (Nonzero, "fail(E0401)", false),
            (Nonzero, "unsupported", false),
            (Trap(None), "trap(overflow)", true),
            (Trap(None), "exit(134)", false),
            (Trap(Some("bounds".into())), "trap(bounds)", true),
            (Trap(Some("bounds".into())), "trap(overflow)", false),
        ];
        for (exp, verdict, want) in cases {
            assert_eq!(exp.matches(verdict), *want, "{exp:?} vs {verdict}");
        }
    }

    #[test]
    fn header_ends_at_first_code_line() {
        let d = parse_directives("//! phase: lex\nlet x = 1\n//! phase: run\n").unwrap();
        assert_eq!(d.phase.as_deref(), Some("lex"));
    }

    #[test]
    fn fmt_relaid_is_the_one_fmt_value() {
        let d = parse_directives("//! check: pass\n//! phase: run\n//! fmt: relaid\n").unwrap();
        assert!(d.relaid);
        assert!(
            !parse_directives("//! check: pass\n//! phase: run\n")
                .unwrap()
                .relaid
        );
        let e = parse_directives("//! check: pass\n//! phase: run\n//! fmt: keep\n").unwrap_err();
        assert!(e.contains("bad `fmt:` value `keep`"), "{e}");
    }

    #[test]
    fn rejects_unknown_phase_and_duplicates() {
        assert!(parse_directives("//! phase: sema\n").is_err());
        assert!(parse_directives("//! phase: lex\n//! phase: run\n").is_err());
        assert!(parse_directives("//! check: pass\n//! check: pass\n").is_err());
        assert!(parse_directives("//! check: maybe\n").is_err());
    }

    #[test]
    fn quoted_comma_stays_in_stdout() {
        let d = parse_directives("//! check: run(exit=0, stdout=\"a, b\")\n").unwrap();
        let Some(Check::Run(r)) = d.check else {
            panic!("expected run")
        };
        assert_eq!(r.stdout.as_deref(), Some("a, b"));
    }

    #[test]
    fn warns_directive_parses_sorted_and_rejects_shapes() {
        let d = parse_directives("//! phase: mem\n//! warns: W1301, E0802, W1301\n").unwrap();
        assert_eq!(d.warns, vec!["E0802", "W1301"]);
        assert!(parse_directives("//! warns: warning\n").is_err());
        assert!(parse_directives("//! warns: W13xx\n").is_err());
        let d = parse_directives("//! phase: mem\n").unwrap();
        assert!(d.warns.is_empty());
    }

    #[test]
    fn forward_directive_carries_a_reason() {
        let d = parse_directives(
            "//! check: fail(E1003)\n//! phase: resolve\n//! forward: borrow expressions\n",
        )
        .unwrap();
        assert_eq!(d.forward.as_deref(), Some("borrow expressions"));
        // A marker with nothing behind it teaches a reader nothing.
        assert!(parse_directives("//! forward:\n").is_err());
        assert!(parse_directives("//! forward: a\n//! forward: b\n").is_err());
        // Absence is the default: an ordinary rule is not an intention.
        let d = parse_directives("//! check: fail(E0401)\n//! phase: typecheck\n").unwrap();
        assert!(d.forward.is_none());
    }

    #[test]
    fn pinned_codes_are_the_check_then_the_warns() {
        let d = parse_directives("//! check: fail(E1003)\n//! warns: W1301, E0802\n").unwrap();
        assert_eq!(d.pinned_codes(), vec!["E1003", "E0802", "W1301"]);
        let d = parse_directives("//! check: pass\n//! phase: run\n").unwrap();
        assert!(d.pinned_codes().is_empty());
    }

    /// The gate should have failed the day `borrow_escape.lu` was
    /// written. This is that day, reconstructed: the file as it stood,
    /// against a catalog that has never heard of E1003.
    #[test]
    fn an_unmarked_pin_on_a_phantom_code_fails_the_gate() {
        let documented: BTreeSet<String> = ["E1001", "E1002", "E1004"]
            .into_iter()
            .map(String::from)
            .collect();
        let as_written = parse_directives(
            "//! check: fail(E1003)\n//! phase: resolve\n//! conforms: mem.tier0.borrow.1\n",
        )
        .unwrap();
        let pins: Vec<Pin> = as_written
            .pinned_codes()
            .into_iter()
            .map(|code| Pin {
                code: code.to_string(),
                file: "corpus/memory/borrow_escape.lu".into(),
                forward: as_written.forward.clone(),
            })
            .collect();
        let (forward, unbacked) = audit_pins(&pins, &documented);
        assert!(forward.is_empty());
        assert_eq!(unbacked.len(), 1, "E1003 is pinned and nothing emits it");
        assert_eq!(unbacked[0].code, "E1003");

        // Marked as the intention it is, the same pin passes — and is
        // published as a forward pin rather than counted as a rule.
        let marked = parse_directives(
            "//! check: fail(E1003)\n//! phase: resolve\n//! forward: borrow expressions\n",
        )
        .unwrap();
        let pins: Vec<Pin> = marked
            .pinned_codes()
            .into_iter()
            .map(|code| Pin {
                code: code.to_string(),
                file: "corpus/memory/borrow_escape.lu".into(),
                forward: marked.forward.clone(),
            })
            .collect();
        let (forward, unbacked) = audit_pins(&pins, &documented);
        assert!(unbacked.is_empty());
        assert_eq!(forward.len(), 1);
        assert_eq!(forward[0].forward.as_deref(), Some("borrow expressions"));
    }

    #[test]
    fn a_documented_code_needs_no_marking() {
        let documented: BTreeSet<String> =
            ["E1001", "W1301"].into_iter().map(String::from).collect();
        let pins = vec![
            Pin {
                code: "E1001".into(),
                file: "corpus/memory/use_after_move.lu".into(),
                forward: None,
            },
            Pin {
                code: "W1301".into(),
                file: "corpus/lints/unused.lu".into(),
                forward: None,
            },
        ];
        let (forward, unbacked) = audit_pins(&pins, &documented);
        assert!(forward.is_empty() && unbacked.is_empty());
    }

    #[test]
    fn phase_ladder_is_ordered() {
        assert!(phase_rank("none").unwrap() < phase_rank("lex").unwrap());
        assert!(phase_rank("wir").unwrap() < phase_rank("run").unwrap());
        assert_eq!(phase_rank("sema"), None);
    }

    #[test]
    fn stdout_directive_decodes_escapes() {
        // Multi-print expectations carry real newlines (`5be3dd2`); `\r`
        // joined the set for protocol corpora (`21b129e`, wolf-lang#128).
        let d = parse_directives(
            "//! check: run(exit=0, stdout=\"a\\nb\\tc\\\\d\\r\\n\")\n//! phase: run\nfn main() {}\n",
        )
        .unwrap();
        let Some(Check::Run(r)) = d.check else {
            panic!("run check");
        };
        assert_eq!(r.stdout.as_deref(), Some("a\nb\tc\\d\r\n"));
    }

    /// #128's sharp half, pinned from this side: a header a machine
    /// cannot parse is a NAMED error carrying the offending line —
    /// never a silent demotion (`cargo xtask corpus` reports it
    /// against THIS file and fails the gate; lupin's sibling-merge is
    /// the interp track's half).
    #[test]
    fn unparseable_headers_are_named_errors() {
        let err = parse_directives("//! check: run(exit=0, stdout=oops)\n").unwrap_err();
        assert!(err.contains("line 1"), "names the line: {err}");
        assert!(err.contains("quoted"), "names the problem: {err}");
        let err = parse_directives("//! phase: run\n//! check: rn(exit=0)\n").unwrap_err();
        assert!(err.contains("line 2"), "names the line: {err}");
    }
}

/// wolf-lang#1187: one corpus file's observation record, from `wolf` at
/// `wolf`: `conform-run <file> --json`, natively for a `phase: run` file
/// (`WOLF_NATIVE=1`), with the file's fixture std root when it has one. A
/// compiler that cannot be started is an error naming its path, never a file
/// skipped: the corpus step once passed having run nothing that way.
pub fn run_row(wolf: &Path, file: &Path, native: bool) -> Result<std::process::Output, String> {
    let mut cmd = std::process::Command::new(wolf);
    cmd.arg("conform-run").arg(file).arg("--json");
    if let Some(root) = fixture_std_root(file) {
        cmd.arg("--std-root").arg(root);
    }
    if native {
        cmd.env("WOLF_NATIVE", "1");
    }
    cmd.output()
        .map_err(|e| format!("cannot run {} on {}: {e}", wolf.display(), file.display()))
}

#[cfg(test)]
mod run_row_tests {
    use super::*;

    /// A compiler that is not there is an error that names where it was
    /// looked for (wolf-lang#1187).
    #[test]
    fn a_missing_compiler_is_an_error_naming_its_path() {
        let wolf = Path::new("/nonexistent/wolf-1187/debug/wolf");
        let err = run_row(wolf, Path::new("corpus/grammar/semicolon.lu"), false)
            .expect_err("a missing compiler cannot run a row");
        assert!(
            err.contains("/nonexistent/wolf-1187/debug/wolf"),
            "the error names the path: {err}"
        );
    }
}

/// wolf-lang#1187: `xtask corpus --file=PATH ...` keeps only the named files of
/// the corpus, in the corpus's order. Every name must be a corpus file: a name
/// that matches nothing is an error naming it, so a selection can never shrink
/// to nothing without saying so. No names keeps the whole corpus.
pub fn select_files(files: Vec<PathBuf>, wanted: &[PathBuf]) -> Result<Vec<PathBuf>, String> {
    if wanted.is_empty() {
        return Ok(files);
    }
    let missing: Vec<String> = wanted
        .iter()
        .filter(|w| !files.iter().any(|f| f == *w))
        .map(|w| w.display().to_string())
        .collect();
    if !missing.is_empty() {
        return Err(format!("not a corpus file: {}", missing.join(", ")));
    }
    Ok(files.into_iter().filter(|f| wanted.contains(f)).collect())
}

#[cfg(test)]
mod select_files_tests {
    use super::*;

    fn corpus() -> Vec<PathBuf> {
        ["corpus/a.lu", "corpus/b.lu", "corpus/c/d.lu"]
            .iter()
            .map(PathBuf::from)
            .collect()
    }

    #[test]
    fn no_names_keep_the_whole_corpus() {
        assert_eq!(select_files(corpus(), &[]).unwrap(), corpus());
    }

    #[test]
    fn names_keep_exactly_those_files_in_corpus_order() {
        let wanted = [PathBuf::from("corpus/c/d.lu"), PathBuf::from("corpus/a.lu")];
        assert_eq!(
            select_files(corpus(), &wanted).unwrap(),
            vec![PathBuf::from("corpus/a.lu"), PathBuf::from("corpus/c/d.lu")]
        );
    }

    #[test]
    fn a_name_that_is_not_a_corpus_file_is_an_error_naming_it() {
        let wanted = [
            PathBuf::from("corpus/a.lu"),
            PathBuf::from("corpus/gone.lu"),
        ];
        let err = select_files(corpus(), &wanted).expect_err("gone.lu is not in the corpus");
        assert!(err.contains("corpus/gone.lu"), "the error names it: {err}");
    }
}
