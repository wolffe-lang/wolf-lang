//! wolf-lang#1487: the size of the worker pool changes how long a compile
//! takes and nothing it writes. The same programs are compiled at every pool
//! size `WOLF_JOBS` and `RAYON_NUM_THREADS` give, and the diagnostics (their
//! text and order, for a person and as JSON) and the debug tier's objects are
//! compared byte for byte. `whole_program.rs` holds release executables to
//! the same rule.
mod lane_exit;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// A pool setting: the variable and its value, or none for the default.
type Setting = Option<(&'static str, String)>;

/// The default first: every other setting is compared with it. `WOLF_JOBS`
/// far above the CPUs gives one worker; `RAYON_NUM_THREADS=8` gives eight on
/// a host with fewer CPUs too.
fn settings() -> Vec<Setting> {
    let cpus = std::thread::available_parallelism().map_or(1, |n| n.get());
    vec![
        None,
        Some(("WOLF_JOBS", "1".into())),
        Some(("WOLF_JOBS", "2".into())),
        Some(("WOLF_JOBS", (cpus * 4).to_string())),
        Some(("RAYON_NUM_THREADS", "1".into())),
        Some(("RAYON_NUM_THREADS", "2".into())),
        Some(("RAYON_NUM_THREADS", "8".into())),
    ]
}

/// `wolf` in `dir` at one pool setting.
fn wolf(dir: &Path, setting: &Setting, args: &[&str]) -> Output {
    let mut c = Command::new(lane_exit::wolf());
    c.current_dir(dir)
        .env_remove("WOLF_STD")
        .env_remove("WOLF_JOBS")
        .env_remove("RAYON_NUM_THREADS")
        .env_remove("RAYON_RS_NUM_CPUS")
        .args(args);
    if let Some((var, value)) = setting {
        c.env(var, value);
    }
    c.output().unwrap()
}

fn fixture(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("pool-identity-{name}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Module `name` of the package in `dir`: a directory of its own.
fn module(dir: &Path, name: &str, text: &str) {
    std::fs::create_dir_all(dir.join(name)).unwrap();
    std::fs::write(dir.join(name).join(format!("{name}.lu")), text).unwrap();
}

/// `main.lu` using `modules` modules and calling `calls` functions of each.
fn main_over(dir: &Path, modules: usize, calls: usize) {
    let mut text = String::new();
    for m in 0..modules {
        text += &format!("use m{m}\n");
    }
    text += "fn main() -> !int {\n    var t = 0\n";
    for m in 0..modules {
        for i in 0..calls {
            text += &format!("    t = t + m{m}.g{i}(t)\n");
        }
    }
    text += "    if t == 0 { 1 } else { 0 }\n}\n";
    std::fs::write(dir.join("main.lu"), text).unwrap();
}

/// Programs with many diagnostics from each parallel phase, and how many:
/// (directory, errors, warnings).
fn programs() -> Vec<(PathBuf, usize, usize)> {
    // Type checking runs one task per body: 40 bodies, two errors in each.
    let bodies = fixture("bodies");
    let mut text = String::new();
    for i in 0..40 {
        text += &format!(
            "fn step_{i}(a: int) -> int {{\n    let x: int = \"t{i}\"\n    \
             let y: str = a\n    x + a\n}}\n"
        );
    }
    std::fs::write(bodies.join("main.lu"), text + "fn main() -> !int { 0 }\n").unwrap();
    // Resolve runs one task per module: 12 modules, five unknown names in each.
    let names = fixture("names");
    for m in 0..12 {
        let mut text = String::new();
        for i in 0..5 {
            text += &format!("/// Adds.\npub fn g{i}(a: int) -> int {{ a + missing_{m}_{i} }}\n");
        }
        module(&names, &format!("m{m}"), &text);
    }
    main_over(&names, 12, 5);
    // A build that succeeds and warns: 6 modules, six undocumented exports in each.
    let warns = fixture("warns");
    for m in 0..6 {
        let mut text = String::new();
        for i in 0..6 {
            text += &format!("pub fn g{i}(a: int) -> int {{ a + {i} }}\n");
        }
        module(&warns, &format!("m{m}"), &text);
    }
    main_over(&warns, 6, 6);
    vec![(bodies, 80, 0), (names, 60, 0), (warns, 0, 36)]
}

/// What a run printed and how it ended, for an exact comparison.
fn seen(out: &Output) -> String {
    format!(
        "exit {:?}\n--- stdout\n{}--- stderr\n{}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// The first line two texts differ at, so a failure is readable.
fn first_difference(a: &str, b: &str) -> String {
    let (mut x, mut y) = (a.lines(), b.lines());
    let mut n = 0;
    loop {
        n += 1;
        match (x.next(), y.next()) {
            (None, None) => return "no line differs".into(),
            (l, r) if l != r => return format!("line {n}: {l:?} against {r:?}"),
            _ => {}
        }
    }
}

#[test]
fn diagnostics_are_the_same_at_every_pool_size() {
    let mut wrong = Vec::new();
    let mut compared = 0;
    for (dir, errors, warnings) in programs() {
        let name = dir.file_name().unwrap().to_string_lossy().into_owned();
        for args in [
            &[
                "build",
                "main.lu",
                "--emit=wir",
                "--error-limit=0",
                "-o",
                "main.wir",
            ][..],
            &["conform-run", "main.lu", "--phase=typecheck", "--json"][..],
        ] {
            let mut default: Option<String> = None;
            for setting in settings() {
                // Twice: a race need not show the first time.
                for _ in 0..2 {
                    let out = wolf(&dir, &setting, args);
                    let text = seen(&out);
                    let Some(want) = &default else {
                        // The comparison means something only over the
                        // diagnostics the program was written to have.
                        let err = String::from_utf8_lossy(&out.stderr);
                        let count =
                            |kind: &str| err.lines().filter(|l| l.starts_with(kind)).count();
                        assert_eq!(
                            (count("error["), count("warning[")),
                            (errors, warnings),
                            "{name} {}: (errors, warnings) in\n{text}",
                            args[0]
                        );
                        default = Some(text);
                        continue;
                    };
                    compared += 1;
                    if text != *want {
                        wrong.push(format!(
                            "{name} {} at {setting:?}: {}",
                            args[0],
                            first_difference(want, &text)
                        ));
                    }
                }
            }
        }
    }
    println!("pool identity: {compared} outputs with diagnostics compared");
    assert_eq!(compared, 3 * 2 * (settings().len() * 2 - 1));
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn debug_objects_are_the_same_at_every_pool_size() {
    if !lane_exit::Machine::Native.served() {
        eprintln!("SKIP: debug_objects_are_the_same_at_every_pool_size: no native tier here");
        return;
    }
    let dir = fixture("objects");
    for m in 0..8 {
        let mut text = String::new();
        for i in 0..12 {
            text += &format!(
                "/// Steps.\npub fn g{i}(a: int) -> int {{\n    let b = a + {i}\n    \
                 if b > {m} {{ b * 2 }} else {{ b }}\n}}\n"
            );
        }
        module(&dir, &format!("m{m}"), &text);
    }
    main_over(&dir, 8, 12);
    let out = dir.join("out");
    let mut default: Option<BTreeMap<String, Vec<u8>>> = None;
    let mut wrong = Vec::new();
    for setting in settings() {
        // The same output path every time: an object may name its own.
        let _ = std::fs::remove_dir_all(&out);
        std::fs::create_dir_all(&out).unwrap();
        let built = wolf(
            &dir,
            &setting,
            &[
                "build",
                "main.lu",
                "--emit=obj",
                "--no-cache",
                "-o",
                "out/prog.o",
            ],
        );
        assert!(built.status.success(), "{setting:?}: {}", seen(&built));
        let mut objects = BTreeMap::new();
        for entry in std::fs::read_dir(&out).unwrap() {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            objects.insert(name, std::fs::read(&path).unwrap());
        }
        let Some(want) = &default else {
            println!("pool identity: {} debug objects", objects.len());
            assert_eq!(
                objects.len(),
                9,
                "one object per module and the root's: {:?}",
                objects.keys()
            );
            default = Some(objects);
            continue;
        };
        if objects.keys().ne(want.keys()) {
            wrong.push(format!("{setting:?}: other objects: {:?}", objects.keys()));
            continue;
        }
        for (name, bytes) in &objects {
            if *bytes != want[name] {
                wrong.push(format!("{setting:?}: {name} differs"));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
