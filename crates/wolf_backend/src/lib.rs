//! The backend interface — the PERMANENT artifact of c06.
//!
//! WIR in, relocatable objects out. `wolf_codegen_clif` (Cranelift, the
//! interim debug backend) and the owned Tier-F backend (c12) both
//! implement [`Backend`]; the driver programs against this trait and
//! branches on [`Capabilities`], never on backend identity (D1: the
//! Cranelift crate is scaffolding and is DELETED at c12 closeout — if
//! replacing it touches anything above this crate, the seam failed).
//!
//! This crate also owns [`layout`] — the aggregate layout rules shared
//! by every backend — and [`abi`] (`6bfff9a`): the call-boundary plans every
//! backend executes mechanically (wolf-native v0 + the SysV C
//! membrane). Both are language contracts, never a Cranelift-private
//! detail.
//!
//! Nothing here may depend on Cranelift — `cargo xtask deps-check`
//! holds the edge (`wir ← backend ← codegen_clif ← driver`).

pub mod abi;
pub mod code_layout;
pub mod dwarf;
mod dwarf_types;
pub mod frame_decode;
pub mod layout;
pub mod read_lend;
pub mod target;

use wolf_wir::ir::{FuncId, Function, Module, SigId};

/// How a symbol participates in linking.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Linkage {
    /// Defined here, visible to the linker (entry points, exports).
    Export,
    /// Defined here, module-internal.
    Local,
    /// Declared here, defined elsewhere (runtime shims, other objects).
    Import,
}

/// One entry of the finished object's symbol table.
#[derive(Clone, Debug)]
pub struct SymbolInfo {
    pub name: String,
    pub linkage: Linkage,
    /// True for functions, false for data.
    pub is_function: bool,
}

/// The finished product: relocatable object bytes plus the symbols the
/// backend defined or imported (the driver's link step consumes both).
#[derive(Clone, Debug)]
pub struct ObjectProduct {
    /// Relocatable ELF object bytes (linux/x86-64 at first; the wider
    /// matrix is c13).
    pub bytes: Vec<u8>,
    pub symbols: Vec<SymbolInfo>,
}

/// A backend error: unsupported construct (honest refusal — the
/// conservatism ledger extends into codegen) or an internal fault.
#[derive(Clone, Debug)]
pub enum BackendError {
    /// The backend cannot compile this yet. Never a silent miscompile:
    /// the driver reports the construct and keeps the file's phase
    /// honest.
    Unsupported(String),
    /// The tier cannot run on THIS host or toolchain (a target the tier
    /// matrix has not reached, a missing or too-old clang) — an
    /// environment fact like an absent `cc`, never a verdict about
    /// the program: the driver exits 2 and every lane skips loudly.
    /// Classifying this as `Unsupported` made a windows host read as
    /// "this program refuses" (the `7a77edd` flip's blind spot).
    Environment(String),
    /// A backend invariant broke — a compiler bug (ICE), never a
    /// verdict.
    Internal(String),
}

impl std::fmt::Display for BackendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BackendError::Unsupported(s) => write!(f, "unsupported: {s}"),
            BackendError::Environment(s) => write!(f, "environment: {s}"),
            BackendError::Internal(s) => write!(f, "internal: {s}"),
        }
    }
}

impl std::error::Error for BackendError {}

/// What a backend can do — the driver branches on THESE, never on the
/// backend's name. Cranelift reports `false`/line-level; the owned
/// Tier-F backend (c12) flips them.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Capabilities {
    /// In-place function patching (resident recompilation). Cranelift
    /// structurally cannot (report 04 §Needs-work); Tier-F can.
    pub supports_in_place_patching: bool,
    /// Debug-info fidelity this backend sustains.
    pub dwarf_fidelity: DwarfFidelity,
}

/// Debug-info fidelity tiers ([`Capabilities::dwarf_fidelity`]).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DwarfFidelity {
    /// No debug info.
    None,
    /// Line tables and whole-function spills; no live-range location lists.
    Lines,
    /// Full variable-location fidelity (Tier-F's DWARF-first design).
    Full,
}

/// A source description, or a legacy machine-shape fallback for hand-built
/// WIR without source metadata. Source integers retain their own signedness,
/// sizes and names even though canonical WIR intentionally erases signedness.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub enum DebugTy {
    /// Source type retained before machine-shape erasure.
    Source(wolf_wir::debug::DebugType),
    I8,
    I16,
    I32,
    I64,
    F32,
    F64,
    Bool,
    Ptr,
}

/// Where debug information flows OUT of a backend — part of the trait
/// from day one so Tier-F's DWARF-first design is not bolted on. `8a5747d`
/// consumes: WIR instructions carry statement-grain source spans, and
/// the backend reports, per function and in this order —
/// [`DebugSink::function`], [`DebugSink::function_span`], then any
/// number of [`DebugSink::var`] and [`DebugSink::srcloc`] calls, then
/// [`DebugSink::function_size`] exactly once. All methods default to
/// no-ops so a sink implements only what its fidelity tier needs.
pub trait DebugSink {
    /// DWARF register of the actual target frame base, not the compiler host.
    fn frame_base_register(&mut self, _register: u16) {}
    /// The completed module's runtime error-tag namespace.
    fn error_tags(&mut self, _tags: &[String]) {}
    /// Whether this compilation explicitly requested debug-only CFI (`-g`).
    fn wants_frame_info(&self) -> bool {
        false
    }
    /// Actual backend unwind rules for the current function. These are written
    /// only to non-allocated `.debug_frame`, never runtime unwind tables.
    fn frame_info(
        &mut self,
        _cie: gimli::write::CommonInformationEntry,
        _fde: gimli::write::FrameDescriptionEntry,
    ) {
    }

    /// A function's definition begins (name is the pre-mangling WIR
    /// name; `symbol` the linker-visible one).
    fn function(&mut self, _func: FuncId, _name: &str, _symbol: &str) {}
    /// The current function's source coordinates: `file` is a
    /// `wolf_span::FileId` index, `lo..hi` the declaration span.
    /// Not called for synthetic functions (entry shims) — they get no
    /// line-table sequence or subprogram DIE.
    fn function_span(&mut self, _file: u32, _lo: u32, _hi: u32) {}
    /// A named scalar variable of the current function, spilled to a
    /// frame slot: location is frame-base-relative (`DW_OP_fbreg`,
    /// frame base = the frame pointer), valid for the whole function
    /// (the debug-tier decision: debuggability over debug-build
    /// speed — no live-range locations yet).
    fn var(&mut self, _name: &str, _ty: DebugTy, _fbreg_offset: i32, _param: bool) {}
    /// A source location for the instruction range starting at
    /// `code_offset` within the current function (`8a5747d`: WIR spans flow
    /// through here into line tables).
    fn srcloc(&mut self, _code_offset: u32, _span_lo: u32, _span_hi: u32) {}
    /// The current function's machine-code size, reported once after
    /// its srclocs (closes the line-table sequence; DW_AT_high_pc).
    fn function_size(&mut self, _size: u32) {}
}

/// One finished DWARF section the debug builder hands back to the
/// backend for embedding in the object ([`Backend::add_debug_sections`]).
#[derive(Clone, Debug)]
pub struct DebugSection {
    /// Section name (`.debug_info`, `.debug_line`, …).
    pub name: &'static str,
    pub data: Vec<u8>,
    pub relocs: Vec<DebugReloc>,
}

/// A relocation inside a [`DebugSection`].
#[derive(Clone, Copy, Debug)]
pub struct DebugReloc {
    /// Offset within the section's data.
    pub offset: u32,
    /// Size of the relocated field in bytes.
    pub size: u8,
    pub target: DebugRelocTarget,
    pub addend: i64,
}

/// What a [`DebugReloc`] points at.
#[derive(Clone, Copy, Debug)]
pub enum DebugRelocTarget {
    /// A function's code address (the backend maps the WIR id to its
    /// object symbol).
    Func(FuncId),
    /// Another debug section, by name (section-relative offset).
    Section(&'static str),
}

/// A [`DebugSink`] that drops everything (the default).
#[derive(Default)]
pub struct NullDebugSink;

impl DebugSink for NullDebugSink {}

/// The backend contract: WIR in, objects out.
///
/// Call order: `declare_function` for every function (so calls resolve
/// regardless of definition order), then `define_function` /
/// `define_data` in any order, then `finish` exactly once. `module`
/// carries the type interner and signature table every call needs;
/// `name` is the WIR-level name call sites reference, `symbol` the
/// linker-visible one (the caller decides mangling via [`mangle`] —
/// entry shims export unmangled symbols through the same path).
pub trait Backend {
    fn capabilities(&self) -> Capabilities;

    /// Provide the source files trap sites resolve against (`e561c6f`):
    /// `wolf_span::FileId` index → display path + line-start table,
    /// the same plain-data shape [`dwarf::DwarfBuilder`] takes. A
    /// backend given none (the default) emits site-less traps — the
    /// one-line `wolf-trap: <kind>` report — exactly as before `e561c6f`;
    /// with the map, trap checks whose WIR instruction carries a
    /// srcspan into a mapped file report `  at <file>:<line>:<col>`
    /// on the second stderr line via `__wolf_rt_trap_at`.
    fn source_files(&mut self, _files: std::collections::HashMap<u32, dwarf::SourceFile>) {}

    /// Declare a function ahead of definition. `sig` indexes the
    /// module's signature table.
    fn declare_function(
        &mut self,
        module: &Module,
        id: FuncId,
        name: &str,
        symbol: &str,
        sig: SigId,
        linkage: Linkage,
    ) -> Result<(), BackendError>;

    /// Lower one verified WIR function to code.
    fn define_function(
        &mut self,
        module: &Module,
        id: FuncId,
        func: &Function,
        debug: &mut dyn DebugSink,
    ) -> Result<(), BackendError>;

    /// Emit a data symbol (v0: the trap-info table; c06's data section
    /// for str/globals rides this same entry point).
    fn define_data(
        &mut self,
        name: &str,
        bytes: &[u8],
        linkage: Linkage,
    ) -> Result<(), BackendError>;

    /// wolf-lang#576 (`[mem.static]`): define module state — `module.data[idx]`,
    /// a `let` (read-only) or `var` (writable) declaration — in this
    /// object under its own symbol, its `#[section]` honoured. Exactly
    /// one object of a build defines each; the others import it on
    /// `data.addr`. Call it before any `define_function`, so a
    /// reference in this object finds the definition.
    fn define_static(
        &mut self,
        _module: &Module,
        _idx: u32,
        _linkage: Linkage,
    ) -> Result<(), BackendError> {
        Err(BackendError::Unsupported(
            "module state on this backend".to_string(),
        ))
    }

    /// Finish debug facts for backend-owned synthetic functions (for example,
    /// C variadic entry trampolines), after all WIR functions are defined.
    fn finish_debug(
        &mut self,
        _module: &Module,
        _debug: &mut dyn DebugSink,
    ) -> Result<(), BackendError> {
        Ok(())
    }

    /// Hand finished DWARF sections (built by the caller's
    /// [`dwarf::DwarfBuilder`] from this backend's `DebugSink` stream)
    /// to the backend for embedding in the object, before `finish`.
    /// The default drops them — a backend reporting
    /// [`DwarfFidelity::None`] has nothing to embed, and the driver
    /// gates on capabilities, never identity.
    fn add_debug_sections(&mut self, _sections: Vec<DebugSection>) -> Result<(), BackendError> {
        Ok(())
    }

    /// Finish the module: all declared functions must be defined.
    fn finish(self: Box<Self>) -> Result<ObjectProduct, BackendError>;
}

/// wolf-lang#576 (`[abi.link.section]`): `#[section]` on an object format other
/// than ELF — Mach-O names a section `segment,section` and COFF groups
/// by `$` — refused by name on both tiers until a lane rules those
/// spellings.
pub fn section_unsupported(format: &str) -> BackendError {
    BackendError::Unsupported(format!(
        "section placement on a {format} target (`#[section]` places ELF sections at this \
         cut, [abi.link.section])"
    ))
}

/// Symbol mangling v1 (revised `8a5747d` for issue #26): `_W` + the
/// WIR item name + `$` + a 16-hex hash of the name, the rendered
/// signature, and the native convention version
/// ([`abi::CONVENTION_VERSION`], `6bfff9a`). WIR names are MODULE-PATH
/// QUALIFIED since `8a5747d` (`std.list.len`, not `len` — lowering owns the
/// qualification; interior dots are ELF-legal), so the full module
/// path is folded into both the visible name and the hash: two
/// modules sharing an item name can never collide. A convention bump
/// changes every symbol, so mixed-convention objects fail to LINK
/// rather than silently miscompile (D7) — the `8a5747d` scheme change
/// itself bumped the version to `wolf-abi-1` under that same rule. Deliberately NOT C-linkable:
/// the FFI membrane is explicit (`extern "c"`/`export` symbols are
/// emitted unmangled). Deterministic across runs — the hash is FNV-1a
/// over stable inputs, no interner indices.
pub fn mangle(module: &Module, name: &str, sig: SigId) -> String {
    mangle_versioned(module, name, sig, abi::CONVENTION_VERSION)
}

/// [`mangle`] with the convention version explicit (the D7 invariant's
/// test seam — production callers use [`mangle`]).
pub fn mangle_versioned(module: &Module, name: &str, sig: SigId, version: &str) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut eat = |bytes: &[u8]| {
        for &b in bytes {
            h ^= b as u64;
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
    };
    eat(version.as_bytes());
    eat(name.as_bytes());
    let data = &module.sigs[sig];
    for p in &data.params {
        eat(module.types.display(p.ty).as_bytes());
        eat(p.mode.keyword().unwrap_or("val").as_bytes());
    }
    for &r in &data.results {
        eat(module.types.display(r).as_bytes());
    }
    format!("_W{name}${h:016x}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use wolf_wir::ir::Param;
    use wolf_wir::types;

    /// The abstraction proof (contract Target 1): a second backend that
    /// counts and emits nothing must compile against the trait.
    struct NullBackend {
        declared: Vec<String>,
        defined: usize,
    }

    impl Backend for NullBackend {
        fn capabilities(&self) -> Capabilities {
            Capabilities {
                supports_in_place_patching: false,
                dwarf_fidelity: DwarfFidelity::None,
            }
        }

        fn declare_function(
            &mut self,
            _module: &Module,
            _id: FuncId,
            name: &str,
            _symbol: &str,
            _sig: SigId,
            _linkage: Linkage,
        ) -> Result<(), BackendError> {
            self.declared.push(name.to_string());
            Ok(())
        }

        fn define_function(
            &mut self,
            _module: &Module,
            _id: FuncId,
            _func: &Function,
            _debug: &mut dyn DebugSink,
        ) -> Result<(), BackendError> {
            self.defined += 1;
            Ok(())
        }

        fn define_data(
            &mut self,
            _name: &str,
            _bytes: &[u8],
            _linkage: Linkage,
        ) -> Result<(), BackendError> {
            Ok(())
        }

        fn finish(self: Box<Self>) -> Result<ObjectProduct, BackendError> {
            Ok(ObjectProduct {
                bytes: Vec::new(),
                symbols: Vec::new(),
            })
        }
    }

    #[test]
    fn null_backend_implements_the_trait() {
        let mut m = Module::new();
        let sig = m.make_sig(vec![Param::val(types::I64)], vec![types::I64]);
        let f = Function::new("id", sig);
        let fid = m.add_func(f);
        let mut b: Box<dyn Backend> = Box::new(NullBackend {
            declared: Vec::new(),
            defined: 0,
        });
        let sym = mangle(&m, "id", sig);
        b.declare_function(&m, fid, "id", &sym, sig, Linkage::Export)
            .unwrap();
        b.define_function(&m, fid, &m.funcs[fid], &mut NullDebugSink)
            .unwrap();
        let product = b.finish().unwrap();
        assert!(product.bytes.is_empty());
    }

    #[test]
    fn mangling_is_deterministic_and_distinguishes_sigs() {
        let mut m = Module::new();
        let s1 = m.make_sig(vec![Param::val(types::I64)], vec![types::I64]);
        let s2 = m.make_sig(vec![Param::val(types::I32)], vec![types::I64]);
        let a = mangle(&m, "f", s1);
        assert_eq!(a, mangle(&m, "f", s1));
        assert!(a.starts_with("_Wf$"));
        let mut seen = HashSet::new();
        assert!(seen.insert(mangle(&m, "f", s1)));
        assert!(seen.insert(mangle(&m, "f", s2)));
        assert!(seen.insert(mangle(&m, "g", s1)));
        // Dotted method names survive (ELF permits interior dots).
        assert!(mangle(&m, "Counter.bump", s1).starts_with("_WCounter.bump$"));
    }

    /// Issue #26: the module path is part of the symbol — two modules
    /// declaring the same item name with the SAME signature must mangle
    /// apart, in both the visible name and the hash.
    #[test]
    fn mangling_folds_the_module_path() {
        let mut m = Module::new();
        let sig = m.make_sig(vec![Param::val(types::I64)], vec![types::I64]);
        let a = mangle(&m, "std.list.len", sig);
        let b = mangle(&m, "std.str.len", sig);
        assert_ne!(a, b, "same item name in two modules must not collide");
        assert!(a.starts_with("_Wstd.list.len$"));
        assert!(b.starts_with("_Wstd.str.len$"));
        // The hash differs too — the path is folded, not just prefixed.
        assert_ne!(a.rsplit('$').next(), b.rsplit('$').next());
    }
}
