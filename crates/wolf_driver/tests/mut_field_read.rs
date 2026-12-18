//! A projected read must follow the same stores and calls as a whole read.

mod lane_exit;

use std::path::Path;
use std::process::Command;

fn observe(case: &str, check: impl Fn(&serde_json::Value)) {
    let entry = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(case)
        .join("main.lu");
    for flag in ["--checked", "--native", "--release"] {
        let out = Command::new(lane_exit::wolf())
            .arg("conform-run")
            .arg(&entry)
            .args([flag, "--json"])
            .output()
            .expect("conform-run");
        if lane_exit::skipped(&out, flag, case) {
            continue;
        }
        assert!(out.status.success(), "{case} {flag}: {out:?}");
        check(&serde_json::from_slice(&out.stdout).expect("observation"));
    }
}

#[test]
fn field_reads_follow_writes_and_relends() {
    observe("mut_field_read", |obs| {
        assert_eq!(obs["verdict"], "exit(0)", "{obs}");
        // right advances from 7 to 8, also passed to put as the value for
        // tail. The whole read sees 19 + 8 + 8 + 2 after the sibling store.
        assert_eq!(
            obs["stdout_inline"], "7 8 8 8 19 37 2 27 31\ntrue 19 8 8 31\n",
            "{obs}"
        );
    });
}

#[test]
fn projecting_a_field_does_not_permit_overlapping_loans() {
    observe("mut_field_overlap", |obs| {
        assert_eq!(obs["verdict"], "fail(E1002)", "{obs}");
        let errors = obs["diagnostics"].as_array().expect("diagnostics");
        assert_eq!(errors.len(), 1, "{obs}");
        assert_eq!(errors[0]["code"], "E1002", "{obs}");
    });
}
