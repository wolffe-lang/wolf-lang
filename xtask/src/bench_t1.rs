//! The T1 micro-suite harness (`8e6216b`, the M2 gate) — the process-driving
//! half; the arithmetic lives in `xtask::t1` where it can be tested.
//!
//! Three commands sit here:
//!
//! - `bench --track=t1` runs the suite: build every lane, check the
//!   correctness sinks agree, measure with paired interleaved runs across
//!   several LAYOUT CONFIGURATIONS, compute each kernel's layout-noise
//!   floor, and emit every sample into the report JSON.
//! - `bench --track=irvolume` measures issue #70's two metrics: the LLVM
//!   IR instruction count handed to LLVM against the naive `c650e73` lowering,
//!   and LLVM's share of Tier-R build wall time.
//! - `bench gate <t1.jsonl>` re-derives the M2 verdict from stored data,
//!   which is how the nightly lane declares (or refuses) M2 without
//!   re-running anything.
//!
//! # Why the layout configurations exist
//!
//! Stabilizer: under randomized layout, -O3 vs -O2 on SPEC CPU2006 is
//! indistinguishable from noise. Mytkowicz: environment-block size and
//! link order alone flip conclusions. Both effects are the size of the
//! effect M2 claims, so the harness perturbs what it can perturb and
//! reports the resulting spread as a floor. Axes exercised here:
//! environment-block size (three sizes) and ASLR on/off (via `setarch
//! -R`, skipped where unavailable).
//!
//! Link order is the third axis report 10 names, and it is **not**
//! exercised: a single-object kernel has no link order, and wolf's driver
//! links internally with no ordering knob. That is recorded as a known
//! limitation in `bench/protocol.md` rather than papered over — and the
//! kernel floor takes the MAXIMUM of the wolf and naive-C floors, which
//! is the conservative direction (a bigger floor swallows more claimed
//! wins).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::Instant;

use xtask::stats;
use xtask::t1::{self, Kernel, Scored, Verdict};

/// The runtime archive the wolf lanes link, and the label that rides into
/// the report JSON beside every wolf number (`5b73bd8` target 1).
///
/// Until `5b73bd8` this was implicit and wrong: the driver locates
/// `libwolf_rt.a` next to the `wolf` binary, the harness runs
/// `target/debug/wolf`, so every wolf lane linked `target/debug/
/// libwolf_rt.a` — the runtime compiled `-O0`. `fa1ede7` measured the size of
/// that mistake on family B (310 vs 180 ns/op between the two runtimes);
/// `5b73bd8` measured it across the suite and found up to **12.8x** on
/// `word_count`. A kernel whose body is runtime calls was reporting a
/// number about the wrong binary.
///
/// So the harness builds `wolf_rt` in release and points `WOLF_RT_LIB`
/// (the driver's override, `wolf_driver::find_rt_lib`) at it. When that
/// build fails the harness says so and falls back to the debug archive
/// **labelled as such** — a lane may be wrong, but it may never be wrong
/// silently.
struct Runtime {
    lib: Option<PathBuf>,
    label: &'static str,
}

impl Runtime {
    /// Build `wolf_rt` in release and resolve the archive.
    fn resolve() -> Runtime {
        if !crate::run_ok("cargo", &["build", "-p", "wolf_rt", "--release", "--quiet"]) {
            eprintln!(
                "t1: `cargo build -p wolf_rt --release` failed — the wolf lanes fall back to the \
                 DEBUG runtime and the report says so"
            );
            return Runtime {
                lib: None,
                label: "wolf_rt: debug (-O0) — the release build failed",
            };
        }
        let p = xtask::wolf_bin::release("libwolf_rt.a");
        if !p.is_file() {
            eprintln!(
                "t1: {} is missing after a successful build — the wolf lanes fall back to the \
                 DEBUG runtime and the report says so",
                p.display()
            );
            return Runtime {
                lib: None,
                label: "wolf_rt: debug (-O0) — target/release/libwolf_rt.a missing",
            };
        }
        Runtime {
            lib: Some(p),
            label: "wolf_rt: release (target/release/libwolf_rt.a)",
        }
    }

    /// A `wolf` invocation with the runtime override applied.
    fn wolf(&self) -> Command {
        let mut c = Command::new(xtask::wolf_bin::wolf_exe());
        if let Some(lib) = &self.lib {
            c.env("WOLF_RT_LIB", lib);
        }
        c
    }

    /// Run a `wolf` invocation to completion, discarding its output.
    fn build_ok(&self, args: &[&str]) -> bool {
        self.wolf()
            .args(args)
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }
}

/// One layout configuration. `pad` is the size of a junk environment
/// variable, which moves the initial stack and everything anchored to it;
/// `aslr` false runs under `setarch -R`.
struct Layout {
    name: &'static str,
    pad: usize,
    aslr: bool,
}

/// L0 is the reference configuration every reported median comes from;
/// L1..L3 exist to measure how much the layout alone can move it.
const LAYOUTS: &[Layout] = &[
    Layout {
        name: "L0",
        pad: 0,
        aslr: true,
    },
    Layout {
        name: "L1",
        pad: 4096,
        aslr: true,
    },
    Layout {
        name: "L2",
        pad: 65536,
        aslr: true,
    },
    Layout {
        name: "L3",
        pad: 0,
        aslr: false,
    },
];

/// The lanes whose layout floor is measured: the gated pair. Everything
/// else is measured at L0 only — the floor's job is to police the gated
/// comparison, and sweeping every lane over every layout would quadruple
/// a suite that already takes minutes.
const FLOOR_LANES: &[&str] = &["wolf", "c_naive"];

/// A built, runnable lane.
struct Built {
    lane: &'static str,
    bin: PathBuf,
    ops: u64,
    /// The toolchain/flags string that lands in the report JSON.
    config: String,
}

/// The per-file IR-volume record (#270): a ratio per corpus path,
/// measured on the linux/x86-64 lane like every other gate number.
const IR_VOLUME_PATH: &str = "bench/ir-volume.json";

struct IrVolumeTable {
    slack: f64,
    files: BTreeMap<String, f64>,
    /// The parsed document, kept so `--record` rewrites only `files`.
    doc: serde_json::Value,
}

/// Read `bench/ir-volume.json`. A missing or unreadable record is an
/// EMPTY table with a loud line (every path reports as new), never a
/// failure: the first run on a rig with no record is how the record
/// gets made.
fn ir_volume_table() -> IrVolumeTable {
    let doc: serde_json::Value = match std::fs::read_to_string(IR_VOLUME_PATH) {
        Ok(text) => match serde_json::from_str(&text) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("bench-gates: {IR_VOLUME_PATH} is not JSON ({e}) — an empty table");
                serde_json::json!({})
            }
        },
        Err(_) => {
            eprintln!("bench-gates: {IR_VOLUME_PATH} is missing — an empty table");
            serde_json::json!({})
        }
    };
    let slack = doc["slack"].as_f64().unwrap_or(0.05);
    let files = doc["files"]
        .as_object()
        .map(|m| {
            m.iter()
                .filter_map(|(p, e)| e["ratio"].as_f64().map(|r| (p.clone(), r)))
                .collect()
        })
        .unwrap_or_default();
    IrVolumeTable { slack, files, doc }
}

/// `--record`: the measured table replaces `files` — every measured
/// path with its counts and its ratio at three decimals — and the rest
/// of the document (note, lane, slack) is carried through untouched.
/// Recorded paths the run did not measure are dropped: a path that
/// refuses on Tier-R has no ratio to hold anyone to.
fn write_ir_volume_table(
    table: &IrVolumeTable,
    measured: &BTreeMap<String, t1::IrVolumeEntry>,
) -> Result<usize, String> {
    let mut doc = table.doc.clone();
    if !doc.is_object() {
        doc = serde_json::json!({});
    }
    let mut files = serde_json::Map::new();
    for (path, e) in measured {
        let Some(ratio) = e.ratio() else { continue };
        files.insert(
            path.clone(),
            serde_json::json!({
                "midend": e.midend,
                "naive": e.naive,
                "ratio": (ratio * 1000.0).round() / 1000.0,
            }),
        );
    }
    let n = files.len();
    doc["files"] = serde_json::Value::Object(files);
    let text = serde_json::to_string_pretty(&doc).map_err(|e| e.to_string())? + "\n";
    std::fs::write(IR_VOLUME_PATH, text).map_err(|e| e.to_string())?;
    Ok(n)
}

/// `clang <flags> -o <bin> <source>` — one translation unit, which is
/// what every kernel in this suite is.
///
/// `5b73bd8` tried to give `a5_hoist_call` a second TU (the only construction
/// in which its "opaque call" is genuinely opaque to clang) and backed it
/// out: wolf compiles whole-program into a single module with no
/// `noinline` and no `func.addr` at Tier-R, so the wolf lane folds the
/// callee no matter what, and a two-TU C lane would have handed wolf a
/// win manufactured by unequal work. The finding is recorded in
/// `bench/kernels/a5_hoist_call/ref.c` and the ledger instead.
fn clang_build(flags: &[&str], bin: &Path, source: &Path) -> bool {
    let mut args: Vec<String> = flags.iter().map(|f| (*f).to_string()).collect();
    args.push("-o".to_string());
    args.push(bin.to_str().expect("utf8 path").to_string());
    args.push(source.to_str().expect("utf8 path").to_string());
    Command::new("clang")
        .args(&args)
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// `setarch -R` availability, probed once.
fn setarch_available() -> bool {
    Command::new("setarch")
        .arg("--help")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// One run of one lane under one layout.
struct Reading {
    /// Nanoseconds per unit of work — the comparison metric.
    ns_per_op: f64,
    /// The lane's own measured wall time for the whole timed region.
    /// Kept because the wolf lanes read it through a MILLISECOND clock
    /// (#84): a delta smaller than `1e6 / ns_total` is one bucket, not a
    /// result, and that can only be checked against the total.
    ns_total: f64,
    sink: String,
    /// The work count the lane reported — retained for the parity
    /// check below. #115's class: a5's C lanes printed the OUTER count
    /// while every other lane printed ops*inner, under-reporting work
    /// 10,000x and rendering a 4537x "win". Every lane of one kernel,
    /// same argv, must report the same ops.
    ops: f64,
}

/// Run one lane once under one layout. `None` on any failure — a lane
/// that cannot run must not silently contribute a number.
fn sample(b: &Built, l: &Layout, setarch: bool) -> Option<Reading> {
    let mut cmd = if !l.aslr && setarch {
        let mut c = Command::new("setarch");
        c.arg("-R").arg(&b.bin);
        c
    } else if !l.aslr {
        return None; // the axis is unavailable; do not fake it
    } else {
        Command::new(&b.bin)
    };
    cmd.arg(b.ops.to_string());
    if l.pad > 0 {
        cmd.env("WOLF_BENCH_LAYOUT_PAD", "x".repeat(l.pad));
    }
    let out = cmd.output().ok()?;
    if !out.status.success() {
        return None;
    }
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
    let ns = v["ns"].as_f64()?;
    let ops = v["ops"].as_f64()?;
    if ops <= 0.0 || ns <= 0.0 {
        return None;
    }
    let sink = match &v["sink"] {
        serde_json::Value::Number(n) => n.to_string(),
        serde_json::Value::String(s) => s.clone(),
        _ => return None,
    };
    Some(Reading {
        ns_per_op: ns / ops,
        ns_total: ns,
        ops,
        sink,
    })
}

/// One report-JSON record. The frozen original schema (`bench`, `track`,
/// `lang`, `metric`, `value`, `unit`, `commit`, `config`, `style`) plus
/// additive `8e6216b` keys — `bench diff` keys on the frozen five and ignores
/// the rest, so extending is safe and dropping one is not.
#[allow(clippy::too_many_arguments)]
fn rec(
    kernel: &Kernel,
    lane: &str,
    metric: &str,
    value: f64,
    unit: &str,
    commit: &str,
    config: &str,
    extra: &[(&str, serde_json::Value)],
) -> serde_json::Value {
    let mut v = serde_json::json!({
        "bench": kernel.name, "track": "t1", "lang": lane, "metric": metric,
        "value": value, "unit": unit, "commit": commit, "config": config,
        "style": crate::style_version(), "family": kernel.family,
    });
    for (k, val) in extra {
        v[*k] = val.clone();
    }
    v
}

/// Build every lane of one kernel. Missing toolchains skip their lane
/// loudly; a missing wolf or naive-C lane fails the kernel outright
/// because the gated comparison is exactly those two.
fn build_lanes(k: &Kernel, dir: &Path, bin_dir: &Path, rt: &Runtime) -> Option<Vec<Built>> {
    let mut out: Vec<Built> = Vec::new();
    let bin = |suffix: &str| bin_dir.join(format!("{}_{suffix}", k.name));
    let s = |p: &Path| p.to_str().expect("utf8 path").to_string();

    // --- wolf, the subject -------------------------------------------
    //
    // `--no-cache` on every wolf lane, for two reasons: a benchmark lane
    // must never measure a cache hit, and the package cache lands NEXT TO
    // the entry file, so caching would have the harness writing build
    // artefacts into the source tree it is benchmarking.
    let wbin = bin("wolf");
    let built = rt
        .wolf()
        .args(["build", &s(&dir.join("kernel.lu")), "-o", &s(&wbin)])
        .arg("--release")
        .arg("--no-cache")
        .output()
        .ok()?;
    if !built.status.success() {
        eprintln!(
            "t1: {}: wolf lane failed to build:\n{}",
            k.name,
            String::from_utf8_lossy(&built.stderr)
        );
        return None;
    }
    out.push(Built {
        lane: "wolf",
        bin: wbin,
        ops: k.ops_wolf,
        config: format!(
            "wolf build --release (clang {}) [{}]",
            clang_version(),
            rt.label
        ),
    });

    // --- the gated comparison: naive C -------------------------------
    let cbin = bin("c_naive");
    if !clang_build(&["-O3"], &cbin, &dir.join("ref.c")) {
        eprintln!("t1: {}: naive C lane failed to build", k.name);
        return None;
    }
    out.push(Built {
        lane: "c_naive",
        bin: cbin,
        ops: k.ops,
        config: format!("clang -O3 ({})", clang_version()),
    });

    // --- secondary, report-only: expert C and Rust -------------------
    if k.expert {
        let b = bin("c_expert");
        if clang_build(&["-O3"], &b, &dir.join("expert.c")) {
            out.push(Built {
                lane: "c_expert",
                bin: b,
                ops: k.ops,
                config: format!("clang -O3, hand-tuned source ({})", clang_version()),
            });
        }
    }
    let rbin = bin("rust");
    if crate::run_ok(
        "rustc",
        &[
            "-O",
            "--edition=2024",
            "-o",
            &s(&rbin),
            &s(&dir.join("ref.rs")),
        ],
    ) {
        out.push(Built {
            lane: "rust",
            bin: rbin,
            ops: k.ops,
            config: format!("rustc -O ({})", rustc_version()),
        });
    }

    // --- the X3 tracker: the same wolf kernel, unchecked -------------
    if k.wrapping {
        let b = bin("wolf_wrapping");
        if rt.build_ok(&[
            "build",
            &s(&dir.join("wrapping.lu")),
            "-o",
            &s(&b),
            "--release",
            "--no-cache",
        ]) {
            out.push(Built {
                lane: "wolf_wrapping",
                bin: b,
                ops: k.ops_wolf,
                config: format!(
                    "wolf build --release, wrapping[int] accumulators [{}]",
                    rt.label
                ),
            });
        }
    }

    // --- the metadata-drop sentinel (report 10 delta 3) --------------
    //
    // PERMANENT lane, family A only (one extra compile+run, per the Q3
    // ruling). It prices the bonus channel: metadata is a bonus (D2), so
    // stripping it must cost speed and nothing else. A shrinking delta on
    // an LLVM bump is channel decay, visible as a number.
    if k.family == "A" {
        let b = bin("wolf_stripped");
        let ok = rt
            .wolf()
            .args(["build", &s(&dir.join("kernel.lu")), "-o", &s(&b)])
            .arg("--release")
            .arg("--no-cache")
            .env("WOLF_STRIP_FACTS", "1")
            .status()
            .map(|st| st.success())
            .unwrap_or(false);
        if ok {
            out.push(Built {
                lane: "wolf_stripped",
                bin: b,
                ops: k.ops_wolf,
                config: format!("wolf build --release, WOLF_STRIP_FACTS=1 [{}]", rt.label),
            });
        }
    }

    // --- the scrutiny lane (report 10 delta 5, UNGATED) --------------
    //
    // Published beside the gated naive-C number so nobody has to
    // re-derive it to embarrass us: clang -O3 -march=native, and PGO'd
    // clang. These are not the gate — the gate is default-flags naive C,
    // which is what people ship — but they are what a sceptical reader
    // will run, so we run them first.
    let nbin = bin("c_native");
    if clang_build(&["-O3", "-march=native"], &nbin, &dir.join("ref.c")) {
        out.push(Built {
            lane: "c_native",
            bin: nbin,
            ops: k.ops,
            config: format!("clang -O3 -march=native ({})", clang_version()),
        });
    }
    if let Some(p) = build_pgo(k, dir, bin_dir) {
        out.push(p);
    }
    if let Some(p) = build_wolf_pgo(k, dir, bin_dir, rt) {
        out.push(p);
    }
    Some(out)
}

/// The wolf PGO lane (`9f7bdfe`), **UNGATED and never part of the M2 gate**.
///
/// The sprint's never-required posture is a contract about the GATE:
/// every `8e6216b` number was achieved without PGO and stays that way, so
/// this lane is published beside the gated figure exactly as the
/// scrutiny lanes are, and `bench gate` never reads it. If it ever
/// becomes load-bearing for M2, that is a regression in the default
/// pipeline and gets triaged as one.
///
/// **Train on one input, measure on another.** The lane trains at
/// `ops/8` sweeps and is measured at the full `ops`, mirroring the
/// clang PGO lane exactly so the two are comparable. Say plainly what
/// that is and is not: the suite's only input knob is the sweep count,
/// so the training and measurement inputs exercise the same code paths
/// at different trip counts. That is a weaker separation than a
/// genuinely different workload would be, and it is the direction that
/// FLATTERS PGO — a profile trained on the shape it is measured on is
/// the best case. The number this lane reports is therefore an upper
/// bound on what PGO buys here, not an estimate of it. Giving the
/// kernels a second, differently-shaped input is the fix and it is a
/// kernel-authoring job, not a harness one.
fn build_wolf_pgo(k: &Kernel, dir: &Path, bin_dir: &Path, rt: &Runtime) -> Option<Built> {
    let s = |p: &Path| p.to_str().expect("utf8 path").to_string();
    let instr = bin_dir.join(format!("{}_wolf_pgo_gen", k.name));
    let use_bin = bin_dir.join(format!("{}_wolf_pgo", k.name));
    let wprof = bin_dir.join(format!("{}.wprof", k.name));
    let _ = std::fs::remove_file(&wprof);
    if !rt.build_ok(&[
        "build",
        &s(&dir.join("kernel.lu")),
        "-o",
        &s(&instr),
        "--release",
        "--no-cache",
        &format!("--profile-gen={}", s(bin_dir)),
    ]) {
        eprintln!("t1: {}: the wolf PGO lane could not instrument", k.name);
        return None;
    }
    // THE TRAINING RUN. A short one: enough to see the hot loop, not
    // enough to double the suite's wall time.
    let train_ops = (k.ops_wolf / 8).max(1);
    let ok = Command::new(&instr)
        .arg(train_ops.to_string())
        .env("WOLF_PROFILE_FILE", &wprof)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    if !ok || !wprof.is_file() {
        eprintln!("t1: {}: the training run wrote no profile", k.name);
        return None;
    }
    if !rt.build_ok(&[
        "build",
        &s(&dir.join("kernel.lu")),
        "-o",
        &s(&use_bin),
        "--release",
        "--no-cache",
        &format!("--profile={}", s(&wprof)),
    ]) {
        eprintln!(
            "t1: {}: the wolf PGO lane could not consume its profile",
            k.name
        );
        return None;
    }
    Some(Built {
        lane: "wolf_pgo",
        bin: use_bin,
        ops: k.ops_wolf,
        config: format!(
            "wolf build --release --profile= (trained on ops/8 = {train_ops}, measured at {}) \
             (clang {}) [{}]",
            k.ops_wolf,
            clang_version(),
            rt.label
        ),
    })
}

/// The PGO'd clang lane: instrument, run once on the real workload, merge,
/// rebuild. Skips (returning `None`) when `llvm-profdata` is absent.
fn build_pgo(k: &Kernel, dir: &Path, bin_dir: &Path) -> Option<Built> {
    let s = |p: &Path| p.to_str().expect("utf8 path").to_string();
    let instr = bin_dir.join(format!("{}_pgo_gen", k.name));
    let use_bin = bin_dir.join(format!("{}_c_pgo", k.name));
    let raw = bin_dir.join(format!("{}.profraw", k.name));
    let prof = bin_dir.join(format!("{}.profdata", k.name));
    if !clang_build(
        &["-O3", "-fprofile-instr-generate"],
        &instr,
        &dir.join("ref.c"),
    ) {
        return None;
    }
    // A short training run: enough to see the hot loop, not enough to
    // double the suite's wall time.
    let train_ops = (k.ops / 8).max(1);
    let ok = Command::new(&instr)
        .arg(train_ops.to_string())
        .env("LLVM_PROFILE_FILE", &raw)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    if !ok {
        return None;
    }
    let Some(profdata) = profdata_binary() else {
        eprintln!("t1: llvm-profdata unavailable — the PGO scrutiny lane is skipped");
        return None;
    };
    if !crate::run_ok(&profdata, &["merge", "-output", &s(&prof), &s(&raw)]) {
        eprintln!(
            "t1: `{profdata} merge` failed (a clang/profdata version mismatch is the usual cause) \
             — the PGO scrutiny lane is skipped"
        );
        return None;
    }
    if !clang_build(
        &["-O3", &format!("-fprofile-instr-use={}", s(&prof))],
        &use_bin,
        &dir.join("ref.c"),
    ) {
        return None;
    }
    Some(Built {
        lane: "c_pgo",
        bin: use_bin,
        ops: k.ops,
        config: format!("clang -O3 + PGO ({})", clang_version()),
    })
}

/// Find a usable `llvm-profdata`: the plain name, then the version-suffixed
/// one matching the clang we build with (distros ship both shapes, and a
/// profdata from a different major refuses the profile).
fn profdata_binary() -> Option<String> {
    let major: String = clang_version()
        .split("clang version ")
        .nth(1)
        .unwrap_or("")
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    let mut candidates = vec!["llvm-profdata".to_string()];
    if !major.is_empty() {
        candidates.push(format!("llvm-profdata-{major}"));
    }
    if let Some(v) = std::env::var_os("LLVM_PROFDATA") {
        candidates.insert(0, v.to_string_lossy().into_owned());
    }
    candidates.into_iter().find(|c| {
        Command::new(c)
            .arg("--version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    })
}

fn tool_version(cmd: &str, args: &[&str]) -> String {
    Command::new(cmd)
        .args(args)
        .output()
        .ok()
        .and_then(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .next()
                .map(str::to_string)
        })
        .unwrap_or_else(|| format!("{cmd} version unknown"))
}

fn clang_version() -> String {
    tool_version("clang", &["--version"])
}

fn rustc_version() -> String {
    tool_version("rustc", &["--version"])
}

/// Collect a vectorization witness for one source file: the LLVM
/// optimization remarks at the opt level that lane actually uses.
/// Deterministic, so it can gate.
fn vector_witness(args: &[&str]) -> Option<String> {
    let out = Command::new("clang").args(args).output().ok()?;
    Some(String::from_utf8_lossy(&out.stderr).into_owned())
}

/// `bench --track=t1`.
pub fn run(runs: u32, only: Option<&str>, commit: &str) -> Option<Vec<serde_json::Value>> {
    let manifest = std::fs::read_to_string("bench/kernels/manifest.json")
        .map_err(|e| eprintln!("t1: read bench/kernels/manifest.json: {e}"))
        .ok()?;
    let kernels = t1::parse_manifest(&manifest)
        .map_err(|e| eprintln!("t1: {e}"))
        .ok()?;
    if !crate::run_ok(
        "cargo",
        &["build", "-p", "wolf_driver", "-p", "wolf_rt", "--quiet"],
    ) {
        return None;
    }
    let rt = Runtime::resolve();
    eprintln!("t1: wolf lanes link {}", rt.label);
    let bin_dir = Path::new("target/bench-t1");
    std::fs::create_dir_all(bin_dir).expect("mkdir bench-t1");
    let setarch = setarch_available();
    if !setarch {
        eprintln!("t1: setarch(1) unavailable — the ASLR layout axis is skipped (floor narrows)");
    }
    let perf = crate::perf_available();
    if !perf {
        eprintln!("t1: perf(1) unavailable — instruction counts skipped (wall time only)");
    }

    let mut records: Vec<serde_json::Value> = Vec::new();
    let mut scored: Vec<Scored> = Vec::new();
    let mut summary_lines: Vec<String> = Vec::new();

    for k in &kernels {
        if only.is_some_and(|f| !f.split(',').any(|n| n == k.name)) {
            continue;
        }
        let dir = Path::new("bench/kernels").join(&k.name);
        let Some(lanes) = build_lanes(k, &dir, bin_dir, &rt) else {
            eprintln!("t1: {}: SKIPPED (a required lane did not build)", k.name);
            continue;
        };

        // ---- correctness first: same inputs, same outputs -----------
        //
        // A performance number from a lane that computes something else
        // is worse than no number. This check is the reason every kernel
        // reports a `sink`.
        let mut sinks: Vec<(&str, String)> = Vec::new();
        let mut ops_seen: Vec<(&str, f64)> = Vec::new();
        for b in &lanes {
            match sample(b, &LAYOUTS[0], setarch) {
                Some(r) => {
                    ops_seen.push((b.lane, r.ops));
                    sinks.push((b.lane, r.sink));
                }
                None => {
                    eprintln!("t1: {}: lane {} would not run", k.name, b.lane);
                    return None;
                }
            }
        }
        // Work accounting second: same inputs, same WORK COUNT. A lane
        // that under-reports ops manufactures a per-op speedup out of
        // arithmetic (#115: a5's C lanes, 10,000x). Exact equality —
        // ops are integer counts.
        let (_, ops_ref) = ops_seen[0];
        let ops_divergent: Vec<String> = ops_seen[1..]
            .iter()
            .filter(|(_, o)| *o != ops_ref)
            .map(|(l, o)| format!("{l}={o}"))
            .collect();
        if !ops_divergent.is_empty() {
            eprintln!(
                "t1: {}: WORK-ACCOUNTING DIVERGENCE — wolf ops={ops_ref}, {}                  (every lane must report the same ops; ops counts inner                  iterations, in every lane)",
                k.name,
                ops_divergent.join(", ")
            );
            return None;
        }
        let (_, reference) = &sinks[0];
        let mut divergent = Vec::new();
        for (lane, sink) in &sinks[1..] {
            if !t1::sinks_agree(reference, sink, k.sink_float) {
                divergent.push(format!("{lane}={sink}"));
            }
        }
        if !divergent.is_empty() {
            eprintln!(
                "t1: {}: CORRECTNESS DIVERGENCE — wolf={reference}, {}",
                k.name,
                divergent.join(", ")
            );
            return None;
        }

        // ---- paired, interleaved measurement ------------------------
        //
        // A/B/A/B on the same core set, with the lane order ROTATED per
        // run so no lane systematically owns the warm cache or the drift
        // at the end of the sweep.
        let mut samples: BTreeMap<(&str, &str), Vec<f64>> = BTreeMap::new();
        // L0 wall times, kept per lane so the clock's resolution can be
        // reported beside the numbers it limits (#84).
        let mut walls: BTreeMap<&str, Vec<f64>> = BTreeMap::new();
        for r in 0..runs {
            for li in 0..lanes.len() {
                let b = &lanes[(li + r as usize) % lanes.len()];
                for l in LAYOUTS {
                    if l.name != "L0" && !FLOOR_LANES.contains(&b.lane) {
                        continue;
                    }
                    if let Some(s) = sample(b, l, setarch) {
                        samples
                            .entry((b.lane, l.name))
                            .or_default()
                            .push(s.ns_per_op);
                        if l.name == "L0" {
                            walls.entry(b.lane).or_default().push(s.ns_total);
                        }
                    }
                }
            }
        }

        // Every sample lands in the report JSON: report 10 delta 5 asks
        // for full per-kernel distributions, not just median+MAD.
        for ((lane, layout), xs) in &samples {
            let config = lanes
                .iter()
                .find(|b| &b.lane == lane)
                .map(|b| b.config.clone())
                .unwrap_or_default();
            for x in xs {
                records.push(rec(
                    k,
                    lane,
                    "ns_per_op",
                    *x,
                    "ns/op",
                    commit,
                    &config,
                    &[("layout", serde_json::json!(layout))],
                ));
            }
        }

        // ---- layout-noise floor -------------------------------------
        let lane_floor = |lane: &str| -> Option<f64> {
            let medians: Vec<f64> = LAYOUTS
                .iter()
                .filter_map(|l| samples.get(&(lane, l.name)))
                .filter_map(|xs| stats::median(xs))
                .collect();
            t1::layout_noise_floor(&medians)
        };
        let mut floors = Vec::new();
        for lane in FLOOR_LANES {
            if let Some(f) = lane_floor(lane) {
                floors.push(f);
                records.push(rec(
                    k,
                    lane,
                    "layout_noise_floor",
                    f,
                    "ratio",
                    commit,
                    "env-size x ASLR perturbation",
                    &[],
                ));
            }
        }
        // The conservative choice: the widest floor either lane showed.
        let floor = floors
            .iter()
            .copied()
            .fold(None::<f64>, |acc, f| Some(acc.map_or(f, |a: f64| a.max(f))));
        if let Some(f) = floor {
            records.push(rec(
                k,
                "suite",
                "layout_noise_floor",
                f,
                "ratio",
                commit,
                "max(wolf, c_naive) — the conservative direction",
                &[],
            ));
        }

        // ---- reported medians, all from L0 --------------------------
        let med = |lane: &str| -> Option<f64> {
            samples.get(&(lane, "L0")).and_then(|xs| stats::median(xs))
        };
        let Some(wolf_med) = med("wolf") else {
            eprintln!("t1: {}: no wolf samples", k.name);
            continue;
        };
        // The folded-workload guard applies to the SUBJECT too (`5b73bd8`). It
        // used to police only the comparison lanes, which is the half of
        // the check that cannot flatter us: a folded wolf lane would
        // manufacture an unbounded win against every other lane at once.
        if !t1::lane_ran_the_work(wolf_med) {
            eprintln!(
                "t1: {}: the WOLF lane folded the workload ({wolf_med:.3e} ns/op) — no comparison \
                 is reported for this kernel",
                k.name
            );
            records.push(rec(
                k,
                "wolf",
                "folded_workload",
                wolf_med,
                "ns/op",
                commit,
                "below the plausibility floor: the loop was constant-folded",
                &[],
            ));
            continue;
        }
        // What one tick of wolf's millisecond clock is worth on this
        // kernel, as a fraction of the whole measurement (#84). The
        // sentinel and every family-A/C delta are read THROUGH this
        // number: a reading smaller than the quantum is one bucket, not a
        // result. Published per lane so nobody has to re-derive it.
        let quantum = |lane: &str| -> Option<f64> {
            t1::clock_quantum_frac(stats::median(walls.get(lane)?)?)
        };
        for b in &lanes {
            if !b.lane.starts_with("wolf") {
                continue;
            }
            let (Some(q), Some(wall)) = (
                quantum(b.lane),
                walls.get(b.lane).and_then(|xs| stats::median(xs)),
            ) else {
                continue;
            };
            records.push(rec(
                k,
                b.lane,
                "clock_quantum_frac",
                q,
                "ratio",
                commit,
                "one tick of time_now_ms over the measured wall: the resolution floor",
                &[("wall_ms", serde_json::json!(wall / 1.0e6))],
            ));
        }
        for b in &lanes {
            if let (Some(mine), Some(mad)) = (
                med(b.lane),
                samples.get(&(b.lane, "L0")).and_then(|xs| stats::mad(xs)),
            ) {
                records.push(rec(
                    k,
                    b.lane,
                    "ns_per_op_median",
                    mine,
                    "ns/op",
                    commit,
                    &b.config,
                    &[("mad", serde_json::json!(mad))],
                ));
            }
        }

        // ---- speedups and verdicts ----------------------------------
        for lane in [
            "c_naive",
            "c_expert",
            "rust",
            "c_native",
            "c_pgo",
            "wolf_wrapping",
            "wolf_stripped",
        ] {
            let Some(other) = med(lane) else { continue };
            // A lane that proved the answer instead of computing it is not
            // a comparison, it is a measurement of the constant folder.
            if !t1::lane_ran_the_work(other) {
                eprintln!(
                    "t1: {}: lane {lane} folded the workload ({other:.3e} ns/op) — no comparison \
                     is reported against it",
                    k.name
                );
                records.push(rec(
                    k,
                    lane,
                    "folded_workload",
                    other,
                    "ns/op",
                    commit,
                    "below the plausibility floor: the loop was constant-folded",
                    &[],
                ));
                continue;
            }
            let speedup = other / wolf_med;
            let v = t1::score(wolf_med, other, floor);
            records.push(rec(
                k,
                "wolf",
                &format!("speedup_vs_{lane}"),
                speedup,
                "ratio",
                commit,
                "median(L0) other / median(L0) wolf",
                &[
                    ("verdict", serde_json::json!(v.label())),
                    ("floor", serde_json::json!(floor)),
                ],
            ));
            if lane == "c_naive" {
                scored.push(Scored {
                    kernel: k.name.clone(),
                    family: k.family.clone(),
                    speedup,
                    floor,
                    verdict: v,
                });
                summary_lines.push(format!(
                    "  {:<18} {} {:>7.3}x vs naive C  {:<4} (floor {:>5.2}%)  {}",
                    k.name,
                    k.family,
                    speedup,
                    v.label(),
                    floor.unwrap_or(0.0) * 100.0,
                    k.thesis
                ));
            }
        }
        // X3: the checked-vs-wrapping delta IS the overhead number.
        if let (Some(w), Some(p)) = (med("wolf"), med("wolf_wrapping")) {
            records.push(rec(
                k,
                "wolf",
                "x3_checked_overhead",
                w / p - 1.0,
                "ratio",
                commit,
                "checked / wrapping - 1",
                &[],
            ));
        }
        // The PGO delta (`9f7bdfe`), UNGATED. Reported as a speedup of the
        // profiled build over the default one — `> 1` means PGO helped
        // — and reported WITH the two things that decide whether it
        // means anything: the layout-noise floor (a win inside the
        // floor is a TIE regardless of MAD, §4 of the protocol) and the
        // clock quantum. A delta the floor swallows is a finding, not a
        // disappointment: it says the default pipeline already had the
        // win, which is exactly the never-required posture holding.
        if let (Some(w), Some(p)) = (med("wolf"), med("wolf_pgo")) {
            let speedup = w / p;
            let q = quantum("wolf")
                .into_iter()
                .chain(quantum("wolf_pgo"))
                .fold(f64::NAN, f64::max);
            let verdict = floor.map(|f| t1::score(p, w, Some(f)));
            let mut extra: Vec<(&str, serde_json::Value)> = vec![
                ("clock_quantum_frac", serde_json::json!(q)),
                (
                    "readable",
                    serde_json::json!(t1::delta_is_readable(speedup - 1.0, q)),
                ),
                ("floor", serde_json::json!(floor)),
                ("train_ops", serde_json::json!((k.ops_wolf / 8).max(1))),
                ("measure_ops", serde_json::json!(k.ops_wolf)),
            ];
            if let Some(v) = &verdict {
                extra.push(("verdict", serde_json::json!(v.label())));
            }
            records.push(rec(
                k,
                "wolf",
                "pgo_speedup",
                speedup,
                "ratio",
                commit,
                "median(L0) default / median(L0) profiled; trained on ops/8, measured at ops",
                &extra,
            ));
            eprintln!(
                "  pgo      {:<18} {:+.2}%  (floor {:.2}%, one clock tick {:.2}%){}",
                k.name,
                (speedup - 1.0) * 100.0,
                floor.unwrap_or(f64::NAN) * 100.0,
                q * 100.0,
                match &verdict {
                    Some(v) => format!("  -> {}", v.label()),
                    None => String::new(),
                }
            );
        }
        // The sentinel: what the bonus channel is worth on this kernel.
        // Reported WITH its resolution (#84): the delta is only a result
        // when it is bigger than one tick of the millisecond clock, and
        // `5b73bd8` sizes family A so that it is.
        if let (Some(w), Some(st)) = (med("wolf"), med("wolf_stripped")) {
            // The sentinel's two lanes are timed by the same clock, so the
            // resolution that limits their RATIO is the coarser of the two
            // readings.
            let q = quantum("wolf")
                .into_iter()
                .chain(quantum("wolf_stripped"))
                .fold(f64::NAN, f64::max);
            let bonus = st / w - 1.0;
            records.push(rec(
                k,
                "wolf",
                "metadata_bonus",
                bonus,
                "ratio",
                commit,
                "stripped / annotated - 1",
                &[
                    ("clock_quantum_frac", serde_json::json!(q)),
                    (
                        "readable",
                        serde_json::json!(t1::delta_is_readable(bonus, q)),
                    ),
                ],
            ));
            eprintln!(
                "  sentinel {:<18} metadata_bonus {:+.2}%  (one clock tick is {:.2}% of this \
                 measurement)",
                k.name,
                bonus * 100.0,
                q * 100.0
            );
        }

        // ---- instruction counts (stability, not honesty) ------------
        if perf {
            for b in &lanes {
                if let Some(instr) = crate::perf_instructions(&b.bin, &b.ops.to_string()) {
                    records.push(rec(
                        k,
                        b.lane,
                        "instructions",
                        instr,
                        "count",
                        commit,
                        &b.config,
                        &[],
                    ));
                }
            }
        }

        // ---- vectorization witnesses (deterministic, gating) --------
        if k.witness {
            let dir_s = |f: &str| dir.join(f).to_str().expect("utf8 path").to_string();
            // Naive C at the level it is gated at.
            if let Some(r) = vector_witness(&[
                "-O3",
                "-Rpass=loop-vectorize",
                "-c",
                "-o",
                "/dev/null",
                &dir_s("ref.c"),
            ]) {
                records.push(rec(
                    k,
                    "c_naive",
                    "vectorized_loops",
                    t1::count_vectorized_loops(&r) as f64,
                    "count",
                    commit,
                    "clang -O3 -Rpass=loop-vectorize",
                    &[],
                ));
            }
            // wolf, on the IR the backend actually hands clang, at the
            // -O2 the backend actually uses.
            let ll = bin_dir.join(format!("{}.ll", k.name));
            let ok = rt.build_ok(&[
                "build",
                &dir_s("kernel.lu"),
                "-o",
                ll.to_str().expect("utf8 path"),
                "--release",
                "--emit=llvm-ir",
                "--no-cache",
            ]);
            if ok
                && let Some(r) = vector_witness(&[
                    "-x",
                    "ir",
                    ll.to_str().expect("utf8 path"),
                    "-O2",
                    "-Rpass=loop-vectorize",
                    "-Wno-override-module",
                    "-c",
                    "-o",
                    "/dev/null",
                ])
            {
                records.push(rec(
                    k,
                    "wolf",
                    "vectorized_loops",
                    t1::count_vectorized_loops(&r) as f64,
                    "count",
                    commit,
                    "clang -x ir -O2 -Rpass=loop-vectorize (the backend's own line)",
                    &[],
                ));
            }
        }
    }

    // ---- the gate, printed straight --------------------------------
    let exceptions = std::fs::read_to_string("bench/bench-exceptions.md")
        .map(|md| t1::parse_exceptions(&md))
        .unwrap_or_default();
    let outcome = t1::evaluate_gate(&scored, &exceptions);
    eprintln!("\n== T1 suite: wolf vs naive clang -O3 (layout floor applied)");
    for line in &summary_lines {
        eprintln!("{line}");
    }
    eprintln!("\n== per family (geomean speedup vs naive C; a family-shaped loss must not hide)");
    for (fam, g) in &outcome.by_family {
        eprintln!("  family {fam}: {g:.3}x");
    }
    match outcome.geomean {
        Some(g) => eprintln!("\n  SUITE geomean: {g:.3}x  (M2 primary needs >= 1.000)"),
        None => eprintln!("\n  SUITE geomean: unavailable"),
    }
    if !outcome.undocumented_losses.is_empty() {
        eprintln!(
            "  undocumented losses > 10%: {}",
            outcome.undocumented_losses.join(", ")
        );
    }
    eprintln!(
        "  M2 primary gate: {}",
        if outcome.primary_holds {
            "HOLDS"
        } else {
            "DOES NOT HOLD"
        }
    );

    // The verdict itself is data, so the nightly lane can read it back.
    let suite = serde_json::json!({
        "bench": "suite", "track": "t1", "lang": "wolf",
        "metric": "geomean_speedup_vs_c_naive",
        "value": outcome.geomean.unwrap_or(0.0), "unit": "ratio",
        "commit": commit, "config": "M2 primary", "style": crate::style_version(),
        "primary_holds": outcome.primary_holds,
        "undocumented_losses": outcome.undocumented_losses,
        "exceptions_declared": outcome.exceptions_declared,
    });
    records.push(suite);
    // Which runtime the wolf lanes linked, stated as data (`5b73bd8` target 1).
    // A suite whose subject is half runtime calls must say which build of
    // the runtime it measured, or its absolute numbers mean nothing.
    records.push(serde_json::json!({
        "bench": "suite", "track": "t1", "lang": "wolf",
        "metric": "runtime_build", "value": f64::from(u8::from(rt.lib.is_some())),
        "unit": "bool", "commit": commit, "config": rt.label,
        "style": crate::style_version(),
    }));
    for (fam, g) in &outcome.by_family {
        records.push(serde_json::json!({
            "bench": "suite", "track": "t1", "lang": "wolf",
            "metric": format!("geomean_speedup_vs_c_naive_family_{fam}"),
            "value": g, "unit": "ratio", "commit": commit,
            "config": "M2 primary, per family", "style": crate::style_version(),
        }));
    }
    Some(records)
}

/// `bench --track=irvolume` — issue #70's two metrics, measured.
///
/// 1. LLVM IR instruction count handed to LLVM vs the naive `c650e73` lowering
///    (`WOLF_MIDEND=0`), geomean across the corpus. Budget: <= 0.50.
///    DETERMINISTIC, so this one gates.
/// 2. LLVM's share of Tier-R build wall time. Budget: <= 0.50.
///    Wall-derived, so this one reports.
///
/// The share is measured without instrumenting the driver: `t_total` is a
/// real clean `--release` build, and `t_llvm` is `clang -x ir -c -O2
/// -fPIC` on the exact IR that build hands clang (same file, same flags,
/// same clang — see `wolf_codegen_llvm::LlvmBackend::finish`). For the
/// single-cluster kernels the two are the same invocation, so the ratio is
/// not an estimate.
pub fn irvolume(commit: &str) -> Option<Vec<serde_json::Value>> {
    let manifest = std::fs::read_to_string("bench/kernels/manifest.json").ok()?;
    let kernels = t1::parse_manifest(&manifest)
        .map_err(|e| eprintln!("irvolume: {e}"))
        .ok()?;
    if !crate::run_ok(
        "cargo",
        &["build", "-p", "wolf_driver", "-p", "wolf_rt", "--quiet"],
    ) {
        return None;
    }
    let dir = Path::new("target/bench-ir");
    std::fs::create_dir_all(dir).expect("mkdir bench-ir");
    // #70 metric 2 times a real `--release` build, and a release build
    // LINKS the runtime — so this lane gets the same `5b73bd8` treatment as the
    // t1 lane, or it would be timing a link against an -O0 archive.
    let rt = Runtime::resolve();
    eprintln!("irvolume: wolf builds link {}", rt.label);
    let mut records = Vec::new();
    let mut ratios: Vec<f64> = Vec::new();
    let mut shares: Vec<f64> = Vec::new();

    let emit = |src: &Path, out: &Path, midend: bool| -> Option<String> {
        let mut cmd = rt.wolf();
        cmd.args([
            "build",
            src.to_str().expect("utf8 path"),
            "-o",
            out.to_str().expect("utf8 path"),
        ])
        .arg("--release")
        .arg("--emit=llvm-ir")
        .arg("--no-cache");
        if !midend {
            cmd.env("WOLF_MIDEND", "0");
        }
        let st = cmd.status().ok()?;
        st.success().then(|| std::fs::read_to_string(out).ok())?
    };

    for k in &kernels {
        let src = Path::new("bench/kernels").join(&k.name).join("kernel.lu");
        let on = dir.join(format!("{}-on.ll", k.name));
        let off = dir.join(format!("{}-off.ll", k.name));
        let (Some(ir_on), Some(ir_off)) = (emit(&src, &on, true), emit(&src, &off, false)) else {
            eprintln!("irvolume: {}: could not emit both lowerings", k.name);
            continue;
        };
        let n_on = t1::count_ir_instructions(&ir_on);
        let n_off = t1::count_ir_instructions(&ir_off);
        let Some(ratio) = t1::ir_ratio(n_on, n_off) else {
            continue;
        };
        ratios.push(ratio);
        let mk = |metric: &str, value: f64, unit: &str, config: &str| {
            serde_json::json!({
                "bench": k.name, "track": "irvolume", "lang": "wolf",
                "metric": metric, "value": value, "unit": unit,
                "commit": commit, "config": config,
                "style": crate::style_version(), "family": k.family,
            })
        };
        records.push(mk("llvm_ir_insts", n_on as f64, "count", "s42 mid-end on"));
        records.push(mk(
            "llvm_ir_insts_naive",
            n_off as f64,
            "count",
            "WOLF_MIDEND=0, the naive s41 lowering",
        ));
        records.push(mk(
            "llvm_ir_ratio",
            ratio,
            "ratio",
            "mid-end / naive; #70 metric 1, budget <= 0.50",
        ));

        // LLVM's share of Tier-R build wall time.
        let prog = dir.join(format!("{}-prog", k.name));
        let t0 = Instant::now();
        let ok = rt.build_ok(&[
            "build",
            src.to_str().expect("utf8 path"),
            "-o",
            prog.to_str().expect("utf8 path"),
            "--release",
            "--no-cache",
        ]);
        let total = t0.elapsed().as_secs_f64();
        if !ok {
            continue;
        }
        let obj = dir.join(format!("{}-ir.o", k.name));
        let t1i = Instant::now();
        let clang_ok = crate::run_ok(
            "clang",
            &[
                "-x",
                "ir",
                on.to_str().expect("utf8 path"),
                "-c",
                "-O2",
                "-fPIC",
                "-Wno-override-module",
                "-o",
                obj.to_str().expect("utf8 path"),
            ],
        );
        let llvm = t1i.elapsed().as_secs_f64();
        if clang_ok && total > 0.0 {
            let share = llvm / total;
            shares.push(share);
            records.push(mk(
                "release_build_wall_s",
                total,
                "s",
                "clean --release build, no cache",
            ));
            records.push(mk(
                "llvm_wall_s",
                llvm,
                "s",
                "clang -x ir -c -O2 -fPIC on the emitted module",
            ));
            records.push(mk(
                "llvm_wall_share",
                share,
                "ratio",
                "#70 metric 2, budget <= 0.50 (report-only: wall-derived). t_total is a \
                 DEBUG-built driver: the front end is slower than shipped, so this share is a \
                 LOWER BOUND — see the s79 A/B in bench/loss-ledger.md",
            ));
        }
    }

    // ---- the same ratio over the CORPUS -----------------------------
    //
    // #70 states the budget "geomean across the corpus", and the kernel
    // suite is 13 files chosen for their hot loops — a biased sample of
    // exactly the shapes the mid-end is best at. The corpus sweep is the
    // number the issue actually asks for. Files the release tier refuses
    // (concurrency, `func.addr`) are skipped, not counted as 1.0.
    let mut corpus_ratios: Vec<f64> = Vec::new();
    let mut refused = 0usize;
    for f in crate::corpus_run_entries() {
        let on = dir.join("corpus-on.ll");
        let off = dir.join("corpus-off.ll");
        let (Some(a), Some(b)) = (emit(&f, &on, true), emit(&f, &off, false)) else {
            refused += 1;
            continue;
        };
        if let Some(r) = t1::ir_ratio(t1::count_ir_instructions(&a), t1::count_ir_instructions(&b))
        {
            corpus_ratios.push(r);
        }
    }
    let geo_corpus = t1::geomean(&corpus_ratios);
    if let Some(g) = geo_corpus {
        records.push(serde_json::json!({
            "bench": "corpus", "track": "irvolume", "lang": "wolf",
            "metric": "geomean_llvm_ir_ratio", "value": g, "unit": "ratio",
            "commit": commit,
            "config": format!(
                "#70 metric 1 over {} corpus run-entries ({refused} refused by Tier-R)",
                corpus_ratios.len()
            ),
            "style": crate::style_version(),
        }));
    }

    let geo_ratio = t1::geomean(&ratios);
    let geo_share = t1::geomean(&shares);
    eprintln!("\n== issue #70, measured");
    match geo_corpus {
        Some(g) => eprintln!(
            "  LLVM IR handed to LLVM, CORPUS: {:.1}% of the naive s41 lowering (geomean, n={}, \
             {refused} refused) — budget <= 50.0%: {}",
            g * 100.0,
            corpus_ratios.len(),
            if g <= 0.50 { "MET" } else { "NOT MET" }
        ),
        None => eprintln!("  LLVM IR ratio over the corpus: unavailable"),
    }
    match geo_ratio {
        Some(g) => eprintln!(
            "  LLVM IR handed to LLVM: {:.1}% of the naive s41 lowering (geomean, n={}) — budget <= 50.0%: {}",
            g * 100.0,
            ratios.len(),
            if g <= 0.50 { "MET" } else { "NOT MET" }
        ),
        None => eprintln!("  LLVM IR ratio: unavailable"),
    }
    match geo_share {
        Some(g) => eprintln!(
            "  LLVM's share of Tier-R build wall: {:.1}% (geomean, n={}) — budget <= 50.0%: {} \
             (LOWER BOUND: t_total is a debug-built driver; s79 measured ~36% with a release \
             driver on 5 kernels, one of them over budget)",
            g * 100.0,
            shares.len(),
            if g <= 0.50 { "MET" } else { "NOT MET" }
        ),
        None => eprintln!("  LLVM wall share: unavailable"),
    }
    for (metric, value, config) in [
        (
            "geomean_llvm_ir_ratio",
            geo_ratio,
            "#70 metric 1, budget <= 0.50 (deterministic: GATES)",
        ),
        (
            "geomean_llvm_wall_share",
            geo_share,
            "#70 metric 2, budget <= 0.50 (wall-derived: report-only)",
        ),
    ] {
        if let Some(v) = value {
            records.push(serde_json::json!({
                "bench": "suite", "track": "irvolume", "lang": "wolf",
                "metric": metric, "value": v, "unit": "ratio",
                "commit": commit, "config": config,
                "style": crate::style_version(),
            }));
        }
    }
    Some(records)
}

/// `cargo xtask bench-gates` — the DETERMINISTIC half of `8e6216b`, and the
/// only part of this sprint that is allowed to fail a PR (D5).
///
/// Two gates, both same-input-same-answer on any machine:
///
/// 1. **IR volume** (#70 metric 1): the ratio of LLVM IR handed to LLVM
///    against the naive `c650e73` lowering. Over the kernel suite it is a
///    geomean ratcheted against `bench/gates.json` (a fixed population —
///    the manifest names it). Over the corpus it is PER FILE since wolf-lang#272
///    (#270): `bench/ir-volume.json` records a ratio per path, an
///    existing path that worsens past its slack reds by name, a path the
///    record has never seen is reported beside the table and never reds
///    on its own, and the corpus geomean is printed as a reference, not
///    gated — nine consecutive re-records of that ceiling were
///    population changes and none a regression. `--record` writes the
///    measured table (linux/x86-64 only, like the gate). The contract's
///    0.50 target is NOT met today (57.7% corpus / 87.5% kernels), so the
///    gate holds the measured values instead of the aspiration and says
///    so out loud — a gate that is red from birth teaches nobody anything.
/// 2. **The baselines execute their workload** (`5b73bd8`): a kernel that
///    declares `baseline_calls` must still reference them in its compiled
///    naive-C binary. `b3_churn`'s malloc was deleted by clang for five
///    sprints and no gate could see it, because a baseline that stops
///    doing its work just looks fast.
/// 3. **Vectorization witnesses** (report 10 delta 2): per-kernel counts of
///    LLVM's `loop-vectorize` remarks, floored per lane. A loop that stops
///    vectorizing fails here before any wall clock moves.
///
/// Skips loudly (exit 0) where the release toolchain is unavailable: a
/// missing clang must not turn into a false red. Same for `nm(1)` on gate
/// 2, per-kernel.
pub fn bench_gates(args: &[String]) -> ExitCode {
    let record = args.iter().any(|a| a == "--record");
    if let Some(bad) = args.iter().find(|a| *a != "--record") {
        eprintln!("bench-gates: unknown flag `{bad}` (flags: --record)");
        return ExitCode::from(2);
    }
    let Ok(gates_text) = std::fs::read_to_string("bench/gates.json") else {
        eprintln!("bench-gates: bench/gates.json is missing");
        return ExitCode::FAILURE;
    };
    let gates: serde_json::Value = match serde_json::from_str(&gates_text) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("bench-gates: bench/gates.json is not JSON: {e}");
            return ExitCode::FAILURE;
        }
    };
    let Ok(manifest) = std::fs::read_to_string("bench/kernels/manifest.json") else {
        eprintln!("bench-gates: bench/kernels/manifest.json is missing");
        return ExitCode::FAILURE;
    };
    let kernels = match t1::parse_manifest(&manifest) {
        Ok(k) => k,
        Err(e) => {
            eprintln!("bench-gates: {e}");
            return ExitCode::FAILURE;
        }
    };
    if !crate::run_ok(
        "cargo",
        &["build", "-p", "wolf_driver", "-p", "wolf_rt", "--quiet"],
    ) {
        return ExitCode::FAILURE;
    }
    if Command::new("clang").arg("--version").output().is_err() {
        eprintln!("bench-gates: clang unavailable — the release tier's gates are skipped");
        return ExitCode::SUCCESS;
    }
    // Both deterministic gates ride the RELEASE tier (`--emit=llvm-ir`
    // and the clang-built C baselines). The tier itself runs on
    // macOS/aarch64 since `63454f6`, but the gates' CEILINGS and geomean
    // history are MEASUREMENTS of the linux/x86-64 lane (D5: gates
    // are rig-pinned; the bench rituals live on wolf-bench-i7) — an
    // arm64 lowering has its own volumes and its own asm shapes, and
    // holding it to another rig's numbers would gate noise, not
    // regressions. Named skip off that rig, same posture as a missing
    // clang: the gates stay pinned by the linux CI lane, and a silent
    // skip THERE is a lane bug.
    if !cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        eprintln!(
            "bench-gates: the IR-volume and vectorization ceilings are linux/x86-64 \
             measurements (rig-pinned, D5) — pinned by the linux CI lane; SKIP on this host"
        );
        return ExitCode::SUCCESS;
    }
    let dir = Path::new("target/bench-gates");
    std::fs::create_dir_all(dir).expect("mkdir bench-gates");
    let wolf_exe = xtask::wolf_bin::wolf_exe();
    let wolf = wolf_exe.as_path();
    let mut failures: Vec<String> = Vec::new();

    let emit = |src: &Path, out: &Path, midend: bool| -> Option<String> {
        let mut cmd = Command::new(wolf);
        cmd.args([
            "build",
            src.to_str().expect("utf8 path"),
            "-o",
            out.to_str().expect("utf8 path"),
        ])
        .arg("--release")
        .arg("--emit=llvm-ir")
        .arg("--no-cache");
        if !midend {
            cmd.env("WOLF_MIDEND", "0");
        }
        cmd.status()
            .ok()
            .filter(|s| s.success())
            .and_then(|_| std::fs::read_to_string(out).ok())
    };

    // ---- gate 1: IR volume ------------------------------------------
    let mut kernel_ratios = Vec::new();
    for k in &kernels {
        let src = Path::new("bench/kernels").join(&k.name).join("kernel.lu");
        let on = dir.join("on.ll");
        let off = dir.join("off.ll");
        let (Some(a), Some(b)) = (emit(&src, &on, true), emit(&src, &off, false)) else {
            failures.push(format!(
                "{}: could not emit both lowerings — the IR-volume gate cannot be evaluated",
                k.name
            ));
            continue;
        };
        if let Some(r) = t1::ir_ratio(t1::count_ir_instructions(&a), t1::count_ir_instructions(&b))
        {
            kernel_ratios.push(r);
        }
    }
    let mut corpus: BTreeMap<String, t1::IrVolumeEntry> = BTreeMap::new();
    for f in crate::corpus_run_entries() {
        let on = dir.join("c-on.ll");
        let off = dir.join("c-off.ll");
        let (Some(a), Some(b)) = (emit(&f, &on, true), emit(&f, &off, false)) else {
            continue; // Tier-R refusals are conservatism, not regressions
        };
        let path = f.to_string_lossy().replace('\\', "/");
        corpus.insert(
            path,
            t1::IrVolumeEntry {
                midend: t1::count_ir_instructions(&a),
                naive: t1::count_ir_instructions(&b),
            },
        );
    }
    let corpus_ratios: Vec<f64> = corpus.values().filter_map(|e| e.ratio()).collect();
    let iv = &gates["ir_volume"];
    let target = iv["contract_target"].as_f64().unwrap_or(0.50);
    let met = |g: f64| {
        if g <= target {
            "MET"
        } else {
            "NOT MET, tracked"
        }
    };
    // The kernel suite: a fixed population (the manifest names it), so
    // its geomean still ratchets.
    match t1::geomean(&kernel_ratios) {
        None => failures.push("ir-volume: no kernel suite ratios were measured".to_string()),
        Some(g) => match iv["kernel_geomean_ceiling"].as_f64() {
            None => failures
                .push("bench/gates.json: ir_volume.kernel_geomean_ceiling is missing".to_string()),
            Some(ceiling) => {
                eprintln!(
                    "bench-gates: IR volume, kernel suite: {:.1}% of naive (n={}) — ratchet \
                     {:.1}%, contract target {:.1}% ({})",
                    g * 100.0,
                    kernel_ratios.len(),
                    ceiling * 100.0,
                    target * 100.0,
                    met(g)
                );
                if g > ceiling {
                    failures.push(format!(
                        "ir-volume: kernel suite geomean {g:.3} exceeds the ratchet \
                         {ceiling:.3} — the mid-end is handing LLVM MORE than it used to"
                    ));
                }
            }
        },
    }
    // The corpus: per file (#270). The geomean is a reference line, never
    // a verdict — it cannot tell a population change from a regression.
    match t1::geomean(&corpus_ratios) {
        None => failures.push("ir-volume: no corpus ratios were measured".to_string()),
        Some(g) => {
            let reference = iv["corpus_geomean_reference"].as_f64().unwrap_or(f64::NAN);
            eprintln!(
                "bench-gates: IR volume, corpus: {:.1}% of naive (n={}) — reference {:.1}% \
                 (report-only since s143), contract target {:.1}% ({})",
                g * 100.0,
                corpus_ratios.len(),
                reference * 100.0,
                target * 100.0,
                met(g)
            );
        }
    }
    let table = ir_volume_table();
    let verdict = t1::ir_volume_ratchet(&table.files, &corpus, table.slack);
    for (path, rec, got) in &verdict.regressed {
        let e = corpus[path];
        failures.push(format!(
            "ir-volume: {path} = {got:.3} (midend {} / naive {}) exceeds its recorded {rec:.3} \
             by more than the {:.0}% slack — the mid-end is handing LLVM MORE for this file \
             than it used to",
            e.midend,
            e.naive,
            table.slack * 100.0
        ));
    }
    for (path, e) in &verdict.new {
        eprintln!(
            "bench-gates: ir-volume new path {path} = {:.3} (midend {} / naive {}) — reported, \
             not gated; `cargo xtask bench-gates --record` on the linux rig records it",
            e.ratio().unwrap_or(f64::NAN),
            e.midend,
            e.naive
        );
    }
    for path in &verdict.unmeasured {
        eprintln!(
            "bench-gates: ir-volume recorded path {path} was not measured (a Tier-R refusal \
             is conservatism, not a regression)"
        );
    }
    for (path, rec, got) in &verdict.improved {
        // The counts ride along so a fold off the CI log can record the
        // path without re-measuring it (the new-path line prints them).
        let e = corpus[path];
        eprintln!(
            "bench-gates: ir-volume {path} improved to {got:.3} (midend {} / naive {}) from its \
             recorded {rec:.3} — `--record` ratchets it down",
            e.midend, e.naive
        );
    }
    eprintln!(
        "bench-gates: ir-volume per-file table: {} recorded, {} measured, {} new, {} \
         unmeasured, {} improved, {} regressed",
        table.files.len(),
        corpus.len(),
        verdict.new.len(),
        verdict.unmeasured.len(),
        verdict.improved.len(),
        verdict.regressed.len()
    );
    if record {
        match write_ir_volume_table(&table, &corpus) {
            Ok(n) => eprintln!("bench-gates: recorded {n} path(s) into {IR_VOLUME_PATH}"),
            Err(e) => failures.push(format!("ir-volume: could not write {IR_VOLUME_PATH}: {e}")),
        }
    }

    // ---- gate 2: the baselines still execute their workload ---------
    //
    // `5b73bd8`'s instrument for the fault the rig had no way to see. A kernel
    // whose thesis is allocation discipline declares `baseline_calls` in
    // the manifest, and its compiled naive-C binary must still reference
    // them: `b3_churn`'s malloc was elided for five sprints and the only
    // thing that noticed was a human reading a disassembly.
    for k in kernels.iter().filter(|k| !k.baseline_calls.is_empty()) {
        let src = Path::new("bench/kernels").join(&k.name).join("ref.c");
        let bin = dir.join(format!("{}-baseline", k.name));
        if !clang_build(&["-O3"], &bin, &src) {
            failures.push(format!("{}: naive C lane would not build", k.name));
            continue;
        }
        let Ok(out) = Command::new("nm").arg("-u").arg(&bin).output() else {
            eprintln!(
                "bench-gates: nm(1) unavailable — the baseline-executes check is skipped for {}",
                k.name
            );
            continue;
        };
        if !out.status.success() {
            eprintln!(
                "bench-gates: nm(1) refused {} — the baseline-executes check is skipped",
                bin.display()
            );
            continue;
        }
        let text = String::from_utf8_lossy(&out.stdout);
        let missing = t1::missing_baseline_calls(&text, &k.baseline_calls);
        if missing.is_empty() {
            eprintln!(
                "bench-gates: baseline {:<18} executes {}",
                k.name,
                k.baseline_calls.join(", ")
            );
        } else {
            failures.push(format!(
                "{}: the naive C baseline no longer calls {} — clang optimized the workload the \
                 kernel exists to compare AWAY, and a baseline that does not do its work only \
                 ever makes wolf look better than it is. Make it escape (see \
                 bench/kernels/b3_churn/ref.c)",
                k.name,
                missing.join(", ")
            ));
        }
    }

    // ---- gate 3: vectorization witnesses ----------------------------
    let witnesses = &gates["vectorization_witnesses"]["kernels"];
    for k in kernels.iter().filter(|k| k.witness) {
        let kdir = Path::new("bench/kernels").join(&k.name);
        let expect = &witnesses[&k.name];
        if expect.is_null() {
            failures.push(format!(
                "{}: declares `witness` but bench/gates.json records no floor for it",
                k.name
            ));
            continue;
        }
        let cs = kdir.join("ref.c");
        if let Some(r) = vector_witness(&[
            "-O3",
            "-Rpass=loop-vectorize",
            "-c",
            "-o",
            "/dev/null",
            cs.to_str().expect("utf8 path"),
        ]) {
            let got = t1::count_vectorized_loops(&r);
            let min = expect["c_naive_min"].as_u64().unwrap_or(0) as usize;
            if got < min {
                // Report, do not gate: how many loops the COMPARISON lane
                // vectorizes depends on the host's clang, so this number is
                // not deterministic across machines and D5 keeps it out of
                // the merge gate. Our own witness floors above are
                // deterministic for a given wolf build and do gate.
                eprintln!(
                    "bench-gates: note: {}: naive C vectorized {got} loop(s), recorded floor \
                     is {min} — this host's clang differs from the one that recorded it; the \
                     floor is report-only",
                    k.name
                );
            }
        }
        let ll = dir.join(format!("{}.ll", k.name));
        if emit(&kdir.join("kernel.lu"), &ll, true).is_some() {
            // `262fbed` witness: the buffer-pointer alignment fact in the
            // emitted module (`!align` on the Header-role data-field
            // load). Deterministic for a given wolf build, so it
            // gates: the claim silently degrading fails HERE before
            // any wall number moves. The soundness DROPS (escape into
            // a call, a branch edge, a call.ind callee) are pinned at
            // the golden level (`llvm_goldens::llvm_align_facts`,
            // `llvm_dyn_dispatch`).
            let amin = expect["align16_min"].as_u64().unwrap_or(0) as usize;
            if amin > 0 {
                let text = std::fs::read_to_string(&ll).unwrap_or_default();
                let got = text.matches("!align").count();
                eprintln!(
                    "bench-gates: witness {:<18} align16={got} (floor {amin})",
                    k.name
                );
                if got < amin {
                    failures.push(format!(
                        "{}: {got} `!align` buffer-pointer claim(s) in the emitted IR,                          floor is {amin} — the s101 alignment fact degraded",
                        k.name
                    ));
                }
            }
            // `62da7cf` witness: the guarded-noalias pair scopes in the
            // emitted module (`{fn}.pairN.a/b` scope definitions from
            // the versioner's overlap guard). Deterministic for a
            // given wolf build, so it gates: the fast-loop window
            // carry LLVM builds from this split (measured: 5 loads ->
            // 3 loads + 2 stores per 4 outputs, the +1 window carried
            // across the backedge in a register) rests on these
            // scopes being minted; the split silently degrading fails
            // HERE before any wall number moves. The asm-level carry
            // itself is host-clang-shaped and lives in the ledger,
            // like align16's measured outcome.
            let pmin = expect["noalias_pair_scopes_min"].as_u64().unwrap_or(0) as usize;
            if pmin > 0 {
                let text = std::fs::read_to_string(&ll).unwrap_or_default();
                let got = text
                    .lines()
                    .filter(|l| l.contains("distinct !{!\"") && l.contains(".pair"))
                    .count();
                eprintln!(
                    "bench-gates: witness {:<18} pair-scopes={got} (floor {pmin})",
                    k.name
                );
                if got < pmin {
                    failures.push(format!(
                        "{}: {got} guarded-noalias pair scope(s) in the emitted IR, floor \
                         is {pmin} — the s104 overlap-guard split degraded",
                        k.name
                    ));
                }
            }
            if let Some(r) = vector_witness(&[
                "-x",
                "ir",
                ll.to_str().expect("utf8 path"),
                "-O2",
                "-Rpass=loop-vectorize",
                "-Wno-override-module",
                "-c",
                "-o",
                "/dev/null",
            ]) {
                let got = t1::count_vectorized_loops(&r);
                let min = expect["wolf_min"].as_u64().unwrap_or(0) as usize;
                eprintln!(
                    "bench-gates: witness {:<18} wolf={got} (floor {min})",
                    k.name
                );
                if got < min {
                    failures.push(format!(
                        "{}: wolf vectorized {got} loop(s), floor is {min} — a loop that used                          to vectorize stopped",
                        k.name
                    ));
                }
            }
        }
    }

    // ---- gate 4: what a program pays before and after main ---------
    startup_gate(dir, wolf, record, &mut failures);

    if failures.is_empty() {
        eprintln!("bench-gates: deterministic bench gates green");
        ExitCode::SUCCESS
    } else {
        for f in &failures {
            eprintln!("bench-gates: {f}");
        }
        ExitCode::FAILURE
    }
}

/// The start-up row's record (wolf-lang#931, wolf-lang#918).
const STARTUP_PATH: &str = "bench/startup.json";

/// wolf-lang#931 (wolf-lang#918): the start-up row. 0.2.35's entry shim began
/// registering the main thread's stack guard before `main` (wolf-lang#869), and
/// every program paid for it — a release-tier hello world 39 us slower on
/// the 16-cpu Linux host (+16 %), seventeen more system calls — with no row anywhere to
/// see it. The DETERMINISTIC half gates: `corpus/hello.lu` on the release
/// tier and its C twin (`bench/startup/hello.c`, the host's clang) are
/// each traced by strace(1) in an empty environment, and the difference
/// in system calls from
/// `execve` to exit is the runtime's own start-up and exit; the dynamic
/// loader's calls appear in both and cancel, so the number holds for a
/// given wolf build on a given C library. It may not rise above
/// `bench/startup.json`'s record (`--record` ratchets it down). The WALL
/// half is report-only: fifty interleaved starts of each, the medians
/// and their ratio printed; on the 16-cpu Linux host the start's spread is about the
/// size of the change the gate exists for (the wolf-lang#931 note), so D5 keeps
/// it out of the merge gate. No `strace` on PATH is a loud skip, or a
/// failure where `WOLF_SYSCALL_REQUIRE_STRACE` is set (every CI job).
///
/// The floor rows ([`floor_rows`]) read the same two programs at their
/// exit stops with address randomisation off (`bench/startup/exitstop.c`):
/// the resident memory and minor faults the hello pays over its C twin,
/// and its own text pages resident, each gated at its record plus a slack;
/// and a main-thread stack overflow's use of the alternate stack its report
/// runs on, which has no guard page below it. Every program here links the
/// release runtime archive, as a release ships it.
fn startup_gate(dir: &Path, wolf: &Path, record: bool, failures: &mut Vec<String>) {
    let Some(strace) = which_on_path("strace") else {
        if std::env::var_os("WOLF_SYSCALL_REQUIRE_STRACE").is_some() {
            failures.push(
                "startup: WOLF_SYSCALL_REQUIRE_STRACE is set and there is no `strace` on \
                 PATH — the start-up row's instrument may not answer with a skip"
                    .to_string(),
            );
        } else {
            eprintln!("bench-gates: startup: SKIPPED — no `strace` on PATH (s265's row)");
        }
        return;
    };
    // Every start-up row reads programs linked against the RELEASE
    // runtime archive, the one a release ships (the debug archive beside
    // `target/debug/wolf` makes the same calls and touches the same
    // pages, but runs slower).
    let rt = Runtime::resolve();
    let Some(rt_lib) = rt.lib.clone() else {
        failures.push(format!(
            "startup: {} — the start-up rows read a program linked against the release \
             runtime archive",
            rt.label
        ));
        return;
    };
    let wolf_bin = dir.join("startup-hello-wolf");
    let c_bin = dir.join("startup-hello-c");
    let built = Command::new(wolf)
        .env("WOLF_RT_LIB", &rt_lib)
        .args(["build", "corpus/hello.lu", "-o"])
        .arg(&wolf_bin)
        .args(["--release", "--no-cache"])
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !built {
        failures.push("startup: corpus/hello.lu would not build on the release tier".to_string());
        return;
    }
    if !clang_build(&["-O2"], &c_bin, Path::new("bench/startup/hello.c")) {
        failures.push("startup: bench/startup/hello.c would not build".to_string());
        return;
    }
    let trace = |bin: &Path, name: &str| -> Option<(usize, usize)> {
        let log = dir.join(format!("startup-{name}.strace"));
        // An empty environment: under `cargo run` LD_LIBRARY_PATH names
        // several directories, and the loader probes each for every
        // library — two for wolf (libgcc_s, libc), one for C — so the
        // difference grew with the caller's environment (the gauntlet
        // read 15 where the bare count is 12; wolf-lang#931).
        let ok = Command::new(&strace)
            .env_clear()
            .arg("-qq")
            .arg("-o")
            .arg(&log)
            .arg(bin)
            .stdout(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        let text = std::fs::read_to_string(&log).ok().filter(|_| ok)?;
        startup_syscalls(&text)
    };
    let (Some((wolf_pre, wolf_all)), Some((c_pre, c_all))) =
        (trace(&wolf_bin, "wolf"), trace(&c_bin, "c"))
    else {
        failures.push(
            "startup: a traced hello failed or wrote no `hello, wolf` line (see \
             target/bench-gates/startup-*.strace)"
                .to_string(),
        );
        return;
    };
    let got = wolf_all as i64 - c_all as i64;
    eprintln!(
        "bench-gates: startup syscalls wolf {wolf_all} ({wolf_pre} before the first write), \
         C {c_all} ({c_pre}); the runtime's own: {got}"
    );
    let mut doc: serde_json::Value = std::fs::read_to_string(STARTUP_PATH)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .filter(serde_json::Value::is_object)
        .unwrap_or_else(|| serde_json::json!({}));
    let mut dirty = false;
    let rec = doc["hello_minus_c_syscalls"].as_i64();
    match rec {
        Some(r) if got > r => failures.push(format!(
            "startup: a release-tier hello world makes {got} more system calls than its C twin, \
             recorded {r} ({STARTUP_PATH}) — something new runs before or after `main` in every \
             wolf program (wolf-lang#918's shape); see target/bench-gates/startup-wolf.strace"
        )),
        Some(r) if got < r => eprintln!(
            "bench-gates: startup: {got} is below the recorded {r} — `--record` ratchets it down"
        ),
        Some(_) => {}
        None => failures.push(format!(
            "startup: {STARTUP_PATH} records no hello_minus_c_syscalls — `--record` on the \
             linux rig writes it"
        )),
    }
    if record && rec.is_none_or(|r| got < r) {
        doc["hello_minus_c_syscalls"] = serde_json::json!(got);
        dirty = true;
    }
    // The wall half, report-only (D5).
    let mut wolf_ns = Vec::new();
    let mut c_ns = Vec::new();
    for i in 0..53 {
        for (bin, out) in [(&wolf_bin, &mut wolf_ns), (&c_bin, &mut c_ns)] {
            let t0 = Instant::now();
            let ok = Command::new(bin)
                .env_clear()
                .stdout(std::process::Stdio::null())
                .status()
                .is_ok_and(|s| s.success());
            if ok && i >= 3 {
                out.push(t0.elapsed().as_nanos() as f64);
            }
        }
    }
    if wolf_ns.len() == 50
        && c_ns.len() == 50
        && let (Some(w), Some(c)) = (stats::median(&wolf_ns), stats::median(&c_ns))
    {
        eprintln!(
            "bench-gates: startup wall (report-only): wolf median {:.1} us, C {:.1} us, \
             ratio {:.2} over 50 interleaved starts",
            w / 1e3,
            c / 1e3,
            w / c
        );
    }
    floor_rows(
        &FloorInputs {
            dir,
            wolf,
            rt_lib: &rt_lib,
            wolf_bin: &wolf_bin,
            c_bin: &c_bin,
        },
        record,
        &mut doc,
        &mut dirty,
        failures,
    );
    if dirty {
        let text = serde_json::to_string_pretty(&doc).expect("json") + "\n";
        match std::fs::write(STARTUP_PATH, text) {
            Ok(()) => eprintln!("bench-gates: startup: recorded into {STARTUP_PATH}"),
            Err(e) => failures.push(format!("startup: could not write {STARTUP_PATH}: {e}")),
        }
    }
}

/// The start-up floor rows' slack over their records: three minor faults and
/// two text pages.
const FLOOR_MINFLT_SLACK: i64 = 3;
const FLOOR_TEXT_SLACK_PAGES: i64 = 2;
/// Reads of each program, interleaved; the rows take the medians.
const FLOOR_READS: usize = 21;

/// What the floor rows read: the two hellos the syscall row built, and the
/// compiler and runtime archive for the overflow program.
struct FloorInputs<'a> {
    dir: &'a Path,
    wolf: &'a Path,
    rt_lib: &'a Path,
    wolf_bin: &'a Path,
    c_bin: &'a Path,
}

/// One read at a program's exit stop (`bench/startup/exitstop.c`).
#[derive(Debug, PartialEq)]
struct ExitStop {
    vmhwm_kb: i64,
    minflt: i64,
    text_kb: i64,
}

/// `key=value` out of the reader's one line.
fn exitstop_field(line: &str, key: &str) -> Option<i64> {
    line.split_whitespace()
        .find_map(|w| w.strip_prefix(key)?.strip_prefix('='))
        .and_then(|v| v.parse().ok())
}

/// The reader's `mem` line → its three numbers.
fn parse_exitstop_mem(line: &str) -> Option<ExitStop> {
    Some(ExitStop {
        vmhwm_kb: exitstop_field(line, "vmhwm_kb")?,
        minflt: exitstop_field(line, "minflt")?,
        text_kb: exitstop_field(line, "text_kb")?,
    })
}

/// One read of the main thread's alternate stack (`exitstop altstack`).
#[derive(Debug, PartialEq)]
struct AltStackRead {
    /// Bytes written below the top, by the kernel and the report together.
    used: i64,
    size: i64,
    /// The kernel's `AT_MINSIGSTKSZ`: the largest signal frame it could push
    /// for this CPU, not the one it pushed; 0 where the kernel gives none.
    frame: i64,
    exit: i64,
}

/// The reader's `altstack` line → its four numbers.
fn parse_exitstop_altstack(line: &str) -> Option<AltStackRead> {
    let rest = line.strip_prefix("altstack ")?;
    Some(AltStackRead {
        used: exitstop_field(rest, "used")?,
        size: exitstop_field(rest, "size")?,
        frame: exitstop_field(rest, "minsigstksz")?,
        exit: exitstop_field(rest, "exit")?,
    })
}

/// The resident row's report-only line: the hello's peak resident memory over
/// its C twin's. It gates nothing: three hosts read 328, 396 and 316 kB with the
/// same five faults, because how many file pages the kernel maps for each
/// fault is the host's. The faults row gates what this one carried.
fn resident_report(wolf_kb: i64, c_kb: i64, spread_kb: i64) -> String {
    format!(
        "resident (kB, hello minus C, report-only): {} (VmHWM medians {wolf_kb} and {c_kb} kB \
         over {FLOOR_READS} reads, the hello's spread {spread_kb} kB)",
        wolf_kb - c_kb
    )
}

/// The alternate-stack row's report-only line: everything written below the
/// top, the kernel's `AT_MINSIGSTKSZ` beside it, and the difference. The byte
/// count gates nothing: it differs between hosts (5960 and 7944 bytes on two
/// hosted runners, 7816 in a container on another machine), and
/// `AT_MINSIGSTKSZ` is the largest frame the kernel could push, not the one it
/// pushed (11952 on the second runner, more than everything written), so the
/// report's own share cannot be told apart. Only the half rule gates.
fn altstack_report(r: &AltStackRead) -> String {
    let frame = if r.frame > 0 {
        format!(
            "AT_MINSIGSTKSZ {}, the difference {}",
            r.frame,
            r.used - r.frame
        )
    } else {
        "the kernel gives no AT_MINSIGSTKSZ".to_string()
    };
    format!(
        "the overflow report's alternate-stack use (report-only): {} of {} bytes written \
         below the top by a main-thread overflow; {frame}",
        r.used, r.size
    )
}

/// The `nm -S` line naming the runtime's main-thread alternate stack →
/// `(link-time address, size)`, both hex in the line. Rust's std has a
/// `MAIN_ALTSTACK` of its own in every program, so the name must carry the
/// runtime's path, `wolf_rt::task::stack` (both manglings spell it
/// `7wolf_rt4task5stack13MAIN_ALTSTACK`).
fn main_altstack_symbol(nm: &str) -> Option<(u64, u64)> {
    nm.lines().find_map(|l| {
        let mut w = l.split_whitespace();
        let (addr, size, kind, name) = (w.next()?, w.next()?, w.next()?, w.next()?);
        (name.contains("7wolf_rt4task5stack13MAIN_ALTSTACK")
            && matches!(kind, "b" | "B" | "d" | "D"))
        .then_some((
            u64::from_str_radix(addr, 16).ok()?,
            u64::from_str_radix(size, 16).ok()?,
        ))
    })
}

/// Run the reader; `Err` carries the failure line to report. A refusal
/// (exit 3: no address randomisation off, no trace, no exit stop) fails
/// by name and is never a skip: the rows cannot read without it.
fn run_exitstop(probe: &Path, args: &[&std::ffi::OsStr]) -> Result<String, String> {
    let out = Command::new(probe)
        .args(args)
        .output()
        .map_err(|e| format!("startup floor: cannot run the reader: {e}"))?;
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
    match out.status.code() {
        Some(0) => Ok(String::from_utf8_lossy(&out.stdout).trim().to_string()),
        Some(3) => Err(format!(
            "startup floor: this host refuses what the floor rows read with ({stderr}): the rows \
             cannot read without it (a container's default seccomp filter refuses \
             personality(ADDR_NO_RANDOMIZE)); run on the host, or with a seccomp profile that \
             allows it"
        )),
        _ => Err(format!("startup floor: the reader failed: {stderr}")),
    }
}

/// One floor row against its record in `doc[key]`: over the record plus
/// `slack` fails; no record yet reads REPORT-ONLY and fails, so no run is
/// green and no head merges while a record is unset; `--record` writes
/// the reading when there is none or it is lower.
#[allow(clippy::too_many_arguments)]
fn floor_row(
    doc: &mut serde_json::Value,
    key: &str,
    label: &str,
    got: i64,
    slack: i64,
    detail: &str,
    record: bool,
    dirty: &mut bool,
    failures: &mut Vec<String>,
) {
    let rec = doc[key].as_i64();
    match rec {
        None if record => {}
        None => {
            eprintln!(
                "bench-gates: startup floor: {label} REPORT-ONLY (no record in {STARTUP_PATH} \
                 yet): {got} ({detail})"
            );
            failures.push(format!(
                "startup floor: {label} has no record in {STARTUP_PATH} (`{key}`); a merge \
                 needs one: the REPORT-ONLY line above is this host's reading, and `cargo xtask \
                 bench-gates --record` on the gate's host writes it"
            ));
        }
        Some(r) if got > r + slack => failures.push(format!(
            "startup floor: {label} reads {got}, over its record {r} plus {slack} \
             ({STARTUP_PATH}, `{key}`): {detail}"
        )),
        Some(r) => eprintln!(
            "bench-gates: startup floor: {label} {got} (record {r}, ceiling {}; {detail})",
            r + slack
        ),
    }
    if record && rec.is_none_or(|r| got < r) {
        doc[key] = serde_json::json!(got);
        *dirty = true;
    }
}

/// The start-up floor (the resident, faults and text a hello pays over its
/// C twin, and how much of the main thread's alternate stack an overflow
/// report uses), read at each program's exit stop with address
/// randomisation off, where a program's resident set is the same from read
/// to read: the kernel maps file pages around each fault (fault-around), and
/// with randomisation the windows fall differently every run.
fn floor_rows(
    inp: &FloorInputs<'_>,
    record: bool,
    doc: &mut serde_json::Value,
    dirty: &mut bool,
    failures: &mut Vec<String>,
) {
    let probe = inp.dir.join("startup-exitstop");
    if !clang_build(&["-O2"], &probe, Path::new("bench/startup/exitstop.c")) {
        failures.push("startup floor: bench/startup/exitstop.c would not build".to_string());
        return;
    }
    let mut wolf_reads = Vec::new();
    let mut c_reads = Vec::new();
    for _ in 0..FLOOR_READS {
        for (bin, out) in [(inp.wolf_bin, &mut wolf_reads), (inp.c_bin, &mut c_reads)] {
            let line = match run_exitstop(&probe, &["mem".as_ref(), bin.as_os_str()]) {
                Ok(l) => l,
                Err(e) => {
                    failures.push(e);
                    return;
                }
            };
            let Some(r) = parse_exitstop_mem(&line) else {
                failures.push(format!(
                    "startup floor: the reader's line is not a read: {line}"
                ));
                return;
            };
            out.push(r);
        }
    }
    let med = |xs: &[ExitStop], f: fn(&ExitStop) -> i64| -> i64 {
        let v: Vec<f64> = xs.iter().map(|r| f(r) as f64).collect();
        stats::median(&v).unwrap_or(0.0).round() as i64
    };
    let spread = |xs: &[ExitStop], f: fn(&ExitStop) -> i64| -> i64 {
        let v: Vec<i64> = xs.iter().map(f).collect();
        v.iter().max().unwrap_or(&0) - v.iter().min().unwrap_or(&0)
    };
    let (w_hwm, c_hwm) = (
        med(&wolf_reads, |r| r.vmhwm_kb),
        med(&c_reads, |r| r.vmhwm_kb),
    );
    let (w_flt, c_flt) = (med(&wolf_reads, |r| r.minflt), med(&c_reads, |r| r.minflt));
    let w_text = med(&wolf_reads, |r| r.text_kb);
    eprintln!(
        "bench-gates: startup floor: {}",
        resident_report(w_hwm, c_hwm, spread(&wolf_reads, |r| r.vmhwm_kb))
    );
    floor_row(
        doc,
        "floor_hello_minus_c_minflt",
        "minor faults (hello minus C)",
        w_flt - c_flt,
        FLOOR_MINFLT_SLACK,
        &format!(
            "medians {w_flt} and {c_flt}, the hello's spread {}",
            spread(&wolf_reads, |r| r.minflt)
        ),
        record,
        dirty,
        failures,
    );
    floor_row(
        doc,
        "floor_hello_text_pages",
        "the hello's own text pages resident",
        w_text / 4,
        FLOOR_TEXT_SLACK_PAGES,
        &format!("{w_text} kB of its r-x mappings at its exit stop"),
        record,
        dirty,
        failures,
    );
    // How much of the main thread's alternate stack the overflow report
    // uses: it has no guard page below it, so a reporter that grows past it
    // would write into whatever lies beneath, silently.
    let ovf = inp.dir.join("startup-overflow");
    let built = Command::new(inp.wolf)
        .env("WOLF_RT_LIB", inp.rt_lib)
        .args(["build", "bench/startup/overflow.lu", "-o"])
        .arg(&ovf)
        .arg("--no-cache")
        .status()
        .is_ok_and(|s| s.success());
    if !built {
        failures.push("startup floor: bench/startup/overflow.lu would not build".to_string());
        return;
    }
    let nm = match Command::new("nm")
        .arg("-S")
        .arg("--defined-only")
        .arg(&ovf)
        .output()
    {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).into_owned(),
        _ => {
            failures.push("startup floor: `nm -S` could not read the overflow program".to_string());
            return;
        }
    };
    let Some((addr, size)) = main_altstack_symbol(&nm) else {
        failures.push(
            "startup floor: the overflow program has no runtime `MAIN_ALTSTACK` object: the main \
             thread's alternate stack is not the runtime's own static, so its use cannot be read"
                .to_string(),
        );
        return;
    };
    let line = match run_exitstop(
        &probe,
        &[
            "altstack".as_ref(),
            format!("{addr:x}").as_ref(),
            size.to_string().as_ref(),
            ovf.as_os_str(),
        ],
    ) {
        Ok(l) => l,
        Err(e) => {
            failures.push(e);
            return;
        }
    };
    let Some(read) = parse_exitstop_altstack(&line) else {
        failures.push(format!(
            "startup floor: the reader's line is not a read: {line}"
        ));
        return;
    };
    let AltStackRead {
        used, size, exit, ..
    } = read;
    if exit != 134 {
        failures.push(format!(
            "startup floor: the overflow program ended with {exit}, not the overflow report's \
             134: its alternate stack was not where the report ran"
        ));
        return;
    }
    if used * 2 > size {
        failures.push(format!(
            "startup floor: the overflow report uses {used} of its {size}-byte alternate stack, \
             more than half: the stack has no guard below it"
        ));
    }
    eprintln!("bench-gates: startup floor: {}", altstack_report(&read));
}

/// `strace -qq` text → `(calls before the first write to stdout, all
/// calls)`, the `execve` line and exit lines excluded; `None` when no
/// line writes the hello.
fn startup_syscalls(text: &str) -> Option<(usize, usize)> {
    let calls: Vec<&str> = text
        .lines()
        .filter(|l| !l.starts_with("+++") && !l.starts_with("---") && !l.starts_with("execve("))
        .filter(|l| !l.trim().is_empty())
        .collect();
    let first = calls
        .iter()
        .position(|l| l.starts_with("write(1, \"hello, wolf"))?;
    // exit_group never returns, so strace prints it unfinished: count it.
    Some((first, calls.len()))
}

/// The first `name` on `PATH`, if any.
fn which_on_path(name: &str) -> Option<PathBuf> {
    std::env::var_os("PATH").and_then(|p| {
        std::env::split_paths(&p)
            .map(|d| d.join(name))
            .find(|c| c.is_file())
    })
}

/// `bench gate <t1.jsonl>` — re-derive the M2 verdict from stored data.
///
/// The nightly lane runs this against the JSONL it just committed, so the
/// declaration ("M2 holds on three consecutive nightly runs") is made from
/// the published numbers and not from a transient in-memory state. Exit 1
/// when the primary gate does not hold.
pub fn gate(path: &str) -> ExitCode {
    let (scored, outcome) = match gate_eval(path) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(2);
        }
    };
    gate_render(path, &scored, &outcome)
}

/// The gate's decision half, separated from its rendering so the
/// ritual (`8e6216b`'s codified nightly) can persist the outcome. Byte-for-
/// byte the same procedure `gate` always ran; `gate` now delegates.
pub fn gate_eval(path: &str) -> Result<(Vec<Scored>, t1::GateOutcome), String> {
    let Ok(body) = std::fs::read_to_string(path) else {
        return Err(format!("bench gate: cannot read {path}"));
    };
    let mut scored: Vec<Scored> = Vec::new();
    let mut floors: BTreeMap<String, f64> = BTreeMap::new();
    let mut rows: Vec<(String, String, f64, String)> = Vec::new();
    for line in body.lines().filter(|l| !l.trim().is_empty()) {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            return Err(format!("bench gate: {path}: malformed JSONL record"));
        };
        let bench = v["bench"].as_str().unwrap_or("");
        let metric = v["metric"].as_str().unwrap_or("");
        if metric == "layout_noise_floor" && v["lang"].as_str() == Some("suite") {
            if let Some(f) = v["value"].as_f64() {
                floors.insert(bench.to_string(), f);
            }
            continue;
        }
        if metric == "speedup_vs_c_naive"
            && let Some(sp) = v["value"].as_f64()
        {
            rows.push((
                bench.to_string(),
                v["family"].as_str().unwrap_or("?").to_string(),
                sp,
                v["verdict"].as_str().unwrap_or("").to_string(),
            ));
        }
    }
    if rows.is_empty() {
        return Err(format!(
            "bench gate: {path} carries no speedup_vs_c_naive records"
        ));
    }
    for (kernel, family, speedup, stored) in rows {
        let floor = floors.get(&kernel).copied();
        // Re-derive rather than trust the stored label: the gate must be
        // reproducible from the raw ratio and the raw floor.
        let verdict = t1::score(1.0, speedup, floor);
        if !stored.is_empty() && stored != verdict.label() {
            return Err(format!(
                "bench gate: {kernel}: stored verdict {stored} disagrees with re-derived {} \
                 — the report JSON and the decision procedure have diverged",
                verdict.label()
            ));
        }
        scored.push(Scored {
            kernel,
            family,
            speedup,
            floor,
            verdict,
        });
    }
    let exceptions = std::fs::read_to_string("bench/bench-exceptions.md")
        .map(|md| t1::parse_exceptions(&md))
        .unwrap_or_default();
    let outcome = t1::evaluate_gate(&scored, &exceptions);
    Ok((scored, outcome))
}

/// The gate's rendering half — exactly the lines the monolithic `gate`
/// printed, over a pre-computed outcome.
pub fn gate_render(path: &str, scored: &[Scored], outcome: &t1::GateOutcome) -> ExitCode {
    eprintln!("== M2 gate over {path}");
    for s in scored {
        eprintln!(
            "  {:<18} {} {:>7.3}x {:<4}{}",
            s.kernel,
            s.family,
            s.speedup,
            s.verdict.label(),
            match s.verdict {
                Verdict::Loss { pct } if pct > 10.0 => {
                    if outcome.excepted_losses.contains(&s.kernel) {
                        "  (documented exception)"
                    } else {
                        "  (UNDOCUMENTED >10% loss)"
                    }
                }
                _ => "",
            }
        );
    }
    for (fam, g) in &outcome.by_family {
        eprintln!("  family {fam}: {g:.3}x");
    }
    match outcome.geomean {
        Some(g) => eprintln!("  suite geomean: {g:.3}x (needs >= 1.000)"),
        None => eprintln!("  suite geomean: unavailable"),
    }
    eprintln!(
        "  exceptions declared: {} (cap 3)",
        outcome.exceptions_declared
    );
    if outcome.primary_holds {
        eprintln!("  M2 primary gate: HOLDS");
        ExitCode::SUCCESS
    } else {
        eprintln!("  M2 primary gate: DOES NOT HOLD — M2 is not declared");
        ExitCode::FAILURE
    }
}

#[cfg(test)]
mod startup_tests {
    use super::{
        AltStackRead, ExitStop, altstack_report, main_altstack_symbol, parse_exitstop_altstack,
        parse_exitstop_mem, resident_report, startup_syscalls,
    };

    #[test]
    fn the_exit_stop_reader_lines_parse() {
        assert_eq!(
            parse_exitstop_mem("vmhwm_kb=1712 minflt=68 text_kb=264 exit=0"),
            Some(ExitStop {
                vmhwm_kb: 1712,
                minflt: 68,
                text_kb: 264
            })
        );
        assert_eq!(parse_exitstop_mem("vmhwm_kb=1712 minflt=68"), None);
        assert_eq!(parse_exitstop_mem("exitstop: refused: ..."), None);
        assert_eq!(
            parse_exitstop_altstack("altstack used=5376 size=32768 minsigstksz=3000 exit=134"),
            Some(AltStackRead {
                used: 5376,
                size: 32768,
                frame: 3000,
                exit: 134
            })
        );
        // A reader that names no signal frame is not a read.
        assert_eq!(
            parse_exitstop_altstack("altstack used=5376 size=32768 exit=134"),
            None
        );
        assert_eq!(
            parse_exitstop_altstack("used=5376 size=32768 minsigstksz=3000 exit=134"),
            None
        );
    }

    #[test]
    fn resident_memory_is_printed_and_gates_nothing() {
        // The second hosted runner's reading, the one over the old ceiling.
        assert_eq!(
            resident_report(1872, 1476, 0),
            "resident (kB, hello minus C, report-only): 396 (VmHWM medians 1872 and 1476 kB \
             over 21 reads, the hello's spread 0 kB)"
        );
    }

    #[test]
    fn the_alternate_stacks_byte_count_is_printed_beside_the_kernels_maximum_frame() {
        let read = |used, frame| AltStackRead {
            used,
            size: 32768,
            frame,
            exit: 134,
        };
        // A container's reading, and a hosted runner's whose AT_MINSIGSTKSZ is
        // more than everything written: the difference is printed as it is.
        assert_eq!(
            altstack_report(&read(7816, 3632)),
            "the overflow report's alternate-stack use (report-only): 7816 of 32768 bytes \
             written below the top by a main-thread overflow; AT_MINSIGSTKSZ 3632, the \
             difference 4184"
        );
        assert!(
            altstack_report(&read(7944, 11952))
                .ends_with("AT_MINSIGSTKSZ 11952, the difference -4008")
        );
        assert!(altstack_report(&read(5960, 0)).ends_with("; the kernel gives no AT_MINSIGSTKSZ"));
    }

    #[test]
    fn the_main_altstack_is_found_by_its_name_in_nm() {
        // Rust's std has a MAIN_ALTSTACK of its own (an 8-byte pointer in its
        // stack_overflow module), linked into every program; nm lists it first
        // here, as its sorted names may.
        let nm = "0000000000001130 0000000000000026 T main\n\
                  000000000005c000 0000000000000008 b _RNvNtNtNtNtCs0123456789a_3std3sys3pal4unix14stack_overflow3imp13MAIN_ALTSTACK\n\
                  000000000005d040 0000000000008000 b _ZN7wolf_rt4task5stack13MAIN_ALTSTACK17h0123456789abcdefE\n\
                  000000000005d000 0000000000000008 b _ZN7wolf_rt4task5stack15MAIN_STACK_HINT17h0123456789abcdefE\n";
        assert_eq!(main_altstack_symbol(nm), Some((0x5d040, 0x8000)));
        // Both manglings name the runtime's own.
        let v0 = "0000000000060cd0 0000000000008000 B _RNvNtNtCshrGjEGBuzaY_7wolf_rt4task5stack13MAIN_ALTSTACK\n";
        assert_eq!(main_altstack_symbol(v0), Some((0x60cd0, 0x8000)));
        // Only std's: the runtime has none (the base, before its static).
        let std_only = "000000000005c000 0000000000000008 b _RNvNtNtNtNtCs0123456789a_3std3sys3pal4unix14stack_overflow3imp13MAIN_ALTSTACK\n";
        assert_eq!(main_altstack_symbol(std_only), None);
        // A function of that name is not the object.
        assert_eq!(
            main_altstack_symbol("0000000000001130 0000000000000026 T MAIN_ALTSTACK_init\n"),
            None
        );
        assert_eq!(main_altstack_symbol(""), None);
    }

    #[test]
    fn startup_counts_skip_execve_and_exit_lines() {
        let t = "execve(\"./h\", [\"./h\"], 0x7ffd /* 3 vars */) = 0\n\
                 brk(NULL) = 0x55\n\
                 openat(AT_FDCWD, \"/proc/self/maps\", O_RDONLY|O_CLOEXEC) = 3\n\
                 write(1, \"hello, wolf\\n\", 12) = 12\n\
                 munmap(0x7f, 32768) = 0\n\
                 exit_group(0) = ?\n\
                 +++ exited with 0 +++\n";
        assert_eq!(startup_syscalls(t), Some((2, 5)));
        assert_eq!(startup_syscalls("execve() = 0\nexit_group(0) = ?\n"), None);
    }
}
