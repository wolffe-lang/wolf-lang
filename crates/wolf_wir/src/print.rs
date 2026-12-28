//! The canonical textual printer. QBE-grade terseness; deterministic
//! by construction: blocks are numbered in reverse postorder from the
//! entry, values in definition order along that layout, and facts are
//! printed sorted. `print → parse → print` reaches a byte-identical
//! fixpoint (tested), which is what makes dumps diff cleanly and gives
//! D8 content-hashing a stable input. Grammar: `wolf_wir/text.md`.

use crate::entity::{EntityList, EntityRef};
use crate::facts::{DerefSize, FactData, Just};
use crate::ir::{Aux, Block, Function, Inst, Module, SigId, Value};
use crate::ops::Opcode;
use std::collections::{BTreeMap, HashSet};
use std::fmt::Write;

/// Canonical numbering for one function: blocks in RPO (unreachable
/// blocks appended in index order), values in definition order.
pub(crate) struct Canon {
    /// Blocks in canonical (print) order.
    pub blocks: Vec<Block>,
    /// Dense table indexed by `Block::index()`; `u32::MAX` = unmapped.
    pub block_num: Vec<u32>,
    /// Dense table indexed by `Value::index()`; `u32::MAX` = unmapped.
    pub value_num: Vec<u32>,
}

impl Canon {
    pub fn block(&self, b: Block) -> String {
        let mut s = String::new();
        let _ = self.write_block(&mut s, b);
        s
    }

    pub fn value(&self, v: Value) -> String {
        let mut s = String::new();
        let _ = self.write_value(&mut s, v);
        s
    }

    #[inline]
    fn write_block(&self, w: &mut impl Write, b: Block) -> std::fmt::Result {
        match self.block_num.get(b.index()).copied() {
            Some(n) if n != u32::MAX => write!(w, "b{n}"),
            _ => write!(w, "b?{b:?}"),
        }
    }

    #[inline]
    fn write_value(&self, w: &mut impl Write, v: Value) -> std::fmt::Result {
        match self.value_num.get(v.index()).copied() {
            Some(n) if n != u32::MAX => write!(w, "%{n}"),
            _ => write!(w, "%?{}", v.as_u32()),
        }
    }
}

/// The successor edges of a block, in terminator operand order.
pub(crate) fn successors(f: &Function, b: Block) -> Vec<Block> {
    let Some(&last) = f.blocks[b].insts.last() else {
        return Vec::new();
    };
    match f.insts[last].aux {
        Aux::Jump(bc) => vec![bc.block],
        Aux::Br(t, e) => vec![t.block, e.block],
        _ => Vec::new(),
    }
}

/// The successor edges of a block as a zero-allocation `(len, [b0, b1])` pair.
#[inline]
pub(crate) fn block_succs(f: &Function, b: Block) -> (usize, [Block; 2]) {
    let dummy = Block::new(0);
    let Some(&last) = f.blocks[b].insts.last() else {
        return (0, [dummy, dummy]);
    };
    match f.insts[last].aux {
        Aux::Jump(bc) => (1, [bc.block, dummy]),
        Aux::Br(t, e) => (2, [t.block, e.block]),
        _ => (0, [dummy, dummy]),
    }
}

/// The order a consumer must WALK a function's blocks in: reverse
/// postorder from the entry, then any remaining layout block in layout
/// order (`810973c`, #72).
///
/// `Function::layout` is a *printing* order — entry first, nothing more
/// (see its doc). Lowering appends blocks as it creates them, and a
/// construct that creates a joining block before the block that feeds it
/// (a `select` arm inside a loop: the latch exists before the arm body
/// does) leaves a use ahead of its def in layout order. That is legal
/// WIR — the verifier checks *dominance*, which the CFG satisfies — so
/// any backend translating in a single forward pass must ask for this
/// order instead of assuming the layout is one. RPO is exactly the
/// guarantee such a pass needs: every reachable definition is visited
/// before every reachable use of it.
///
/// The reachable prefix matches the canonical print numbering, so a
/// dump and a codegen walk see one order.
pub fn block_order(f: &Function) -> Vec<Block> {
    let mut order = reachable_rpo(f);
    let mut seen = vec![false; f.blocks.len()];
    for &b in &order {
        seen[b.index()] = true;
    }
    for &b in &f.layout {
        if !seen[b.index()] {
            seen[b.index()] = true;
            order.push(b);
        }
    }
    order
}

/// Reverse postorder over the blocks reachable from the entry.
/// Successors are visited in reverse so the RPO lists then-targets
/// before else-targets (natural reading order for diamonds and loops).
pub(crate) fn reachable_rpo(f: &Function) -> Vec<Block> {
    let n = f.blocks.len();
    let mut post: Vec<Block> = Vec::with_capacity(n);
    let Some(entry) = f.entry() else {
        return post;
    };
    if !f.blocks.contains(entry) {
        return post;
    }
    let mut seen = vec![false; n];
    // Iterative DFS: (block, next successor index in reversed successor order).
    let mut stack: Vec<(Block, usize)> = Vec::with_capacity(n.min(64));
    seen[entry.index()] = true;
    stack.push((entry, 0));
    while let Some((b, i)) = stack.last().copied() {
        let (len, succs) = block_succs(f, b);
        if i < len {
            stack.last_mut().expect("nonempty").1 += 1;
            // Visit successors in reverse order so then-targets precede else-targets in RPO.
            let s = succs[len - 1 - i];
            if f.blocks.contains(s) && !seen[s.index()] {
                seen[s.index()] = true;
                stack.push((s, 0));
            }
        } else {
            post.push(b);
            stack.pop();
        }
    }
    post.reverse();
    post
}

pub(crate) fn canonicalize(f: &Function) -> Canon {
    let nb = f.blocks.len();
    let mut post = reachable_rpo(f);
    let mut block_num = vec![u32::MAX; nb];
    for (n, &b) in post.iter().enumerate() {
        block_num[b.index()] = n as u32;
    }
    // Unreachable blocks (and blocks outside the layout) print too —
    // the printer must not lose code on unverified modules. Appended
    // in entity-index order.
    if post.len() < nb {
        for b in f.blocks.keys() {
            if block_num[b.index()] == u32::MAX {
                block_num[b.index()] = post.len() as u32;
                post.push(b);
            }
        }
    }
    // Values: definition order along the canonical block order.
    let nv = f.values.len();
    let mut value_num = vec![u32::MAX; nv];
    let mut next = 0u32;
    for &b in &post {
        for v in f.vpool.iter(f.blocks[b].params) {
            let slot = &mut value_num[v.index()];
            if *slot == u32::MAX {
                *slot = next;
                next += 1;
            }
        }
        for &inst in &f.blocks[b].insts {
            for v in f.vpool.iter(f.insts[inst].results) {
                let slot = &mut value_num[v.index()];
                if *slot == u32::MAX {
                    *slot = next;
                    next += 1;
                }
            }
        }
    }
    // Any value not defined along the layout (raw-API orphans) still
    // needs a stable name.
    if (next as usize) < nv {
        for slot in &mut value_num {
            if *slot == u32::MAX {
                *slot = next;
                next += 1;
            }
        }
    }
    Canon {
        blocks: post,
        block_num,
        value_num,
    }
}

fn write_sig(m: &Module, sig: SigId, out: &mut impl Write) -> std::fmt::Result {
    write_sig_data(m, &m.sigs[sig], out)
}

fn write_sig_data(m: &Module, data: &crate::ir::SigData, out: &mut impl Write) -> std::fmt::Result {
    out.write_str("(")?;
    for (i, p) in data.params.iter().enumerate() {
        if i > 0 {
            out.write_str(", ")?;
        }
        if let Some(kw) = p.mode.keyword() {
            out.write_str(kw)?;
            out.write_str(" ")?;
        }
        m.types.write_display(out, p.ty)?;
    }
    out.write_str(")")?;
    if !data.results.is_empty() {
        out.write_str(" -> ")?;
        for (i, &t) in data.results.iter().enumerate() {
            if i > 0 {
                out.write_str(", ")?;
            }
            m.types.write_display(out, t)?;
        }
    }
    if let Some(fixed) = data.variadic {
        write!(out, " variadic({fixed})")?;
    }
    Ok(())
}

fn render_decl_sig(m: &Module, sig: SigId) -> String {
    let mut data = m.sigs[sig].clone();
    if let Some(fixed) = data.variadic {
        data.params = data
            .params
            .into_iter()
            .filter(|p| !m.types.is_token(p.ty))
            .take(fixed as usize)
            .collect();
    }
    let mut s = String::new();
    let _ = write_sig_data(m, &data, &mut s);
    s
}

fn write_args(
    canon: &Canon,
    f: &Function,
    args: EntityList<Value>,
    skip: usize,
    out: &mut impl Write,
) -> std::fmt::Result {
    for (i, v) in f.vpool.iter(args).skip(skip).enumerate() {
        if i > 0 {
            out.write_str(", ")?;
        }
        canon.write_value(out, v)?;
    }
    Ok(())
}

fn write_edge(
    canon: &Canon,
    f: &Function,
    bc: crate::ir::BlockCall,
    out: &mut impl Write,
) -> std::fmt::Result {
    canon.write_block(out, bc.block)?;
    if !bc.args.is_empty() {
        out.write_str("(")?;
        write_args(canon, f, bc.args, 0, out)?;
        out.write_str(")")?;
    }
    Ok(())
}

/// Write one instruction (no indentation, no trailing newline) directly into `out`.
fn write_inst(
    m: &Module,
    f: &Function,
    canon: &Canon,
    inst: Inst,
    out: &mut impl Write,
) -> std::fmt::Result {
    let data = &f.insts[inst];
    let args = data.args;
    let results = data.results;
    if !results.is_empty() {
        // The memory family (token-minting) and reserved ops carry
        // explicit result types; everything else derives result types.
        let explicit = data.op.explicit_results();
        for (i, v) in f.vpool.iter(results).enumerate() {
            if i > 0 {
                out.write_str(", ")?;
            }
            canon.write_value(out, v)?;
            if explicit || (data.op == Opcode::Load && m.types.is_union(f.value_ty(v))) {
                out.write_str(": ")?;
                m.types.write_display(out, f.value_ty(v))?;
            }
        }
        out.write_str(" = ")?;
    }
    out.write_str(data.op.base_mnemonic())?;
    // Mnemonic suffix.
    match data.op {
        Opcode::Iconst
        | Opcode::Fconst
        | Opcode::Sext
        | Opcode::Zext
        | Opcode::Itrunc
        | Opcode::Sitofp
        | Opcode::Uitofp
        | Opcode::FtosiChk
        | Opcode::FtouiChk
        | Opcode::Load => {
            if let Some(r) = f.vpool.first(results) {
                // wolf-lang#870: a union blob's type rides the result
                // annotation (the suffix is one token).
                if m.types.is_union(f.value_ty(r)) {
                    out.write_str(".union")?;
                } else {
                    out.write_str(".")?;
                    m.types.write_display(out, f.value_ty(r))?;
                }
            }
        }
        Opcode::Store => {
            if let Some(a) = f.vpool.first(args) {
                if m.types.is_union(f.value_ty(a)) {
                    out.write_str(".union")?;
                } else {
                    out.write_str(".")?;
                    m.types.write_display(out, f.value_ty(a))?;
                }
            }
        }
        Opcode::Icmp => {
            if let Aux::IntCc(cc) = data.aux {
                out.write_str(".")?;
                out.write_str(cc.mnemonic())?;
            }
        }
        Opcode::Fcmp => {
            if let Aux::FloatCc(cc) = data.aux {
                out.write_str(".")?;
                out.write_str(cc.mnemonic())?;
            }
        }
        Opcode::Trap => {
            // `Assert` is the default kind and prints as bare `trap`
            // (the pre-s28 form); other kinds carry a dotted suffix.
            if let Aux::Trap(k) = data.aux
                && k != crate::ops::TrapKind::Assert
            {
                out.write_str(".")?;
                out.write_str(k.mnemonic())?;
            }
        }
        _ => {}
    }
    // Operands.
    match data.aux {
        // `iconst N`, and `region.foreign ROLE` (`430f5a4`): a bare immediate
        // with no operands to render beside it.
        Aux::Int(n) if matches!(data.op, Opcode::Iconst | Opcode::RegionForeign) => {
            write!(out, " {n}")?;
        }
        Aux::FloatBits(bits) => {
            let is_f32 = f
                .vpool
                .first(results)
                .is_some_and(|r| matches!(m.types.get(f.value_ty(r)), crate::types::TypeData::F32));
            if is_f32 {
                write!(out, " 0x{:08x}", bits as u32)?;
            } else {
                write!(out, " 0x{bits:016x}")?;
            }
        }
        Aux::Bool(b) => {
            write!(out, " {b}")?;
        }
        Aux::Scale(scale) => {
            out.write_str(" ")?;
            write_args(canon, f, args, 0, out)?;
            write!(out, ", {scale}")?;
        }
        Aux::Int(k) => {
            // agg.get field index.
            out.write_str(" ")?;
            write_args(canon, f, args, 0, out)?;
            write!(out, ", {k}")?;
        }
        Aux::Callee(ef) => {
            out.write_str(" @")?;
            out.write_str(&f.ext_funcs[ef].name)?;
            out.write_str("(")?;
            write_args(canon, f, args, 0, out)?;
            out.write_str(")")?;
            let sig = f.ext_funcs[ef].sig;
            if data.op == Opcode::Call && m.sigs[sig].variadic.is_some() {
                out.write_str(" : ")?;
                write_sig(m, sig, out)?;
            }
        }
        Aux::Data(idx) => {
            let name = m
                .data
                .get(idx as usize)
                .map(|d| d.name.as_str())
                .unwrap_or("?");
            out.write_str(" @")?;
            out.write_str(name)?;
        }
        // `call.ind %f(%args…) : (…) -> …` — the sig rendered INLINE
        // by content (`18931bc` target 7a): the D8 hash input is this
        // printed form, and a raw `sigN` here would be its first
        // non-content byte.
        Aux::Sig(sig) => {
            out.write_str(" ")?;
            canon.write_value(out, f.vpool.at(args, 0))?;
            out.write_str("(")?;
            write_args(canon, f, args, 1, out)?;
            out.write_str(") : ")?;
            write_sig(m, sig, out)?;
        }
        Aux::Jump(bc) => {
            out.write_str(" ")?;
            write_edge(canon, f, bc, out)?;
        }
        Aux::Br(t, e) => {
            out.write_str(" ")?;
            write_args(canon, f, args, 0, out)?;
            out.write_str(", ")?;
            write_edge(canon, f, t, out)?;
            out.write_str(", ")?;
            write_edge(canon, f, e, out)?;
        }
        Aux::None | Aux::IntCc(_) | Aux::FloatCc(_) | Aux::Trap(_) => {
            if !args.is_empty() {
                out.write_str(" ")?;
                write_args(canon, f, args, 0, out)?;
            }
        }
    }
    Ok(())
}

/// Render one instruction (no indentation, no trailing newline).
pub(crate) fn render_inst(m: &Module, f: &Function, canon: &Canon, inst: Inst) -> String {
    let mut s = String::new();
    let _ = write_inst(m, f, canon, inst, &mut s);
    s
}

/// Render one fact line (no indentation).
pub(crate) fn render_fact(canon: &Canon, fact: &FactData) -> String {
    let mut s = String::from("fact ");
    match fact.kind {
        crate::facts::FactKind::Noalias(a, b) => {
            s.push_str("noalias ");
            let _ = canon.write_value(&mut s, a);
            s.push(' ');
            let _ = canon.write_value(&mut s, b);
        }
        crate::facts::FactKind::Deref(v, size) => {
            s.push_str("deref ");
            let _ = canon.write_value(&mut s, v);
            s.push(' ');
            match size {
                DerefSize::Const(n) => {
                    let _ = write!(s, "{n}");
                }
                DerefSize::Scaled { elem, count } => {
                    let _ = write!(s, "{elem}x");
                    let _ = canon.write_value(&mut s, count);
                }
            }
        }
        crate::facts::FactKind::Range(v, lo, hi) => {
            s.push_str("range ");
            let _ = canon.write_value(&mut s, v);
            let _ = write!(s, " {lo}..={hi}");
        }
        crate::facts::FactKind::Region(v, r) => {
            s.push_str("region ");
            let _ = canon.write_value(&mut s, v);
            let _ = write!(s, " {r}");
        }
        crate::facts::FactKind::Frozen(v) => {
            s.push_str("frozen ");
            let _ = canon.write_value(&mut s, v);
        }
    }
    match fact.just {
        Just::Theorem(t) => {
            s.push_str(" : ");
            s.push_str(t.tag());
        }
        Just::DefOp => s.push_str(" : op"),
        Just::Op(v) => {
            s.push_str(" : op ");
            let _ = canon.write_value(&mut s, v);
        }
        Just::Summary(d) => {
            let _ = write!(s, " : summary.{d:016x}");
        }
        Just::Guard(v) => {
            s.push_str(" : guard ");
            let _ = canon.write_value(&mut s, v);
        }
    }
    s
}

/// Write one function in canonical form directly to `out`, optionally
/// overriding its name and export flag (for zero-clone D8 normalization).
pub(crate) fn write_function(
    m: &Module,
    f: &Function,
    name_override: Option<&str>,
    export_override: Option<bool>,
    out: &mut impl Write,
) -> std::fmt::Result {
    let canon = canonicalize(f);
    // wolf-lang#576 [abi.link.section]: the placement is canonical text.
    if let Some(sec) = &f.section {
        out.write_str("section \"")?;
        write_escaped_bytes(sec.as_bytes(), out)?;
        out.write_str("\" ")?;
    }
    let is_export = export_override.unwrap_or(f.export);
    let export = match (is_export, f.ret_ext) {
        (false, _) => "",
        (true, crate::ir::Mode::Sext) => "export sext ",
        (true, crate::ir::Mode::Zext) => "export zext ",
        (true, _) => "export ",
    };
    out.write_str(export)?;
    // c28 [ct.attr.carry]: the constant-time contract is canonical
    // text — `consttime(i, j)` lists the SECRET signature params.
    if let Some(c) = &f.consttime {
        out.write_str("consttime(")?;
        for (i, &p) in c.secret_params.iter().enumerate() {
            if i > 0 {
                out.write_str(", ")?;
            }
            write!(out, "{p}")?;
        }
        out.write_str(") ")?;
    }
    out.write_str("fn @")?;
    out.write_str(name_override.unwrap_or(&f.name))?;
    write_sig(m, f.sig, out)?;
    out.write_str(" {\n")?;
    // Facts, sorted by rendered line — deterministic and diff-stable.
    if !f.facts.is_empty() {
        let mut fact_lines: Vec<String> =
            f.facts.values().map(|fd| render_fact(&canon, fd)).collect();
        fact_lines.sort();
        for line in fact_lines {
            out.write_str("  ")?;
            out.write_str(&line)?;
            out.write_str("\n")?;
        }
    }
    for &b in &canon.blocks {
        let params = f.blocks[b].params;
        canon.write_block(out, b)?;
        if !params.is_empty() {
            out.write_str("(")?;
            for (i, v) in f.vpool.iter(params).enumerate() {
                if i > 0 {
                    out.write_str(", ")?;
                }
                canon.write_value(out, v)?;
                out.write_str(": ")?;
                m.types.write_display(out, f.value_ty(v))?;
            }
            out.write_str(")")?;
        }
        out.write_str(":\n")?;
        for &inst in &f.blocks[b].insts {
            out.write_str("  ")?;
            write_inst(m, f, &canon, inst, out)?;
            out.write_str("\n")?;
        }
    }
    out.write_str("}\n")
}

/// Render one function in canonical form.
pub(crate) fn print_function(m: &Module, f: &Function) -> String {
    let mut out = String::new();
    let _ = write_function(m, f, None, None, &mut out);
    out
}

fn write_escaped_bytes(bytes: &[u8], out: &mut impl Write) -> std::fmt::Result {
    for &b in bytes {
        match b {
            b'"' => out.write_str("\\\"")?,
            b'\\' => out.write_str("\\\\")?,
            b'\n' => out.write_str("\\n")?,
            b'\t' => out.write_str("\\t")?,
            b'\r' => out.write_str("\\r")?,
            0x20..=0x7e => out.write_char(b as char)?,
            _ => write!(out, "\\x{b:02x}")?,
        }
    }
    Ok(())
}

/// Escape data bytes for the canonical `data @name = "…"` form:
/// printable ASCII verbatim, `\"` `\\` `\n` `\t` `\r`, and `\xNN` for
/// everything else (non-ASCII bytes stay bytes — the data section is
/// bytes, not text).
pub(crate) fn escape_bytes(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() + 2);
    let _ = write_escaped_bytes(bytes, &mut s);
    s
}

/// wolf-lang#576: one module-state declaration's canonical line —
/// `data @sym = let|var "bytes" align N [section ".x"]` or
/// `data @sym = extern`.
fn render_static(d: &crate::ir::DataDecl, st: &crate::ir::StaticData) -> String {
    if st.kind == crate::ir::StaticKind::Extern {
        return format!("data @{} = extern", d.name);
    }
    let mut line = format!(
        "data @{} = {} \"{}\" align {}",
        d.name,
        st.kind.keyword(),
        escape_bytes(&d.bytes),
        st.align
    );
    if let Some(sec) = &st.section {
        write!(line, " section \"{}\"", escape_bytes(sec.as_bytes())).unwrap();
    }
    line
}

/// Every module-state declaration a build DEFINES (`let`/`var`), one
/// canonical line each, in definition order (wolf-lang#576). The object that
/// defines them folds this text into its cache key: the other objects
/// only import them, so their printed WIR names what they read, while
/// this text is what the defining object emits.
pub fn print_statics(m: &Module) -> String {
    let mut out = String::new();
    for d in &m.data {
        if let Some(st) = &d.stat
            && d.is_defined_static()
        {
            writeln!(out, "{}", render_static(d, st)).unwrap();
        }
    }
    out
}

/// Print a module in canonical form: `decl`s (every declared or called
/// name, sorted), then `data` declarations in definition order, then
/// functions in definition order, blank-line separated.
pub fn print_module(m: &Module) -> String {
    let funcs: Vec<_> = m.funcs.keys().collect();
    print_selected(m, &funcs)
}

/// [`print_module`] restricted to a subset of functions: the sorted
/// `decl` union of the subset's callees, the data declarations the
/// subset references (in definition order), and the functions in the
/// given order. The whole-module print is `print_selected(all)`. This
/// is the per-module cache-key input of the `0a68e8c` driver: the printed
/// text IS the codegen input, so hashing it keys objects soundly (D8).
pub fn print_selected(m: &Module, funcs: &[crate::ir::FuncId]) -> String {
    let mut decls: BTreeMap<String, SigId> = BTreeMap::new();
    for (name, sig) in &m.decls {
        decls.entry(name.clone()).or_insert(*sig);
    }
    let mut used_data: HashSet<u32> = HashSet::new();
    for &fid in funcs {
        let f = &m.funcs[fid];
        for ef in f.ext_funcs.values() {
            decls.entry(ef.name.clone()).or_insert(ef.sig);
        }
        for inst in f.insts.values() {
            if let Aux::Data(idx) = inst.aux {
                used_data.insert(idx);
            }
        }
    }
    let mut out = String::new();
    for (name, sig) in &decls {
        writeln!(out, "decl @{name}{}", render_decl_sig(m, *sig)).unwrap();
    }
    let mut any_head = !decls.is_empty();
    for (i, d) in m.data.iter().enumerate() {
        if !used_data.contains(&(i as u32)) {
            continue;
        }
        if let Some(st) = &d.stat {
            writeln!(out, "{}", render_static(d, st)).unwrap();
        } else if d.funcs.is_empty() {
            writeln!(out, "data @{} = \"{}\"", d.name, escape_bytes(&d.bytes)).unwrap();
        } else {
            // `de9b737`: a vtable — fn-pointer slots, content in the dump so
            // the D8 hash sees the slot list like any other bytes.
            let slots: Vec<String> = d.funcs.iter().map(|f| format!("@{f}")).collect();
            writeln!(out, "data @{} = fns ({})", d.name, slots.join(", ")).unwrap();
        }
        any_head = true;
    }
    let mut first = !any_head;
    for &fid in funcs {
        if !first {
            out.push('\n');
        }
        first = false;
        out.push_str(&print_function(m, &m.funcs[fid]));
    }
    out
}
