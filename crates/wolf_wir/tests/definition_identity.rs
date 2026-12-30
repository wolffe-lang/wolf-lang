//! References may repeat a declaration. A second definition may not replace it.
use wolf_wir::{parse_module, verify_module};

#[test]
fn a_signature_does_not_identify_a_definition() {
    let text = "fn @a(i64) -> i64 {\nb0(%0: i64):\n  ret %0\n}\n";
    let mut module = parse_module(text).unwrap();
    let f = module.funcs.values().next().unwrap().clone();
    module.add_decl(f.name.clone(), f.sig);
    verify_module(&module).unwrap();
    module.add_func(f);
    let e = verify_module(&module).expect_err("repeated definition, same signature");
    assert!(e.to_string().contains("duplicate definition"), "{e}");
}
