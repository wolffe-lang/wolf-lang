//! Prediction: bounded directory cursors keep the opened directory after a
//! rename; descriptor times follow the inode; exact opens neither widen rights
//! nor truncate early; no-replace rename preserves an existing destination.
//! Each witness must first fail on a compiler without the new builtins. The
//! execution backends are selected explicitly; a compile error is never a skip.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn run(cmd: &mut Command, dir: &Path) -> Output {
    cmd.current_dir(dir)
        .env("SHELL", "/bin/sh")
        .env("HOME", dir.join("home"))
        .output()
        .expect("run test process")
}

fn witness(name: &str, source: &str, setup: impl FnOnce(&Path)) {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("filesystem_stream")
        .join(name);
    if dir.exists() {
        std::fs::remove_dir_all(&dir).unwrap();
    }
    std::fs::create_dir_all(dir.join("home")).unwrap();
    setup(&dir);
    let entry = dir.join("main.lu");
    std::fs::write(&entry, source).unwrap();
    let lanes = std::env::var("WOLF_FILESYSTEM_STREAM_TIERS").unwrap_or_else(|_| {
        if cfg!(windows) {
            "native,checked".into()
        } else {
            "native,release,checked".into()
        }
    });
    for lane in lanes.split(',') {
        assert!(
            matches!(lane, "native" | "release" | "checked"),
            "unknown tier {lane}"
        );
        let wolf = env!("CARGO_BIN_EXE_wolf");
        let out = if lane == "checked" {
            run(
                Command::new(wolf)
                    .args(["conform-run", "--json", "--checked"])
                    .arg(&entry),
                &dir,
            )
        } else {
            let binary = dir.join(format!("probe-{lane}{}", std::env::consts::EXE_SUFFIX));
            let mut build = Command::new(wolf);
            build
                .arg("build")
                .arg(&entry)
                .arg("--no-cache")
                .arg("-o")
                .arg(&binary);
            if lane == "release" {
                build.arg("--release");
            }
            let built = run(&mut build, &dir);
            assert!(
                built.status.success(),
                "FAIL {name} tier={lane} compile\n{}",
                String::from_utf8_lossy(&built.stderr)
            );
            run(&mut Command::new(binary), &dir)
        };
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        let pass = if lane == "checked" {
            let record = stdout
                .lines()
                .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
                .last()
                .unwrap_or_else(|| {
                    panic!("FAIL {name} tier={lane} missing record\n{stdout}\n{stderr}")
                });
            record["verdict"] == "exit(0)"
                || (record["verdict"] == "exit" && record["exit_code"] == 0)
        } else {
            out.status.success()
        };
        assert!(pass, "FAIL {name} tier={lane}\n{stdout}\n{stderr}");
        eprintln!("PASS {name} tier={lane}");
    }
}

#[test]
fn directory_stream_held_directory_after_rename() {
    witness(
        "directory-stream-held-directory-after-rename",
        r#"
fn at_end(cursor: int) -> !bool {
    fs_dir_stream_next(cursor) else |e| { return match e { eof => true, _ => false } }
    false
}
fn main() -> !int {
    if os_name() == "windows" || os_name() == "freebsd" {
        fs_dir_stream_open("tree") else |e| { return match e { unsupported => 0, _ => 1 } }
        return 2
    }
    let cursor = fs_dir_stream_open("tree")?
    fs_rename("tree", "held")?
    fs_create_dir("tree")?
    fs_write_text("tree/replacement", "wrong")?
    let (name, info) = fs_dir_stream_next(cursor)?
    if name.len() != 5 || name[0] != 99 || info.len() != 20 || info[1] != 4 { return 1 }
    if !at_end(cursor)? { return 2 }
    fs_write_text("held/later", "new")?
    if !at_end(cursor)? { return 3 }
    fs_dir_stream_close(cursor)?
    fs_dir_stream_close(cursor) else |e| { return match e { invalid => 0, _ => 4 } }
    5
}
"#,
        |d| {
            std::fs::create_dir(d.join("tree")).unwrap();
            std::fs::write(d.join("tree/child"), b"held").unwrap();
        },
    );
}

#[test]
fn file_times_explicit_nanoseconds() {
    witness(
        "file-times-explicit-nanoseconds",
        r#"
fn main() -> !int {
    let f = fs_open("file")?
    if os_name() == "windows" || os_name() == "freebsd" {
        fs_set_times_fd(f, 1234567890, 123456789, 1500000000, 987654321) else |e| {
            fs_close(f)?
            return match e { unsupported => 0, _ => 1 }
        }
        return 2
    }
    fs_rename("file", "held")?
    fs_write_text("file", "replacement")?
    fs_set_times_fd(f, 1234567890, 123456789, 1500000000, 987654321)?
    let info = fs_fstat_record(f)?
    fs_close(f)?
    if info[14] != 1500000000 || info[15] != 987654321 { return 1 }
    0
}
"#,
        |d| {
            std::fs::write(d.join("file"), b"original").unwrap();
        },
    );
}

#[test]
fn regular_open_no_truncate_tail() {
    witness(
        "regular-open-no-truncate-tail",
        r#"
fn main() -> !int {
    if os_name() == "windows" || os_name() == "freebsd" {
        fs_open_regular("file", false, true, false, false, false, false, false, 384) else |e| {
            return match e { unsupported => 0, _ => 1 }
        }
        return 2
    }
    let f = fs_open_regular("file", false, true, false, false, false, false, false, 384)?
    fs_write(f, "x")?
    fs_close(f)?
    if fs_read_text("file")? != "xong tail" { return 1 }
    let r = fs_open_regular("new", true, false, true, false, false, true, false, 384)?
    fs_close(r)?
    0
}
"#,
        |d| {
            std::fs::write(d.join("file"), b"long tail").unwrap();
        },
    );
}

#[test]
fn regular_open_boolean_table() {
    let mut source = String::from("fn main() -> !int {\n");
    let mut accepted = 0;
    for mask in 0u8..128 {
        let b: Vec<bool> = (0..7).map(|i| mask & (1 << i) != 0).collect();
        let valid = (b[0] || b[1]) && (!b[3] || b[1]) && (!b[4] || b[1]) && (!b[5] || b[2]);
        accepted += usize::from(valid);
        let options = b.iter().map(bool::to_string).collect::<Vec<_>>().join(", ");
        let expected = if !valid {
            "invalid"
        } else if b[5] {
            "exists"
        } else {
            "ok"
        };
        source.push_str(&format!(r#"
    var row{mask} = "ok"
    let f{mask} = fs_open_regular("file", {options}, 384) else |e| {{
        row{mask} = match e {{ invalid => "invalid", exists => "exists", unsupported => "unsupported", _ => "other" }}
        0 - 1
    }}
    if f{mask} >= 0 {{ fs_close(f{mask})? }}
    if row{mask} != "{expected}" && !(row{mask} == "unsupported" && {valid} && (os_name() == "windows" || os_name() == "freebsd")) {{ return 1 }}
"#));
    }
    assert_eq!(accepted, 54);
    source.push_str("    0\n}\n");
    witness("regular-open-boolean-table", &source, |d| {
        std::fs::write(d.join("file"), b"data").unwrap();
    });
}

#[test]
fn regular_open_write_only_no_read() {
    witness(
        "regular-open-write-only-no-read",
        r#"
fn main() -> !int {
    if os_name() == "windows" || os_name() == "freebsd" {
        fs_open_regular("file", false, true, false, false, false, false, false, 384) else |e| {
            return match e { unsupported => 0, _ => 1 }
        }
        return 2
    }
    let f = fs_open_regular("file", false, true, false, false, false, false, false, 384)?
    fs_write(f, "x")?
    fs_close(f)?
    0
}
"#,
        |d| {
            std::fs::write(d.join("file"), b"data").unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(d.join("file"), std::fs::Permissions::from_mode(0o200))
                    .unwrap();
                assert!(
                    std::fs::read(d.join("file")).is_err(),
                    "REFUSED write-only control can still read; use an ordinary account"
                );
            }
        },
    );
}

#[test]
fn rename_no_replace_existing_file() {
    witness(
        "rename-no-replace-existing-file",
        r#"
fn main() -> !int {
    var refused = false
    fs_rename_noreplace("from", "to") else |e| {
        refused = match e {
            exists => true,
            unsupported => os_name() == "pax" || os_name() == "windows" || os_name() == "freebsd",
            _ => false,
        }
    }
    if !refused { return 1 }
    if fs_read_text("from")? != "source" || fs_read_text("to")? != "destination" { return 2 }
    0
}
"#,
        |d| {
            std::fs::write(d.join("from"), b"source").unwrap();
            std::fs::write(d.join("to"), b"destination").unwrap();
        },
    );
}
