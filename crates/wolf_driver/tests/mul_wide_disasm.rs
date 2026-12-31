//! The instruction behind `u64_mul_wide` (`[type.wrap.wide]`,
//! wolf-lang#1666), read from the object code: one widening multiplication
//! in place (`mul` on x86-64, `mul` and `umulh` on arm64), no call, and
//! nothing written to memory beside what a twin with one plain product
//! writes. Native and release, hosted and freestanding.
//!
//! An exported function enters and leaves the runtime by a call each, and a
//! native build keeps named values in the frame for a debugger, so calls and
//! stores are compared with the twin's, not with none.

mod lane_exit;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

const FREESTANDING: &str = "x86_64-unknown-none";

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/mul_wide")
        .join(name)
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Target {
    Hosted,
    Freestanding,
}

/// Build the object on `tier` (`native` | `release`) in its own scratch
/// directory. Any failure fails the gate: there is no host this build
/// may be skipped on.
fn build_obj(target: Target, tier: &str, test: &str) -> PathBuf {
    let (case, entry) = match target {
        Target::Hosted => (format!("{test}_hosted_{tier}"), "main.lu"),
        Target::Freestanding => (format!("{test}_free_{tier}"), "kmain.lu"),
    };
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("mul_wide_disasm")
        .join(case);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir");
    for f in ["wide.lu", entry] {
        std::fs::copy(fixture(f), dir.join(f)).expect("copy fixture");
    }
    let obj = dir.join("wide.o");
    let o = obj.to_str().unwrap().to_string();
    let mut args = vec!["build", "wide.lu", "--emit=obj", "-o", &o];
    if target == Target::Freestanding {
        args.extend(["--target", FREESTANDING]);
    }
    if tier == "release" {
        args.push("--release");
    }
    let out = Command::new(lane_exit::wolf())
        .current_dir(&dir)
        .args(&args)
        .output()
        .expect("wolf runs");
    assert!(
        out.status.success() && obj.is_file(),
        "wolf {} ({target:?}, {tier}) must build an object (exit {:?}) — a refusal or a \
         compile error is the gate failing, never a skip:\n{}",
        args.join(" "),
        out.status.code(),
        text(&out.stderr)
    );
    obj
}

/// Every defined symbol's address (Mach-O's leading `_` stripped).
fn addresses(obj: &Path) -> Vec<(String, u64)> {
    use object::{Object, ObjectSymbol};
    let bytes = std::fs::read(obj).expect("read object");
    let file = object::File::parse(&*bytes).expect("parse object");
    let macho = file.format() == object::BinaryFormat::MachO;
    file.symbols()
        .filter(|s| !s.is_undefined())
        .filter_map(|s| {
            let n = s.name().ok()?;
            let n = if macho {
                n.strip_prefix('_').unwrap_or(n)
            } else {
                n
            };
            Some((n.to_string(), s.address()))
        })
        .collect()
}

/// One instruction: offset, mnemonic (a `lock` prefix kept as part of
/// it) and operand text.
#[derive(Clone, Debug)]
struct Insn {
    at: u64,
    mnemonic: String,
    ops: String,
}

/// Parse `objdump -d --no-show-raw-insn` (GNU or LLVM) into functions,
/// keyed by symbol with Mach-O's leading `_` stripped.
fn parse_objdump(dis: &str) -> BTreeMap<String, Vec<Insn>> {
    let mut out: BTreeMap<String, Vec<Insn>> = BTreeMap::new();
    let mut cur: Option<String> = None;
    for line in dis.lines() {
        let t = line.trim();
        if let Some(name) = t
            .strip_suffix(">:")
            .and_then(|l| l.split_once(" <"))
            .map(|(_, n)| n.strip_prefix('_').unwrap_or(n).to_string())
        {
            out.entry(name.clone()).or_default();
            cur = Some(name);
            continue;
        }
        let Some(name) = &cur else { continue };
        let Some((addr, rest)) = t.split_once(':') else {
            continue;
        };
        let Ok(at) = u64::from_str_radix(addr.trim(), 16) else {
            continue;
        };
        let rest = rest.trim();
        if rest.is_empty() {
            continue;
        }
        let (mut mnemonic, mut ops) = match rest.split_once(char::is_whitespace) {
            Some((m, o)) => (m.to_string(), o.trim().to_string()),
            None => (rest.to_string(), String::new()),
        };
        if mnemonic == "lock" {
            let (m, o) = ops
                .split_once(char::is_whitespace)
                .map(|(m, o)| (m.to_string(), o.trim().to_string()))
                .unwrap_or((ops.clone(), String::new()));
            mnemonic = format!("lock {m}");
            ops = o;
        }
        out.get_mut(name).unwrap().push(Insn { at, mnemonic, ops });
    }
    out
}

/// The multiplications of a function, by mnemonic, sorted.
fn multiplications(insns: &[Insn]) -> Vec<&str> {
    let mut found: Vec<&str> = insns
        .iter()
        .map(|i| i.mnemonic.as_str())
        .filter(|m| m.contains("mul") || m.starts_with("madd") || m.starts_with("umadd"))
        .collect();
    found.sort_unstable();
    found
}

/// A call, or a store that is not the frame's own: a register the caller
/// owns is saved on entry whatever the function computes.
fn leaves_registers(i: &Insn, x86: bool) -> bool {
    let callers = |r: &str| {
        let r = r.trim();
        if x86 {
            ["rbx", "rbp", "r12", "r13", "r14", "r15"].contains(&r)
        } else {
            r.strip_prefix('x')
                .and_then(|n| n.parse::<u32>().ok())
                .is_some_and(|n| (19..=30).contains(&n))
        }
    };
    if x86 {
        i.mnemonic.starts_with("call")
            || (i.mnemonic.starts_with("mov")
                && i.ops
                    .split_once(',')
                    .is_some_and(|(to, from)| to.contains('[') && !callers(from)))
    } else {
        i.mnemonic == "bl"
            || i.mnemonic == "blr"
            || (i.mnemonic.starts_with("st") && !i.ops.split(',').next().is_some_and(callers))
    }
}

fn functions(obj: &Path, x86: bool) -> BTreeMap<String, Vec<Insn>> {
    let mut cmd = Command::new("objdump");
    cmd.args(["-d", "--no-show-raw-insn"]);
    if x86 {
        cmd.args(["-M", "intel"]);
    }
    let out = cmd
        .arg(obj)
        .output()
        .unwrap_or_else(|e| panic!("`objdump` is part of this gate's host (no skip): {e}"));
    assert!(out.status.success(), "objdump: {}", text(&out.stderr));
    let mut funcs = parse_objdump(&text(&out.stdout));
    // The first function of a Mach-O section can carry the section's label:
    // find it by its symbol's address.
    for (name, at) in addresses(obj) {
        let hit = funcs
            .values()
            .find(|v| v.first().is_some_and(|i| i.at == at))
            .cloned();
        if let (false, Some(v)) = (funcs.contains_key(&name), hit) {
            funcs.insert(name, v);
        }
    }
    funcs
}

/// Each export's multiplications, and no call or store its twin has not.
fn assert_in_place(obj: &Path, x86: bool, release: bool, what: &str) {
    let funcs = functions(obj, x86);
    let code = |name: &str| {
        funcs
            .get(name)
            .unwrap_or_else(|| panic!("{what}: {name} is not in the disassembly"))
    };
    let away = |name: &str| {
        code(name)
            .iter()
            .filter(|i| leaves_registers(i, x86))
            .count()
    };
    let mut wrong = Vec::new();
    for (name, twin) in [
        ("wide_both", "twin_both"),
        ("wide_high", "twin_one"),
        ("wide_low", "twin_one"),
        ("wide_folded", "twin_one"),
    ] {
        // A native build inlines no call, so nothing folds there.
        if name == "wide_folded" && !release {
            continue;
        }
        let got = multiplications(code(name));
        let right = match (name, x86) {
            ("wide_both" | "wide_high", true) => got == ["mul"],
            ("wide_both", false) => got == ["mul", "umulh"],
            // A native build may answer the half that is not used as well.
            ("wide_high", false) => got == ["umulh"] || got == ["mul", "umulh"],
            ("wide_low", true) => got == ["mul"] || got == ["imul"],
            ("wide_low", false) => got == ["mul"] || got == ["mul", "umulh"],
            _ => got.is_empty(),
        };
        let (n, m) = (away(name), away(twin));
        eprintln!("REPORT {what} {name} {got:?} calls and stores {n}, {twin} {m}");
        if !right || n > m {
            let listing: Vec<String> = code(name)
                .iter()
                .map(|i| format!("    {:x}: {} {}", i.at, i.mnemonic, i.ops))
                .collect();
            wrong.push(format!(
                "{name}: {got:?}, calls and stores {n} beside {twin}'s {m}\n{}",
                listing.join("\n")
            ));
        }
    }
    assert!(wrong.is_empty(), "{what}:\n{}", wrong.join("\n"));
}

/// Every host builds the freestanding objects; the program links nothing.
#[test]
fn a_kernel_build_has_the_function() {
    for tier in ["native", "release"] {
        build_obj(Target::Freestanding, tier, "objects");
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn x86_64_is_one_mul() {
    for target in [Target::Hosted, Target::Freestanding] {
        for tier in ["native", "release"] {
            let o = build_obj(target, tier, "x86");
            assert_in_place(
                &o,
                true,
                tier == "release",
                &format!("x86-64 {tier} {target:?}"),
            );
        }
    }
}

#[cfg(target_arch = "aarch64")]
#[test]
fn aarch64_is_mul_and_umulh() {
    for tier in ["native", "release"] {
        let o = build_obj(Target::Hosted, tier, "a64");
        assert_in_place(&o, false, tier == "release", &format!("aarch64 {tier}"));
    }
}
