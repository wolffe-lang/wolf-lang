//! s40 acceptance — the native str/List/fs tier, cross-lane.
//!
//! Every fixture runs through `conform-run` on BOTH lanes (`--checked`
//! = the reference executor, `--native` = wir → Cranelift → cc) and
//! must produce the IDENTICAL verdict and stdout hash — the corpus's
//! cross-lane sha discipline as a pinned test, extended over the s40
//! surface: value-position interpolation (with format specs), the s37
//! str method set, region-backed Lists (push/pop/get/len/iteration,
//! `bounds` identity on OOB), and the s38 fs builtin family over D30
//! rows. Native refusals FAIL here — this file is the anti-regression
//! gate for exactly the refusal family #40 closed.
//!
//! Hosts the native tier refuses skip loudly at runtime (the s59
//! pattern: these tests start passing the moment a gate lifts).
//!
//! Exit statuses here follow `[conf.exit]` (s169): a static
//! rejection is **2**, not 1 — 1 is what a program that RAN and
//! returned an error out of `main` exits with, and the two were
//! indistinguishable at the process level until the clause ruled.

mod lane_exit;

use std::path::Path;
use std::process::Command;

/// A host path spelled for embedding in a wolf string literal:
/// forward slashes only — a windows backslash path would not lex
/// (`\a` is no escape), and the OS accepts `/` at the API level.
fn lu_path(p: &Path) -> String {
    p.display().to_string().replace('\\', "/")
}

fn wolf() -> &'static str {
    lane_exit::wolf()
}

struct Obs {
    verdict: String,
    stdout: String,
}

/// One conform-run lane over a fixture. `None` (with a loud SKIP)
/// only for environment failures (exit 2 from the native rung: no cc,
/// no rt staticlib); refusals are visible as `unsupported` verdicts
/// and fail the assertions below.
fn lane(case: &str, src: &str, flag: &str) -> Option<Obs> {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(case);
    std::fs::create_dir_all(&dir).expect("mkdir");
    let entry = dir.join(format!("{case}.lu"));
    std::fs::write(&entry, src).expect("write fixture");
    let out = Command::new(wolf())
        .arg("conform-run")
        .arg(&entry)
        .arg(flag)
        .arg("--json")
        .output()
        .expect("wolf runs");
    if lane_exit::skipped(&out, flag, &format!("wolf {flag}")) && flag == "--native" {
        eprintln!(
            "SKIP: environment cannot run the native lane: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
        return None;
    }
    assert!(
        out.status.success(),
        "conform-run {flag} failed on {case}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let rec: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("observation record parses");
    Some(Obs {
        verdict: rec["verdict"].as_str().unwrap_or("").to_string(),
        stdout: rec["stdout_inline"].as_str().unwrap_or("").to_string(),
    })
}

/// Run both lanes; assert identical verdict + stdout AND the expected
/// verdict/stdout. Skips (environment only) skip the whole assertion.
fn parity(case: &str, src: &str, want_verdict: &str, want_stdout: &str) {
    let checked = lane(case, src, "--checked").expect("checked lane always runs");
    assert_eq!(
        checked.verdict, want_verdict,
        "{case}: checked verdict (stdout {:?})",
        checked.stdout
    );
    assert_eq!(checked.stdout, want_stdout, "{case}: checked stdout");
    let Some(native) = lane(case, src, "--native") else {
        return;
    };
    assert_eq!(
        native.verdict, checked.verdict,
        "{case}: cross-lane verdict divergence"
    );
    assert_eq!(
        native.stdout, checked.stdout,
        "{case}: cross-lane stdout divergence"
    );
}

#[test]
fn interpolation_materializes_in_value_position() {
    parity(
        "s40_interp_value",
        r#"
fn greet(name: str) -> str {
    "hello, {name}"
}

fn main() -> !int {
    let g = greet("wolf")
    let n = 7
    let pi = 1.5
    let all = "{g} n={n:>3} f={pi} b={n == 7}"
    print(all)
    print("len={all.len}")
    0
}
"#,
        "exit(0)",
        "hello, wolf n=  7 f=1.5 b=true\nlen=30\n",
    );
}

#[test]
fn the_str_method_set_agrees() {
    parity(
        "s40_str_methods",
        r#"
fn main() -> !int {
    let s = "  the Wolf runs  "
    let t = s.trim()
    print(t.upper())
    print(t.lower())
    print("{t.len} {t.is_empty()} {s.trim_start().len} {s.trim_end().len}")
    print("{t.starts_with("the")} {t.ends_with("runs")} {t.contains("Wolf")}")
    let off = t.find("Wolf") else { return 9 }
    let roff = t.rfind("s") else { return 9 }
    print("{off} {roff} {t.count("o")}")
    let mid = t.get(4..8) else { return 9 }
    let miss = t.get(0..99) else "?"
    print("{mid} {miss}")
    let rest = t.strip_prefix("the ") else { return 9 }
    print(rest.replace("runs", "sleeps"))
    print("ab".repeat(3))
    let parts = t.split(" ")
    let ws = t.words()
    let ls = "a\nb".lines()
    let bs = "é".bytes()
    print("{parts.len} {ws.len} {ls.len} {bs.len} {bs[0]}")
    // [mem.str.chars] (s120, #17; typed s121, D58): `List[char]` —
    // `{c}` prints the CHARACTER, `c as int` names the scalar,
    // identically on both lanes — 1-, 2- and 3-byte code points.
    let cs = "aé中".chars()
    print("{cs.len} {cs[0]} {cs[1]} {cs[2]} {cs[2] as int}")
    // [mem.str.empty] (s71, #56): the empty-needle family is defined
    // identically on both lanes — count 0, one whole piece, identity.
    let ep = "abc".split("")
    print("{"abc".count("")} {ep.len} {ep[0]} {"abc".replace("", "-")}")
    0
}
"#,
        "exit(0)",
        "THE WOLF RUNS\nthe wolf runs\n13 false 15 15\ntrue true true\n4 12 1\nWolf ?\nWolf sleeps\nababab\n3 3 2 2 195\n3 a é 中 20013\n0 1 abc abc\n",
    );
}

#[test]
fn str_ordering_and_equality_agree() {
    parity(
        "s40_str_order",
        r#"
fn main() -> !int {
    let a = "wolf" < "wolves" && "z" < "é" && "a" <= "a" && "b" > "a"
    let b = "wolf" == "wolf" && "wolf" != "Wolf"
    print("{a} {b}")
    0
}
"#,
        "exit(0)",
        "true true\n",
    );
}

#[test]
fn lists_grow_read_pop_and_iterate() {
    parity(
        "s40_list_basic",
        r#"
fn main() -> !int {
    var xs = List[int]()
    var i = 0
    while i < 40 {
        (mut xs).push(i * i)
        i += 1
    }
    var total = 0
    var k = 0
    while k < xs.len {
        total += xs[k]
        k += 1
    }
    let last = (mut xs).pop() else { return 9 }
    let first = xs.first() else { return 9 }
    let got = xs.get(3) else { return 9 }
    print("{total} {last} {first} {got} {xs.is_empty()}")
    (mut xs).clear()
    let gone = (mut xs).pop() else 0 - 1
    print("{xs.len} {gone}")
    0
}
"#,
        "exit(0)",
        "20540 1521 0 9 false\n0 -1\n",
    );
}

#[test]
fn list_oob_is_the_bounds_trap_on_both_lanes() {
    parity(
        "s40_list_oob",
        r#"
fn main() -> !int {
    var xs = List[int]()
    (mut xs).push(1)
    print("{xs[2]}")
    0
}
"#,
        "trap(bounds)",
        "",
    );
}

#[test]
fn str_lists_hold_pairs() {
    parity(
        "s40_list_str",
        r#"
fn main() -> !int {
    var names = List[str]()
    (mut names).push("wolf")
    (mut names).push("pack of {3} wolves")
    print("{names.len} {names[1]} {names[0].upper()}")
    0
}
"#,
        "exit(0)",
        "2 pack of 3 wolves WOLF\n",
    );
}

#[test]
fn fs_roundtrip_and_rows_agree() {
    // The fixture writes inside the test tmpdir; both lanes see the
    // same real filesystem.
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("s40_fs_data");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir");
    let path = dir.join("note.txt");
    let src = format!(
        r#"
fn main() -> !int {{
    let p = "{p}"
    fs_write_text(p, "three wolves\n")?
    let text = fs_read_text(p)?
    print("read: {{text.trim()}} exists={{fs_exists(p)}}")
    let fd = fs_open(p)?
    let head = fs_read(fd, 5)?
    fs_close(fd)?
    fs_remove(p)?
    let miss = fs_read_text(p) else |_| "gone"
    print("{{head}} {{miss}} exists={{fs_exists(p)}}")
    0
}}
"#,
        p = lu_path(&path)
    );
    parity(
        "s40_fs_roundtrip",
        &src,
        "exit(0)",
        "read: three wolves exists=true\nthree gone exists=false\n",
    );
}

#[test]
fn fs_error_rows_carry_their_tags() {
    parity(
        "s40_fs_tags",
        r#"
fn main() -> !int {
    let text = fs_read_text("target/s40-no-such-dir/absent.txt")?
    print("unreachable: {text}")
    0
}
"#,
        "exit(1)",
        "error: not_found\n",
    );
}

// ------------------- s90 / #51 + #52: bytes, dirs, modes, rename --

#[test]
fn the_s90_fs_surface_agrees_across_lanes() {
    // Everything #51 and #52 asked for, in one program, on both
    // lanes: a moded (appending) open, byte io over a file no text
    // reader can hold, a sorted listing, recursive create/remove,
    // metadata, and a rename that never reads the bytes it moves.
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("s90_fs_data");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir");
    let src = format!(
        r#"
fn main() -> !int {{
    let root = "{p}"
    let nest = "{p}/tree/deep"
    let bin = "{p}/bin.dat"
    let moved = "{p}/moved.dat"
    let log = "{p}/log.txt"
    fs_create_dir_all(nest)?
    fs_write_text("{p}/zebra.txt", "z")?
    fs_write_text("{p}/Alpha.txt", "a")?
    // Mode 1 truncates, so the two lanes append to the same
    // starting point (the fixture directory is shared, on purpose:
    // both lanes must see one real filesystem).
    fs_write_text(log, "")?

    var b = List[byte]()
    (mut b).push(128 as byte)
    (mut b).push(0 as byte)
    (mut b).push(255 as byte)
    (mut b).push(65 as byte)
    fs_write_bytes(bin, b)?
    let refused = fs_read_text(bin) else |_| "text refused"
    let back = fs_read_bytes(bin)?
    print("{{refused}} n={{back.len}} {{back[0]}} {{back[2]}} size={{fs_size(bin)?}}")

    fs_rename(bin, moved)?
    print("moved={{fs_is_file(moved)}} src={{fs_exists(bin)}}")
    let fd = fs_open_mode(moved, 0)?
    let head = fs_read_chunk(fd, 2)?
    let tail = fs_read_chunk(fd, 64)?
    fs_close(fd)?
    print("head={{head.len}}:{{head[0]}} tail={{tail.len}}:{{tail[1]}}")

    let a = fs_open_mode(log, 2)?
    fs_write(a, "one\n")?
    fs_close(a)?
    let a2 = fs_open_mode(log, 2)?
    fs_write(a2, "two\n")?
    fs_close(a2)?
    print("appended={{fs_read_text(log)?.trim()}} bytes={{fs_size(log)?}}")

    let names = fs_read_dir(root)?
    for n in names {{
        print("entry {{n}}")
    }}
    print("dirs={{fs_is_dir(nest)}} files={{fs_is_file(log)}} count={{names.len}}")

    let bad = fs_open_mode(log, 77) else |_| 0 - 1
    let raced = fs_open_mode(log, 4) else |_| 0 - 2
    print("bad={{bad}} raced={{raced}}")

    let nb = fs_open_mode(moved, 5)?
    let nbst = fs_fstat(nb)?
    let nbhead = fs_read_chunk(nb, 2)?
    fs_close(nb)?
    print("nb kind={{nbst[0]}} size={{nbst[1]}} head={{nbhead[0]}}")

    fs_remove_dir_all("{p}/tree")?
    print("unmade={{!fs_exists(nest)}}")
    0
}}
"#,
        p = lu_path(&dir)
    );
    parity(
        "s90_fs_surface",
        &src,
        "exit(0)",
        "text refused n=4 128 255 size=4\n\
         moved=true src=false\n\
         head=2:128 tail=2:65\n\
         appended=one\ntwo bytes=8\n\
         entry Alpha.txt\n\
         entry log.txt\n\
         entry moved.dat\n\
         entry tree\n\
         entry zebra.txt\n\
         dirs=true files=true count=5\n\
         bad=-1 raced=-2\n\
         nb kind=0 size=4 head=128\n\
         unmade=true\n",
    );
}

#[test]
fn the_s90_rows_carry_the_same_tags_on_both_lanes() {
    // Tag IDENTITY, not just failure: `?` out of `main` prints the
    // tag's name, so a lane that coarsened differently would show it
    // here. `invalid` is s90's new never-coarsened tag; `exists` and
    // `cross_device` ride the ErrorKind coarsening the checked lane
    // established, so `exists` proves the coarsening still agrees.
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("s90_fs_rows");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir");
    let file = dir.join("f.bin");
    std::fs::write(&file, b"x").expect("fixture");
    for (case, body, tag) in [
        (
            "s90_row_invalid_mode",
            format!("let fd = fs_open_mode(\"{p}\", 42)?", p = lu_path(&file)),
            "invalid",
        ),
        (
            "s90_row_exists",
            format!("fs_create_dir(\"{p}\")?", p = lu_path(&dir)),
            "exists",
        ),
        (
            "s90_row_dir_not_found",
            format!("let ns = fs_read_dir(\"{p}/nope\")?", p = lu_path(&dir)),
            "not_found",
        ),
        (
            "s90_row_chunk_eof",
            format!(
                "let fd = fs_open_mode(\"{p}\", 0)?\n    \
                 let first = fs_read_chunk(fd, 64)?\n    \
                 let second = fs_read_chunk(fd, 64)?",
                p = lu_path(&file)
            ),
            "eof",
        ),
    ] {
        let src = format!("\nfn main() -> !int {{\n    {body}\n    0\n}}\n");
        parity(case, &src, "exit(1)", &format!("error: {tag}\n"));
    }
}

/// A closed handle is `io` on both lanes even at `max = 0`. This is
/// the divergence s90 found in #40's `fs_read`: the native shim
/// answered the size question first (`ok("")`) and the checked
/// executor answered the handle question first (`io`), so a program
/// that read zero bytes from a closed file disagreed with itself
/// across the lanes. Both now check the handle first; `fs_read_chunk`
/// was written to match.
#[test]
fn a_closed_handle_is_io_at_zero_length_on_both_lanes() {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("s90_zero_read");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir");
    let file = dir.join("z.txt");
    std::fs::write(&file, b"z").expect("fixture");
    let src = format!(
        r#"
fn main() -> !int {{
    let p = "{p}"
    let fd = fs_open(p)?
    fs_close(fd)?
    let text = fs_read(fd, 0) else |_| "text io"
    let bytes = fs_read_chunk(fd, 0) else |_| List[byte]()
    print("{{text}} bytes={{bytes.len}}")
    0
}}
"#,
        p = lu_path(&file)
    );
    parity("s90_zero_read", &src, "exit(0)", "text io bytes=0\n");
}

#[test]
fn os_exe_agrees_across_lanes() {
    // #69. The two lanes name DIFFERENT binaries (the checked lane's
    // executable is the test host), so the observable that can agree
    // is the property the rig needs: a non-empty path naming a real
    // file, i.e. something spawnable.
    parity(
        "s90_os_exe",
        r#"
fn main() -> !int {
    let exe = os_exe()?
    print("file={fs_is_file(exe)} empty={exe.len == 0}")
    0
}
"#,
        "exit(0)",
        "file=true empty=false\n",
    );
}

/// s137 (#233, `[os.cpus]`): the two lanes agree on the NUMBER, not
/// merely on a relation. That is the claim worth pinning, because
/// this value decides how many processes a program starts: a
/// `workers auto` that resolved to 8 under `wolf run` and 64 under
/// `wolf run --checked` would be a language that cannot answer its
/// own question. Both lanes read the same source
/// (`available_parallelism`), so the number is compared against
/// itself across the seam by printing it and letting `parity` require
/// identical stdout — the relation is asserted beside it, since the
/// count on the runner is not something this file may name.
#[test]
fn os_cpus_agrees_across_lanes() {
    parity(
        "s137_os_cpus",
        r#"
fn main() -> !int {
    let n = os_cpus()?
    let again = os_cpus()?
    print("ge1={n >= 1} stable={n == again} n={n}")
    0
}
"#,
        "exit(0)",
        &format!(
            "ge1=true stable=true n={}\n",
            std::thread::available_parallelism().map_or(1, |n| n.get())
        ),
    );
}

// ------------------------- s81 / #58: the validating byte source --

#[test]
fn str_from_utf8_validates_identically_on_both_lanes() {
    // The border post (#58). The two lanes run different code — the
    // checked machine's `String::from_utf8`, the native tier's
    // `wolf_rt::str::__wolf_rt_str_from_utf8` — so the parity here is
    // the claim that "it validates" means the SAME set on both. Every
    // refused column is one named UTF-8 failure mode. (The two
    // "not a byte at all" columns retired at s136: `List[byte]` cannot
    // hold 256 or -1.)
    parity(
        "s81_from_utf8",
        r#"
fn decode(bs: List[byte]) -> str {
    str_from_utf8(bs) else "X"
}

fn seq(a: int, b: int, c: int, dd: int, n: int) -> List[byte] {
    var l = List[byte]()
    if n > 0 { (mut l).push(a as byte) }
    if n > 1 { (mut l).push(b as byte) }
    if n > 2 { (mut l).push(c as byte) }
    if n > 3 { (mut l).push(dd as byte) }
    l
}

fn main() -> !int {
    let ok = decode(seq(119, 111, 108, 102, 4))
    let astral = decode(seq(240, 159, 144, 186, 4))
    let nul = decode(seq(119, 0, 102, 0, 3))
    let round = decode("wolf é".bytes())
    print("{ok} {astral} {nul.len} {round} {round.len}")
    let lone = decode(seq(128, 0, 0, 0, 1))
    let trunc = decode(seq(226, 130, 0, 0, 2))
    let overlong = decode(seq(192, 175, 0, 0, 2))
    let surrogate = decode(seq(237, 160, 128, 0, 3))
    let too_big = decode(seq(245, 128, 128, 128, 4))
    print("{lone}{trunc}{overlong}{surrogate}{too_big}")
    0
}
"#,
        "exit(0)",
        "wolf 🐺 3 wolf é 7\nXXXXX\n",
    );
}

#[test]
fn str_equality_agrees_across_the_inline_threshold() {
    // s81 target 1: `==` is a length guard plus an inline byte compare
    // below 64 bytes and the runtime's `memcmp` above it. Two code
    // paths, one answer — and the checked lane, which has neither,
    // is the referee.
    parity(
        "s81_str_eq",
        r#"
fn eq(a: str, b: str) -> int {
    if a == b { 1 } else { 0 }
}

fn main() -> !int {
    let short_hit = eq("wolf", "wolf")
    let short_miss = eq("wolfa", "wolfb")
    let len_miss = eq("wolf", "wolves")
    let empty = eq("", "")
    let long_a = "wolf".repeat(40)
    let long_hit = eq(long_a, "wolf".repeat(40))
    let long_miss = eq(long_a, "{"wolf".repeat(39)}wolg")
    let long_len = eq(long_a, "wolf".repeat(39))
    let ne = if "é" != "e" { 1 } else { 0 }
    print("{short_hit}{short_miss}{len_miss}{empty}{long_hit}{long_miss}{long_len}{ne}")
    0
}
"#,
        "exit(0)",
        "10011001\n",
    );
}

#[test]
fn the_runtime_symbol_table_covers_the_s40_families() {
    // Every shim lowering can emit must be declared in the codegen's
    // symbol contract (the RT_SYMBOLS drift guard).
    for family in [
        "strbuf_", "str_", "list_", "fs_", "env_", "os_", "time_",
        // The s73 conc families (scope/chan/select/sync/proc).
        "scope_", "chan_", "sync_", "when_", "proc_",
        // The s106 net family (#118's first crossing).
        "net_",  // The s107 json family (#118's last crossing).
        "json_", // The s173 pool family (#31/#268).
        "pool_",
    ] {
        let n = wolf_codegen_clif::RT_SYMBOLS
            .iter()
            .filter(|(name, ..)| name.starts_with(&format!("__wolf_rt_{family}")))
            .count();
        assert!(n > 0, "no {family} symbols in RT_SYMBOLS");
    }
    // 78 at s40/s73; s75 adds the D43 line brackets; s76 the
    // ambient-region enter/leave pair; s81 the validating byte source
    // (`str_from_utf8`, wolf-lang#58); s90 the ten fs entries of
    // #51/#52 plus `os_exe` (#69); s106 the eight net entries (#118's
    // first crossing — seven s39 builtins plus `net_deadline`); s107
    // the four json kernels plus the process trio (#118's last
    // crossing — the checked-native builtin split closes); s114 the
    // three signal-reception entries (#126: listen/wait/raise); s115
    // the two net byte twins (#137: net_read_bytes/net_write_bytes);
    // s118 the OS random source (#143: os_random — one entry, no row,
    // nonzero rc traps); s120 the code-point iterator (#17:
    // str_chars — the materializing `chars()`, [mem.str.chars]);
    // s121 the char print pair (D58: write_char/strbuf_char — `{c}`
    // prints the character, never the code point); s125 the sited trap
    // (`trap_at` — the second stderr line naming file:line:col);
    // s131 the region accounting queries (#187: region_bytes /
    // live_region_bytes — the wolf_rt ledger surfaced, one i64 read
    // each); s132 the region cap installer (D68/#187:
    // region_set_cap — the creation-time byte budget, one call after
    // region.new, breach = trap(alloc-contract) at the alloc site);
    // s136 the unix-domain pair (#227: net_listen_unix /
    // net_connect_unix — a path pair in, the fd or the negated code
    // back, `[os.net.unix]`); s137 the listener a prefork server can
    // share (#234/#235: net_listen_with — the address pair plus the
    // reuse flag and the backlog hint, `[os.net.listen.opts]`;
    // net_adopt_listener and os_spawn_with — the two halves of
    // descriptor inheritance, `[os.proc.inherit]`).
    // s137 (#127): readiness over a set, `[os.net.wait]`.
    // s141 (#254): the gathered write and the stream option —
    // `[os.net.writev]`, `[os.net.nodelay]`.
    // s142 (#263, #261): the parse behind `to_int` (str_to_int — pair
    // in, code out, the word through the slot) and the stat on an
    // open handle (fs_fstat — `[os.fs.fstat]`, a three-word
    // `List[int]` through the slot).
    for sym in [
        "__wolf_rt_net_listen_with",
        "__wolf_rt_net_adopt_listener",
        "__wolf_rt_os_spawn_with",
        "__wolf_rt_net_wait",
        // s137 (#233): the schedulable core count, `[os.cpus]`.
        "__wolf_rt_os_cpus",
        "__wolf_rt_net_writev",
        "__wolf_rt_net_nodelay",
        "__wolf_rt_str_to_int",
        "__wolf_rt_fs_fstat",
        // s143 (#268): a proc's `int` result rides its exit reason.
        "__wolf_rt_task_value",
        // s150 (#300, [conc.chan.payload]): a closure's callable
        // record in the ambient region; a channel of payload boxes and
        // the boxes themselves (fill from a slot, empty into one).
        "__wolf_rt_closure_alloc",
        "__wolf_rt_chan_new_boxed",
        "__wolf_rt_box_new",
        "__wolf_rt_box_take",
        // s152 (#11/#154, [type.map]): the keyed store's five seams —
        // the header, the slot-shaped get/set, the pairs copy, clear.
        "__wolf_rt_map_new",
        "__wolf_rt_map_get",
        "__wolf_rt_map_set",
        "__wolf_rt_map_pairs",
        "__wolf_rt_map_clear",
        // s165 (#344): the key erase.
        "__wolf_rt_map_remove",
        // s165 (#384): `copy` of a List and of a Map.
        "__wolf_rt_list32_copy",
        "__wolf_rt_map_copy",
        // s170 (#110): the blocking join that collects a proc's typed
        // completion value.
        "__wolf_rt_proc_join",
        // s173 (#31/#268): the generational slot arena behind
        // `Pool[T]` and `handle T` — the eleven seams, of which
        // `addr` is the one a place write goes through.
        "__wolf_rt_pool_new",
        "__wolf_rt_pool_reserve",
        "__wolf_rt_pool_addr",
        "__wolf_rt_pool_read",
        "__wolf_rt_pool_write",
        "__wolf_rt_pool_remove",
        "__wolf_rt_pool_alive",
        "__wolf_rt_pool_len",
        "__wolf_rt_pool_capacity",
        "__wolf_rt_pool_clear",
        "__wolf_rt_pool_next",
        // s179 (#431): a task env copied into a scope the spawning
        // frame did not open.
        "__wolf_rt_scope_env_copy",
        // s199 (#426): the handle's offset — `[os.fs.seek]`,
        // `[os.fs.tell]`, `[os.fs.read_at]`.
        "__wolf_rt_fs_seek",
        "__wolf_rt_fs_tell",
        "__wolf_rt_fs_read_at",
        // s200 (#417, #407, #411): the fused copy, the task's host code
        // and its text, the byte scan.
        "__wolf_rt_fs_copy_chunk",
        "__wolf_rt_os_error",
        "__wolf_rt_os_error_text",
        "__wolf_rt_bytes_find",
        "__wolf_rt_bytes_count",
        // s215 (pelt's H2): the spawn with a descriptor map, the pipe,
        // chdir and isatty — `[os.proc.fds]`, `[os.proc.pipe]`,
        // `[os.fs.chdir]`, `[os.fs.isatty]`.
        "__wolf_rt_os_spawn_fds",
        "__wolf_rt_os_pipe",
        "__wolf_rt_os_chdir",
        "__wolf_rt_os_isatty",
        // s219 (#622): the Ctrl-C and job-control eleven.
        "__wolf_rt_os_signal_ignore",
        "__wolf_rt_os_signal_default",
        "__wolf_rt_os_signal_poll",
        "__wolf_rt_os_spawn_job",
        "__wolf_rt_os_proc_pid",
        "__wolf_rt_os_wait_status",
        "__wolf_rt_os_pgid",
        "__wolf_rt_os_term_foreground",
        "__wolf_rt_os_term_set_foreground",
        "__wolf_rt_os_term_mode",
        "__wolf_rt_os_term_set_mode",
        // s225 (#534): the exec and the removal — `[os.proc.exec]`,
        // `[os.env.unset]`.
        "__wolf_rt_os_exec",
        "__wolf_rt_env_unset",
        // s218 (#625, #626): the full stat record, the link's target and
        // the typed listing — `[os.fs.stat]`, `[os.fs.readlink]`,
        // `[os.fs.readdir]`.
        "__wolf_rt_fs_stat_record",
        "__wolf_rt_fs_read_link",
        "__wolf_rt_fs_read_dir_entries",
        // s228 (#663): the bulk list slice, `[mem.list.slice]`.
        "__wolf_rt_list32_slice",
        // s230 (#346, #698, #699, #700, #702, #704): the calls that
        // change a file, and the mask — `[os.fs.mode]`,
        // `[os.fs.create.mode]`, `[os.fs.symlink]`, `[os.fs.link]`,
        // `[os.fs.times]`, `[os.fs.truncate]`, `[os.fs.umask]`.
        "__wolf_rt_fs_set_mode",
        "__wolf_rt_fs_open_perm",
        "__wolf_rt_fs_create_dir_mode",
        "__wolf_rt_fs_symlink",
        "__wolf_rt_fs_link",
        "__wolf_rt_fs_set_times",
        "__wolf_rt_fs_truncate",
        "__wolf_rt_os_umask",
        // s232 (#679, #681, #691, #141): the ignored set, the send, a
        // meaning's number, this process's id and its parent's.
        "__wolf_rt_os_signal_ignored",
        "__wolf_rt_os_signal_send",
        "__wolf_rt_os_signal_number",
        "__wolf_rt_os_pid",
        "__wolf_rt_os_ppid",
        // s234 (#719): the window's size, the special characters, the
        // wait on a descriptor and a signal set — `[os.term.size]`,
        // `[os.term.chars]`, `[os.signal.wait.fd]`.
        "__wolf_rt_os_term_size",
        "__wolf_rt_os_term_chars",
        "__wolf_rt_os_signal_wait_fd",
        // s236 (#633, #701, #742): who the process runs as, the drop,
        // and a file's owner — `[os.proc.ids]`, `[os.proc.ids.set]`,
        // `[os.fs.owner]`.
        "__wolf_rt_os_uid",
        "__wolf_rt_os_euid",
        "__wolf_rt_os_gid",
        "__wolf_rt_os_egid",
        "__wolf_rt_os_groups",
        "__wolf_rt_os_set_ids",
        "__wolf_rt_fs_set_owner",
        "__wolf_rt_fs_set_owner_fd",
        // s239 (#750): the readiness set made before `main` —
        // `[os.net.reactor]`.
        "__wolf_rt_reactor_start",
        // s243 (#763): the signal hub made before `main` —
        // `[os.signal.hub]`.
        "__wolf_rt_signal_start",
        // s241 (#739, #740, #741, #762): `[os.signal.send.group]`,
        // `[os.signal.send.all]`, `[os.term.group]`, `[os.signal.host]`,
        // `[os.signal.text]`.
        "__wolf_rt_os_signal_send_group",
        "__wolf_rt_os_signal_send_all",
        "__wolf_rt_os_set_pgid",
        "__wolf_rt_os_signal_last",
        "__wolf_rt_os_signal_realtime",
        "__wolf_rt_os_signal_text",
        // s242 (#680): `[os.proc.poll]`.
        "__wolf_rt_os_wait_poll",
        // s246 (#781, #783, #784): the descriptor waits' wake pipe made
        // before `main`, `[os.signal.disp.one]`, `[os.signal.exit]`.
        "__wolf_rt_signal_wait_fd_start",
        "__wolf_rt_os_signal_ignore_one",
        "__wolf_rt_os_signal_default_one",
        "__wolf_rt_os_exit_signal",
        // s246 (ruling #88 R3 D): `[os.proc.status]`, `[os.proc.poll]`.
        "__wolf_rt_os_wait_status_core",
        "__wolf_rt_os_wait_poll_core",
        // s247 (ruling #90): `[os.proc.fork]`.
        "__wolf_rt_os_fork",
        // s248 (#798): `[os.clock.ns]`.
        "__wolf_rt_os_clock_ns",
        // `[os.clock.cpu]` (wolf-std#207): processor time.
        "__wolf_rt_os_cpu_self",
        "__wolf_rt_os_cpu_children",
        "__wolf_rt_os_cpu_thread",
        // s248 (#796, #797): `[os.fs.sync]`, `[os.fs.realpath]`.
        "__wolf_rt_fs_sync",
        "__wolf_rt_fs_sync_dir",
        "__wolf_rt_fs_realpath",
        // s254 (#820, #818): `[os.fs.access]`, `[os.fs.lock]`,
        // `[os.fs.fstat.record]`, `[os.fs.mkfifo]`, `[os.fs.nonblock]`.
        "__wolf_rt_fs_access",
        "__wolf_rt_fs_lock",
        "__wolf_rt_fs_unlock",
        "__wolf_rt_fs_fstat_record",
        "__wolf_rt_fs_mkfifo",
        "__wolf_rt_fs_set_nonblock",
        "__wolf_rt_fs_write_some",
        // s248 (#795): `[os.signal.wait.fds]`.
        "__wolf_rt_os_signal_wait_fds",
        // s248 (#794): `[os.term.restore]`, the registration and the
        // restore on a return from `main`.
        "__wolf_rt_os_term_restore_at_exit",
        "__wolf_rt_term_restore_exit",
        // s253 (#819): `[os.uname]`; (#811) `[os.proc.core]`; (#815)
        // `[os.proc.adopt]`.
        "__wolf_rt_os_name",
        "__wolf_rt_os_arch",
        // wolf-lang#858: `[os.hostname]`.
        "__wolf_rt_os_hostname",
        "__wolf_rt_os_core_limit",
        "__wolf_rt_os_set_core_limit",
        "__wolf_rt_os_core_off",
        "__wolf_rt_fs_adopt",
        // s272 (#686, #921, #922, #975): `[os.fs.statfs]`, `[os.proc.chroot]`,
        // `[os.proc.priority]`, `[os.signal.action.one]`.
        "__wolf_rt_fs_statfs",
        "__wolf_rt_os_chroot",
        "__wolf_rt_os_getpriority",
        "__wolf_rt_os_setpriority",
        "__wolf_rt_os_setpriority_pid",
        "__wolf_rt_os_signal_action_one",
        // s277 (#707, #1029, #1030, #1031, #1033): `[os.fs.at]` and its
        // clauses, `[os.fs.mode.fd]`.
        "__wolf_rt_fs_open_at",
        "__wolf_rt_fs_stat_at",
        "__wolf_rt_fs_remove_at",
        "__wolf_rt_fs_create_dir_at",
        "__wolf_rt_fs_symlink_at",
        "__wolf_rt_fs_link_at",
        "__wolf_rt_fs_read_dir_entries_at",
        "__wolf_rt_fs_set_mode_fd",
        "__wolf_rt_fs_dir_stream_open",
        "__wolf_rt_fs_dir_stream_next",
        "__wolf_rt_fs_dir_stream_close",
        "__wolf_rt_fs_set_times_fd",
        "__wolf_rt_fs_open_regular",
        "__wolf_rt_fs_rename_noreplace",
        // wolf-std#156: `[os.fs.cursor]`, `[os.fs.component]`.
        "__wolf_rt_fs_dir_cursor_open",
        "__wolf_rt_fs_dir_cursor_next",
        "__wolf_rt_fs_dir_cursor_close",
        "__wolf_rt_fs_lstat_component",
        "__wolf_rt_fs_open_component",
        "__wolf_rt_fs_read_link_component",
        // s290: `[os.proc.session]`, `[os.term.session]`.
        "__wolf_rt_os_spawn_session",
        // wolf-lang#863: `[os.proc.env]`.
        "__wolf_rt_os_spawn_env",
        "__wolf_rt_os_setsid",
        "__wolf_rt_os_sid",
        // wolf-lang#1677: `[os.term.session.of]`.
        "__wolf_rt_os_sid_of",
        // s292: `[os.term.pty]`, `[os.term.size.set]`, `[os.term.attr]`.
        "__wolf_rt_os_term_open_pty",
        "__wolf_rt_os_term_pty_name",
        "__wolf_rt_os_term_set_size",
        "__wolf_rt_os_term_attr",
        "__wolf_rt_os_term_set_attr",
        // s290, the one wait: `[os.ready.wait]`, `[os.ready.set]`,
        // `[os.net.write.some]`, `[os.net.peer.cred]`.
        "__wolf_rt_os_wait_ready",
        "__wolf_rt_os_ready_open",
        "__wolf_rt_os_ready_set",
        "__wolf_rt_os_ready_wait",
        "__wolf_rt_os_ready_close",
        "__wolf_rt_net_write_some",
        "__wolf_rt_net_peer_cred",
        // `[os.net.pair]`, `[os.proc.adopt.stream]`.
        "__wolf_rt_net_pair",
        "__wolf_rt_net_adopt_stream",
        // s256 (#866): `[conf.trap.stack]` — the main thread's guard
        // bounds and alternate signal stack, one call at startup.
        "__wolf_rt_stack_start",
        // s267 (#962): `[abi.target.main]` — the C entry's arguments for
        // the argv readers, the shim's first call.
        "__wolf_rt_main_start",
        // s255 (#844): `[type.list.reserve]`.
        "__wolf_rt_list32_reserve",
        // wolf-lang#1377: `[mem.list.copy-within]`.
        "__wolf_rt_list32_copy_block",
        // wolf-lang#1177: an aimed copy enters a list's region by its header.
        "__wolf_rt_list32_enter",
        // s261 (#899, #406): the name and all byte arguments.
        "__wolf_rt_env_arg0",
        "__wolf_rt_env_args_bytes",
        "__wolf_rt_env_vars_bytes",
        // s271 (#970, #958): a failing test assertion's message and
        // compared values, retained for the trap report.
        "__wolf_rt_assert_buf",
        "__wolf_rt_assert_detail",
        // wolf-lang#730 (`[conc.proc.kill]` step 2): the record of a
        // spawn that raises `[conc.proc.arg]`'s obligation.
        "__wolf_rt_proc_owe",
        // wolf-lang#1092: the end of a region value's last owner.
        "__wolf_rt_region_drop",
        // wolf-lang#1092: the spawner's half of a region proc argument.
        "__wolf_rt_region_transfer",
        // wolf-lang#1641 (`[conc.ffi.external]`): an exported function that
        // C may have called, the program's own call of one, and the way
        // back from a call into C.
        "__wolf_rt_export_enter",
        "__wolf_rt_export_exit",
        "__wolf_rt_export_own",
        "__wolf_rt_c_left",
    ] {
        assert!(
            wolf_codegen_clif::RT_SYMBOLS
                .iter()
                .any(|(name, ..)| *name == sym),
            "{sym} is not declared in RT_SYMBOLS"
        );
    }
    assert_eq!(
        wolf_codegen_clif::RT_SYMBOLS.len(),
        328,
        "RT_SYMBOLS count moved — keep the s40/s73 families in sync with wolf_rt"
    );
}

// ------------------------------------------ s142: to_int (#263) --

/// `str.to_int() -> int ! {parse}` on both lanes, byte-identical —
/// the corpus battery (`strings/to_int.lu`) including the magnitudes
/// outside `i64`, which are the row on both wolf tiers (there is no
/// `int` the text names; X3 forbids a quiet wrap). Those three inputs
/// lived here alone while the reference interpreter parsed a wider
/// integer; wolf-interp#69 closed at lupin 0.1.28 and s143 moved them
/// into the corpus battery too (`[mem.str.to_int]`, wolf-lang#265).
#[test]
fn to_int_agrees_across_lanes_including_overflow() {
    parity(
        "s142_to_int",
        r#"
fn show(label: str, s: str) {
    let v = s.to_int() else |err| match err {
        parse => {
            print("{label} parse")
            0 - 1
        },
    }
    if v != 0 - 1 { print("{label} {v}") }
}

fn main() -> !int {
    show("plain", "42")
    show("spaces", "  7  ")
    show("uni_ws", "\u{a0}12\u{2003}")
    show("neg", "-13")
    show("plus", "+5")
    show("zeros", "007")
    show("max", "9223372036854775807")
    show("min", "-9223372036854775808")
    show("over", "9223372036854775808")
    show("under", "-9223372036854775809")
    show("huge", "99999999999999999999")
    show("word", "four")
    show("empty", "")
    let total = ("3".to_int() else 0) + ("four".to_int() else 0) + ("5".to_int() else 0)
    print("sum {total}")
    0
}
"#,
        "exit(0)",
        "plain 42\nspaces 7\nuni_ws 12\nneg -13\nplus 5\nzeros 7\nmax 9223372036854775807\nmin -9223372036854775808\nover parse\nunder parse\nhuge parse\nword parse\nempty parse\nsum 8\n",
    );
}

/// The row propagates out of `main` the documented way on both
/// lanes (`error: parse`, exit 1 — `rows/to_int_parse.lu`).
#[test]
fn to_int_row_escapes_main_on_both_lanes() {
    parity(
        "s142_to_int_row",
        "fn main() -> !int {\n    let n = \"four\".to_int()?\n    print(\"{n}\")\n    0\n}\n",
        "exit(1)",
        "error: parse\n",
    );
}

/// s166 (`[type.method.root]`) retired wolf-lang#263's not-yet here: a
/// `str` method the builtins do not answer is `std.str`'s
/// (`[type.method.home]`), so with no std root configured the call is
/// E0301 naming the home module and the three ways to point at one.
/// The record carries the code, not an unsupported construct, and
/// `wolf build` says the same thing in its own voice.
#[test]
fn a_str_method_outside_the_set_comes_from_std_str() {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("s166_str_home");
    std::fs::create_dir_all(&dir).expect("mkdir");
    let entry = dir.join("s166_str_home.lu");
    std::fs::write(
        &entry,
        "fn main() -> !int {\n    let x = \"3.5\".to_float() else 0.0\n    print(\"{x}\")\n    0\n}\n",
    )
    .expect("write fixture");
    let out = Command::new(wolf())
        // This row promises no configured std; the test runner may have one.
        .env_remove("WOLF_STD")
        .arg("conform-run")
        .arg(&entry)
        .args(["--json", "--checked"])
        .output()
        .expect("wolf runs");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let rec: serde_json::Value = serde_json::from_slice(&out.stdout).expect("a record");
    assert_eq!(rec["verdict"], "fail(E0301)");
    assert_eq!(rec["phase_reached"], "typecheck");
    let codes: Vec<&str> = rec["diagnostics"]
        .as_array()
        .expect("diagnostics")
        .iter()
        .filter_map(|d| d["code"].as_str())
        .collect();
    assert_eq!(codes, ["E0301"], "the record carries the code");
    assert!(
        rec["x-unsupported-construct"].is_null(),
        "nothing is unsupported: {rec}"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("error[E0301]: `to_float` is not a builtin method of `str`"),
        "stderr names the method: {stderr}"
    );
    // And `wolf build`'s own voice — the line the maintainer reads.
    let out = Command::new(wolf())
        // This row promises no configured std; the test runner may have one.
        .env_remove("WOLF_STD")
        .arg("build")
        .arg(&entry)
        .arg("-o")
        .arg(dir.join("never-linked"))
        .output()
        .expect("wolf runs");
    assert_eq!(out.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("error[E0301]: `to_float` is not a builtin method of `str`")
            && stderr.contains(
                "no standard library is configured, so `std.str` cannot answer this call"
            ),
        "build names the method and the std root: {stderr}"
    );
}

/// With a configured home, the same spelling is a missing method (E0403),
/// not an unconfigured-home error (E0301). Pin both the protocol and CLI
/// diagnostics independently of the runner's WOLF_STD or a sibling checkout.
#[test]
fn a_missing_str_method_with_a_configured_home_is_e0403() {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("s263_str_home_missing_method");
    let root = dir.join("std");
    std::fs::create_dir_all(root.join("str")).expect("mkdir std.str");
    std::fs::write(
        root.join("str/str.lu"),
        "pub fn identity(s: str) -> str { s }\n",
    )
    .expect("write std.str without to_float");
    let entry = dir.join("main.lu");
    std::fs::write(
        &entry,
        "fn main() -> !int {\n    let x = \"3.5\".to_float() else 0.0\n    print(\"{x}\")\n    0\n}\n",
    )
    .expect("write fixture");
    for protocol in [true, false] {
        let mut cmd = Command::new(wolf());
        cmd.env("WOLF_STD", &root);
        if protocol {
            cmd.arg("conform-run")
                .arg(&entry)
                .args(["--json", "--checked"]);
        } else {
            cmd.arg("build")
                .arg(&entry)
                .arg("-o")
                .arg(dir.join("never-linked"));
        }
        let out = cmd.output().expect("wolf runs");
        if protocol {
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            let rec: serde_json::Value = serde_json::from_slice(&out.stdout).expect("a record");
            assert_eq!(rec["verdict"], "fail(E0403)");
            assert_eq!(rec["phase_reached"], "typecheck");
            assert_eq!(rec["diagnostics"].as_array().unwrap().len(), 1);
            assert_eq!(rec["diagnostics"][0]["code"], "E0403");
            assert!(rec["x-unsupported-construct"].is_null());
        } else {
            assert_eq!(out.status.code(), Some(2));
        }
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("error[E0403]: `str` has no method named `to_float`"),
            "{stderr}"
        );
        assert!(
            stderr.contains("std.str") && !stderr.contains("no standard library is configured"),
            "{stderr}"
        );
    }
}

// ---------------------------------------- s142: fs_fstat (#261) --

/// `fs_fstat(fd)` on both lanes: `[kind, size, modified_ms]` off the
/// open handle agrees with the path stats, a closed and a forged
/// handle are `io` — the corpus witness's relations, plus the one it
/// cannot print on every host: a directory handle is `kind` 1 where
/// `fs_open` opens a directory (unix), and on windows `fs_open`
/// refuses the directory first (`denied`), so `kind` 1 is unreachable
/// there — stated, not papered.
#[test]
fn fs_fstat_agrees_across_lanes() {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("s142_fstat");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("sub")).expect("mkdir");
    let file = dir.join("f.txt");
    std::fs::write(&file, b"12345").expect("fixture");
    let dir_case = if cfg!(unix) {
        r#"
    let dfd = fs_open(d)?
    let dst = fs_fstat(dfd)?
    print("dir_kind={dst[0]}")
    fs_close(dfd)?"#
    } else {
        r#"
    var dir_open = "opened"
    fs_open(d) else |e| match e {
        denied => {
            dir_open = "denied"
            0
        },
        _ => 0,
    }
    print("dir_open={dir_open}")"#
    };
    let src = format!(
        r#"
fn main() -> !int {{
    let p = "{p}"
    let d = "{d}"
    let fd = fs_open(p)?
    let st = fs_fstat(fd)?
    print("kind={{st[0]}} size={{st[1]}} same_size={{st[1] == fs_size(p)?}} same_mtime={{st[2] == fs_modified_ms(p)?}} recent={{st[2] > 1577836800000}}")
    fs_close(fd)?
    let closed = fs_fstat(fd) else |_| List[int]()
    let forged = fs_fstat(999999) else |_| List[int]()
    print("closed={{closed.len}} forged={{forged.len}}"){dir_case}
    0
}}
"#,
        p = lu_path(&file),
        d = lu_path(&dir.join("sub")),
        dir_case = dir_case
    );
    let tail = if cfg!(unix) {
        "dir_kind=1\n"
    } else {
        "dir_open=denied\n"
    };
    parity(
        "s142_fstat",
        &src,
        "exit(0)",
        &format!(
            "kind=0 size=5 same_size=true same_mtime=true recent=true\nclosed=0 forged=0\n{tail}"
        ),
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// ------------------------------ s143: interpolation holes (#268) --

/// `[type.interp.value]` on both lanes, byte for byte: the corpus
/// battery (`strings/interp_values.lu`) — the checked machine's
/// type-directed renderer and the native tier's structural walk
/// (`emit_value`: aggregate reads, a branch per union state, a
/// compare chain per tag, the module's tag-name table) agree on
/// every shape.
#[test]
fn interpolation_of_composites_agrees_across_lanes() {
    parity(
        "s143_interp_values",
        r#"struct Doc { title: str, words: int }
struct Pair { a: int, b: Doc }
enum Shape { Dot, Line(int), Rect(int, int) }

fn half(n: int) -> int ! {odd} {
    if n % 2 == 1 { return odd }
    n / 2
}
fn digit(s: str) -> int ! {BadDigit(str, int), too_short} {
    if s.len < 1 { return too_short }
    if s < "0" || s > "9" { return BadDigit(s, s.len) }
    s.to_int() else 0
}

fn main() -> !int {
    let d = Doc { title: "regions", words: 900 }
    print("struct {d}")
    let t = (1, "two", 3.5, true, 'c')
    var xs = List[int]()
    (mut xs).push(1)
    (mut xs).push(2)
    (mut xs).push(3)
    let s = "built {d} {t} {xs}"
    let p = Pair { a: 1, b: d }
    print("nested {p}")
    print("tuple {t}")
    print("list {xs}")
    let empty = List[str]()
    print("empty {empty}")
    var ds = List[Doc]()
    (mut ds).push(Doc { title: "moves", words: 640 })
    print("docs {ds}")
    let ok = half(14)
    print("union ok {ok}")
    let bad = half(3)
    print("union err {bad}")
    let a = digit("q") else |err| { print("caught {err}"); 0 }
    let b = digit("") else |err| { print("caught {err}"); 0 }
    let c = digit("4") else |err| { print("caught {err}"); 0 }
    print("abc {a} {b} {c}")
    let e = half(5) else |err| { print("row {err}"); 0 }
    print("shape {Shape.Line(4)} {Shape.Rect(2, 3)}")
    print(s)
    let popped = (mut xs).pop()
    print("popped {popped}")
    0
}
"#,
        "exit(0)",
        "struct Doc { title: regions, words: 900 }\nnested Pair { a: 1, b: Doc { title: regions, words: 900 } }\ntuple (1, two, 3.5, true, c)\nlist [1, 2, 3]\nempty []\ndocs [Doc { title: moves, words: 640 }]\nunion ok 7\nunion err odd\ncaught BadDigit(q, 1)\ncaught too_short\nabc 0 0 4\nrow odd\nshape Shape.Line(4) Shape.Rect(2, 3)\nbuilt Doc { title: regions, words: 900 } (1, two, 3.5, true, c) [1, 2, 3]\npopped 3\n",
    );
}

/// A payload-free variant read bare (`Shape.Dot`) renders qualified
/// on the native tier (`[type.interp.agg]`); the checked lane refuses
/// that read as a module item today, so this is native-only.
#[test]
fn a_bare_variant_renders_qualified_natively() {
    let Some(native) = lane(
        "s143_bare_variant",
        "enum Shape { Dot, Line(int) }\nfn main() -> !int {\n    let d = Shape.Dot\n    print(\"{d} {Shape.Line(2)}\")\n    0\n}\n",
        "--native",
    ) else {
        return;
    };
    assert_eq!(native.verdict, "exit(0)");
    assert_eq!(native.stdout, "Shape.Dot Shape.Line(2)\n");
}

/// `[type.interp.reason]`'s `fault(kind)` spells the trap kind from
/// the lowerer's own table; that table must be the runtime's, code
/// for code — the two crates cannot share the constants (the
/// dependency direction is locked), so parity is asserted here.
#[test]
fn the_lowerers_trap_kind_table_is_the_runtimes() {
    for (code, name) in wolf_wir::lower::TRAP_KIND_NAMES {
        assert_eq!(
            wolf_rt::native::trap_kind_name(code as i32),
            name,
            "trap code {code}"
        );
    }
    assert_eq!(wolf_rt::native::trap_kind_name(999), "unknown");
}
