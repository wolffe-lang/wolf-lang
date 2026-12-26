//! A Map anywhere in the rendered type is refused at the hole, before
//! either neighbouring call can print. The reference interpreter still
//! renders Maps at 0.1.64; keep that exception specific to the old pin.
mod lane_exit;

use std::path::{Path, PathBuf};
use std::process::Command;

const REASON: &str = "string interpolation of a `Map` (iterate `pairs()`)";

fn check(case: &str, old_rendering: &str) {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let file = root
        .join("tests/fixtures/map_hole")
        .join(case)
        .join("main.lu");
    let source = std::fs::read_to_string(&file).unwrap();
    let at = source.find("{v}").unwrap() + 1;
    let lupin = std::env::var_os("LUPIN").map(PathBuf::from).or_else(|| {
        root.ancestors()
            .map(|p| p.join("../wolf-interp/target/release/lupin"))
            .find(|p| p.is_file())
    });
    for machine in ["--checked", "--native", "--release", "lupin"] {
        let mut cmd = if machine == "lupin" {
            let Some(exe) = &lupin else {
                assert!(std::env::var_os("WOLF_PAIRING_REQUIRE_SIBLING").is_none());
                eprintln!("SKIP: no sibling lupin for {case} (set LUPIN)");
                continue;
            };
            let mut cmd = Command::new(exe);
            cmd.arg("conform-run");
            cmd
        } else {
            let mut cmd = Command::new(lane_exit::wolf());
            cmd.args(["conform-run", machine]);
            cmd
        };
        let out = cmd.arg("--json").arg(&file).output().unwrap();
        if machine != "lupin" && lane_exit::skipped(&out, machine, case) {
            continue;
        }
        assert!(out.status.success(), "{case} {machine}: {out:?}");
        let rec: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        eprintln!("READING {case} {machine} {rec}");
        if case == "pairs" || (machine == "lupin" && rec["impl_version"] == "0.1.64") {
            assert_eq!(rec["verdict"], "exit(0)", "{rec}");
            assert_eq!(rec["stdout_inline"], old_rendering, "{rec}");
        } else {
            assert_eq!(rec["verdict"], "unsupported", "{rec}");
            assert_eq!(rec["phase_reached"], "resolve", "{rec}");
            assert_eq!(rec["x-unsupported-construct"], REASON, "{rec}");
            assert_eq!(
                rec["x-unsupported-span"],
                serde_json::json!([at, at + 1]),
                "{rec}"
            );
            assert!(rec["stdout_inline"].is_null(), "{rec}");
        }
    }
}

macro_rules! row {
    ($name:ident, $old:literal) => {
        #[test]
        fn $name() {
            check(stringify!($name), $old);
        }
    };
}

row!(bare, "mark\n{x: 3} 7\n");
row!(list, "mark\n7 [{x: 3}]\n");
row!(tuple_first, "mark\n7 ({x: 3}, true)\n");
row!(tuple_last, "mark\n(true, {x: 3}) 7\n");
row!(field_first, "mark\n7 Box { m: {x: 3}, n: 2 }\n");
row!(field_last, "mark\nBox { n: 2, m: {x: 3} } 7\n");
row!(deep, "mark\nBox { entries: [(3, {x: 3})] } 7\n");
row!(variant, "mark\nE.With({x: 3}) 7\n");
row!(inactive, "mark\n7 E.Plain\n");
row!(ok, "mark\nmissing 7\n");
row!(payload, "mark\n7 4\n");
row!(recursive, "mark\n7 Tree { children: [], m: {x: 3} }\n");
row!(pairs, "mark\n7 [(x, 3)]\n");
