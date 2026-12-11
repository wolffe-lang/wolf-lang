//! wolf-lang#1194, wolf-lang#1203, wolf-lang#730: a native build lowers each
//! body's memory once. The mem rung's check lowers every body for its
//! diagnostics and carries the facts WIR lowering reads (the owed `spawn
//! proc`s and the closure copies), so WIR lowering lowers nothing again.
//! Before, WIR lowering lowered the whole package once more for each fact it
//! needed: three lowerings a body for a package that both spawns a proc and
//! builds a capturing closure.
//!
//! Pinned through the driver's own timing rows: building `corpus/procs.lu`
//! (a `spawn proc` and capturing closures) to WIR, the checked bodies have
//! exactly as many `mem/lower` rows as `mem/check` rows.

mod lane_exit;

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;

#[test]
fn a_native_build_lowers_each_body_once() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../corpus/procs.lu");
    let dir = std::env::temp_dir().join(format!("wolf-mem-lowering-once-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("scratch dir");
    let entry = dir.join("procs.lu");
    std::fs::copy(&src, &entry).expect("copy corpus/procs.lu");
    let timings = dir.join("timings.json");
    let out = Command::new(lane_exit::wolf())
        .arg("build")
        .arg(&entry)
        .arg("--emit=wir")
        .arg("--no-cache")
        .arg("-o")
        .arg(dir.join("procs.wir"))
        .arg(format!("--timings=json:{}", timings.display()))
        .current_dir(&dir)
        .output()
        .expect("wolf runs");
    assert!(
        out.status.success(),
        "wolf build --emit=wir failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let doc: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&timings).expect("timings written"))
            .expect("timings parse");
    let rows = doc["builds"]
        .as_array()
        .and_then(|b| b.last())
        .and_then(|b| b["rows"].as_array())
        .expect("timing rows");
    let mut lower: BTreeMap<(String, String), u64> = BTreeMap::new();
    let mut check: BTreeMap<(String, String), u64> = BTreeMap::new();
    for r in rows {
        if r["scope"] != "unit" {
            continue;
        }
        let key = (
            r["unit"].as_str().unwrap_or("").to_string(),
            r["detail"].as_str().unwrap_or("").to_string(),
        );
        let n = r["count"].as_u64().unwrap_or(0);
        match r["phase"].as_str() {
            Some("mem/lower") => *lower.entry(key).or_default() += n,
            Some("mem/check") => *check.entry(key).or_default() += n,
            _ => {}
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
    assert!(!check.is_empty(), "the build checked some bodies: {rows:?}");
    let lowered: u64 = check
        .keys()
        .map(|k| lower.get(k).copied().unwrap_or(0))
        .sum();
    let checked: u64 = check.values().sum();
    assert_eq!(
        lowered, checked,
        "memory lowerings of the checked bodies against their checks (each body once): \
         lower {lower:?}, check {check:?}"
    );
}
