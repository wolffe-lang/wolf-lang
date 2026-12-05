//! wolf-lang#1291: a field read through a `mut` parameter, in both
//! tiers' machine code and in the release tier's LLVM IR. The release
//! tier's mid-end deletes loads of fields nobody reads; the native tier
//! compiles lowering's output as built, so these rows read its
//! disassembly, and the naive LLVM IR (the IR-volume gate's denominator)
//! beside the mid-end's. The programs live with the lowering rows, in
//! `crates/wolf_wir/tests/fixtures/projection/`.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

/// Each program and what it prints, the same on both tiers.
const PROGRAMS: [(&str, &str); 5] = [
    ("pick_base", "3 3\n"),
    ("pick_plus", "3 3\n"),
    ("wide_base", "2 1\n"),
    ("wide_plus", "2 1\n"),
    ("shadow", "40 40 16 40 16\n"),
];

/// Pairs that differ by one field nothing reads, and the function in
/// both that reads `loads` fields through its `mut` parameter.
const PAIRS: [(&str, &str, &str, usize); 2] = [
    ("pick_base", "pick_plus", "pick", 1),
    ("wide_base", "wide_plus", "check", 3),
];

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn run(cmd: &mut Command) -> String {
    let out = cmd.output().expect("run command");
    assert!(
        out.status.success(),
        "{cmd:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).expect("UTF-8 output")
}

fn supported() -> bool {
    if cfg!(any(target_os = "linux", target_os = "macos")) {
        return true;
    }
    eprintln!("SKIP: the disassembly rows run on Linux and macOS");
    false
}

/// Build every program once per test binary: native and release
/// executables, their disassembly, and the release tier's LLVM IR with
/// the mid-end on and off. Exit 2 is a compile error, never a skip.
fn built() -> &'static Path {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        run(Command::new(env!("CARGO"))
            .current_dir(root())
            .args(["build", "-p", "wolf_rt"]));
        let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("projection-frames");
        let _ = std::fs::remove_dir_all(&dir);
        for (prog, _) in PROGRAMS {
            let out = dir.join(prog);
            std::fs::create_dir_all(&out).expect("scratch directory");
            let src = root()
                .join("crates/wolf_wir/tests/fixtures/projection")
                .join(prog)
                .join("main.lu");
            for tier in ["native", "release"] {
                let bin = out.join(tier);
                let mut build = Command::new(env!("CARGO_BIN_EXE_wolf"));
                build
                    .current_dir(root())
                    .env_remove("WOLF_MIDEND")
                    .arg("build")
                    .arg(&src)
                    .args(["--no-cache", "--deny-warnings", "-o"])
                    .arg(&bin);
                if tier == "release" {
                    build.arg("--release");
                }
                run(&mut build);
                let dis = if cfg!(target_os = "macos") {
                    run(Command::new("otool").arg("-tvV").arg(&bin))
                } else {
                    run(Command::new("objdump")
                        .args(["-d", "--no-show-raw-insn"])
                        .arg(&bin))
                };
                std::fs::write(out.join(format!("{tier}.dis")), dis).expect("write disassembly");
            }
            for (ir, midend) in [("midend.ll", true), ("naive.ll", false)] {
                let mut emit = Command::new(env!("CARGO_BIN_EXE_wolf"));
                emit.current_dir(root())
                    .arg("build")
                    .arg(&src)
                    .arg("-o")
                    .arg(out.join(ir))
                    .args(["--release", "--emit=llvm-ir", "--no-cache"]);
                if midend {
                    emit.env_remove("WOLF_MIDEND");
                } else {
                    emit.env("WOLF_MIDEND", "0");
                }
                run(&mut emit);
            }
        }
        dir
    })
}

fn read(prog: &str, file: &str) -> String {
    std::fs::read_to_string(built().join(prog).join(file)).expect("read a built artifact")
}

/// The instructions of symbol `W<name>$…` as (mnemonic, operands), from
/// `otool -tvV` or `objdump -d --no-show-raw-insn`.
fn insts(dis: &str, name: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut active = false;
    let mut found = false;
    for line in dis.lines() {
        let line = line.trim_end();
        if line.ends_with(':') && !line.contains('\t') {
            active = line.contains(&format!("W{name}$"));
            found |= active;
            continue;
        }
        if !active {
            continue;
        }
        let Some((_, rest)) = line.split_once('\t') else {
            continue;
        };
        let (op, args) = match rest.split_once(|c: char| c.is_whitespace()) {
            Some((op, args)) => (op, args.trim()),
            None => (rest, ""),
        };
        if !op.is_empty() {
            out.push((op.to_string(), args.to_string()));
        }
    }
    assert!(found, "missing non-inlined {name} symbol");
    out
}

/// A load of program data: from memory into a register, not through the
/// stack or frame pointer.
fn is_data_load(op: &str, args: &str) -> bool {
    if cfg!(target_arch = "aarch64") {
        op.starts_with("ld")
            && args.contains('[')
            && !args.contains("[sp")
            && !args.contains("[x29")
    } else {
        // AT&T order: the source comes first.
        op.starts_with("mov")
            && args.rsplit_once(',').is_some_and(|(src, dst)| {
                src.contains('(')
                    && !src.contains("%rsp")
                    && !src.contains("%rbp")
                    && dst.trim().starts_with('%')
            })
    }
}

fn data_loads(insts: &[(String, String)]) -> usize {
    insts
        .iter()
        .filter(|(op, args)| is_data_load(op, args))
        .count()
}

fn number(s: &str) -> u64 {
    let s = s.trim().trim_start_matches(['#', '$']);
    let s = s
        .split(|c: char| !c.is_ascii_hexdigit() && c != 'x')
        .next()
        .unwrap();
    if let Some(hex) = s.strip_prefix("0x") {
        u64::from_str_radix(hex, 16).expect("hex immediate")
    } else {
        s.parse().expect("decimal immediate")
    }
}

/// The prologue's register pushes and its explicit stack reservation.
fn frame(insts: &[(String, String)]) -> (u64, u64) {
    let (mut pushed, mut reserved, mut x16) = (0, 0, 0);
    for (op, args) in insts.iter().take(40) {
        let op = op.as_str();
        if op == "mov"
            && let Some(value) = args.strip_prefix("x16, ")
        {
            x16 = number(value);
        } else if (op == "stp" || op == "str")
            && args.ends_with('!')
            && let Some((_, off)) = args.split_once("[sp, #-")
        {
            pushed += number(off);
        } else if op == "push" || op == "pushq" {
            pushed += 8;
        } else if op == "sub"
            && let Some(rest) = args.strip_prefix("sp, sp, ")
        {
            reserved += if rest == "x16" {
                x16
            } else if rest.contains("lsl #12") {
                number(rest) << 12
            } else {
                number(rest)
            };
        } else if (op == "sub" || op == "subq") && args.starts_with('$') && args.ends_with(",%rsp")
        {
            reserved += number(args);
        }
    }
    (pushed, reserved)
}

/// Instructions inside `define … @"_W<name>$…"`, counted the way the
/// IR-volume gate counts a module (`xtask` `count_ir_instructions`).
fn ir_count(module: &str, name: &str) -> usize {
    let mut lines = module.lines();
    assert!(
        lines.any(|l| l.starts_with("define") && l.contains(&format!("_W{name}$"))),
        "no define for {name}"
    );
    lines
        .map(str::trim)
        .take_while(|l| *l != "}")
        .filter(|l| !l.is_empty() && !l.starts_with(';') && !(l.ends_with(':') && !l.contains(' ')))
        .count()
}

/// A field read through a `mut` parameter loads that field on the native
/// tier, and a field nothing reads adds nothing to the reader.
#[test]
fn projection_native_loads() {
    if !supported() {
        return;
    }
    for (base, plus, name, want) in PAIRS {
        let b = insts(&read(base, "native.dis"), name);
        let p = insts(&read(plus, "native.dis"), name);
        let (lb, lp) = (data_loads(&b), data_loads(&p));
        eprintln!(
            "projection native {name}: {base} {} instructions {lb} loads, {plus} {} instructions {lp} loads",
            b.len(),
            p.len()
        );
        assert!(
            lb <= want && lp <= want,
            "native `{name}` loads fields it never reads: {lb} / {lp} loads, {want} read"
        );
        assert_eq!(b.len(), p.len(), "an unread field grew native `{name}`");
    }
    let check = insts(&read("wide_base", "native.dis"), "check").len();
    assert!(
        check < 100,
        "native `check` is {check} instructions for three field reads"
    );
}

/// The naive LLVM IR (the IR-volume gate's denominator) carries no load
/// of a field nobody reads: `pick`'s equals the mid-end's, and an unread
/// field adds nothing to `check`'s.
#[test]
fn projection_naive_ir_matches_midend() {
    if !supported() {
        return;
    }
    for prog in ["pick_base", "pick_plus"] {
        let naive = ir_count(&read(prog, "naive.ll"), "pick");
        let midend = ir_count(&read(prog, "midend.ll"), "pick");
        eprintln!("projection ir {prog} pick: naive {naive}, mid-end {midend}");
        assert_eq!(naive, midend, "{prog}: naive `pick` carries dead loads");
    }
    let base = ir_count(&read("wide_base", "naive.ll"), "check");
    let plus = ir_count(&read("wide_plus", "naive.ll"), "check");
    eprintln!("projection ir check: naive {base} / {plus}");
    assert_eq!(base, plus, "an unread field grew naive `check`");
    assert!(
        base < 100,
        "naive `check` is {base} instructions for three field reads"
    );
}

/// Guard: a field nothing reads does not move the reader's frame on
/// either tier.
#[test]
fn projection_frames_hold() {
    if !supported() {
        return;
    }
    for tier in ["native.dis", "release.dis"] {
        for (base, plus, name, _) in PAIRS {
            let b = frame(&insts(&read(base, tier), name));
            let p = frame(&insts(&read(plus, tier), name));
            eprintln!(
                "projection frame {tier} {name}: {base} {b:?}, {plus} {p:?} (pushed, reserved)"
            );
            assert_eq!(b, p, "{tier}: an unread field moved `{name}`'s frame");
        }
    }
}

/// Behaviour guard: every program prints the same on both tiers.
#[test]
fn projection_outputs_unchanged() {
    if !supported() {
        return;
    }
    for (prog, want) in PROGRAMS {
        for tier in ["native", "release"] {
            let got = run(&mut Command::new(built().join(prog).join(tier)));
            assert_eq!(got, want, "{tier}/{prog}");
        }
    }
}

#[test]
fn projection_parsers_read_both_targets() {
    let arm = "__Wpick$abc:\n0000\tstp\tx29, x30, [sp, #-0x10]!\n0004\tsub\tsp, sp, #0x10\n\
               0008\tldr\tx0, [x1, x11]\n000c\tldur\tx0, [x29, #-0x8]\n0010\tret\n";
    let a = insts(arm, "pick");
    assert_eq!(a.len(), 5);
    assert_eq!(frame(&a), (16, 16));
    let x86 = "0000000000001139 <_Wpick$abc>:\n    1139:\tpush   %rbp\n    113a:\tsub    $0x10,%rsp\n\
               \x20   113e:\tmov    0x9(%rdi),%rax\n    1142:\tmov    %rax,(%rdi)\n    1145:\tret\n";
    let x = insts(x86, "pick");
    assert_eq!(x.len(), 5);
    assert_eq!(frame(&x), (8, 16));
    if cfg!(target_arch = "aarch64") {
        assert_eq!(data_loads(&a), 1);
    } else {
        assert_eq!(data_loads(&x), 1);
    }
    let ll = "define internal i64 @\"_Wpick$abc\"(ptr %p0) {\nb0:\n  %t1 = load i64, ptr %p0\n  ret i64 %t1\n}\n";
    assert_eq!(ir_count(ll, "pick"), 2);
}
