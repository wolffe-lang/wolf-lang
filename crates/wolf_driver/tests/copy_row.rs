//! Only the live payload of a fallible `copy region` result is copied (#1448).
mod lane_exit;

use std::path::Path;
use std::process::Command;

fn observe(case: &str, flag: &str, expected: Option<&str>) {
    let entry = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/copy_row")
        .join(case)
        .join("main.lu");
    let out = Command::new(lane_exit::wolf())
        .args(["conform-run", "--json", flag])
        .arg(entry)
        .output()
        .unwrap();
    if flag != "--checked" && lane_exit::skipped(&out, flag, case) {
        return;
    }
    assert!(out.status.success(), "{out:?}");
    let r: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    if let Some(want) = expected {
        assert_eq!(r["verdict"], "exit(0)", "{r}");
        assert_eq!(r["stdout_inline"], want, "{r}");
    } else {
        assert_eq!(r["verdict"], "fail(E1010)", "{r}");
        assert_eq!(r["phase_reached"], "mem", "{r}");
        assert!(r["stdout_inline"].is_null(), "{r}");
    }
}

macro_rules! machines {
    ($case:literal, $output:expr, $checked:ident, $native:ident, $release:ident) => {
        #[test]
        fn $checked() {
            observe($case, "--checked", $output);
        }
        #[test]
        fn $native() {
            observe($case, "--native", $output);
        }
        #[test]
        fn $release() {
            observe($case, "--release", $output);
        }
    };
}

machines!(
    "label",
    Some("row 3\nbad\n"),
    label_checked,
    label_native,
    label_release
);
machines!(
    "list",
    Some("head 8 tail 8\n"),
    list_checked,
    list_native,
    list_release
);
machines!(
    "mixed",
    Some("count 42\ntext 1\nmissing\nok 3\n"),
    mixed_checked,
    mixed_native,
    mixed_release
);
machines!(
    "caught",
    Some("Text(text 1)\n"),
    caught_checked,
    caught_native,
    caught_release
);
machines!(
    "charge",
    Some("false\nCount(42)\ntrue\nText(text 1)\nfalse\nMissing\nfalse\n3\n"),
    charge_checked,
    charge_native,
    charge_release
);
machines!(
    "scalar",
    Some("3 bad 0\n"),
    scalar_checked,
    scalar_native,
    scalar_release
);
machines!(
    "handle",
    None,
    handle_checked,
    handle_native,
    handle_release
);
