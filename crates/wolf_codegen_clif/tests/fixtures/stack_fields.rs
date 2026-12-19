//! Run verified WIR before and after memopt alone. Full optimization
//! would fold branches or inline calls before the barriers are tested.
use wolf_wir::midend::{OptStats, Options, run_named_pass};

fn compare(name: &str, src: &str, want: i32, trap: Option<&str>) {
    let mut m = wolf_wir::parse_module(src).expect("parse");
    wolf_wir::verify_module(&m).expect("input verifies");
    let opts = Options {
        verify_each: true,
        ..Options::default()
    };
    for id in m.funcs.keys().collect::<Vec<_>>() {
        run_named_pass(&mut m, id, "memopt", &opts, &mut OptStats::default()).expect("memopt");
    }
    let post = wolf_wir::print_module(&m);
    for (phase, text) in [("raw", src), ("memopt", post.as_str())] {
        let Some((code, stderr)) = super::run_wir(&format!("slot_{name}_{phase}"), text) else {
            return;
        };
        assert_eq!(code, want, "{name} {phase}: {stderr}\n{text}");
        if let Some(kind) = trap {
            assert!(stderr.contains(kind), "{name} {phase}: {stderr}");
        }
    }
}

// A write reaching any byte of the initially zero word makes it nonzero.
// Compare the whole word, not just the low byte that an exit code retains.
fn overwrite(name: &str, body: &str) {
    let src = format!(
        "fn @probe(i64) -> i64 {{
    b0(%index: i64):
      %size = iconst.i64 16
      %zero = iconst.i64 0
      %one = iconst.i64 1
      %p: ptr, %m: mem.r0 = stack.alloc %size
      %a = store.i64 %zero, %p, %m
      {body}
      %read = load.i64 %p, %b
      %changed = icmp.ne %read, %zero
      br %changed, b1, b2
    b1:
      ret %one
    b2:
      ret %zero
    }}
    fn @main() -> i64 {{
    b0:
      %idx = iconst.i64 0
      %out = call @probe(%idx)
      ret %out
    }}\n"
    );
    compare(name, &src, 1, None);
}

#[test]
fn overlapping_store_changes_the_word() {
    overwrite(
        "overlap",
        "%q = ptr.off %p, %one, 4\n  %b = store.i64 %one, %q, %a, 4",
    );
}

#[test]
fn dynamic_offset_can_be_zero() {
    overwrite(
        "dynamic",
        "%q = ptr.off %p, %index, 8\n  %b = store.i64 %one, %q, %a",
    );
}

#[test]
fn a_byte_store_changes_the_word() {
    overwrite(
        "width",
        "%byte = iconst.i8 1\n  %b = store.i8 %byte, %p, %a",
    );
}

#[test]
fn a_float_store_changes_the_word() {
    overwrite(
        "float",
        "%float = fconst.f64 0x3ff0000000000000\n  %b = store.f64 %float, %p, %a",
    );
}

#[test]
fn two_unproved_pointers_can_be_the_same_word() {
    let src = "fn @probe(ptr, ptr, mem.r0) -> i64 {
    b0(%p: ptr, %q: ptr, %m: mem.r0):
      %zero = iconst.i64 0
      %one = iconst.i64 1
      %a = store.i64 %zero, %p, %m
      %b = store.i64 %one, %q, %a
      %read = load.i64 %p, %b
      ret %read
    }
    fn @main() -> i64 {
    b0:
      %size = iconst.i64 8
      %p: ptr, %m: mem.r0 = stack.alloc %size
      %v, %t = call @probe(%p, %p, %m)
      ret %v
    }\n";
    compare("unproved", src, 1, None);
}

#[test]
fn join_observes_the_taken_path_only() {
    // The initial store dominates both arms. The overwrite does not.
    for (cond, want) in [("true", 1), ("false", 0)] {
        let src = format!(
            "fn @main() -> i64 {{
        b0:
          %size = iconst.i64 8
          %zero = iconst.i64 0
          %one = iconst.i64 1
          %p: ptr, %m: mem.r0 = stack.alloc %size
          %a = store.i64 %zero, %p, %m
          %cond = bconst {cond}
          br %cond, b1, b2
        b1:
          %b = store.i64 %one, %p, %a
          jmp b3(%b)
        b2:
          jmp b3(%a)
        b3(%joined: mem.r0):
          %read = load.i64 %p, %joined
          ret %read
        }}\n"
        );
        compare(&format!("join_{cond}"), &src, want, None);
    }
}

#[test]
fn a_lent_slot_observes_the_callees_write() {
    let src = "fn @set(mut ptr, mem.r0) {
    b0(%p: ptr, %m: mem.r0):
      %next = iconst.i64 9
      %n = store.i64 %next, %p, %m
      ret
    }
    fn @main() -> i64 {
    b0:
      %size = iconst.i64 8
      %p: ptr, %m: mem.r0 = stack.alloc %size
      %one = iconst.i64 1
      %a = store.i64 %one, %p, %m
      %b = call @set(%p, %a)
      %read = load.i64 %p, %b
      ret %read
    }\n";
    compare("call", src, 9, None);
}

#[test]
fn intervening_overflow_precedes_division_by_zero() {
    let src = "fn @main() -> i64 {
    b0:
      %size = iconst.i64 16
      %zero = iconst.i64 0
      %one = iconst.i64 1
      %max = iconst.i64 9223372036854775807
      %p: ptr, %m: mem.r0 = stack.alloc %size
      %q = ptr.off %p, %one, 8
      %a = store.i64 %zero, %p, %m
      %b = store.i64 %one, %q, %a
      %overflow = iadd.chk %max, %one
      %read = load.i64 %p, %b
      %later = idiv.chk %one, %read
      ret %later
    }\n";
    compare("trap", src, 134, Some("wolf-trap: overflow"));
}

#[test]
fn ninth_sibling_store_still_reads_the_correct_value() {
    let mut src = String::from(
        "fn @main() -> i64 {
        b0:
          %size = iconst.i64 16
          %one = iconst.i64 1
          %answer = iconst.i64 42
          %p: ptr, %m: mem.r0 = stack.alloc %size
          %q = ptr.off %p, %one, 8
          %s0 = store.i64 %answer, %p, %m\n",
    );
    for i in 0..9 {
        src.push_str(&format!("  %s{} = store.i64 %one, %q, %s{i}\n", i + 1));
    }
    src.push_str("  %read = load.i64 %p, %s9\n  ret %read\n}\n");
    compare("limit", &src, 42, None);
}
