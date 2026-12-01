//! Codegen clusters and the import decision (s43 target 4) — wolf's
//! codegen-units analog, chosen by the compiler and invisible to
//! users.
//!
//! # Clustering
//!
//! The deduped call graph is partitioned into clusters that lower and
//! link in parallel. One constraint, then two forces, in this order:
//!
//! 0. **Reference co-residency (s117, #136)** — a `func.addr` referee
//!    (task-entry shim, s105 closure entry) is fused with its referrer
//!    unconditionally, before affinity and exempt from the target-size
//!    cap. This is correctness, not preference: the release emitter
//!    resolves `func.addr` only inside its own object, and the debug
//!    tier accepts every program the partition could otherwise break.
//! 1. **Affinity** — hot caller/callee pairs belong together, so no
//!    inlining win is lost to the partition in the first place.
//!    Agglomeration walks call edges by descending weight
//!    ([`edge_weight`]) and fuses their groups while the fused group
//!    stays under the target size. This is the min-cut-flavored half:
//!    the heaviest edges are the ones the partition must not cut.
//!
//!    Without a profile the weight is the static estimate
//!    `sites × (1 + loop depth)`. With one (s45), an edge into a body
//!    the profile says is hot is multiplied by
//!    `Thresholds::cluster_hot_boost` — "hot" being the reserved
//!    `hot=` slot the summary now carries. An edge whose callee the
//!    profile does not name is left at its static weight, so a stale
//!    or partial profile can only ADD information to the partition,
//!    never subtract it, and an entirely unprofiled build partitions
//!    exactly as it did before s45.
//!
//!    **A hot cycle stays whole (wolf-lang#1238).** Before affinity, a
//!    call-graph cycle of at most `Thresholds::cluster_cycle_max` WIR is
//!    fused into one group past the target, as refs are, and so are the
//!    small callees it reaches that only one unit's inliner can take
//!    (refused for import by [`importable`], at most `import_max`),
//!    transitively. clang inlines only within a unit, so a cycle cut by
//!    the target left its helpers' shape to the placement below.
//! 2. **Placement** — groups are then placed, largest first, each into
//!    the first cluster in its OWN order (SHA-256 of the group's least
//!    function name and the cluster index) whose load stays within
//!    `Thresholds::cluster_slack_pct` of the ideal, and into the
//!    lightest cluster only when none does. Summed WIR size stays even
//!    within the slack, and one group's change moves only the groups that
//!    compete with it for a cluster: an unrelated edit no longer
//!    reshuffles every placement after it (wolf-lang#1238), which the
//!    lightest-bin packing before it did.
//!
//! # Determinism (D4)
//!
//! Cluster assignment is a pure function of the deduped graph. Every
//! ordering is explicit and content-derived: edges by
//! `(−weight, caller, callee)`, cycles by their least member's name,
//! groups by `(−size, content hash, name)`, each group's clusters by the
//! hash of its name and their index, the fallback by `(load, index)`. No wall clock, no thread order, no
//! core count, no hash-map iteration order anywhere. Budgets are
//! iteration/count-fixed. Two clean builds of one commit therefore
//! produce identical clusters — and identical objects.
//!
//! # The import decision (thin-LTO import semantics)
//!
//! A call whose callee lives in another cluster cannot be inlined
//! without the body — so the body is IMPORTED into the caller's
//! cluster: made visible to [`super::inline`], which then applies the
//! ordinary s42 budget to it. Import candidacy is decided from
//! SUMMARIES ALONE (no bodies loaded), under a per-cluster
//! count-fixed budget.
//!
//! Refused by construction, whatever the budget says:
//! - **recursive** callees (the inliner refuses them anyway),
//! - **multi-block callees with effect-token parameters** (the s42 v0
//!   restriction: the final token version per chain must be
//!   syntactically evident),
//! - **task-seam carriers** (`__wolf_rt_scope_*`/`_proc_*`/`_task_*`/
//!   `_chan_*`/`_select_*`): the s42 conc conservatism restated at the
//!   whole-program layer. A spawn edge is a call and calls are opaque;
//!   refusing the IMPORT keeps that reasoning inside one cluster
//!   instead of asking it to hold across a partition it cannot see.
//!
//! Every knob here lives in the mid-end's ONE tunable table
//! ([`Thresholds`], s42 amendment 4) — `cluster_target_size`,
//! `cluster_max`, `import_max`, `import_budget` — never as scattered
//! constants.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use super::Thresholds;
use super::summary::{FuncSummary, ProgramSummary};

/// One codegen cluster: the functions that lower into one object,
/// plus the bodies imported into it for cross-cluster inlining.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cluster {
    /// `c00`, `c01`, … — the object's cache-friendly name.
    pub name: String,
    /// Member function names, sorted.
    pub members: Vec<String>,
    /// Imported (not owned) function names, sorted — inlining
    /// candidates from other clusters.
    pub imports: Vec<String>,
    /// Summed member WIR size.
    pub size: u32,
    /// Content key: the members' and imports' body hashes. This is
    /// what the driver's cluster-object cache keys on.
    pub key: String,
}

/// Partition `summary`'s call graph. See the module docs for the
/// algorithm and its determinism argument.
pub fn partition(summary: &ProgramSummary, th: &Thresholds) -> Vec<Cluster> {
    let n = summary.funcs.len();
    if n == 0 {
        return Vec::new();
    }
    let idx: BTreeMap<&str, usize> = summary
        .funcs
        .iter()
        .enumerate()
        .map(|(i, f)| (f.name.as_str(), i))
        .collect();
    let size: Vec<u32> = summary.funcs.iter().map(|f| f.size).collect();
    let total: u64 = size.iter().map(|&s| s as u64).sum();
    let target = th.cluster_target_size.max(1) as u64;
    let want = total.div_ceil(target) as usize;
    let clusters = want.clamp(1, th.cluster_max.max(1)).min(n);
    if clusters == 1 {
        let members: Vec<String> = summary.funcs.iter().map(|f| f.name.clone()).collect();
        return vec![finish("c00", members, Vec::new(), summary)];
    }
    // ---- 0. reference co-residency (s117, #136) -----------------------
    //
    // A `func.addr` referee must land in its referrer's object: the
    // release emitter resolves the symbol only inside its own subset,
    // so separating them turns a running program into a refusal (task
    // shims, s105 closure entries — any `func.addr` construct, by
    // construction). These are CORRECTNESS edges, fused before
    // affinity and WITHOUT the target-size cap: co-residency is
    // required, not preferred, and a group the cap would have refused
    // is exactly the shape that was broken (a spawner already over
    // `cluster_target_size` still owns its shim). Deterministic: the
    // summary is name-sorted and each `refs` list is name-sorted.
    let mut uf: Vec<usize> = (0..n).collect();
    let mut group_size: Vec<u32> = size.clone();
    for (i, f) in summary.funcs.iter().enumerate() {
        for r in &f.refs {
            let Some(&j) = idx.get(r.as_str()) else {
                continue;
            };
            let (ri, rj) = (find(&mut uf, i), find(&mut uf, j));
            if ri == rj {
                continue;
            }
            let (keep, gone) = if ri < rj { (ri, rj) } else { (rj, ri) };
            uf[gone] = keep;
            group_size[keep] += group_size[gone];
            group_size[gone] = 0;
        }
    }
    // ---- 0.5 hot cycles (wolf-lang#1238) -----------------------------
    //
    // A cycle within `cluster_cycle_max` is fused whole, past the target
    // size, and pulls in the small callees only one unit can inline. Each
    // pulled callee's own such callees follow. A callee already in a kept
    // cycle stays there (cycles in their least member's name order).
    let mut kept: Vec<Vec<usize>> = sccs(summary, &idx)
        .into_iter()
        .filter(|c| c.iter().map(|&i| size[i] as u64).sum::<u64>() <= th.cluster_cycle_max as u64)
        .collect();
    kept.sort_by(|a, b| summary.funcs[a[0]].name.cmp(&summary.funcs[b[0]].name));
    let mut pinned: BTreeSet<usize> = BTreeSet::new();
    for c in &kept {
        for &j in &c[1..] {
            union(&mut uf, &mut group_size, c[0], j);
        }
        pinned.insert(find(&mut uf, c[0]));
    }
    for c in &kept {
        let mut work: VecDeque<usize> = c.iter().copied().collect();
        while let Some(i) = work.pop_front() {
            for e in &summary.funcs[i].calls {
                let Some(&j) = idx.get(e.callee.as_str()) else {
                    continue;
                };
                let rj = find(&mut uf, j);
                if pinned.contains(&rj) {
                    continue;
                }
                let f = &summary.funcs[j];
                if f.size <= th.import_max && !importable(f, th) && group_size[rj] <= th.import_max
                {
                    union(&mut uf, &mut group_size, c[0], j);
                    pinned.insert(find(&mut uf, c[0]));
                    work.push_back(j);
                }
            }
        }
    }
    // ---- 1. affinity agglomeration ------------------------------------
    let mut edges: Vec<(u32, usize, usize)> = Vec::new();
    for (i, f) in summary.funcs.iter().enumerate() {
        for c in &f.calls {
            if let Some(&j) = idx.get(c.callee.as_str())
                && i != j
            {
                edges.push((edge_weight(c, summary.funcs[j].hotness, th), i, j));
            }
        }
    }
    // Descending weight; ties by caller then callee NAME (the summary
    // is name-sorted, so index order is name order).
    edges.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));
    for (_, i, j) in edges {
        let (ri, rj) = (find(&mut uf, i), find(&mut uf, j));
        if ri == rj {
            continue;
        }
        if group_size[ri] + group_size[rj] > th.cluster_target_size {
            continue; // cutting here keeps the partition balanced
        }
        let (keep, gone) = if ri < rj { (ri, rj) } else { (rj, ri) };
        uf[gone] = keep;
        group_size[keep] += group_size[gone];
        group_size[gone] = 0;
    }
    // ---- 2. placement --------------------------------------------------
    let mut groups: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for i in 0..n {
        let r = find(&mut uf, i);
        groups.entry(r).or_default().push(i);
    }
    // Descending group size; ties by the group's smallest body hash,
    // then its smallest name — content, never arena order.
    let mut order: Vec<(u32, &str, &str, Vec<usize>)> = groups
        .into_values()
        .map(|g| {
            let sz: u32 = g.iter().map(|&i| size[i]).sum();
            let hash = g
                .iter()
                .map(|&i| summary.funcs[i].body_hash.as_str())
                .min()
                .unwrap_or("");
            let name = g
                .iter()
                .map(|&i| summary.funcs[i].name.as_str())
                .min()
                .unwrap_or("");
            (sz, hash, name, g)
        })
        .collect();
    order.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(b.1)).then(a.2.cmp(b.2)));
    let mut bins: Vec<(u32, Vec<usize>)> = vec![(0, Vec::new()); clusters];
    // Within the slack: 100 × (load + size) × clusters ≤ (100 + slack) ×
    // total, in integers.
    let within = |load: u32, sz: u32| {
        100 * (load as u64 + sz as u64) * clusters as u64
            <= (100 + th.cluster_slack_pct as u64) * total
    };
    for (sz, _, name, g) in order {
        let mut pref: Vec<(String, usize)> = (0..clusters)
            .map(|k| (crate::hash::sha256_hex(format!("{name}/{k}").as_bytes()), k))
            .collect();
        pref.sort();
        let bi = pref
            .iter()
            .map(|&(_, k)| k)
            .find(|&k| within(bins[k].0, sz))
            .unwrap_or_else(|| {
                bins.iter()
                    .enumerate()
                    .min_by_key(|(i, (load, _))| (*load, *i))
                    .map(|(i, _)| i)
                    .expect("at least one bin")
            });
        bins[bi].0 += sz;
        bins[bi].1.extend(g);
    }
    bins.into_iter()
        .enumerate()
        .map(|(i, (_, members))| {
            let mut names: Vec<String> = members
                .into_iter()
                .map(|j| summary.funcs[j].name.clone())
                .collect();
            names.sort();
            finish(&format!("c{i:02}"), names, Vec::new(), summary)
        })
        .filter(|c| !c.members.is_empty())
        .collect()
}

/// One call edge's partition weight. `callee_hot` is the callee's
/// `hot=` slot: `None` (unknown, the default and the no-profile case)
/// leaves the static estimate untouched.
///
/// Saturating throughout: weights only order edges, so a saturated one
/// is still "as heavy as anything gets", and no workload length can
/// make the partition wrap.
fn edge_weight(c: &super::summary::CallEdge, callee_hot: Option<u32>, th: &Thresholds) -> u32 {
    let base = c.sites.saturating_mul(1 + c.depth);
    match callee_hot {
        Some(h) if h >= th.hot_rank => base.saturating_mul(th.cluster_hot_boost.max(1)),
        _ => base,
    }
}

/// Fuse the groups of `a` and `b`, keeping the smaller root (the refs and
/// affinity steps' rule).
fn union(uf: &mut [usize], group_size: &mut [u32], a: usize, b: usize) {
    let (ra, rb) = (find(uf, a), find(uf, b));
    if ra == rb {
        return;
    }
    let (keep, gone) = if ra < rb { (ra, rb) } else { (rb, ra) };
    uf[gone] = keep;
    group_size[keep] += group_size[gone];
    group_size[gone] = 0;
}

/// The call graph's cycles of more than one function, each as sorted
/// indices. Iterative Tarjan over the summary's call edges, nodes in index
/// (name) order and edges in callee-name order, so the answer is a pure
/// function of the summary.
fn sccs(summary: &ProgramSummary, idx: &BTreeMap<&str, usize>) -> Vec<Vec<usize>> {
    let n = summary.funcs.len();
    let adj: Vec<Vec<usize>> = summary
        .funcs
        .iter()
        .map(|f| {
            f.calls
                .iter()
                .filter_map(|c| idx.get(c.callee.as_str()).copied())
                .collect()
        })
        .collect();
    let mut index = vec![usize::MAX; n];
    let mut low = vec![0usize; n];
    let mut on = vec![false; n];
    let mut stack: Vec<usize> = Vec::new();
    let mut out = Vec::new();
    let mut next = 0usize;
    for root in 0..n {
        if index[root] != usize::MAX {
            continue;
        }
        // (node, position in its adjacency list)
        let mut walk: Vec<(usize, usize)> = vec![(root, 0)];
        index[root] = next;
        low[root] = next;
        next += 1;
        stack.push(root);
        on[root] = true;
        while let Some(&(v, pos)) = walk.last() {
            if pos < adj[v].len() {
                let w = adj[v][pos];
                if let Some(top) = walk.last_mut() {
                    top.1 += 1;
                }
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
                let mut comp = Vec::new();
                while let Some(w) = stack.pop() {
                    on[w] = false;
                    comp.push(w);
                    if w == v {
                        break;
                    }
                }
                if comp.len() > 1 {
                    comp.sort_unstable();
                    out.push(comp);
                }
            }
        }
    }
    out
}

fn find(uf: &mut [usize], mut x: usize) -> usize {
    while uf[x] != x {
        uf[x] = uf[uf[x]];
        x = uf[x];
    }
    x
}

/// Fill in a cluster's derived fields (size and content key).
fn finish(name: &str, members: Vec<String>, imports: Vec<String>, s: &ProgramSummary) -> Cluster {
    let size = members
        .iter()
        .filter_map(|m| s.get(m))
        .map(|f| f.size)
        .sum();
    let mut acc = format!("summary-format {}\ncluster {name}\n", s.version);
    for m in &members {
        acc.push_str(&format!(
            "member {m} {}\n",
            s.get(m).map(|f| f.body_hash.as_str()).unwrap_or("?")
        ));
    }
    for i in &imports {
        acc.push_str(&format!(
            "import {i} {}\n",
            s.get(i).map(|f| f.body_hash.as_str()).unwrap_or("?")
        ));
    }
    Cluster {
        name: name.to_string(),
        members,
        imports,
        size,
        key: crate::hash::sha256_hex(acc.as_bytes()),
    }
}

/// Recompute every cluster's derived fields against a fresh summary
/// (bodies change under cross-cluster inlining; the cache key must
/// name what the backend will actually see).
pub fn rekey(clusters: &[Cluster], s: &ProgramSummary) -> Vec<Cluster> {
    clusters
        .iter()
        .map(|c| {
            let members: Vec<String> = c
                .members
                .iter()
                .filter(|m| s.get(m).is_some())
                .cloned()
                .collect();
            let imports: Vec<String> = c
                .imports
                .iter()
                .filter(|i| s.get(i).is_some())
                .cloned()
                .collect();
            finish(&c.name, members, imports, s)
        })
        .collect()
}

/// Decide the cross-cluster imports for every cluster, from summaries
/// alone. Returns the clusters with `imports` filled in.
pub fn decide_imports(clusters: &[Cluster], s: &ProgramSummary, th: &Thresholds) -> Vec<Cluster> {
    // name → owning cluster index.
    let mut owner: BTreeMap<&str, usize> = BTreeMap::new();
    for (i, c) in clusters.iter().enumerate() {
        for m in &c.members {
            owner.insert(m.as_str(), i);
        }
    }
    clusters
        .iter()
        .enumerate()
        .map(|(ci, c)| {
            // Candidate imports: (benefit, callee) over every member's
            // cross-cluster call edge.
            let mut cand: BTreeMap<&str, u32> = BTreeMap::new();
            for m in &c.members {
                let Some(f) = s.get(m) else { continue };
                for e in &f.calls {
                    if owner.get(e.callee.as_str()).copied() == Some(ci) {
                        continue; // same cluster: ordinary inlining
                    }
                    let Some(callee) = s.get(&e.callee) else {
                        continue;
                    };
                    if !importable(callee, th) {
                        continue;
                    }
                    // Same weight the partition used, so the import
                    // ranking and the partition agree about what "hot"
                    // means instead of each having its own opinion.
                    *cand.entry(callee.name.as_str()).or_insert(0) +=
                        edge_weight(e, callee.hotness, th);
                }
            }
            // Highest benefit first; ties by name. Spend the budget.
            let mut ranked: Vec<(u32, &str)> = cand.into_iter().map(|(n, b)| (b, n)).collect();
            ranked.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(b.1)));
            let mut spent = 0u32;
            let mut imports: Vec<String> = Vec::new();
            for (_, name) in ranked {
                let sz = s.get(name).map(|f| f.size).unwrap_or(0);
                if spent + sz > th.import_budget {
                    continue;
                }
                spent += sz;
                imports.push(name.to_string());
            }
            imports.sort();
            finish(&c.name, c.members.clone(), imports, s)
        })
        .collect()
}

/// Import candidacy, from the summary alone (see the module docs).
fn importable(f: &FuncSummary, th: &Thresholds) -> bool {
    if f.flags.recursive || f.flags.task_seam {
        return false;
    }
    // The inliner's own rule for a multi-block body that takes effect
    // tokens (wolf-lang#978): only at or under its cap.
    if f.flags.token_params && !f.flags.single_block && f.size > th.inline_token_blocks_max {
        return false;
    }
    // The inliner's own hard cap still applies at the site; importing a
    // body it could never accept is pure compile-time waste.
    f.size <= th.import_max.min(th.inline_single_use.max(th.inline_max))
}

/// The names visible to `c`'s inliner: its members plus its imports.
pub(crate) fn visible(c: &Cluster) -> BTreeSet<String> {
    c.members.iter().chain(c.imports.iter()).cloned().collect()
}
