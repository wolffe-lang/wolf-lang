//! Module summaries — the thin-LTO spine.
//!
//! A summary is everything the whole-program phase needs to reason
//! about a function WITHOUT loading its body: size, call edges, the
//! fact digest, and the body's content hash (D8). Summaries are cheap
//! to compute (one linear scan per function), cheap to hash, and
//! **frozen**: c12's resident compiler and the tooling track key on
//! this format, so the schema below changes only with a version bump.
//!
//! The format is documented for consumers in
//! `wolf_wir/summary-format.md` (as `text.md` documents the WIR
//! textual format); this module is its implementation.
//!
//! # The frozen schema (v3)
//!
//! The canonical serialization is line-oriented text — one function per
//! line, deterministic field order, no floats, no wall-clock, no
//! thread-order inputs. It is the hash input and the `--codegen-report`
//! surface at once (one format, one authority):
//!
//! ```text
//! summary-format 3
//! fn <name> home=<module> size=<insts> blocks=<n> flags=<EMTSRKA|-> \
//!    hash=<sha256> facts=<regions/noalias/ranges/deref/frozen> \
//!    ret=<lo..=hi|-> stores=[a<k>:<lo..=hi>,…] \
//!    hot=<-|u32> calls=[<callee>@<depth>/<sites>/<constargs>,…] \
//!    refs=[<referee>,…] impls=[]
//! ```
//!
//! v2 (`ceca1d1`) adds the interprocedural range half — `ret=` is the
//! function's provable return range (`-` = unbounded), `stores=` the
//! store-meet per visible local container allocation site (`a<k>` in
//! RPO discovery order; poisoned or store-free sites are absent).
//! Both are computed by `midend/interproc.rs` on the same bodies this
//! index describes. The bump invalidates every release cluster cache
//! key by construction (the version leads the key accumulator).
//!
//! v3 (`dde12aa`, #136) adds `refs=` — the module functions whose address
//! this function takes via `func.addr` (task-entry shims, `fc7fdec`
//! closure/fn-value entries, and every future `func.addr` construct
//! by construction). A reference is a REACHABILITY edge the call
//! graph cannot see: the release emitter resolves a `func.addr`
//! symbol only inside its own object, so the partitioner must keep
//! referee with referrer — unconditionally, where a call edge is
//! only an affinity preference. Kept apart from `calls` on purpose:
//! a reference has no call site, so it must not feed the import
//! ranking or the inline budget. The bump invalidates every release
//! cluster cache key by construction, same as v2's.
//!
//! Field vocabulary:
//! - `home` — the defining source module (`root` for the package root;
//!   `-` when the caller has no module map, e.g. a hand-built fixture).
//! - `size` — WIR instruction count over the reachable layout: the
//!   quantity every threshold in [`super::Thresholds`] is denominated
//!   in.
//! - `flags` — one letter per predicate, in this fixed order, `-` where
//!   absent: `E` exported (C membrane), `M` the program entry,
//!   `T` has effect-token parameters, `S` single-block body, `R`
//!   recursive (in a call-graph SCC with itself), `K` contains a task
//!   seam (`__wolf_rt_scope_*`/`__wolf_rt_proc_*` — the conc
//!   conservatism marker), `A` address-taken (`func.addr`).
//! - `hash` — the D8 content hash of the NORMALIZED body (equivalence
//!   up to local names only; see [`super::dedup::body_hash`]).
//! - `facts` — the D2 fact digest: counts per fact kind, in the fixed
//!   order region/noalias/range/deref/frozen.
//! - `hot` — the hotness hint. **The first format reserved this slot and `9f7bdfe` fills
//!   it; the format did not change to accommodate it, which is the
//!   whole point of having reserved it.** `-` means *unknown* (no
//!   profile, or a profile with no record for this body) and is the
//!   default in every build. A number is a **normalized 0..=1000
//!   hotness rank**: `1000 × this body's peak block count ÷ the
//!   hottest peak block count in the program`, integer arithmetic, ties
//!   included. It is deliberately relative and bounded rather than a
//!   raw count: the summary index is folded into the release cluster
//!   cache key, and a raw count would make the key depend on how long
//!   the training run happened to be. `hot=0` is *proven cold* (a
//!   record exists and the body never executed) and is real
//!   information; `hot=-` is *unknown* and must never be treated as
//!   cold — that is what keeps a stale profile from degrading a build
//!   below the no-profile one. See [`apply_profile`].
//! - `calls` — outgoing edges to MODULE functions (external `decl`
//!   callees, including every `__wolf_rt_*` seam, are not edges; they
//!   are opaque by construction). The three fields after `@` are the
//!   deepest loop depth any site sits at, the site count, and the
//!   constant-argument count — the exact inputs [`super::inline`]'s budget consults, so
//!   the import decision can be made from summaries alone.
//! - `refs` — v3 (`dde12aa`): outgoing `func.addr` REFERENCE edges to
//!   module functions, name-sorted and deduped. No depth/site/const
//!   payload: a reference is not a call site, so nothing here feeds
//!   the inline budget or the import ranking — it exists so the
//!   partitioner can keep the referee co-resident with its referrer
//!   (the release emitter's own-object subset rule for `func.addr`).
//! - `impls` — **RESERVED HEADROOM**. Per-trait
//!   possible-implementation sets, for the singleton-dyn
//!   devirtualization pass ruled POST-M2 backlog by report 10 (no T1
//!   kernel is dyn-bound). The field is emitted and parsed at v1 and is
//!   ALWAYS EMPTY; when the pass lands it fills in without a version
//!   bump, which is precisely why it is frozen now — c12/tooling can
//!   rely on the slot existing. Nothing in this sprint writes it, and
//!   no pass reads it.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use crate::ir::{Aux, FuncId, Function, Module};
use crate::ops::Opcode;

use super::analysis;
use super::dedup::body_hash;

/// The frozen summary format version. Bump ONLY with a schema change;
/// it is folded into every release-tier cache key, so a bump
/// invalidates cluster objects and nothing else.
pub const SUMMARY_FORMAT_VERSION: u32 = 3;

/// The home-module map: WIR function name → defining source module.
/// The mid-end has no notion of source modules (one `Module` holds the
/// whole package), so the driver supplies this; fixtures use
/// [`Homes::single`].
#[derive(Clone, Debug, Default)]
pub struct Homes {
    map: BTreeMap<String, String>,
}

impl Homes {
    /// Every function in one nameless module (the fixture/library
    /// shape): the module phase then optimizes the program as one unit.
    pub fn single() -> Homes {
        Homes::default()
    }

    /// Record `func`'s defining module.
    pub fn set(&mut self, func: impl Into<String>, home: impl Into<String>) {
        self.map.insert(func.into(), home.into());
    }

    /// The map the driver uses: a WIR function's home is the sema
    /// module owning the source file its spans point into. Synthetic
    /// functions (entry shims, hand-built fixtures) have no file and
    /// ride the root module — the same rule the `0a68e8c` per-module object
    /// split uses, so homes and objects never disagree.
    pub fn from_package(pkg: &wolf_sema::Package, m: &Module) -> Homes {
        let mut file_mod: HashMap<u32, usize> = HashMap::new();
        for (mi, md) in pkg.modules.iter().enumerate() {
            for &fi in &md.files {
                file_mod.insert(pkg.files[fi].raw.file.index() as u32, mi);
            }
        }
        let mut homes = Homes::default();
        for (_, f) in m.funcs.iter() {
            let mi = f
                .src_file
                .and_then(|fi| file_mod.get(&fi).copied())
                .unwrap_or(0);
            let dotted = pkg
                .modules
                .get(mi)
                .map(|md| md.dotted())
                .unwrap_or_default();
            homes.set(
                f.name.clone(),
                if dotted.is_empty() { "root" } else { &dotted },
            );
        }
        homes
    }

    /// The home of `func` — `"-"` when unmapped (synthetic functions
    /// and fixtures).
    pub fn home_of(&self, func: &str) -> &str {
        self.map.get(func).map(String::as_str).unwrap_or("-")
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }
}

/// The D2 fact digest — counts per kind, never the facts themselves.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FactDigest {
    pub region: u32,
    pub noalias: u32,
    pub range: u32,
    pub deref: u32,
    pub frozen: u32,
}

/// Per-function flags (the fixed `EMTSRKA` letter order).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Flags {
    pub exported: bool,
    pub entry: bool,
    pub token_params: bool,
    pub single_block: bool,
    pub recursive: bool,
    pub task_seam: bool,
    pub address_taken: bool,
}

impl Flags {
    fn render(&self) -> String {
        let bits = [
            (self.exported, 'E'),
            (self.entry, 'M'),
            (self.token_params, 'T'),
            (self.single_block, 'S'),
            (self.recursive, 'R'),
            (self.task_seam, 'K'),
            (self.address_taken, 'A'),
        ];
        bits.iter()
            .map(|&(on, c)| if on { c } else { '-' })
            .collect()
    }
}

/// One outgoing call edge, aggregated over its sites.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CallEdge {
    pub callee: String,
    /// Deepest loop depth any site of this edge sits at.
    pub depth: u32,
    pub sites: u32,
    /// Constant integer arguments at the deepest site (the inline
    /// budget's bonus input).
    pub const_args: u32,
}

/// RESERVED: a trait and the implementations a call site could
/// dispatch to. Always empty at v1 — see the module docs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TraitImpls {
    pub trait_name: String,
    pub impls: Vec<String>,
}

/// One function's summary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FuncSummary {
    pub name: String,
    pub home: String,
    pub size: u32,
    pub blocks: u32,
    pub flags: Flags,
    pub body_hash: String,
    pub facts: FactDigest,
    /// v2 (`ceca1d1`): the provable return range; `None` = unbounded.
    pub ret: Option<(i128, i128)>,
    /// v2 (`ceca1d1`): store-meet per local container allocation site.
    pub stores: Vec<(u32, (i128, i128))>,
    /// The `hot=` slot: `None` = unknown (no profile / no record),
    /// `Some(0..=1000)` = normalized hotness rank. See the module docs
    /// and [`apply_profile`].
    pub hotness: Option<u32>,
    pub calls: Vec<CallEdge>,
    /// v3 (`dde12aa`): `func.addr` reference edges — module functions whose
    /// address this body takes, name-sorted and deduped. Reachability
    /// for the partitioner, never a call site — see the module docs.
    pub refs: Vec<String>,
    /// RESERVED: always empty at v1.
    pub impls: Vec<TraitImpls>,
}

impl FuncSummary {
    /// This function's one canonical line.
    pub fn render(&self) -> String {
        let calls: Vec<String> = self
            .calls
            .iter()
            .map(|c| format!("{}@{}/{}/{}", c.callee, c.depth, c.sites, c.const_args))
            .collect();
        let impls: Vec<String> = self
            .impls
            .iter()
            .map(|t| format!("{}:{}", t.trait_name, t.impls.join("|")))
            .collect();
        let stores: Vec<String> = self
            .stores
            .iter()
            .map(|(k, (lo, hi))| format!("a{k}:{lo}..={hi}"))
            .collect();
        format!(
            "fn {} home={} size={} blocks={} flags={} hash={} facts={}/{}/{}/{}/{} ret={} \
             stores=[{}] hot={} calls=[{}] refs=[{}] impls=[{}]",
            self.name,
            self.home,
            self.size,
            self.blocks,
            self.flags.render(),
            self.body_hash,
            self.facts.region,
            self.facts.noalias,
            self.facts.range,
            self.facts.deref,
            self.facts.frozen,
            match self.ret {
                Some((lo, hi)) => format!("{lo}..={hi}"),
                None => "-".to_string(),
            },
            stores.join(","),
            match self.hotness {
                Some(h) => h.to_string(),
                None => "-".to_string(),
            },
            calls.join(","),
            self.refs.join(","),
            impls.join(",")
        )
    }
}

/// The whole program's summaries, in function-name order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProgramSummary {
    pub version: u32,
    pub funcs: Vec<FuncSummary>,
}

impl ProgramSummary {
    /// The canonical serialization (the frozen schema).
    pub fn render(&self) -> String {
        let mut out = format!("summary-format {}\n", self.version);
        for f in &self.funcs {
            out.push_str(&f.render());
            out.push('\n');
        }
        out
    }

    /// Content digest of the whole summary index.
    pub fn digest(&self) -> String {
        crate::hash::sha256_hex(self.render().as_bytes())
    }

    pub fn get(&self, name: &str) -> Option<&FuncSummary> {
        self.funcs
            .binary_search_by(|f| f.name.as_str().cmp(name))
            .ok()
            .map(|i| &self.funcs[i])
    }
}

/// The top of the normalized hotness scale (`hot=1000` is the hottest
/// body in the program). A rank, not a count — see the module docs.
pub const HOTNESS_SCALE: u32 = 1000;

/// Fill the reserved `hot=` slot from a `.wprof` (`9f7bdfe`), and score how
/// much of the profile applied.
///
/// Matching is by **content hash and nothing else** — a record applies
/// to a body iff it names that body's D8 hash. Consequences, all of
/// them intended:
///
/// - a record for a body this build does not contain is STALE: it is
///   dropped, silently as far as the summary is concerned and with one
///   counted summary line as far as the driver is concerned. It can
///   never be applied to the wrong body, because the only thing that
///   could match it is a body with the same hash, which is the same
///   body;
/// - a body with no record keeps `hot=-` (unknown), NOT `hot=0`. A
///   half-stale profile therefore leaves the un-matched half of the
///   program exactly as the no-profile build would have it, instead of
///   marking it cold and pessimizing it;
/// - a fully stale profile changes no field of the index, so the
///   summary digest, the cluster keys, and the emitted binary are
///   byte-identical to a no-profile build.
///
/// The scale is taken over the peak BLOCK count, not the entry count:
/// a function called once around a million-iteration loop is hot, and
/// entry counts say it is not.
pub fn apply_profile(
    s: &mut ProgramSummary,
    profile: &crate::profile::Profile,
) -> crate::profile::Coverage {
    let cov = crate::profile::coverage(profile, s.funcs.iter().map(|f| f.body_hash.as_str()));
    let peak = |f: &FuncSummary| profile.get(&f.body_hash).map(|r| r.peak());
    let top = s.funcs.iter().filter_map(peak).max().unwrap_or(0);
    for f in &mut s.funcs {
        let Some(p) = profile.get(&f.body_hash).map(|r| r.peak()) else {
            continue; // unknown stays unknown
        };
        f.hotness = Some(if top == 0 {
            0
        } else {
            // Integer, deterministic, saturating: no floats anywhere
            // near a value that rides a cache key.
            ((u128::from(p) * u128::from(HOTNESS_SCALE)) / u128::from(top)) as u32
        });
    }
    cov
}

/// Work done by module summarization's call-graph analysis.
#[derive(Clone, Debug, Default)]
pub struct SummaryWork {
    /// Graph visits performed while computing [`recursive_set`].
    pub recursion_steps: usize,
}

/// Summarize every function in `m` (target 4's module phase).
/// Deterministic: output is sorted by function name; every internal
/// traversal is over sorted or arena-index order.
pub fn summarize(m: &Module, homes: &Homes) -> ProgramSummary {
    summarize_counted(
        m,
        homes,
        &mut super::interproc::IprWork::default(),
        &mut SummaryWork::default(),
    )
}

/// [`summarize`], counting the interprocedural analysis it runs
/// (wolf-lang#1415), reusing cached body hashes for unchanged functions.
pub(crate) fn summarize_counted_with_hashes(
    m: &Module,
    homes: &Homes,
    work: &mut super::interproc::IprWork,
    summary_work: &mut SummaryWork,
    hashes: &mut HashMap<String, String>,
    verify_each: bool,
) -> ProgramSummary {
    summarize_with_hashes(
        m,
        homes,
        &super::interproc::analyze_counted(m, work),
        summary_work,
        hashes,
        verify_each,
    )
}

/// [`summarize`], counting the interprocedural analysis it runs
/// (wolf-lang#1415).
pub(crate) fn summarize_counted(
    m: &Module,
    homes: &Homes,
    work: &mut super::interproc::IprWork,
    summary_work: &mut SummaryWork,
) -> ProgramSummary {
    let mut hashes = HashMap::new();
    summarize_counted_with_hashes(m, homes, work, summary_work, &mut hashes, false)
}

/// [`summarize`] from an analysis of exactly this module state, so a
/// caller that also needs the analysis runs it once (wolf-lang#1415).
pub(crate) fn summarize_with_hashes(
    m: &Module,
    homes: &Homes,
    ipr: &super::interproc::Ipr,
    summary_work: &mut SummaryWork,
    hashes: &mut HashMap<String, String>,
    verify_each: bool,
) -> ProgramSummary {
    // v2 (`ceca1d1`): the interprocedural range half rides the same scan.
    let by_name: HashMap<&str, FuncId> = m
        .funcs
        .iter()
        .map(|(id, f)| (f.name.as_str(), id))
        .collect();
    // Address-taken is a module-wide property: any `func.addr` naming
    // the function anywhere (task entries are the live case).
    let mut address_taken: BTreeSet<&str> = BTreeSet::new();
    for (_, f) in m.funcs.iter() {
        for &b in &f.layout {
            for &inst in &f.blocks[b].insts {
                if f.insts[inst].op == Opcode::FuncAddr
                    && let Aux::Callee(ef) = f.insts[inst].aux
                {
                    address_taken.insert(f.ext_funcs[ef].name.as_str());
                }
            }
        }
    }
    // `de9b737`: a vtable slot is address-taken the same way — the shim's
    // address escapes into module data, so its identity is pinned
    // (dedup) and it never inlines away.
    for d in &m.data {
        for fname in &d.funcs {
            address_taken.insert(fname.as_str());
        }
    }
    let recursive = recursive_set(m, &by_name, &mut summary_work.recursion_steps);
    let mut funcs: Vec<FuncSummary> = m
        .funcs
        .iter()
        .map(|(id, f)| {
            let hash = if let Some(cached) = hashes.get(&f.name) {
                if verify_each {
                    assert_eq!(
                        cached.as_str(),
                        body_hash(m, f).as_str(),
                        "cached body hash stale for `{}`",
                        f.name
                    );
                }
                cached.clone()
            } else {
                let h = body_hash(m, f);
                hashes.insert(f.name.clone(), h.clone());
                h
            };
            one(
                m,
                id,
                f,
                homes,
                &by_name,
                &address_taken,
                &recursive,
                ipr,
                hash,
            )
        })
        .collect();
    funcs.sort_by(|a, b| a.name.cmp(&b.name));
    ProgramSummary {
        version: SUMMARY_FORMAT_VERSION,
        funcs,
    }
}

#[allow(clippy::too_many_arguments)]
fn one(
    m: &Module,
    id: FuncId,
    f: &Function,
    homes: &Homes,
    by_name: &HashMap<&str, FuncId>,
    address_taken: &BTreeSet<&str>,
    recursive: &[bool],
    ipr: &super::interproc::Ipr,
    hash: String,
) -> FuncSummary {
    let single_no_loop = f.layout.len() == 1 && f.blocks.len() == 1 && {
        let entry = f.layout[0];
        let (n, succs) = crate::print::block_succs(f, entry);
        !(0..n).any(|i| succs[i] == entry)
    };
    let (rpo, loops_opt): (Vec<crate::ir::Block>, Option<analysis::Loops>) = if single_no_loop {
        (vec![f.layout[0]], None)
    } else {
        let cfg = analysis::cfg(f);
        if cfg.has_back_edge() {
            let doms = analysis::dominators(&cfg);
            let loops = analysis::loops(f, &cfg, &doms);
            (cfg.rpo, Some(loops))
        } else {
            (cfg.rpo, None)
        }
    };
    let mut size = 0u32;
    let mut facts = FactDigest::default();
    let mut task_seam = false;
    // Edges keyed by callee name; `depth` takes the max, `const_args`
    // the count at the deepest site (ties: the first in RPO).
    let mut edges: BTreeMap<String, CallEdge> = BTreeMap::new();
    // v3 (`dde12aa`): `func.addr` reference edges, deduped and name-sorted
    // by the set itself.
    let mut refs: BTreeSet<String> = BTreeSet::new();
    for &b in &rpo {
        let depth = loops_opt.as_ref().map_or(0, |l| l.depth(b));
        for &inst in &f.blocks[b].insts {
            size += 1;
            // `de9b737`: a `data.addr` of a vtable is an edge to every slot
            // shim — the table is emitted in the object that uses it,
            // and its slots relocate against functions that must be
            // co-resident (`func.addr`'s own subset rule). Without
            // these edges the partitioner separates shim from table
            // and the release tier refuses a program the debug tier
            // runs.
            if f.insts[inst].op == Opcode::DataAddr
                && let Aux::Data(di) = f.insts[inst].aux
            {
                if let Some(d) = m.data.get(di as usize) {
                    for fname in &d.funcs {
                        if !by_name.contains_key(fname.as_str()) {
                            continue;
                        }
                        let e = edges.entry(fname.clone()).or_insert_with(|| CallEdge {
                            callee: fname.clone(),
                            depth: 0,
                            sites: 0,
                            const_args: 0,
                        });
                        e.sites += 1;
                        if depth >= e.depth {
                            e.depth = depth;
                        }
                    }
                }
                continue;
            }
            // `dde12aa` (#136): a `func.addr` naming a module function is a
            // REFERENCE edge — the task-entry / closure-entry shape.
            // The release emitter resolves the symbol only inside its
            // own object, so the partitioner must see this edge or it
            // separates shim from spawner and the release tier refuses
            // a program the debug tier runs (the issue's asymmetry).
            // Never folded into `calls`: there is no call site here,
            // so nothing for the import ranking or inline budget.
            if f.insts[inst].op == Opcode::FuncAddr {
                if let Aux::Callee(ef) = f.insts[inst].aux {
                    let name = &f.ext_funcs[ef].name;
                    if by_name.contains_key(name.as_str()) {
                        refs.insert(name.clone());
                    }
                }
                continue;
            }
            if f.insts[inst].op != Opcode::Call {
                continue;
            }
            let Aux::Callee(ef) = f.insts[inst].aux else {
                continue;
            };
            let name = &f.ext_funcs[ef].name;
            if is_task_seam(name) {
                task_seam = true;
            }
            if !by_name.contains_key(name.as_str()) {
                continue; // external decl: opaque, never an edge
            }
            let const_args = f
                .vpool
                .iter(f.insts[inst].args)
                .filter(|&a| analysis::const_int(f, a).is_some())
                .count() as u32;
            let e = edges.entry(name.clone()).or_insert_with(|| CallEdge {
                callee: name.clone(),
                depth: 0,
                sites: 0,
                const_args: 0,
            });
            e.sites += 1;
            if depth >= e.depth {
                e.depth = depth;
                e.const_args = const_args;
            }
        }
    }
    for fd in f.facts.values() {
        use crate::facts::FactKind;
        match fd.kind {
            FactKind::Region(..) => facts.region += 1,
            FactKind::Noalias(..) => facts.noalias += 1,
            FactKind::Range(..) => facts.range += 1,
            FactKind::Deref(..) => facts.deref += 1,
            FactKind::Frozen(..) => facts.frozen += 1,
        }
    }
    let token_params = f
        .entry()
        .map(|e| {
            f.block_params(e)
                .iter()
                .any(|&p| m.types.is_token(f.value_ty(p)))
        })
        .unwrap_or(false);
    FuncSummary {
        name: f.name.clone(),
        home: homes.home_of(&f.name).to_string(),
        size,
        blocks: rpo.len() as u32,
        flags: Flags {
            exported: f.export,
            entry: f.name == "main",
            token_params,
            single_block: f.layout.len() == 1,
            recursive: recursive[crate::entity::EntityRef::index(id)],
            task_seam,
            address_taken: address_taken.contains(f.name.as_str()),
        },
        body_hash: hash,
        facts,
        ret: ipr.rets.get(&f.name).copied().flatten(),
        stores: ipr
            .stores
            .get(&f.name)
            .map(|st| st.iter().map(|(&k, &r)| (k, r)).collect())
            .unwrap_or_default(),
        hotness: None,
        calls: edges.into_values().collect(),
        refs: refs.into_iter().collect(),
        impls: Vec::new(),
    }
}

/// A conc seam: the runtime entry points that create, spawn into, or
/// join a structured scope or proc. A callee carrying one is never
/// imported across a cluster boundary (the `c055bf8` conc conservatism,
/// restated at the whole-program layer).
pub(crate) fn is_task_seam(name: &str) -> bool {
    name.starts_with("__wolf_rt_scope_")
        || name.starts_with("__wolf_rt_proc_")
        || name.starts_with("__wolf_rt_task_")
        || name.starts_with("__wolf_rt_chan_")
        || name.starts_with("__wolf_rt_select_")
}

/// Functions that can reach themselves through module `Aux::Callee`
/// edges — direct self-edges and every SCC of size >= 2 alike (the
/// inliner refuses them, so the import decision must not offer them
/// either).
///
/// Iterative Tarjan's SCC over dense function indices: O(|V| + |E|).
fn recursive_set(m: &Module, by_name: &HashMap<&str, FuncId>, steps: &mut usize) -> Vec<bool> {
    use crate::entity::EntityRef;
    let n = m.funcs.len();
    let mut succ: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut out = vec![false; n];
    let mut mark = vec![u32::MAX; n];
    for (id, f) in m.funcs.iter() {
        let u = id.index();
        let stamp = id.as_u32();
        let edges = &mut succ[u];
        for &b in &f.layout {
            for &inst in &f.blocks[b].insts {
                if let Aux::Callee(ef) = f.insts[inst].aux
                    && let Some(&cid) = by_name.get(f.ext_funcs[ef].name.as_str())
                {
                    let v = cid.index();
                    if v == u {
                        out[u] = true;
                    }
                    if mark[v] != stamp {
                        mark[v] = stamp;
                        edges.push(v);
                    }
                }
            }
        }
    }
    let mut index = vec![usize::MAX; n];
    let mut low = vec![0usize; n];
    let mut on = vec![false; n];
    let mut stack: Vec<usize> = Vec::new();
    let mut walk: Vec<(usize, usize)> = Vec::new();
    let mut next = 0usize;
    for root in 0..n {
        if index[root] != usize::MAX {
            continue;
        }
        *steps += 1;
        index[root] = next;
        low[root] = next;
        next += 1;
        stack.push(root);
        on[root] = true;
        walk.push((root, 0));
        while let Some(&(v, pos)) = walk.last() {
            if pos < succ[v].len() {
                let w = succ[v][pos];
                walk.last_mut().expect("nonempty").1 += 1;
                *steps += 1;
                if index[w] == usize::MAX {
                    index[w] = next;
                    low[w] = next;
                    next += 1;
                    stack.push(w);
                    on[w] = true;
                    walk.push((w, 0));
                } else if on[w] {
                    low[v] = low[v].min(index[w]);
                }
                continue;
            }
            walk.pop();
            if let Some(&(parent, _)) = walk.last() {
                low[parent] = low[parent].min(low[v]);
            }
            if low[v] == index[v] {
                let pos = stack
                    .iter()
                    .rposition(|&w| w == v)
                    .expect("SCC root on stack");
                let members = &stack[pos..];
                let multi = members.len() > 1;
                for &w in members {
                    on[w] = false;
                    if multi {
                        out[w] = true;
                    }
                }
                stack.truncate(pos);
            }
        }
    }
    out
}
