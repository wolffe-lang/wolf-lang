//! s32 Target 1 — "a wolf binary that never spawns is a C binary":
//! the symbol half. A no-spawn corpus-shaped program, built by `wolf
//! build` through the `--gc-sections` link, must carry NO scheduler
//! symbols — no scope/spawn entry points, no pool, nothing of the
//! task layer. (The no-background-threads half is wolf_rt's own
//! tests/no_spawn.rs, over the lazily-initialized pool.)
//!
//! Hosts the native tier refuses skip loudly at runtime (the `7a77edd`
//! pattern: these tests start passing the moment a gate lifts).

mod lane_exit;

use std::path::{Path, PathBuf};
use std::process::Command;

fn wolf() -> &'static str {
    env!("CARGO_BIN_EXE_wolf")
}

/// A program that prints and traps-nothing — uses the print path (so
/// SOME wolf_rt symbols are live) but never spawns.
const NO_SPAWN: &str = "\
fn main() -> int {
    let who = \"wolf\"
    print(\"hello, {who}\")
    0
}
";

fn build_fixture(case: &str, src: &str) -> Option<PathBuf> {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(case);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir");
    let entry = dir.join("prog.lu");
    std::fs::write(&entry, src).expect("write fixture");
    let exe = dir.join("prog");
    let out = Command::new(wolf())
        .arg("build")
        .arg(&entry)
        .arg("-o")
        .arg(&exe)
        .output()
        .expect("wolf runs");
    match out.status.code() {
        Some(0) => Some(exe),
        Some(2) if lane_exit::environment_refusal(&out, "wolf build") => {
            eprintln!(
                "SKIP: environment cannot link native binaries: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
            None
        }
        other => panic!(
            "wolf build failed (exit {other:?}): {}",
            String::from_utf8_lossy(&out.stderr)
        ),
    }
}

#[test]
fn no_spawn_binary_has_no_scheduler_symbols() {
    let Some(exe) = build_fixture("no_spawn_symbols", NO_SPAWN) else {
        return;
    };
    // The binary still runs (gc-sections broke nothing).
    let run = Command::new(&exe).output().expect("run");
    assert_eq!(run.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&run.stdout), "hello, wolf\n");

    let bytes = std::fs::read(&exe).expect("read exe");
    let obj = object::File::parse(&*bytes).expect("object parses");
    use object::{Object, ObjectSymbol};
    // Mach-O prefixes every C-level symbol with `_`; strip it so one
    // banned list serves both formats (`7a77edd`).
    let strip = |n: &str| -> String {
        if matches!(obj.format(), object::BinaryFormat::MachO) {
            n.strip_prefix('_').unwrap_or(n).to_string()
        } else {
            n.to_string()
        }
    };
    let syms: Vec<String> = obj
        .symbols()
        .filter_map(|s| s.name().ok().map(strip))
        .collect();
    // Sanity: the check can see wolf_rt symbols at all (print is
    // live in this program).
    assert!(
        syms.iter().any(|s| s == "__wolf_rt_print_str"),
        "symbol table unreadable or stripped — the assertion below \
         would be vacuous"
    );
    // The law: no scheduler surface in a no-spawn binary — and no
    // proc registry/supervisor surface in a no-proc binary (the `b918bad`
    // half of the same crate-graph check: a no-spawn program is a fortiori
    // no-proc).
    for banned in [
        "__wolf_rt_scope_new",
        "__wolf_rt_scope_spawn",
        "__wolf_rt_scope_join_free",
        "__wolf_rt_task_checkpoint",
        "__wolf_rt_region_transfer",
        "__wolf_rt_dump_tasks",
        "__wolf_rt_proc_spawn",
        "__wolf_rt_proc_self",
        "__wolf_rt_proc_monitor",
        "__wolf_rt_proc_link",
        "__wolf_rt_proc_kill",
        "__wolf_rt_proc_cancel",
        "__wolf_rt_proc_owe",
        "__wolf_rt_region_adopt",
        // The `8f49989` native-lowering additions (conc_abi.rs + the chan/
        // sync/select seams): same law — a no-spawn binary links none
        // of them.
        "__wolf_rt_task_killed",
        "__wolf_rt_proc_spawn_outcome",
        "__wolf_rt_scope_env_copy",
        "__wolf_rt_chan_new",
        "__wolf_rt_chan_send",
        "__wolf_rt_chan_recv",
        "__wolf_rt_select",
        "__wolf_rt_sync_new",
        "__wolf_rt_sync_get",
        "__wolf_rt_sync_set",
        "__wolf_rt_when_acquire",
        "__wolf_rt_when_release",
    ] {
        assert!(
            !syms.iter().any(|s| s == banned),
            "no-spawn binary carries scheduler symbol {banned}"
        );
    }
}
