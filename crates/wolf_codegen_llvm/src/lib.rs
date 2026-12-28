//! Release backend (Tier-R): WIR → LLVM IR → object (c09, s41–s45).
//!
//! Sits behind [`wolf_backend::Backend`] — the same seam the Cranelift
//! debug tier sits behind; the driver branches on capabilities, never
//! identity (D1). The two tiers share WIR-in and the `wolf_backend`
//! layout/ABI plans; they diverge at instruction selection.
//!
//! # The rented-backend seam (s41 recorded delta)
//!
//! D1 rents LLVM. The contract recommended `inkwell`; this
//! implementation instead emits **textual LLVM IR** and drives the
//! system `clang` (`clang -x ir -c -O2`) to object bytes. Recorded
//! rationale, by velocity per the contract's own rule:
//! - D33 (no build scripts, dependency-thin) is preserved exactly —
//!   zero new crate dependencies; `llvm-sys`/`inkwell` both carry
//!   build scripts and hard-pin LLVM majors.
//! - The toolchain requirement is *one binary already required by the
//!   link step's ecosystem*: `clang` ≥ [`CLANG_MIN_MAJOR`] on PATH
//!   (hosts with LLVM newer than any binding crate supports — e.g.
//!   LLVM 22 — work day one).
//! - Textual IR is the *reviewable artifact* the snapshot story wants:
//!   per-fact goldens diff as plain text, and byte-identical output
//!   for identical input is trivially auditable.
//!
//! Everything above this crate is inkwell-compatible: swapping the
//! text emitter for a builder API touches only this crate (the s28
//! seam holds).
//!
//! # LLVM version pin + bump policy
//!
//! [`CLANG_MIN_MAJOR`] is the single pinned floor. Bumping it (or the
//! CI-provisioned LLVM major) happens in its own commit, and only
//! after a clean LONG fuzz run of the metadata differential rig
//! (`tests/fact_fuzz.rs` with `WOLF_FACT_FUZZ_N` raised) — the
//! Rust-noalias lesson, mechanized as policy.
//!
//! # The fact-disposition ledger — the RELEASE column (s28's table)
//!
//! The debug tier's ledger (wolf_codegen_clif) records what Tier-F
//! *erases*; this column records what Tier-R *exploits*:
//!
//! | WIR carrier            | Disposition at LLVM tier                  |
//! |------------------------|-------------------------------------------|
//! | `noalias a b`          | USED: `mut`/`read` param modes lower to    |
//! |                        | `noalias`(/`readonly`) `noundef` argument  |
//! |                        | attributes; cross-region disjointness      |
//! |                        | rides the scope metadata below             |
//! | `deref p N`            | USED: `dereferenceable(N)` at the def      |
//! |                        | site; allocation call sites carry it as a  |
//! |                        | return attribute                           |
//! | `range v lo..=hi`      | USED: `!range` on integer loads; checked-  |
//! |                        | arith postconditions ride the overflow-    |
//! |                        | checked CFG itself (no metadata needed)    |
//! | `region p rN`          | USED: one `!alias.scope` domain per        |
//! |                        | function, one scope per region CLASS (s80: |
//! |                        | every same-role `region.foreign` root      |
//! |                        | shares one); every load/store lists all    |
//! |                        | other classes in `!noalias`, and every     |
//! |                        | CALL lists the classes it provably cannot  |
//! |                        | reach (s83 — interprocedural-strength      |
//! |                        | disjointness, reports/01 fact 2)           |
//! | `frozen p`             | USED: `!invariant.load` on loads through   |
//! |                        | `sync.freeze` tokens / frozen pointers     |
//! | allocation alignment   | USED: `align 16` on `region.alloc`/        |
//! | (report 10 delta 2)    | `stack.alloc` pointers; natural `align`    |
//! |                        | on every scalar access                     |
//! | effect tokens          | ERASED to program order + the scope        |
//! | (`mem.rN`, `io`)       | metadata (the order was the semantics;     |
//! |                        | the scopes are the licence LLVM needs)     |
//! | trap kinds             | KEPT: cold out-of-line blocks calling      |
//! |                        | `__wolf_rt_trap(kind)` + `unreachable`;    |
//! |                        | cold `!prof` weights on every trap and     |
//! |                        | error-row arc (report 10 delta 3);         |
//! |                        | verdicts match the debug tier exactly (X3  |
//! |                        | is profile-independent)                    |
//! | call purity bits       | NOT YET: WIR carries no purity facts at    |
//! |                        | v0 — `memory(...)`/`willreturn` land when  |
//! |                        | s42's analyses mint them                   |
//!
//! Metadata is the BONUS channel (D2): our own mid-end (s42) exploits
//! the same facts in WIR, so LLVM dropping any of this costs speed,
//! never correctness. *Wrong* metadata miscompiles — which is why
//! [`EmitOptions::strip_facts`] exists and the differential fuzz rig
//! compares stripped vs annotated lowerings at -O0/-O2/-O3
//! (`tests/fact_fuzz.rs`; the s44 sentinel lane reuses it).
//!
//! # No unwinding (D30)
//!
//! Every define and declare is `nounwind`; there is no code path in
//! this crate that can emit `invoke`, `landingpad`, or a personality —
//! and a CI test greps every emitted module to hold it that way.

mod emit;
pub mod fuzzgen;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use wolf_backend::{
    Backend, BackendError, Capabilities, DebugSink, DwarfFidelity, Linkage, ObjectProduct,
    SymbolInfo,
};
use wolf_wir::ir::{FuncId, Function, Module as WirModule, SigId};

pub use emit::{BranchWeights, EmitOptions};

/// Minimum `clang` major this backend accepts — the one pinned place
/// (bump policy in the crate docs).
pub const CLANG_MIN_MAJOR: u32 = 15;

/// The targets this tier emits for (c13: linux/x86-64 since s41,
/// macOS/aarch64 since s127). Each carries the exact module-header
/// constants — the triple and datalayout written into every emitted
/// module. The datalayout is the classic silent-miscompile site, so
/// neither string is hand-composed: the linux pair is s41's verbatim
/// (and must never move — the linux goldens pin it byte-for-byte);
/// the macOS pair is taken from Apple clang's own emission for this
/// host (clang 21, 2026-08), and `tests/target_header.rs` re-derives
/// it from the host clang on every macOS run so drift is loud.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ReleaseTarget {
    /// x86-64 linux (SysV): the s41 target.
    LinuxX64,
    /// macOS/aarch64 (AAPCS64 + Apple deltas): the s127 target.
    MacosArm64,
    /// kw04 (`[abi.target.none]`, `[abi.target.none.codegen]`): the
    /// freestanding `x86_64-unknown-none`, emitted from any host with a
    /// clang — never [`ReleaseTarget::host`]. ELF, the SysV C plan,
    /// small PIC; every function `noredzone`, frame pointers kept, and
    /// no MMX/SSE/AVX (`+soft-float`). The datalayout is the x86-64 ELF
    /// one, which is the linux string (re-derived from clang 23's own
    /// emission for `x86_64-unknown-none-elf` on kasumi, kw04).
    X86_64None,
}

impl ReleaseTarget {
    /// The host's target, when this tier supports the host.
    pub fn host() -> Option<ReleaseTarget> {
        if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
            Some(ReleaseTarget::LinuxX64)
        } else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
            Some(ReleaseTarget::MacosArm64)
        } else {
            None
        }
    }

    /// The `target triple` header line's value. The macOS triple is
    /// deliberately UNVERSIONED (`arm64-apple-macosx`, not clang's
    /// versioned `…macosx26.0.0`): emission stays byte-identical
    /// across machines, and clang applies its own default deployment
    /// target at object emission (witnessed end-to-end: the object
    /// links, ad-hoc signs, and runs).
    pub fn triple(self) -> &'static str {
        match self {
            ReleaseTarget::LinuxX64 => "x86_64-unknown-linux-gnu",
            ReleaseTarget::MacosArm64 => "arm64-apple-macosx",
            ReleaseTarget::X86_64None => "x86_64-unknown-none-elf",
        }
    }

    /// The `target datalayout` header line's value (provenance above).
    pub fn datalayout(self) -> &'static str {
        match self {
            ReleaseTarget::LinuxX64 | ReleaseTarget::X86_64None => {
                "e-m:e-p270:32:32-p271:32:32-p272:64:64-i64:64-i128:128-f80:128-n8:16:32:64-S128"
            }
            ReleaseTarget::MacosArm64 => {
                "e-m:o-p270:32:32-p271:32:32-p272:64:64-i64:64-i128:128-n32:64-S128-Fn32"
            }
        }
    }

    /// The C-membrane lowering contract this target's plans execute
    /// against ([`wolf_backend::abi::CTarget`]).
    pub(crate) fn ctarget(self) -> wolf_backend::abi::CTarget {
        match self {
            ReleaseTarget::LinuxX64 | ReleaseTarget::X86_64None => {
                wolf_backend::abi::CTarget::SysvX64
            }
            ReleaseTarget::MacosArm64 => wolf_backend::abi::CTarget::AppleArm64,
        }
    }
}

/// The LLVM implementation of the backend trait.
pub struct LlvmBackend {
    cx: emit::ModuleCx,
    /// WIR name → declared entry: how call sites resolve.
    funcs: HashMap<String, emit::FuncEntry>,
    /// Symbols DEFINED in this module (they never get `declare`s).
    defined: HashSet<String>,
    /// Symbols declared with `Linkage::Local` (O(1) linkage lookup in `define_function`).
    local_symbols: HashSet<String>,
    /// Finished `define`s, in definition order.
    func_irs: Vec<(String, String)>,
    /// Data globals defined through [`Backend::define_data`].
    data_globals: Vec<String>,
    symbols: Vec<SymbolInfo>,
    /// The emission target (host-derived unless the options pinned
    /// one — the cross-emission witness surface).
    target: ReleaseTarget,
    clang: String,
    /// The optimization level handed to clang (`-O2` per the contract;
    /// s42 shrinks what we hand the pipeline, s44 measures it).
    opt: &'static str,
}

impl LlvmBackend {
    /// A release backend for the host target with the default fact
    /// emission. The tier serves linux/x86-64 (s41) and macOS/aarch64
    /// (s127); any other host — or a missing or too-old system LLVM —
    /// is an HONEST refusal naming the requirement (D33: system LLVM
    /// is a documented toolchain requirement, provisioned by the CI
    /// lane, never a build script).
    pub fn new() -> Result<LlvmBackend, BackendError> {
        Self::with_options(EmitOptions::default())
    }

    /// [`LlvmBackend::new`] with explicit emission options (the fuzz
    /// rig's metadata-stripped control lane; the goldens' pinned
    /// cross-emission target).
    pub fn with_options(mut opts: EmitOptions) -> Result<LlvmBackend, BackendError> {
        let target = match opts.target.or_else(ReleaseTarget::host) {
            Some(t) => t,
            None => {
                return Err(BackendError::Environment(
                    "this host cannot run the release tier: the release tier targets \
                     linux/x86-64 and macOS/aarch64 (s41 + s127; c13 owns the matrix) \
                     — this host is neither, and further platforms follow as their \
                     own sprints"
                        .to_string(),
                ));
            }
        };
        opts.target = Some(target);
        let clang = clang_binary();
        match clang_major(&clang) {
            Some(v) if v >= CLANG_MIN_MAJOR => {}
            Some(v) => {
                return Err(BackendError::Environment(format!(
                    "`{clang}` is LLVM {v}; the release tier requires clang >= {CLANG_MIN_MAJOR} \
                     (system LLVM is a toolchain requirement — see wolf_codegen_llvm docs)"
                )));
            }
            None => {
                return Err(BackendError::Environment(format!(
                    "`{clang}` not found — the release tier requires clang >= {CLANG_MIN_MAJOR} \
                     on PATH (or WOLF_CLANG); system LLVM is a documented toolchain \
                     requirement, never a build script (D33)"
                )));
            }
        }
        Ok(LlvmBackend {
            cx: emit::ModuleCx::new(opts),
            funcs: HashMap::new(),
            defined: HashSet::new(),
            local_symbols: HashSet::new(),
            func_irs: Vec::new(),
            data_globals: Vec::new(),
            symbols: Vec::new(),
            target,
            clang,
            opt: "-O2",
        })
    }

    /// The complete module IR assembled from everything defined so far
    /// — the `--emit=llvm-ir` surface and the snapshot/fuzz substrate.
    /// Pure text: byte-identical input yields byte-identical IR.
    pub fn module_ir(&self) -> String {
        let cap: usize = 256
            + self.cx.globals.iter().map(|s| s.len() + 1).sum::<usize>()
            + self.data_globals.iter().map(|s| s.len() + 1).sum::<usize>()
            + self
                .func_irs
                .iter()
                .map(|(_, ir)| ir.len() + 1)
                .sum::<usize>()
            + self.cx.decls.values().map(|s| s.len() + 1).sum::<usize>()
            + self
                .cx
                .intrinsics
                .iter()
                .map(|s| s.len() + 1)
                .sum::<usize>()
            + self.cx.meta.iter().map(|s| s.len() + 12).sum::<usize>();
        let mut out = String::with_capacity(cap);
        out.push_str("; wolf release tier - WIR -> LLVM IR\n");
        out.push_str("source_filename = \"wolf\"\n");
        out.push_str(&format!(
            "target datalayout = \"{}\"\n",
            self.target.datalayout()
        ));
        out.push_str(&format!("target triple = \"{}\"\n\n", self.target.triple()));
        for g in &self.cx.globals {
            out.push_str(g);
            out.push('\n');
        }
        for g in &self.data_globals {
            out.push_str(g);
            out.push('\n');
        }
        if !self.cx.globals.is_empty() || !self.data_globals.is_empty() {
            out.push('\n');
        }
        for (_, ir) in &self.func_irs {
            out.push_str(ir);
            out.push('\n');
        }
        for (sym, decl) in &self.cx.decls {
            if !self.defined.contains(sym) {
                out.push_str(decl);
                out.push('\n');
            }
        }
        for d in &self.cx.intrinsics {
            out.push_str(d);
            out.push('\n');
        }
        if !self.cx.meta.is_empty() {
            out.push('\n');
            for (i, m) in self.cx.meta.iter().enumerate() {
                out.push_str(&format!("!{i} = {m}\n"));
            }
        }
        out
    }

    /// The IR of every defined function, in definition order (the
    /// golden-snapshot surface, mirroring the debug tier's
    /// `clif_texts`).
    pub fn ir_texts(&self) -> &[(String, String)] {
        &self.func_irs
    }
}

/// The clang binary: `WOLF_CLANG` wins, `clang` on PATH otherwise.
fn clang_binary() -> String {
    std::env::var("WOLF_CLANG")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "clang".to_string())
}

/// Probe `clang --version` for the major version.
fn clang_major(clang: &str) -> Option<u32> {
    let out = Command::new(clang).arg("--version").output().ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    // "... clang version NN.N.N ..." (possibly prefixed by a distro).
    let idx = text.find("clang version ")?;
    let rest = &text[idx + "clang version ".len()..];
    let major: String = rest.chars().take_while(char::is_ascii_digit).collect();
    major.parse().ok()
}

impl Backend for LlvmBackend {
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            supports_in_place_patching: false,
            // Release-tier debug info is a later story (s58 territory);
            // v0 is honest: none. The driver's DWARF builder gates on
            // this, so no dead sections are built.
            dwarf_fidelity: DwarfFidelity::None,
        }
    }

    fn source_files(
        &mut self,
        files: std::collections::HashMap<u32, wolf_backend::dwarf::SourceFile>,
    ) {
        self.cx.site_files = files;
    }

    fn declare_function(
        &mut self,
        module: &WirModule,
        id: FuncId,
        name: &str,
        symbol: &str,
        sig: SigId,
        linkage: Linkage,
    ) -> Result<(), BackendError> {
        let _ = sig;
        let export = module.funcs.get(id).is_some_and(|f| f.export);
        self.funcs.insert(
            name.to_string(),
            emit::FuncEntry {
                symbol: symbol.to_string(),
                export,
            },
        );
        if linkage != Linkage::Import {
            self.defined.insert(symbol.to_string());
        }
        if linkage == Linkage::Local {
            self.local_symbols.insert(symbol.to_string());
        }
        self.symbols.push(SymbolInfo {
            name: symbol.to_string(),
            linkage,
            is_function: true,
        });
        Ok(())
    }

    fn define_function(
        &mut self,
        module: &WirModule,
        _id: FuncId,
        func: &Function,
        _debug: &mut dyn DebugSink,
    ) -> Result<(), BackendError> {
        let Some(entry) = self.funcs.get(&func.name) else {
            return Err(BackendError::Internal(format!(
                "function `{}` defined before being declared",
                func.name
            )));
        };
        let symbol = entry.symbol.clone();
        if func.section.is_some() && self.target == ReleaseTarget::MacosArm64 {
            return Err(wolf_backend::section_unsupported("Mach-O"));
        }
        let linkage = if self.local_symbols.contains(&symbol) {
            "internal "
        } else {
            ""
        };
        let ir = emit::emit_function(
            &mut self.cx,
            module,
            func,
            &symbol,
            linkage,
            &self.funcs,
            &self.defined,
        )?;
        self.func_irs.push((func.name.clone(), ir));
        Ok(())
    }

    fn define_static(
        &mut self,
        module: &WirModule,
        idx: u32,
        linkage: Linkage,
    ) -> Result<(), BackendError> {
        let Some(d) = module.data.get(idx as usize) else {
            return Err(BackendError::Internal(format!(
                "module state {idx} missing"
            )));
        };
        let Some(st) = d.stat.as_ref().filter(|_| d.is_defined_static()) else {
            return Err(BackendError::Internal(format!(
                "`{}` is not module state with a definition",
                d.name
            )));
        };
        if st.section.is_some() && self.target == ReleaseTarget::MacosArm64 {
            return Err(wolf_backend::section_unsupported("Mach-O"));
        }
        let vis = match linkage {
            Linkage::Export => "",
            Linkage::Local => "internal ",
            Linkage::Import => {
                return Err(BackendError::Internal(
                    "define_static with Import linkage".to_string(),
                ));
            }
        };
        let kw = if st.kind == wolf_wir::ir::StaticKind::Var {
            "global"
        } else {
            "constant"
        };
        // An all-zero `var` is `zeroinitializer`, which LLVM places in
        // `.bss` ([mem.static.2]); a constant stays read-only data.
        let init = if d.bytes.iter().all(|&b| b == 0) {
            "zeroinitializer".to_string()
        } else {
            data_const(&d.bytes)
        };
        let section = match &st.section {
            Some(sec) => format!(", section \"{}\"", emit::llvm_escape(sec)),
            None => String::new(),
        };
        self.data_globals.push(format!(
            "@\"{}\" = {vis}{kw} [{} x i8] {init}{section}, align {}",
            d.name,
            d.bytes.len().max(1),
            st.align
        ));
        self.defined.insert(d.name.clone());
        self.symbols.push(SymbolInfo {
            name: d.name.clone(),
            linkage,
            is_function: false,
        });
        Ok(())
    }

    fn define_data(
        &mut self,
        name: &str,
        bytes: &[u8],
        linkage: Linkage,
    ) -> Result<(), BackendError> {
        let vis = match linkage {
            Linkage::Export => "",
            Linkage::Local => "internal ",
            Linkage::Import => {
                return Err(BackendError::Internal(
                    "define_data with Import linkage".to_string(),
                ));
            }
        };
        self.data_globals.push(format!(
            "@\"{name}\" = {vis}constant [{} x i8] {}, align 8",
            bytes.len().max(1),
            data_const(bytes),
        ));
        self.defined.insert(name.to_string());
        self.symbols.push(SymbolInfo {
            name: name.to_string(),
            linkage,
            is_function: false,
        });
        Ok(())
    }

    fn finish(self: Box<Self>) -> Result<ObjectProduct, BackendError> {
        let ir = self.module_ir();
        let tmp = std::env::temp_dir();
        let dir = scratch_dir(&tmp, &SCRATCH_SEQ).map_err(|e| {
            BackendError::Internal(format!("create a dir in {}: {e}", tmp.display()))
        })?;
        let ll = dir.join("wolf.ll");
        let obj = dir.join("wolf.o");
        std::fs::write(&ll, &ir)
            .map_err(|e| BackendError::Internal(format!("write {}: {e}", ll.display())))?;
        // -x ir: the module carries its own triple/datalayout;
        // -fPIC: host toolchains link PIE by default (matches the
        // debug tier's is_pic).
        let mut cmd = Command::new(&self.clang);
        // kw07: the freestanding target names itself to the DRIVER too.
        // The module's own triple sets the code clang emits, but the
        // driver validates its flags against the HOST's default target
        // first: on a windows host `-fPIC` is "unsupported for target
        // x86_64-pc-windows-msvc" and the object was never built. The
        // hosted targets keep the host default (the invocation, and so
        // every hosted object, unchanged).
        if self.target == ReleaseTarget::X86_64None {
            cmd.arg(format!("--target={}", self.target.triple()));
        }
        let out = cmd
            .arg("-x")
            .arg("ir")
            .arg(&ll)
            .arg("-c")
            .arg(self.opt)
            .arg("-fPIC")
            .arg("-Wno-override-module")
            .arg("-o")
            .arg(&obj)
            .output()
            .map_err(|e| BackendError::Internal(format!("cannot run `{}`: {e}", self.clang)))?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            let _ = std::fs::remove_dir_all(&dir);
            return Err(BackendError::Internal(format!(
                "clang rejected the emitted IR (a lowering bug, never a verdict):\n{stderr}"
            )));
        }
        let bytes = std::fs::read(&obj)
            .map_err(|e| BackendError::Internal(format!("read {}: {e}", obj.display())))?;
        let _ = std::fs::remove_dir_all(&dir);
        Ok(ObjectProduct {
            bytes,
            symbols: self.symbols,
        })
    }
}

/// The process's scratch-directory sequence (wolf-lang#583).
static SCRATCH_SEQ: AtomicU64 = AtomicU64::new(0);

/// A directory under `base` that this call alone owns: named by the pid
/// and the next number in `seq`, and made with `create_dir`, which
/// fails on a name that exists, so a leftover from an earlier process
/// with the same pid is stepped over, never shared.
///
/// wolf-lang#583 (s210): the driver finishes units in parallel in one
/// process (`units.par_iter()`), and 0.2.23 named this directory by pid
/// and wall-clock nanos with `create_dir_all`. On macOS the clock is
/// microsecond-grained, so two units could share a directory. The
/// first to finish then deleted the other's `wolf.o` (an ICE), or one
/// unit's object was built from the other's IR.
fn scratch_dir(base: &Path, seq: &AtomicU64) -> std::io::Result<PathBuf> {
    let pid = std::process::id();
    loop {
        let dir = base.join(format!(
            "wolf-llvm-{pid}-{}",
            seq.fetch_add(1, Ordering::Relaxed)
        ));
        match std::fs::create_dir(&dir) {
            Ok(()) => return Ok(dir),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
}

/// Render bytes for a data global.
fn data_const(bytes: &[u8]) -> String {
    if bytes.is_empty() {
        return "zeroinitializer".to_string();
    }
    let mut s = String::with_capacity(bytes.len() + 4);
    s.push_str("c\"");
    for &b in bytes {
        match b {
            b'"' | b'\\' => {
                s.push_str(&format!("\\{b:02X}"));
            }
            0x20..=0x7e => s.push(b as char),
            _ => {
                s.push_str(&format!("\\{b:02X}"));
            }
        }
    }
    s.push('"');
    s
}

#[cfg(test)]
mod scratch_tests {
    use super::scratch_dir;
    use std::collections::HashSet;
    use std::sync::atomic::AtomicU64;
    use std::sync::{Arc, Barrier};

    fn fresh_base(tag: &str) -> std::path::PathBuf {
        let base = std::env::temp_dir().join(format!("wolf-s210-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).expect("the test's base dir");
        base
    }

    /// The forced collision (wolf-lang#583): the names the sequence
    /// hands out next already exist, as an earlier process with this
    /// pid would have left them. `scratch_dir` steps over both and makes
    /// a new one; 0.2.23's `create_dir_all` returned the existing
    /// directory to the caller as if it were fresh.
    #[test]
    fn an_existing_name_is_stepped_over_never_shared() {
        let base = fresh_base("collide");
        let pid = std::process::id();
        for n in 0..2 {
            std::fs::create_dir(base.join(format!("wolf-llvm-{pid}-{n}"))).expect("plant");
        }
        let seq = AtomicU64::new(0);
        let dir = scratch_dir(&base, &seq).expect("a fresh dir");
        assert_eq!(dir, base.join(format!("wolf-llvm-{pid}-2")));
        assert!(std::fs::read_dir(&dir).expect("made").next().is_none());
        std::fs::remove_dir_all(&base).expect("cleanup");
    }

    /// Many threads at a barrier, one sequence: every caller gets its own
    /// directory, whatever the clock's grain.
    #[test]
    fn concurrent_callers_get_distinct_dirs() {
        let base = fresh_base("race");
        let seq = Arc::new(AtomicU64::new(0));
        let barrier = Arc::new(Barrier::new(32));
        let threads: Vec<_> = (0..32)
            .map(|_| {
                let (base, seq, barrier) = (base.clone(), seq.clone(), barrier.clone());
                std::thread::spawn(move || {
                    barrier.wait();
                    scratch_dir(&base, &seq).expect("a dir")
                })
            })
            .collect();
        let dirs: HashSet<_> = threads
            .into_iter()
            .map(|t| t.join().expect("thread"))
            .collect();
        assert_eq!(dirs.len(), 32, "two callers shared a directory");
        std::fs::remove_dir_all(&base).expect("cleanup");
    }
}
