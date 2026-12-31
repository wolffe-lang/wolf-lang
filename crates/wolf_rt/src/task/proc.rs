//! Procs and supervision (`b918bad`) — Armstrong's model without the copy
//! tax (report 03 §"Wolf's answer").
//!
//! # The model
//!
//! A proc is a **failure domain**: an unforgeable generational id, a
//! name, a root task scope, an owned region set, and its mailbox
//! channels (`[conc.proc.1]`). Procs interact by message only — the
//! id is opaque, no memory handle crosses this API, so the post-v1
//! OS-process backend fits behind the same surface (03 Q1; the COPL
//! checklist, Armstrong thesis ~L956–976). The registry and the
//! region-ledger hooks are lazily initialized on the first proc spawn:
//! a program that never spawns a proc links none of this (pay-for-what-you-use — the
//! driver's `--gc-sections` test bans the `__wolf_rt_proc_*` symbols
//! from no-proc binaries).
//!
//! A proc is one task tree and no other task: its exit sequence runs on
//! the thread whose task was the tree's last to finish, from that
//! task's `child_done`, once the scope's lock is released
//! (wolf-lang#1249). Through 0.2.42 a second task per proc, its reaper,
//! waited out the tree in a blocking join and ran the sequence.
//!
//! # Exit reasons and the two teardown laws
//!
//! `[conc.proc.exit]`'s closed set — `normal(value) | error(value) |
//! killed | cancelled` — is [`ProcExit`]. Reasons are VALUES,
//! delivered to monitors over ordinary `f0da6e6` channels, so
//! `[conc.mm.hb.proc]`'s edge rides the channel's own send↔recv
//! synchronization. A trapped/panicked proc task becomes
//! `error(value)` with the reserved [`TRAP_ERROR_TAG`] — a proc's
//! trap is an exit reason, never process death (unless the root
//! domain: `[conc.proc.root]`).
//!
//! The two teardown laws, side by side (the signature distinction,
//! litmus-pinned by `corpus/conc/proc_kill_defers.lu` /
//! `proc_cancel_defers.lu`):
//!
//! - **Kill** (`[conc.proc.kill]`, in order): (1) the task tree is
//!   cancelled *without running further user code* — blocking points
//!   raise the [`pool::KilledToken`] teardown instead of returning a
//!   value, so pending `defer`/`errdefer` DO NOT run; (2) external
//!   frames are waited out or fenced (`[conc.ffi.kill]` — v0 has no
//!   FFI inside procs, so this step is vacuous and documented);
//!   (3) the region ledger bulk-frees; (4) exit reasons deliver.
//! - **Cancel** (`[conc.proc.cancel]`): cooperative delivery at
//!   `[conc.cancel.points]`; blocking points return the cancellation
//!   VALUE and ordinary returns run the defers
//!   (`[conc.cancel.defer]`). A proc that completes its value despite
//!   cancellation keeps `normal(value)`.
//!
//! On the crash/normal path the order is deliver-then-free (sprint
//! Target 5: monitors never observe a freed region's data — reasons
//! are values and cross-proc data was moved or frozen); on the
//! kill path the order is free-then-deliver, exactly
//! `[conc.proc.kill]`'s (3)-(4).
//!
//! # Region ownership & the ledger (Target 2)
//!
//! Every region created inside a proc is owned by it: the region
//! entry points report create/free through the fn-pointer seam in
//! native.rs (installed here, at registry init), and ownership moves
//! at the transfer seams — `__wolf_rt_region_transfer` (send side)
//! detaches from the donor, [`__wolf_rt_region_adopt`] (recv side,
//! frozen ahead of codegen consumption) attaches to the receiver.
//! Bulk-free on exit walks the ledger, not the objects (Tier-1
//! wholesale free). Frozen `imm` data never enters the ledger —
//! freezing is `c055bf8`'s shared tier; the v0 ledger tracks region arenas
//! only.
//!
//! # link / monitor / supervision (Targets 4–5)
//!
//! `link(a, b)` couples fates symmetrically and idempotently per pair
//! (`[conc.proc.link.pair]`); an abnormal exit (`error`/`killed`)
//! delivers a kill to the partner, unless the partner traps exits
//! ([`set_trap_exit`]) — then the reason arrives as an ordinary
//! message. `monitor(p)` returns a channel that delivers the exit
//! reason as a value — asymmetric observation, observer outlives
//! observed (late monitors on an exited proc get the recorded reason
//! immediately). The **root supervisor's domain is the process**
//! (`[conc.proc.root]`): linking to [`ROOT_DOMAIN`]
//! couples a proc to it. An abnormal link death requests the killed-proc
//! sequence for every live proc, then terminates with [`ROOT_DEATH_EXIT`]
//! when teardown drains or the one grace period expires. Supervision *strategies* are library code
//! over these two primitives (Armstrong's posture): the minimal
//! restart-capable [`supervise`] loop ships here (restart, N-in-window
//! give-up, escalate by returning [`Supervised::GaveUp`] to the
//! caller — one level up, ultimately the root supervisor); richer
//! strategy trees are `dae8ea0` stdlib. Flat beats deep (AXD301).
//!
//! # Handlers: atomic and non-blocking (Target 3)
//!
//! Mailboxes are ordinary `f0da6e6` channels and a proc's receive loop is
//! `select` — no selective receive, ever (03 Q3). A handler runs to
//! completion without interleaving on proc state and may not block:
//! statically the checker's job (c05), dynamically a debug-assert at
//! every runtime-owned blocking point (`pool::blocking` checks
//! [`in_handler`] — defense in depth). Long work is spawned onto the
//! proc's scope; its completion is another message.
//!
//! # Codegen/sema seams (honest refusals)
//!
//! The `__wolf_rt_proc_*` C surface below is frozen ahead of
//! consumption (the s28/s32/`f0da6e6` pattern). Nothing emits calls to it
//! yet: typecheck still refuses every concurrency construct with the
//! "concurrency typing (c05)" NotYet (spawn-with-closure gates
//! frontend-side), so the conc corpus tier sits at `phase: resolve`
//! and the litmuses execute under lupin. Kill teardown for COMPILED
//! task bodies is likewise deferred to the codegen sprint that lowers
//! the no-defer teardown branch: C ABI frames are never unwound
//! (`[conc.cancel.c]`), so the C entry points suppress the token and
//! surface the cancelled status value instead — documented, not
//! silent.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use super::chan::{Arm, Chan, select};
use super::hooks::{SchedEvent, sched_point};
use super::pool::{self, Body, TaskCtx};
use super::scope::{ExitReason, ScopeInner};
use crate::handles::SeqTable;
use crate::native;

/// The root supervisor's domain id — the process itself
/// (`[conc.proc.root]`; `[conc.task.root]`). Never a real proc id
/// (real ids carry a nonzero generation in the high word).
pub const ROOT_DOMAIN: u64 = 0;

/// Process exit status when the root supervisor domain dies
/// abnormally (`[conc.proc.root]`): nonzero and
/// implementation-specified — conforming tools compare the outcome
/// class, never this number (`[conf.trap.exit]` discipline).
pub const ROOT_DEATH_EXIT: i32 = 121;

// One budget for the whole shutdown. It leaves room for a file sync
// already in flight without making a crashed program look hung.
const ROOT_DEATH_GRACE: Duration = Duration::from_millis(500);
static ROOT_DYING: AtomicBool = AtomicBool::new(false);
static ROOT_WAITER: OnceLock<std::thread::Thread> = OnceLock::new();
// A reason is published before every exit step has finished. Keep a
// separate count through the epilogue; only the last proc can wake root.
static PROCS_DRAINING: AtomicUsize = AtomicUsize::new(0);

/// The reserved `error(value)` tag of a trapped/panicked proc task —
/// a trap becomes an exit reason at the proc boundary, and this is
/// the value it carries until row payloads land (`dae8ea0`; the
/// debug-build return trace joins it there).
pub const TRAP_ERROR_TAG: i64 = -1;

/// A proc's exit reason — `[conc.proc.exit]`'s closed set, as a
/// value. The variant order is the wire `kind` code (0..=4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcExit {
    /// Completed with its value.
    Normal {
        /// The completion value (i64 register, `[abi.err]` shape).
        value: i64,
    },
    /// An error value crossed the proc boundary; panicked Rust-side
    /// tasks carry [`TRAP_ERROR_TAG`].
    Error {
        /// The error row tag.
        tag: i64,
    },
    /// Kill teardown (`[conc.proc.kill]`) — defers did not run.
    Killed,
    /// Structured cancellation reached the proc and it did not
    /// complete a value (`[conc.proc.cancel]`) — defers ran.
    Cancelled,
    /// A trap fired on a task inside the proc and was contained at
    /// the boundary (wolf-lang#204): the proc died by the killed-proc
    /// sequence (`[conc.proc.kill]` — no further user code, regions
    /// bulk-freed BEFORE delivery) and the trap's kind code rides as
    /// the reason's payload — reasons are values, never unwinding
    /// (`[conc.proc.exit]`). The kind codes are
    /// [`native::trap_code`]'s closed vocabulary (no new trap kind —
    /// that is the containment's point).
    Fault {
        /// The trap kind code ([`native::trap_code`]).
        kind: i32,
    },
}

impl ProcExit {
    /// The reason-class code (hook payloads, the wire word's low
    /// byte): 0 normal, 1 error, 2 killed, 3 cancelled, 4 fault.
    pub fn kind(self) -> u8 {
        match self {
            ProcExit::Normal { .. } => 0,
            ProcExit::Error { .. } => 1,
            ProcExit::Killed => 2,
            ProcExit::Cancelled => 3,
            ProcExit::Fault { .. } => 4,
        }
    }

    /// True for the reasons that propagate over links
    /// (`[conc.proc.2]`: ABNORMAL exit kills the partner). `normal`
    /// completion and orderly cancellation do not propagate; a
    /// contained trap does (a faulted partner is a dead partner).
    pub fn is_abnormal(self) -> bool {
        matches!(
            self,
            ProcExit::Error { .. } | ProcExit::Killed | ProcExit::Fault { .. }
        )
    }

    /// Pack the reason into one channel word: kind in the low byte,
    /// payload (value, tag, or trap kind) in the upper 56 bits — the
    /// v0 wire shape monitors receive over their `f0da6e6` channel (payloads
    /// outside ±2^55 truncate; row-value payloads replace this
    /// packing when `dae8ea0` lands them). The word shape is pinned by
    /// snapshot below.
    pub fn encode(self) -> u64 {
        let (kind, payload) = match self {
            ProcExit::Normal { value } => (0u64, value),
            ProcExit::Error { tag } => (1, tag),
            ProcExit::Killed => (2, 0),
            ProcExit::Cancelled => (3, 0),
            ProcExit::Fault { kind } => (4, i64::from(kind)),
        };
        ((payload as u64) << 8) | kind
    }

    /// Unpack [`Self::encode`]'s word (arithmetic shift restores the
    /// payload's sign). Unknown kinds decode as `error(TRAP_ERROR_TAG)`
    /// — a forged word is a fault value, never UB.
    pub fn decode(word: u64) -> ProcExit {
        let payload = (word as i64) >> 8;
        match word & 0xFF {
            0 => ProcExit::Normal { value: payload },
            1 => ProcExit::Error { tag: payload },
            2 => ProcExit::Killed,
            3 => ProcExit::Cancelled,
            4 => ProcExit::Fault {
                kind: payload as i32,
            },
            _ => ProcExit::Error {
                tag: TRAP_ERROR_TAG,
            },
        }
    }
}

/// What a proc body hands back (the Rust scaffolding surface; the C
/// surface maps `0 → Value(0)`, nonzero → `Fail` per `[abi.err]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcOutcome {
    /// Completed with a value — reason `normal(value)`.
    Value(i64),
    /// Completed with an error value — reason `error(tag)`.
    Fail {
        /// The error row tag.
        tag: i64,
    },
    /// The body acknowledged cancellation and stopped without a value
    /// — reason `cancelled` (`[conc.proc.cancel]`).
    Cancelled,
}

/// Why a proc operation did not apply: the id is stale (generational
/// ids fault cleanly — X5 spirit; the C surface maps this to
/// `trap(stale-handle)`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcErr {
    /// No live or exited proc behind this id.
    Stale,
}

// ---- registry -------------------------------------------------------------

/// The word [`ExitWords`] holds for a proc that has not exited. Never
/// a reason: [`ProcExit::encode`] puts the class (0..=4) in the low
/// byte.
const RUNNING: u64 = u64::MAX;

/// Procs per block of [`ExitWords`].
const BLOCK: usize = 512;
/// A full block is packed when at most this many of its words differ
/// from its commonest one.
const PACK_MAX: usize = 32;

/// One block of exit words.
enum Block {
    /// A word a proc, in index order.
    Open(Vec<u64>),
    /// Every proc of a full block ended with `common` but the few in
    /// `others` (offset in the block, word) — a still-running proc is
    /// one of the few, with [`RUNNING`].
    Packed {
        common: u64,
        others: Vec<(u16, u64)>,
    },
}

/// The exit reason word of every proc ever spawned, by index (wolf-lang#668,
/// wolf-lang#662).
///
/// A `Proc[T]` is a copyable id with no lifetime, and
/// `[conc.proc.join]` promises that a join after the exit answers, any
/// number of times; so the runtime can never tell that an id will not
/// be asked about again, and SOMETHING per finished proc has to stay.
/// This is the least that can: no object, no channel, one word — and
/// where a block of [`BLOCK`] consecutive procs ended alike (a server's
/// per-request procs, all `normal(0)`), one word for the block. Procs
/// that each end with their own value keep their 8 bytes each.
struct ExitWords {
    blocks: Vec<Block>,
    len: usize,
}

impl ExitWords {
    const fn new() -> ExitWords {
        ExitWords {
            blocks: Vec::new(),
            len: 0,
        }
    }

    /// A new proc: its index, marked running.
    fn push_running(&mut self) -> usize {
        let i = self.len;
        if i.is_multiple_of(BLOCK) {
            self.blocks.push(Block::Open(Vec::new()));
        }
        match self.blocks.last_mut() {
            Some(Block::Open(words)) => words.push(RUNNING),
            _ => unreachable!("the last block is open until it is full"),
        }
        self.len += 1;
        i
    }

    /// The word for index `i`: a reason, [`RUNNING`], or `None` for an
    /// index no proc was ever given.
    fn get(&self, i: usize) -> Option<u64> {
        if i >= self.len {
            return None;
        }
        Some(match &self.blocks[i / BLOCK] {
            Block::Open(words) => words[i % BLOCK],
            Block::Packed { common, others } => others
                .iter()
                .find(|(at, _)| usize::from(*at) == i % BLOCK)
                .map_or(*common, |&(_, w)| w),
        })
    }

    /// Record the exit of the proc at index `i`.
    fn set(&mut self, i: usize, word: u64) {
        debug_assert!(i < self.len);
        let full = i / BLOCK < self.len / BLOCK;
        let block = &mut self.blocks[i / BLOCK];
        match block {
            Block::Open(words) => {
                words[i % BLOCK] = word;
                // Worth a look once the block is full and nearly all
                // of it has exited; a block of distinct reasons is
                // looked at `PACK_MAX` times and then left alone.
                if full
                    && words.iter().filter(|&&w| w == RUNNING).count() <= PACK_MAX
                    && let Some(packed) = pack(words)
                {
                    *block = packed;
                }
            }
            Block::Packed { common, others } => {
                let at = (i % BLOCK) as u16;
                if word == *common {
                    others.retain(|&(o, _)| o != at);
                    if others.is_empty() {
                        others.shrink_to_fit();
                    }
                } else if let Some(slot) = others.iter_mut().find(|(o, _)| *o == at) {
                    slot.1 = word;
                } else {
                    // The proc's word was the common one: only a proc
                    // that already exited, and an exit is recorded once.
                    debug_assert!(false, "a second exit for one proc");
                    others.push((at, word));
                }
            }
        }
    }
}

/// A full block as its commonest word and the exceptions, when the
/// exceptions are few.
fn pack(words: &[u64]) -> Option<Block> {
    // The commonest exit word by a majority vote (Boyer–Moore): if no
    // word holds a majority the block does not pack anyway.
    let mut common = RUNNING;
    let mut votes = 0usize;
    for &w in words.iter().filter(|&&w| w != RUNNING) {
        if votes == 0 {
            common = w;
        }
        if w == common {
            votes += 1;
        } else {
            votes -= 1;
        }
    }
    if common == RUNNING {
        return None;
    }
    let others: Vec<(u16, u64)> = words
        .iter()
        .enumerate()
        .filter(|&(_, &w)| w != common)
        .map(|(at, &w)| (at as u16, w))
        .collect();
    (others.len() <= PACK_MAX).then_some(Block::Packed { common, others })
}

/// What the runtime keeps per proc. A proc's index is a counter that
/// only goes up, so an id is never reused (the generation half stays
/// 1, as it always has). While the proc runs, its object is in `live`;
/// when it exits, the object leaves and its reason word stays in
/// `exits` — as [`ProcExit::encode`] packs it, which is exactly what
/// every later reader is handed (`monitor` and `join` deliver the
/// encoded word; `kill`, `cancel` and `link` read its class).
struct Registry {
    /// Index → the running proc.
    live: SeqTable<Arc<Proc>>,
    /// Index → the exit reason word, or [`RUNNING`].
    exits: ExitWords,
    /// Proc-root scope id → proc id (scope-chain attribution:
    /// `current_proc` walks to the root scope and looks it up here).
    scope_to_proc: HashMap<u64, u64>,
    /// Region handle → owning proc id (the free/transfer side of the
    /// ledger; the per-proc set below is the bulk-free walk).
    region_owner: HashMap<usize, u64>,
    /// Proc id → owned region handles.
    proc_regions: HashMap<u64, HashSet<usize>>,
    /// Proc id → the live procs it OWES (`[conc.proc.kill]` step 2,
    /// wolf-lang#730): procs a task of it spawned under
    /// `[conc.proc.arg]`'s obligation, recorded by [`owe`]. A record
    /// drops when its proc exits; a dying proc kills and waits out
    /// what is left here before its regions free.
    owed_by: HashMap<u64, HashSet<u64>>,
    /// Owed proc id → the proc that owes it (the reverse of `owed_by`,
    /// so an exit can drop its own record).
    owner_of: HashMap<u64, u64>,
}

static REGISTRY: OnceLock<Mutex<Registry>> = OnceLock::new();

static LEDGER_HOOKS: native::RegionLedgerHooks = native::RegionLedgerHooks {
    on_new: ledger_on_new,
    on_free: ledger_on_free,
};

fn registry() -> &'static Mutex<Registry> {
    REGISTRY.get_or_init(|| {
        // First proc: install the region-ledger seam (native.rs calls
        // through it from now on) — the lazy-init moment — and the
        // trap-containment seam beside it (wolf-lang#204): from the first
        // proc on, a trap on a task inside a proc dies at the proc
        // boundary instead of taking the process.
        native::install_region_ledger_hooks(&LEDGER_HOOKS);
        native::install_trap_containment(contain_trap);
        Mutex::new(Registry {
            live: SeqTable::new(),
            exits: ExitWords::new(),
            scope_to_proc: HashMap::new(),
            region_owner: HashMap::new(),
            proc_regions: HashMap::new(),
            owed_by: HashMap::new(),
            owner_of: HashMap::new(),
        })
    })
}

/// Pack (generation, index) — generation in the high word so id 0 is
/// never a real proc (it is [`ROOT_DOMAIN`]). v0 pins generation 1
/// (an index is never reused); the shape is the contract.
fn pack_id(generation: u32, index: u32) -> u64 {
    (u64::from(generation) << 32) | u64::from(index)
}

fn slot_index(id: u64) -> Option<u32> {
    // v0: generation must be exactly 1 (no reuse yet); anything else
    // is a stale or forged id.
    if id >> 32 != 1 {
        return None;
    }
    Some((id & 0xFFFF_FFFF) as u32)
}

fn live_proc(id: u64) -> Result<Arc<Proc>, ProcErr> {
    let reg = registry().lock().unwrap();
    slot_index(id)
        .and_then(|i| reg.live.get(u64::from(i)))
        .cloned()
        .ok_or(ProcErr::Stale)
}

// ---- the proc object -------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Running,
    Exited(ProcExit),
}

struct ProcSt {
    phase: Phase,
    /// Kill requested (`[conc.proc.kill]` step 1 begun) — decides the
    /// reason ahead of anything the tree reports.
    kill_requested: bool,
    /// A trap was contained at this proc's boundary (wolf-lang#204): the
    /// trap kind code. The FIRST decided teardown wins: a fault only
    /// records into a proc that is still running and not already
    /// being killed, and once recorded it decides the reason ahead of
    /// `kill_requested`.
    fault: Option<i32>,
    /// The body completed with this value (reason `normal(value)`).
    value: Option<i64>,
    /// The body stopped by acknowledging cancellation.
    main_cancelled: bool,
    /// Linked partner ids (idempotent per pair,
    /// `[conc.proc.link.pair]`); may contain [`ROOT_DOMAIN`].
    links: Vec<u64>,
    /// Monitor channels awaiting the exit reason.
    monitors: Vec<Arc<Chan>>,
    /// Trap-exit mailbox: link deaths arrive as messages instead of
    /// kills (the acceptance's "trap converts to a message").
    trap_exit: Option<Arc<Chan>>,
    /// Threads asleep on the proc's condvar for its exit (wolf-lang#1249):
    /// counted under this lock before each wait and uncounted after it, so
    /// the publish's wake, decided under the same lock, knows whether
    /// anyone can hear it.
    sleepers: u32,
}

/// One supervised failure domain. Runtime-internal: the public
/// surface is the id-keyed functions below — no memory handle crosses
/// the proc API.
struct Proc {
    id: u64,
    scope: Arc<ScopeInner>,
    st: Mutex<ProcSt>,
    cv: Condvar,
}

// ---- spawn ------------------------------------------------------------------

/// Spawn a proc under the root supervisor (`[conc.task.root]`):
/// `body` runs as the proc-main task of a fresh, parentless scope —
/// the failure domain's boundary — and when the last task of that
/// scope is done, its thread decides the exit reason and runs the
/// delivery/free sequence ([`exit_sequence`]). Returns the proc's
/// opaque id.
pub fn spawn_proc(name: &str, body: impl FnOnce(&TaskCtx) -> ProcOutcome + Send + 'static) -> u64 {
    // The proc's root task scope: parentless — enclosing-scope
    // cancellation must NOT reach into a foreign failure domain.
    let scope = ScopeInner::new_proc(&format!("proc:{name}"));
    // `[os.proc.fork]`: the proc counts as a live task from here to its
    // exit sequence's last act, so a fork is `busy` through its teardown.
    super::scope::hold_live();
    let proc = {
        let mut reg = registry().lock().unwrap();
        let index = u32::try_from(reg.exits.push_running()).expect("proc ids exhausted");
        let id = pack_id(1, index);
        // The same lock covers admission and the shutdown snapshot. A
        // concurrent spawn is either in the snapshot or never starts.
        if ROOT_DYING.load(SeqCst) {
            reg.exits.set(index as usize, ProcExit::Killed.encode());
            super::scope::release_live();
            return id;
        }
        PROCS_DRAINING.fetch_add(1, SeqCst);
        let proc = Arc::new(Proc {
            id,
            scope: scope.clone(),
            st: Mutex::new(ProcSt {
                phase: Phase::Running,
                kill_requested: false,
                fault: None,
                value: None,
                main_cancelled: false,
                links: Vec::new(),
                monitors: Vec::new(),
                trap_exit: None,
                sleepers: 0,
            }),
            cv: Condvar::new(),
        });
        reg.live.insert(u64::from(index), proc.clone());
        reg.scope_to_proc.insert(scope.id(), id);
        reg.proc_regions.insert(id, HashSet::new());
        proc
    };
    sched_point(SchedEvent::ProcSpawn { proc: proc.id });

    // The exit hook FIRST, then proc-main: the scope's live count can
    // reach 0 only after a child has counted in and finished, so the
    // hook is there for the child that ends the tree.
    let exit_proc = proc.clone();
    scope.on_quiescent(Box::new(move |first_fail| {
        exit_sequence(&exit_proc, first_fail);
    }));
    let main_proc = proc.clone();
    pool::spawn_task(
        &scope,
        &format!("proc-main:{name}"),
        Body::Rust(Box::new(move |ctx| {
            if ROOT_DYING.load(SeqCst) {
                main_proc.st.lock().unwrap().kill_requested = true;
                return ExitReason::Killed;
            }
            match body(ctx) {
                ProcOutcome::Value(v) => {
                    main_proc.st.lock().unwrap().value = Some(v);
                    ExitReason::Normal
                }
                ProcOutcome::Fail { tag } => ExitReason::Error { tag },
                ProcOutcome::Cancelled => {
                    main_proc.st.lock().unwrap().main_cancelled = true;
                    ExitReason::Cancelled
                }
            }
        })),
    );
    proc.id
}

/// The exit sequence — runs once per proc, on the thread whose task was
/// the last of the proc's tree to finish, after that task's `child_done`
/// has released the scope's lock. The tree is quiescent by construction
/// (`[conc.task.join]` — the crash path's "once the tree is
/// quiescent"); `first_fail`, the first failure in schedule order, is
/// the crash reason.
fn exit_sequence(proc: &Arc<Proc>, first_fail: Option<ExitReason>) {
    // Decide the reason (`[conc.proc.exit]`) — but do NOT publish it
    // yet: publication (phase + tombstone) is what lets a racing
    // `monitor()` deliver immediately, and on the kill-ordered path
    // the reason must not be observable before the ledger frees
    // (`[conc.proc.kill]` (3)-(4); `[mem.region.cap.3]` — wolf-lang#204 found
    // the early `Phase::Exited` write let an early monitor read
    // `fault(...)` with the breaching charge still live).
    let reason = {
        let st = proc.st.lock().unwrap();
        if let Some(kind) = st.fault {
            // A contained trap: the fault decided the teardown
            // before any kill that raced in behind it — the reason
            // carries the trap kind to the join as a value.
            ProcExit::Fault { kind }
        } else if st.kill_requested {
            ProcExit::Killed
        } else {
            match first_fail {
                Some(ExitReason::Error { tag }) => ProcExit::Error { tag },
                // A Rust-side panic becomes an exit reason at the
                // proc boundary — not process death (unless root).
                Some(_) => ProcExit::Error {
                    tag: TRAP_ERROR_TAG,
                },
                None => match (st.value, st.main_cancelled) {
                    (Some(value), _) => ProcExit::Normal { value },
                    (None, true) => ProcExit::Cancelled,
                    // Cancellation delivered and every task drained
                    // without reporting a value.
                    (None, false) if proc.scope.is_cancelled() => ProcExit::Cancelled,
                    (None, false) => ProcExit::Normal { value: 0 },
                },
            }
        }
    };
    sched_point(SchedEvent::ProcExit {
        proc: proc.id,
        kind: reason.kind(),
    });

    // Take the region ledger (both maps) and the procs this proc still
    // owes, under one lock — the slot stays Live and the phase stays
    // Running until `publish`, so every observer still queues behind
    // the teardown instead of reading around it.
    let (owned, owed): (Vec<usize>, Vec<u64>) = {
        let mut reg = registry().lock().unwrap();
        reg.scope_to_proc.remove(&proc.scope.id());
        let owned = reg
            .proc_regions
            .remove(&proc.id)
            .unwrap_or_default()
            .into_iter()
            .collect::<Vec<usize>>();
        for h in &owned {
            reg.region_owner.remove(h);
        }
        let mut owed: Vec<u64> = reg
            .owed_by
            .remove(&proc.id)
            .unwrap_or_default()
            .into_iter()
            .collect();
        owed.sort_unstable();
        for id in &owed {
            reg.owner_of.remove(id);
        }
        (owned, owed)
    };

    // `[conc.proc.kill]` step (2) (wolf-lang#730): a proc that dies by a
    // kill or a contained trap kills every proc it still owes and waits
    // for that proc's own killed-proc sequence to end before step (3)
    // frees anything — an owed proc reads bytes in this proc's regions,
    // and a trap or a kill can land between a spawn and the join where
    // no static rule over the frame can see it. Every other exit only
    // drops its records: its frames met each obligation on the paths
    // they took (`[conc.proc.arg]`'s must-join check), or the bytes
    // outlive this proc.
    if matches!(reason, ProcExit::Killed | ProcExit::Fault { .. }) && !owed.is_empty() {
        let live: Vec<Arc<Proc>> = owed.iter().filter_map(|&id| live_proc(id).ok()).collect();
        for p in &live {
            kill_mark(p);
        }
        for p in &live {
            wait_exited(p);
        }
    }

    // Publish the reason: the registry's word (late monitors read it),
    // then phase + cv (kill()/monitor() waiters), then the registered
    // monitors/links are taken for delivery. Ordered AROUND the
    // bulk-free per teardown law below.
    let publish = |reason: ProcExit| -> (Vec<Arc<Chan>>, Vec<u64>) {
        {
            let mut reg = registry().lock().unwrap();
            if let Some(i) = slot_index(proc.id) {
                reg.live.remove(u64::from(i));
                reg.exits.set(i as usize, reason.encode());
            }
            // An owed proc's record drops with its exit: nothing is left
            // for its owner to wait out.
            if let Some(owner) = reg.owner_of.remove(&proc.id)
                && let Some(set) = reg.owed_by.get_mut(&owner)
            {
                set.remove(&proc.id);
                if set.is_empty() {
                    reg.owed_by.remove(&owner);
                }
            }
        }
        let mut st = proc.st.lock().unwrap();
        st.phase = Phase::Exited(reason);
        // Wake only a `kill`, an owner's or the root's wait that sleeps here
        // (wolf-lang#1249 step 4): `join` waits on a monitor channel, so most
        // exits have no one to wake, and each sleeper counts itself under
        // this lock before it waits.
        if st.sleepers > 0 {
            #[cfg(test)]
            super::scope::wake_seam::PUBLISH_WAKES.fetch_add(1, SeqCst);
            proc.cv.notify_all();
        }
        (
            std::mem::take(&mut st.monitors),
            std::mem::take(&mut st.links),
        )
    };

    // `[conc.ffi.kill]` step 2 is vacuous in v0 (no FFI runs inside
    // procs yet); the wait-out-or-fence obligation lands with c10.
    let root = if matches!(reason, ProcExit::Killed | ProcExit::Fault { .. }) {
        // Kill order (`[conc.proc.kill]`): (3) bulk-free, (4) deliver.
        // A contained trap dies by the same sequence (wolf-lang#204) — and
        // free-BEFORE-deliver is the bound half of the cap contract
        // (`[mem.region.cap.3]`): by the time `fault(alloc-contract)`
        // reaches the join, the breaching proc's charge is already
        // reclaimed wholesale, so a supervisor that admits work on the
        // reason never races the memory it was promised back. The
        // reason publishes AFTER the free, so even a monitor that
        // races the exit sequence cannot read it early.
        bulk_free(&owned);
        let (monitors, links) = publish(reason);
        deliver(reason, monitors, &links)
    } else {
        // Crash/normal order (sprint Target 5): deliver, then free —
        // a monitor never observes a freed region's data (reasons are
        // values; cross-proc data moved or froze).
        let (monitors, links) = publish(reason);
        let root = deliver(reason, monitors, &links);
        #[cfg(test)]
        exit_seam::pause(exit_seam::At::BeforeFree);
        bulk_free(&owned);
        root
    };
    #[cfg(test)]
    exit_seam::pause(exit_seam::At::LastAct);
    // The last act (`[os.proc.fork]`): the proc's own live count goes,
    // after the free, the publish and the delivery, in either order.
    proc.scope.kill_over();
    super::scope::release_live();
    if PROCS_DRAINING.fetch_sub(1, SeqCst) == 1
        && let Some(waiter) = ROOT_WAITER.get()
    {
        waiter.unpark();
    }
    // The proc which discovered root's death counts itself out before
    // waiting: it cannot finish teardown and wait for itself at once.
    if let Some(root) = root {
        root.finish();
    }
}

/// A pause inside the exit sequence, in test builds only (wolf-lang#1249):
/// the fork row holds a proc's teardown at one point and tries a real fork
/// there. Armed for one point at a time, by a row that runs alone in its
/// own process; unarmed, a pass costs one uncontended lock.
#[cfg(test)]
pub(crate) mod exit_seam {
    use std::sync::{Condvar, Mutex};
    use std::time::{Duration, Instant};

    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    pub(crate) enum At {
        /// A normal exit, after the publish and the delivery, before the free.
        BeforeFree,
        /// The sequence's last act: after the free, the publish and the
        /// delivery, in whichever order the reason took.
        LastAct,
    }

    struct St {
        armed: Option<At>,
        held: bool,
        released: bool,
    }

    static ST: Mutex<St> = Mutex::new(St {
        armed: None,
        held: false,
        released: false,
    });
    static CV: Condvar = Condvar::new();

    /// The next sequence to reach `at` holds there until [`release`].
    pub(crate) fn arm(at: At) {
        *ST.lock().unwrap() = St {
            armed: Some(at),
            held: false,
            released: false,
        };
    }

    pub(super) fn pause(at: At) {
        let mut st = ST.lock().unwrap();
        if st.armed != Some(at) {
            return;
        }
        st.armed = None;
        st.held = true;
        CV.notify_all();
        while !st.released {
            st = CV.wait(st).unwrap();
        }
    }

    /// Whether a sequence came to the armed point within `limit`.
    pub(crate) fn wait_held(limit: Duration) -> bool {
        let deadline = Instant::now() + limit;
        let mut st = ST.lock().unwrap();
        while !st.held {
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            st = CV.wait_timeout(st, deadline - now).unwrap().0;
        }
        true
    }

    pub(crate) fn release() {
        ST.lock().unwrap().released = true;
        CV.notify_all();
    }
}

/// Wholesale-free the ledger's regions (Tier-1): the walk is over
/// the ledger, never the object graph — a cyclic 100 MB region costs
/// one arena free.
fn bulk_free(owned: &[usize]) {
    for &h in owned {
        // SAFETY: ledger invariant — every recorded handle is a live
        // region the quiescent tree can no longer touch; each is
        // freed exactly once (the ledger entry was removed above, so
        // the free hook finds nothing to double-account).
        unsafe { native::__wolf_rt_region_free(h as *mut core::ffi::c_void) };
    }
}

/// Deliver `reason` to every monitor, then walk the links
/// (`[conc.proc.2]`): abnormal reasons kill the partner — unless it
/// traps exits, then the reason arrives as a message. Deliveries are
/// non-blocking sends (a full mailbox never wedges an exit sequence).
fn deliver(reason: ProcExit, monitors: Vec<Arc<Chan>>, links: &[u64]) -> Option<RootDeath> {
    // Arm shutdown before delivering to monitors or other links, where
    // another proc or the scheduler may be holding a lock.
    let root = if reason.is_abnormal() && links.contains(&ROOT_DOMAIN) {
        RootDeath::start(reason)
    } else {
        None
    };
    let word = reason.encode();
    for m in monitors {
        // Monitor channels are runtime-created with capacity 1 and
        // receive exactly one delivery — but never block on a
        // misbehaving receiver: the else-arm drops the delivery
        // rather than wedging the exit sequence.
        let _ = select(&[Arm::Send(&m, word)], None, true);
        // wolf-lang#668 (#662): the proc's reference goes here, not at the end
        // of the exit sequence — a compiled monitor's channel is dropped by
        // whoever lets go of it last, and the program may already
        // have received.
        super::chan::monitor_delivered(m);
    }
    if !reason.is_abnormal() {
        return None;
    }
    for &partner in links {
        if partner == ROOT_DOMAIN {
            continue;
        }
        let Ok(p) = live_proc(partner) else {
            continue; // already down
        };
        let trap = p.st.lock().unwrap().trap_exit.clone();
        match trap {
            // Trap converts the kill to a message (acceptance:
            // "unless trapped; trap converts to a message").
            Some(mb) => {
                let _ = select(&[Arm::Send(&mb, word)], None, true);
            }
            None => kill_mark(&p),
        }
    }
    root
}

/// Begin kill teardown for `p` (`[conc.proc.kill]` step 1): mark the
/// proc and its scope killed and wake every blocking point. The
/// exit sequence completes steps 3–4.
fn kill_mark(p: &Arc<Proc>) {
    sched_point(SchedEvent::ProcKill { proc: p.id });
    {
        let mut st = p.st.lock().unwrap();
        if matches!(st.phase, Phase::Exited(_)) {
            return; // late kill: the reason is already decided
        }
        st.kill_requested = true;
    }
    p.scope.kill();
}

/// Trap containment (wolf-lang#204, the [`native::install_trap_containment`]
/// seam): a trap fired on the calling thread. If the calling task
/// runs inside a proc, the proc is the failure domain
/// (`[conc.proc.1]`): record `fault(kind)` — the first decided
/// teardown wins — begin the killed-proc sequence for the rest of the
/// tree (`[conc.proc.kill]`: no further user code, so no `defer`
/// below the boundary runs), retire the trapping task so the tree can
/// quiesce, and PARK this thread for good. Parking is the
/// no-unwinding law made mechanism: compiled wolf frames are never
/// unwound (`[abi.native.nounwind]`) and never resumed either — the
/// measured containment cost is one held worker thread (and its
/// stack's high water) per contained trap, which the pool compensates
/// for like any indefinitely blocked task. RETURNS (and the process-
/// exit trap path proceeds unchanged) when the task runs in the root
/// domain — `main`'s tree, or a plain task outside any proc
/// (`[conc.proc.root]`: the root domain's trap is process death).
fn contain_trap(kind: i32) {
    // `[abi.c.panic]`: in a callback from C the fault ends the process.
    // Contained here it would strand the C frames with what they hold.
    if super::leave::in_c() {
        return;
    }
    let Some(pid) = current_proc() else { return };
    let Ok(p) = live_proc(pid) else { return };
    {
        let mut st = p.st.lock().unwrap();
        if !matches!(st.phase, Phase::Exited(_)) && !st.kill_requested && st.fault.is_none() {
            st.fault = Some(kind);
        }
    }
    kill_mark(&p);
    pool::finish_current_task(ExitReason::Killed);
    pool::park_after_contained_trap();
}

/// Start the deadline guard alone, for the row that plants a panic in it.
#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
pub(crate) fn start_root_guard() {
    assert!(RootDeath::start(ProcExit::Fault { kind: 1 }).is_some());
}

/// The first abnormal link notification owns the one shutdown.
struct RootDeath(ProcExit);

impl RootDeath {
    fn start(reason: ProcExit) -> Option<Self> {
        if ROOT_DYING.swap(true, SeqCst) {
            return None;
        }
        let deadline = Instant::now() + ROOT_DEATH_GRACE;
        // Arm this before any diagnostic, teardown lock or pool call.
        // Even terminal output and libc exit handlers may block. No
        // program that does not take this path starts the guard.
        if crate::helper::spawn("wolf-root-end", move || {
            #[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
            crate::helper_rows::plant("wolf-root-end");
            while let Some(left) = deadline.checked_duration_since(Instant::now()) {
                if left.is_zero() {
                    break;
                }
                std::thread::sleep(left);
            }
            root_death_cutoff();
        })
        .is_err()
        {
            root_death_cutoff();
        }
        Some(Self(reason))
    }

    fn finish(self) -> ! {
        eprintln!(
            "wolf-proc: root supervisor domain died ({}): killing live procs",
            match self.0.kind() {
                0 => "normal",
                1 => "error",
                2 => "killed",
                3 => "cancelled",
                _ => "fault",
            }
        );
        let live: Vec<Arc<Proc>> = {
            let reg = registry().lock().unwrap();
            reg.live.values().cloned().collect()
        };
        for p in &live {
            kill_mark(p);
        }
        let _ = ROOT_WAITER.set(std::thread::current());
        if PROCS_DRAINING.load(SeqCst) != 0 {
            pool::blocking(|| {
                // The last epilogue releases the count before it unparks
                // us; the token also covers a completion before park().
                while PROCS_DRAINING.load(SeqCst) != 0 {
                    std::thread::park();
                }
            });
        }
        crate::term::restore_root_death(true);
        std::process::exit(ROOT_DEATH_EXIT);
    }
}

fn root_died(reason: ProcExit) {
    if let Some(root) = RootDeath::start(reason) {
        root.finish();
    }
}

fn root_death_cutoff() -> ! {
    crate::term::restore_root_death(false);
    #[cfg(unix)]
    // SAFETY: this ends the whole process without calling user handlers.
    unsafe {
        libc::_exit(ROOT_DEATH_EXIT)
    }
    #[cfg(windows)]
    {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetCurrentProcess() -> *mut c_void;
            fn TerminateProcess(process: *mut c_void, status: u32) -> i32;
        }
        // SAFETY: the pseudo handle names only this process. Unlike
        // ExitProcess, this path does not call DLL detach handlers.
        unsafe { TerminateProcess(GetCurrentProcess(), ROOT_DEATH_EXIT as u32) };
        std::process::abort(); // The current process could not be terminated.
    }
    #[cfg(not(any(unix, windows)))]
    std::process::exit(ROOT_DEATH_EXIT)
}

/// A kill of a waiting task nudges every parked wait
/// ([`super::parked::wake_all`]); one parked on a proc's exit re-checks.
impl super::parked::Wake for Proc {
    fn wake(&self) {
        let _g = self.st.lock().unwrap();
        self.cv.notify_all();
    }
}

/// [`wait_exited`] for a task that may itself be killed meanwhile (the
/// `kill` verb's wait): returns when `p` has exited, or when the calling
/// task's own proc is killed — the caller then leaves at its shim. Two
/// procs waiting on each other's ends (one owes the other and kills it,
/// `[conc.proc.kill]` step 2) cannot then wait forever.
fn wait_exited_unless_killed(p: &Arc<Proc>) {
    let me = pool::current_scope();
    pool::blocking(|| {
        let _parked = me.is_some().then(|| super::parked::park_on(&**p));
        #[cfg(test)]
        super::scope::wake_seam::pause(super::scope::wake_seam::At::KillWait, p.id);
        let mut st = p.st.lock().unwrap();
        loop {
            if matches!(st.phase, Phase::Exited(_)) || me.as_ref().is_some_and(|s| s.is_killed()) {
                return;
            }
            st.sleepers += 1;
            st = p.cv.wait(st).unwrap();
            st.sleepers -= 1;
        }
    });
}

/// Block (with compensation) until `p`'s exit sequence publishes the
/// reason.
fn wait_exited(p: &Arc<Proc>) -> ProcExit {
    pool::blocking(|| {
        let mut st = p.st.lock().unwrap();
        loop {
            if let Phase::Exited(r) = st.phase {
                return r;
            }
            st.sleepers += 1;
            st = p.cv.wait(st).unwrap();
            st.sleepers -= 1;
        }
    })
}

// ---- the public verbs -------------------------------------------------------

/// Kill `proc` (`[conc.proc.kill]`): teardown without user code, then
/// bulk-free, then delivery. Blocks until the sequence completes —
/// except for self-kill, which returns and lets the teardown reach
/// the caller at its next blocking point. Late kills on an exited
/// proc are no-ops (the reason is already decided).
pub fn kill(proc: u64) -> Result<(), ProcErr> {
    let p = match live_proc(proc) {
        Ok(p) => p,
        // A recorded exit is not stale — kill-after-exit is a no-op.
        Err(e) => return exited_reason(proc).map(|_| ()).map_err(|_| e),
    };
    kill_mark(&p);
    if current_proc() == Some(proc) {
        return Ok(()); // self-kill: the unwind reaches us shortly
    }
    wait_exited_unless_killed(&p);
    Ok(())
}

/// Record `proc` as OWED by the calling task's proc (`[conc.proc.kill]`
/// step 2, wolf-lang#730): compiled code calls this right after a spawn
/// that raises `[conc.proc.arg]`'s obligation, before the spawner can
/// park. Nothing is recorded in the root domain (its death is the
/// process's, which takes every proc), nor for a proc that has already
/// exited; the record drops when `proc` exits.
pub fn owe(proc: u64) {
    let Some(owner) = current_proc() else { return };
    if owner == proc {
        return;
    }
    let mut reg = registry().lock().unwrap();
    let live = slot_index(proc).is_some_and(|i| reg.live.get(u64::from(i)).is_some());
    if !live {
        return;
    }
    reg.owed_by.entry(owner).or_default().insert(proc);
    reg.owner_of.insert(proc, owner);
}

/// Deliver structured cancellation to `proc` (`[conc.proc.cancel]`):
/// cooperative at blocking points, defers run. Returns immediately;
/// the exit reason (cancelled — or normal(value) if the body still
/// completes) arrives at monitors as usual.
pub fn cancel(proc: u64) -> Result<(), ProcErr> {
    let p = match live_proc(proc) {
        Ok(p) => p,
        Err(e) => return exited_reason(proc).map(|_| ()).map_err(|_| e),
    };
    p.scope.cancel();
    Ok(())
}

/// Monitor `proc`: returns a fresh capacity-1 channel that delivers
/// the exit reason as an encoded word ([`ProcExit::decode`]) —
/// failure detection with reason, asymmetric. Monitoring an already
/// exited proc delivers immediately (the observer always learns the
/// fate).
pub fn monitor(proc: u64) -> Result<Arc<Chan>, ProcErr> {
    let ch = Chan::new(1);
    match live_proc(proc) {
        Ok(p) => {
            let mut st = p.st.lock().unwrap();
            if let Phase::Exited(r) = st.phase {
                drop(st);
                let _ = select(&[Arm::Send(&ch, r.encode())], None, true);
            } else {
                st.monitors.push(ch.clone());
            }
            Ok(ch)
        }
        Err(_) => {
            let r = exited_reason(proc)?;
            let _ = select(&[Arm::Send(&ch, r.encode())], None, true);
            Ok(ch)
        }
    }
}

/// Join `proc`: block the calling task until it exits and answer the
/// reason (wolf-lang#430, wolf-lang#110 — BACKLOG B21 ruled the talk-back
/// shape to be a typed result the supervisor collects at the join).
///
/// It is [`monitor`] plus a receive, deliberately: the monitor
/// channel already carries `[conc.proc.exit]`'s reason for a proc
/// that is live AND for one that has already exited (the tombstone
/// path), so a join after the exit is not a lost wakeup.
///
/// **A join returns only once `proc` has exited** (`[conc.proc.join]`,
/// wolf-lang#732). The receive is a blocking point, and a cancellation
/// of the JOINING task reaches it there, but the join forwards it
/// instead of surfacing it: it delivers [`cancel`] to `proc` and keeps
/// waiting, with a wait only a kill of the joiner ends, and answers the
/// reason `proc` exits with. The joining task stays cancelled; its next
/// blocking point surfaces that. A frame that joined on every path may
/// then free the bytes `proc` was handed. A KILLED joiner still answers
/// `cancelled` here and leaves at its shim (`[conc.proc.kill]`).
///
/// A stale id is the caller's fault and reaches the C shim as a trap,
/// exactly as `monitor`'s does.
pub fn join(proc: u64) -> Result<ProcExit, ProcErr> {
    let ch = monitor(proc)?;
    // A monitor channel is never closed by anyone but its own delivery,
    // so a failed receive is the JOINER being cancelled or torn down,
    // never the observed proc vanishing.
    if let Ok(word) = ch.recv() {
        return Ok(ProcExit::decode(word));
    }
    if pool::current_scope().is_some_and(|s| s.is_killed()) {
        return Ok(ProcExit::Cancelled);
    }
    let _ = cancel(proc);
    match ch.recv_unless_killed() {
        Ok(word) => Ok(ProcExit::decode(word)),
        Err(_) => Ok(ProcExit::Cancelled),
    }
}

/// Link `a` and `b` symmetrically and idempotently per pair
/// (`[conc.proc.link.pair]`; `w.link()`'s one-arg spelling passes the
/// calling task's domain — [`current_proc`] or [`ROOT_DOMAIN`]).
/// Either side's ABNORMAL exit kills the other (`[conc.proc.2]`),
/// which the partner may trap ([`set_trap_exit`]). Linking to an
/// already-abnormally-exited proc propagates immediately (the Erlang
/// posture: no lost exit signals).
pub fn link(a: u64, b: u64) -> Result<(), ProcErr> {
    if a == b {
        return Ok(());
    }
    // Resolve both sides first; a stale id is the caller's fault.
    let ra = resolve(a)?;
    let rb = resolve(b)?;
    // Dead-partner propagation, both directions (an exited-normal
    // partner just never fires — linking to it is a quiet no-op).
    if let Side::Exited(reason) = ra
        && reason.is_abnormal()
    {
        propagate_link_death(reason, b);
        return Ok(());
    }
    if let Side::Exited(reason) = rb
        && reason.is_abnormal()
    {
        propagate_link_death(reason, a);
        return Ok(());
    }
    if let Side::Live(p) = &ra {
        let mut st = p.st.lock().unwrap();
        if !st.links.contains(&b) {
            st.links.push(b);
        }
    }
    if let Side::Live(p) = &rb {
        let mut st = p.st.lock().unwrap();
        if !st.links.contains(&a) {
            st.links.push(a);
        }
    }
    Ok(())
}

/// One side of a link: the root domain, a live proc, or a recorded
/// exit.
enum Side {
    Root,
    Live(Arc<Proc>),
    Exited(ProcExit),
}

fn resolve(id: u64) -> Result<Side, ProcErr> {
    if id == ROOT_DOMAIN {
        return Ok(Side::Root);
    }
    match live_proc(id) {
        Ok(p) => Ok(Side::Live(p)),
        Err(_) => exited_reason(id).map(Side::Exited),
    }
}

fn propagate_link_death(reason: ProcExit, target: u64) {
    if target == ROOT_DOMAIN {
        root_died(reason);
        return;
    }
    if let Ok(p) = live_proc(target) {
        let trap = p.st.lock().unwrap().trap_exit.clone();
        match trap {
            Some(mb) => {
                let _ = select(&[Arm::Send(&mb, reason.encode())], None, true);
            }
            None => kill_mark(&p),
        }
    }
}

/// Trap exits for `proc`: linked partners' deaths arrive on `mailbox`
/// as encoded reason words instead of kills. Supervisors are exactly
/// this plus a receive loop (Armstrong: supervisors are just code
/// over links).
pub fn set_trap_exit(proc: u64, mailbox: Arc<Chan>) -> Result<(), ProcErr> {
    let p = live_proc(proc)?;
    p.st.lock().unwrap().trap_exit = Some(mailbox);
    Ok(())
}

/// The recorded exit reason of a proc that already exited.
fn exited_reason(id: u64) -> Result<ProcExit, ProcErr> {
    let reg = registry().lock().unwrap();
    match slot_index(id).and_then(|i| reg.exits.get(i as usize)) {
        Some(word) if word != RUNNING => Ok(ProcExit::decode(word)),
        _ => Err(ProcErr::Stale),
    }
}

/// The calling task's proc, if it runs inside one (scope-chain
/// attribution to the proc-root scope). `None` means the root domain.
pub fn current_proc() -> Option<u64> {
    let scope = pool::current_scope()?;
    let root = scope.root();
    let reg = REGISTRY.get()?;
    reg.lock().unwrap().scope_to_proc.get(&root.id()).copied()
}

// ---- the region ledger ------------------------------------------------------

fn ledger_on_new(handle: usize) {
    let Some(pid) = current_proc() else { return };
    let mut reg = registry().lock().unwrap();
    reg.region_owner.insert(handle, pid);
    if let Some(set) = reg.proc_regions.get_mut(&pid) {
        set.insert(handle);
    }
}

fn ledger_on_free(handle: usize, _bytes: usize) {
    let Some(reg) = REGISTRY.get() else { return };
    let mut reg = reg.lock().unwrap();
    if let Some(pid) = reg.region_owner.remove(&handle)
        && let Some(set) = reg.proc_regions.get_mut(&pid)
    {
        set.remove(&handle);
    }
}

/// Ownership left the donor at a moving send
/// (`__wolf_rt_region_transfer`'s ledger half: "the ledger moves with
/// the word"). Until the receiver adopts it the region is in flight —
/// owned by the channel, exactly the resource posture
/// `[conc.proc.kill]` prescribes for cross-proc resources.
pub(crate) fn region_transferred(handle: usize) {
    let Some(reg) = REGISTRY.get() else { return };
    let mut reg = reg.lock().unwrap();
    if let Some(pid) = reg.region_owner.remove(&handle)
        && let Some(set) = reg.proc_regions.get_mut(&pid)
    {
        set.remove(&handle);
    }
}

/// Attach `handle` to the calling proc's ledger — the receive side of
/// a region move. A proc's entry calls it for each region its spawn
/// handed over (wolf-lang#1092). A frozen region joins no ledger: it
/// outlives the proc.
///
/// # Safety
///
/// `handle` must be a live region handle the caller just received
/// over a channel (it is in-flight: no ledger owns it).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_region_adopt(
    handle: *mut core::ffi::c_void,
) -> *mut core::ffi::c_void {
    // SAFETY: caller contract — a live handle.
    if !unsafe { native::region_is_frozen(handle) } {
        ledger_on_new(handle as usize);
    }
    handle
}

/// One proc's ledger: (region count, total bytes) — the per-proc
/// resource accounting Erlang never had (thesis ~L7235–7244);
/// The debugger and the `9c337ba` recorder read it here. An exited or
/// stale proc reads (0, 0): its ledger was bulk-freed.
pub fn proc_ledger(proc: u64) -> (u64, u64) {
    let Some(reg) = REGISTRY.get() else {
        return (0, 0);
    };
    let reg = reg.lock().unwrap();
    let Some(set) = reg.proc_regions.get(&proc) else {
        return (0, 0);
    };
    let count = set.len() as u64;
    let bytes: u64 = set
        .iter()
        // SAFETY: ledger invariant — recorded handles are live, and
        // the registry lock holds off every free (the free hook locks
        // it before the arena drops).
        .map(|&h| unsafe { native::region_bytes(h as *mut core::ffi::c_void) } as u64)
        .sum();
    (count, bytes)
}

/// Every proc's outstanding ledger, summed: (count, bytes). The
/// crash-cleanup acceptance drives this back to its baseline.
pub fn ledger_live() -> (u64, u64) {
    let Some(reg) = REGISTRY.get() else {
        return (0, 0);
    };
    let reg = reg.lock().unwrap();
    let count = reg.region_owner.len() as u64;
    let bytes: u64 = reg
        .region_owner
        .keys()
        // SAFETY: as in [`proc_ledger`].
        .map(|&h| unsafe { native::region_bytes(h as *mut core::ffi::c_void) } as u64)
        .sum();
    (count, bytes)
}

// ---- handler context (Target 3) ----------------------------------------------

thread_local! {
    static HANDLER_DEPTH: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// True while a proc message handler runs on this thread —
/// `pool::blocking`'s debug-assert reads it (handlers are atomic and
/// non-blocking, `[conc.chan.mailbox]`).
pub(crate) fn in_handler() -> bool {
    HANDLER_DEPTH.with(std::cell::Cell::get) > 0
}

/// Run one message handler atomically: `f` runs to completion without
/// interleaving on proc state, and any runtime-owned blocking
/// primitive inside it debug-asserts (the checker rejects the static
/// cases; this is the dynamic defense in depth). The receive-loop
/// lowering brackets handler bodies with this; long work is spawned
/// onto the proc's scope and completes via another message.
pub fn with_handler<R>(f: impl FnOnce() -> R) -> R {
    struct Depth;
    impl Drop for Depth {
        fn drop(&mut self) {
            HANDLER_DEPTH.with(|d| d.set(d.get() - 1));
        }
    }
    HANDLER_DEPTH.with(|d| d.set(d.get() + 1));
    let _g = Depth;
    f()
}

// ---- the minimal supervisor (Target 5) ----------------------------------------

/// Restart policy: at most `max_restarts` abnormal exits inside any
/// sliding `window` before the supervisor gives up.
#[derive(Debug, Clone, Copy)]
pub struct RestartPolicy {
    /// Abnormal exits tolerated within the window.
    pub max_restarts: u32,
    /// The sliding window.
    pub window: Duration,
}

/// What [`supervise`] concluded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Supervised {
    /// The child completed (normal or orderly-cancelled); its final
    /// reason.
    Done(ProcExit),
    /// N-times-in-window exhausted: the give-up ESCALATES by
    /// returning to the caller — one level up, ultimately the root
    /// supervisor (richer strategy trees are `dae8ea0` stdlib; flat beats
    /// deep).
    GaveUp {
        /// The child's final abnormal reason.
        last: ProcExit,
        /// Restarts spent before giving up.
        restarts: u32,
    },
}

/// The minimal restart-capable supervisor: spawn the child via
/// `factory`, monitor it, restart on abnormal exit within
/// [`RestartPolicy`], give up and escalate past the budget. Runs on
/// the calling task (supervisors are just code over links/monitors).
pub fn supervise(
    name: &str,
    policy: RestartPolicy,
    mut factory: impl FnMut() -> Box<dyn FnOnce(&TaskCtx) -> ProcOutcome + Send>,
) -> Supervised {
    let mut restarts: Vec<Instant> = Vec::new();
    loop {
        let child = spawn_proc(name, factory());
        let m = monitor(child).expect("freshly spawned child");
        let reason = match m.recv() {
            Ok(word) => ProcExit::decode(word),
            // The supervisor itself was cancelled: stop supervising;
            // the child keeps its own fate.
            Err(_) => return Supervised::Done(ProcExit::Cancelled),
        };
        if !reason.is_abnormal() {
            return Supervised::Done(reason);
        }
        let now = Instant::now();
        restarts.retain(|t| now.duration_since(*t) < policy.window);
        if restarts.len() as u32 >= policy.max_restarts {
            return Supervised::GaveUp {
                last: reason,
                restarts: restarts.len() as u32,
            };
        }
        restarts.push(now);
    }
}

// ---- the C entry surface -------------------------------------------------
//
// Frozen ahead of consumption (the s28/s32/`f0da6e6` pattern): codegen's
// proc lowering will emit calls to these symbols once c05 typing and
// the conc lowering land; the surface is fixed here first. Stale ids
// fault cleanly as trap(stale-handle) (X5). A no-proc binary carries
// none of these symbols (pay-for-what-you-use — driver test).

use core::ffi::c_void;

/// Spawn `entry(env)` as a proc under the root supervisor; returns
/// the proc id. `entry` returns 0 for normal completion (value 0 in
/// v0 — typed completion values ride the `dae8ea0` row work) or an error
/// tag (`[abi.err]`). Kill teardown for compiled bodies is deferred
/// to the codegen sprint that lowers the no-defer branch — C frames
/// are never unwound (`[conc.cancel.c]`), so blocking points inside
/// `entry` surface the cancelled status value instead.
///
/// # Safety
///
/// `entry` must be callable with `env` (which moves); `name`
/// must address `name_len` readable bytes when non-null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_proc_spawn(
    entry: unsafe extern "C" fn(*mut c_void) -> i64,
    env: *mut c_void,
    name: *const u8,
    name_len: i64,
) -> u64 {
    let name = super::name_from_raw(name, name_len);
    let name = if name.is_empty() {
        "proc".to_string()
    } else {
        name
    };
    let env = pool::SendPtr(env);
    spawn_proc(&name, move |_| {
        // Capture the SendPtr wrapper whole (disjoint capture would
        // otherwise grab the raw, non-Send field).
        let moved_env = env;
        // SAFETY: caller contract — lowered proc body + moved env;
        // entered so that a kill can leave it at its park (wolf-lang#896).
        let tag = unsafe { super::leave::run_compiled(entry, moved_env.0) };
        if tag == 0 {
            ProcOutcome::Value(0)
        } else {
            ProcOutcome::Fail { tag }
        }
    })
}

/// The calling task's proc id, or [`ROOT_DOMAIN`] (0) in the root
/// domain.
#[unsafe(no_mangle)]
pub extern "C" fn __wolf_rt_proc_self() -> u64 {
    current_proc().unwrap_or(ROOT_DOMAIN)
}

/// Monitor `proc`: returns a fresh channel handle delivering the
/// encoded exit reason word. Stale ids trap (stale-handle). The handle
/// is a monitor's (wolf-lang#668, `chan.rs`): every channel shim takes it, and
/// nothing has to free it.
#[unsafe(no_mangle)]
pub extern "C" fn __wolf_rt_proc_monitor(proc: u64) -> *mut c_void {
    match monitor(proc) {
        // wolf-lang#668 (#662): a table handle, not a leaked pointer — the
        // channel goes when its delivery has been received.
        Ok(ch) => super::chan::monitor_handle(ch),
        Err(ProcErr::Stale) => native::__wolf_rt_trap(native::trap_code::STALE_HANDLE),
    }
}

/// Join `proc`: blocks until it exits and returns the encoded exit
/// reason word ([`ProcExit::encode`] — the same word a monitor
/// channel delivers, so one decoder serves both readers). Stale ids
/// trap (stale-handle), like `monitor`'s.
#[unsafe(no_mangle)]
pub extern "C" fn __wolf_rt_proc_join(proc: u64) -> u64 {
    let word = match join(proc) {
        Ok(r) => r.encode(),
        Err(ProcErr::Stale) => native::__wolf_rt_trap(native::trap_code::STALE_HANDLE),
    };
    // wolf-lang#896 (#683): the join is a park; a killed joiner leaves here rather
    // than answer `cancelled` to its `else`.
    // SAFETY: called by compiled code directly; nothing left to drop.
    unsafe { super::leave_if_killed() };
    word
}

/// Link `a` and `b` (`b == 0` spells `w.link()`: the caller's domain,
/// proc or root — `[conc.proc.link.pair]`). Stale ids trap
/// (stale-handle).
#[unsafe(no_mangle)]
pub extern "C" fn __wolf_rt_proc_link(a: u64, b: u64) {
    let b = if b == ROOT_DOMAIN {
        current_proc().unwrap_or(ROOT_DOMAIN)
    } else {
        b
    };
    if link(a, b).is_err() {
        native::__wolf_rt_trap(native::trap_code::STALE_HANDLE);
    }
}

/// Kill `proc` (`[conc.proc.kill]`). Stale ids trap (stale-handle);
/// late kills on an exited proc are no-ops.
#[unsafe(no_mangle)]
pub extern "C" fn __wolf_rt_proc_kill(proc: u64) {
    if kill(proc).is_err() {
        native::__wolf_rt_trap(native::trap_code::STALE_HANDLE);
    }
    // wolf-lang#896 (#683): the kill waits for its target's end; a killer that was
    // itself killed meanwhile leaves here.
    // SAFETY: called by compiled code directly; nothing left to drop.
    unsafe { super::leave_if_killed() };
}

/// Cancel `proc` (`[conc.proc.cancel]`). Stale ids trap.
#[unsafe(no_mangle)]
pub extern "C" fn __wolf_rt_proc_cancel(proc: u64) {
    if cancel(proc).is_err() {
        native::__wolf_rt_trap(native::trap_code::STALE_HANDLE);
    }
}

/// Record `proc` as owed by the calling task's proc ([`owe`]):
/// lowering emits this right after `__wolf_rt_proc_spawn_outcome` for a
/// spawn that raises `[conc.proc.arg]`'s obligation, and for no other.
/// Never parks, never traps.
#[unsafe(no_mangle)]
pub extern "C" fn __wolf_rt_proc_owe(proc: u64) {
    owe(proc);
}

// ---- acceptance tests ----------------------------------------------------

#[cfg(test)]
mod tests {
    use super::super::ChanErr;
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering::SeqCst};

    /// Prediction on the old runtime: the child reaches root death with all
    /// three locks held and stalls. The test never unlocks them; the deadline
    /// path must exit the child without touching them.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn root_grace_bypasses_held_locks() {
        use std::process::{Command, Stdio};

        const CHILD: &str = "WOLF_ROOT_GRACE_LOCK_CHILD";
        const READY: &[u8] = b"root-grace locks held\n";
        if std::env::var_os(CHILD).is_some() {
            let ready = Arc::new(std::sync::Barrier::new(2));
            let holder = ready.clone();
            std::thread::spawn(move || {
                pool::with_injector_locked(|| {
                    let _teardown = registry().lock().unwrap();
                    let _out = std::io::stdout().lock();
                    let _err = std::io::stderr().lock();
                    holder.wait();
                    loop {
                        std::thread::park();
                    }
                });
            });
            ready.wait();
            // SAFETY: the child has a test-owned stdout pipe. A raw write
            // marks the seam without trying to take the held Rust lock.
            assert_eq!(
                unsafe { libc::write(libc::STDOUT_FILENO, READY.as_ptr().cast(), READY.len()) },
                READY.len() as isize
            );
            root_died(ProcExit::Fault { kind: 1 });
            panic!("the first root death returned");
        }
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "task::proc::tests::root_grace_bypasses_held_locks",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(4);
        let code = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status.code();
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                break None;
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        let out = child.wait_with_output().unwrap();
        assert!(
            out.stdout.windows(READY.len()).any(|w| w == READY),
            "child did not reach the locks: {out:?}"
        );
        if code != Some(ROOT_DEATH_EXIT) {
            println!("FAIL root-grace-held-locks: expected 121 after readiness, got {code:?}");
        }
        assert_eq!(code, Some(ROOT_DEATH_EXIT));
        println!("PASS root-grace-held-locks");
    }

    /// Receive one exit reason from a monitor channel, decoded.
    /// Bounded wait for a condition another thread makes true. Tests
    /// that used to sample once after a sleep were the load-flaky
    /// ones (#50): a red gate must mean a red pin, so this WAITS for
    /// the event and fails, naming it, only when it never arrives.
    fn wait_until(what: &str, mut cond: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !cond() {
            assert!(Instant::now() < deadline, "{what} never happened");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn recv_reason(m: &Arc<Chan>) -> ProcExit {
        ProcExit::decode(m.recv().expect("monitor delivers"))
    }

    /// The exit-reason taxonomy, pinned against `[conc.proc.exit]`'s
    /// enumeration (acceptance: "reason taxonomy snapshot-tested")
    /// — and the v0 wire packing round-trips, sign included.
    #[test]
    fn exit_reason_taxonomy_and_packing_snapshot() {
        let reasons = [
            ProcExit::Normal { value: 7 },
            ProcExit::Error { tag: -42 },
            ProcExit::Killed,
            ProcExit::Cancelled,
            ProcExit::Fault {
                kind: native::trap_code::ALLOC_CONTRACT,
            },
        ];
        let shapes: Vec<String> = reasons.iter().map(|r| format!("{r:?}")).collect();
        assert_eq!(
            shapes,
            [
                "Normal { value: 7 }",
                "Error { tag: -42 }",
                "Killed",
                "Cancelled",
                "Fault { kind: 9 }",
            ]
        );
        for (i, r) in reasons.iter().enumerate() {
            assert_eq!(r.kind(), i as u8);
            assert_eq!(ProcExit::decode(r.encode()), *r);
        }
        // The packed words themselves are contract (low byte = kind).
        // fault(alloc-contract)'s word is the one the WIR reason
        // predicates compare against ([conc.proc.exit] mapping):
        // trap kind 9 in the payload, reason class 4 in the low byte.
        assert_eq!(ProcExit::Normal { value: 7 }.encode(), (7 << 8));
        assert_eq!(ProcExit::Killed.encode(), 2);
        assert_eq!(
            ProcExit::Fault {
                kind: native::trap_code::ALLOC_CONTRACT
            }
            .encode(),
            (9 << 8) | 4
        );
    }

    /// Monitor delivers `normal(value)`; the observer outlives the
    /// observed, and a LATE monitor still learns the fate.
    #[test]
    fn monitor_normal_and_late_monitor() {
        let w = spawn_proc("worker", |_| ProcOutcome::Value(7));
        let m = monitor(w).unwrap();
        assert_eq!(recv_reason(&m), ProcExit::Normal { value: 7 });
        // Late monitor: the proc has exited; the tombstone delivers.
        let late = monitor(w).unwrap();
        assert_eq!(recv_reason(&late), ProcExit::Normal { value: 7 });
    }

    /// Crash-cleanup (acceptance): a proc plants regions, then
    /// crashes with an error value. The monitor receives the planted
    /// `error(tag)`, and the region ledger bulk-frees back to its
    /// baseline (walked by ledger, not by object graph).
    #[test]
    fn crash_frees_ledger_and_delivers_planted_error() {
        let (base_count, base_bytes) = ledger_live();
        let probed = Arc::new(Mutex::new((0u64, 0u64)));
        let probe = probed.clone();
        let w = spawn_proc("crasher", move |_| {
            for _ in 0..3 {
                let h = native::__wolf_rt_region_new();
                // SAFETY: fresh live handle; the proc ledger owns it
                // from here (bulk-free reclaims it on exit).
                unsafe {
                    native::__wolf_rt_region_alloc(h, 4096);
                }
            }
            *probe.lock().unwrap() = proc_ledger(current_proc().unwrap());
            ProcOutcome::Fail { tag: 42 }
        });
        let m = monitor(w).unwrap();
        assert_eq!(recv_reason(&m), ProcExit::Error { tag: 42 });
        // Ledger accounting saw all three regions and their bytes.
        let (count, bytes) = *probed.lock().unwrap();
        assert_eq!(count, 3);
        assert!(bytes >= 3 * 4096, "ledger bytes: {bytes}");
        // Crash path is deliver-then-free: THIS proc's ledger empties
        // after delivery, so wait for it. `ledger_live` is process-
        // global and a parallel sibling can hold regions, so the
        // global check is "back to at most baseline", waited for.
        wait_until("this proc's regions being freed", || {
            proc_ledger(w) == (0, 0)
        });
        wait_until("the global ledger returning to baseline", || {
            let (c, b) = ledger_live();
            c <= base_count && b <= base_bytes
        });
    }

    /// THE defer law, kill half (`[conc.proc.kill]`,
    /// `proc_kill_defers.lu`'s runtime twin): a killed proc's blocked
    /// task never runs another line of user code — the defer
    /// stand-in after the blocking point stays unreached — and its
    /// regions free wholesale BEFORE the reason delivers (kill
    /// ordering: free, then deliver).
    #[test]
    fn killed_proc_skips_defers_and_frees_regions() {
        let (base_count, _) = ledger_live();
        let defer_ran = Arc::new(AtomicBool::new(false));
        let blocked = Arc::new(Mutex::new(None::<Arc<Chan>>));
        let (dr, bl) = (defer_ran.clone(), blocked.clone());
        let w = spawn_proc("sleeper", move |_| {
            let h = native::__wolf_rt_region_new();
            // SAFETY: fresh live handle, proc-owned.
            unsafe {
                native::__wolf_rt_region_alloc(h, 1024);
            }
            let ch = Chan::new(0);
            *bl.lock().unwrap() = Some(ch.clone());
            let _ = ch.recv(); // killed here: recv never returns
            dr.store(true, SeqCst); // the defer stand-in — must NOT run
            ProcOutcome::Value(1)
        });
        // Wait until the proc is actually parked at its recv.
        let deadline = Instant::now() + Duration::from_secs(10);
        while blocked.lock().unwrap().is_none() {
            assert!(Instant::now() < deadline, "proc never reached its recv");
            std::thread::sleep(Duration::from_millis(2));
        }
        std::thread::sleep(Duration::from_millis(20)); // let it park
        let m = monitor(w).unwrap();
        kill(w).unwrap();
        assert_eq!(recv_reason(&m), ProcExit::Killed);
        // Kill order is free-then-deliver: by delivery THIS proc's
        // ledger is already empty — that is the ordering under test,
        // and it needs no wait.
        assert_eq!(proc_ledger(w), (0, 0));
        // `ledger_live` is process-global. Under a parallel `cargo
        // test` a sibling test's proc may hold a region at this
        // instant, so the global count is not a same-instant
        // assertion (#50: this line was the flaky one). Wait for it.
        wait_until("the global ledger returning to baseline", || {
            ledger_live().0 <= base_count
        });
        assert!(
            !defer_ran.load(SeqCst),
            "user code ran after the kill ([conc.proc.kill]: defers do not run)"
        );
    }

    /// THE defer law, cancel half (`[conc.proc.cancel]` /
    /// `[conc.cancel.defer]`, `proc_cancel_defers.lu`'s runtime
    /// twin): cancellation surfaces as a VALUE at the blocking point,
    /// the defer stand-in after it DOES run, and the reason is
    /// `cancelled`.
    #[test]
    fn cancelled_proc_runs_defers() {
        let defer_ran = Arc::new(AtomicBool::new(false));
        let blocked = Arc::new(Mutex::new(None::<Arc<Chan>>));
        let (dr, bl) = (defer_ran.clone(), blocked.clone());
        let w = spawn_proc("sleeper", move |_| {
            let ch = Chan::new(0);
            *bl.lock().unwrap() = Some(ch.clone());
            match ch.recv() {
                Err(ChanErr::Cancelled) => {
                    dr.store(true, SeqCst); // the defer stand-in — MUST run
                    ProcOutcome::Cancelled
                }
                other => panic!("expected the cancel value, got {other:?}"),
            }
        });
        let deadline = Instant::now() + Duration::from_secs(10);
        while blocked.lock().unwrap().is_none() {
            assert!(Instant::now() < deadline, "proc never reached its recv");
            std::thread::sleep(Duration::from_millis(2));
        }
        let m = monitor(w).unwrap();
        cancel(w).unwrap();
        assert_eq!(recv_reason(&m), ProcExit::Cancelled);
        assert!(
            defer_ran.load(SeqCst),
            "defers must run under cancellation ([conc.cancel.defer])"
        );
    }

    /// `[conc.proc.cancel]`'s second half: a proc that completes its
    /// value despite cancellation keeps `normal(value)`.
    #[test]
    fn cancelled_proc_completing_keeps_normal() {
        let blocked = Arc::new(Mutex::new(None::<Arc<Chan>>));
        let bl = blocked.clone();
        let w = spawn_proc("stubborn", move |_| {
            let ch = Chan::new(0);
            *bl.lock().unwrap() = Some(ch.clone());
            let _ = ch.recv(); // cancel surfaces here as a value
            ProcOutcome::Value(9) // ...and the body still completes
        });
        let deadline = Instant::now() + Duration::from_secs(10);
        while blocked.lock().unwrap().is_none() {
            assert!(Instant::now() < deadline, "proc never reached its recv");
            std::thread::sleep(Duration::from_millis(2));
        }
        let m = monitor(w).unwrap();
        cancel(w).unwrap();
        assert_eq!(recv_reason(&m), ProcExit::Normal { value: 9 });
    }

    /// A proc that parks on a fresh channel until its proc is killed or
    /// cancelled, then answers `value`.
    fn parked_body(value: i64) -> impl FnOnce(&TaskCtx) -> ProcOutcome + Send + 'static {
        move |_| {
            let ch = Chan::new(0);
            let _ = ch.recv();
            ProcOutcome::Value(value)
        }
    }

    /// `[conc.proc.kill]` step 2 (wolf-lang#730): a killed proc kills
    /// the proc it owes and waits for that proc's end before its own
    /// regions free and its reason is delivered — so by the time `kill`
    /// returns, the owed proc has already exited `killed`, and its
    /// record is gone.
    #[test]
    fn a_killed_proc_kills_and_waits_out_the_proc_it_owes() {
        let child = Arc::new(Mutex::new(None::<u64>));
        let slot = child.clone();
        let p = spawn_proc("owing", move |ctx| {
            let c = spawn_proc("owed", parked_body(1));
            owe(c);
            *slot.lock().unwrap() = Some(c);
            parked_body(2)(ctx)
        });
        wait_until("the owed proc being spawned", || {
            child.lock().unwrap().is_some()
        });
        let c = child.lock().unwrap().expect("spawned");
        let mc = monitor(c).unwrap();
        std::thread::sleep(Duration::from_millis(20)); // let both park
        kill(p).unwrap();
        assert_eq!(
            exited_reason(c),
            Ok(ProcExit::Killed),
            "the owed proc must end before its owner's reason is published"
        );
        assert_eq!(recv_reason(&mc), ProcExit::Killed);
        let reg = registry().lock().unwrap();
        assert!(!reg.owner_of.contains_key(&c) && !reg.owed_by.contains_key(&p));
    }

    /// The rule reaches owed procs only: a proc spawned without the
    /// obligation (scalars, frozen data, `main`'s bytes) may outlive its
    /// spawner and keeps running when the spawner is killed.
    #[test]
    fn a_killed_proc_leaves_a_proc_it_does_not_owe_running() {
        let child = Arc::new(Mutex::new(None::<u64>));
        let slot = child.clone();
        let p = spawn_proc("spawner", move |ctx| {
            let c = spawn_proc("free", parked_body(1));
            *slot.lock().unwrap() = Some(c);
            parked_body(2)(ctx)
        });
        wait_until("the free proc being spawned", || {
            child.lock().unwrap().is_some()
        });
        let c = child.lock().unwrap().expect("spawned");
        std::thread::sleep(Duration::from_millis(20));
        kill(p).unwrap();
        assert!(
            live_proc(c).is_ok(),
            "a proc nobody owes outlives its spawner"
        );
        kill(c).unwrap();
        assert_eq!(exited_reason(c), Ok(ProcExit::Killed));
    }

    /// The contained-trap half of step 2: a proc whose task traps kills
    /// the proc it owes before its `fault(...)` reason is delivered.
    #[test]
    fn a_contained_trap_kills_the_proc_its_proc_owes() {
        let child = Arc::new(Mutex::new(None::<u64>));
        let slot = child.clone();
        let p = spawn_proc("trapping", move |_| {
            let c = spawn_proc("owed", parked_body(1));
            owe(c);
            *slot.lock().unwrap() = Some(c);
            std::thread::sleep(Duration::from_millis(20));
            let h = native::__wolf_rt_region_new();
            // SAFETY: fresh live handle, proc-owned; the cap precedes any
            // allocation, and the second charge is the breach.
            unsafe {
                native::__wolf_rt_region_set_cap(h, 64);
                native::__wolf_rt_region_alloc(h, 64);
                native::__wolf_rt_region_alloc(h, 1);
            }
            unreachable!("the breach must trap at the allocating site");
        });
        let m = monitor(p).unwrap();
        assert_eq!(
            recv_reason(&m),
            ProcExit::Fault {
                kind: native::trap_code::ALLOC_CONTRACT
            }
        );
        let c = child.lock().unwrap().expect("spawned before the trap");
        assert_eq!(
            exited_reason(c),
            Ok(ProcExit::Killed),
            "the owed proc must end before the fault is delivered"
        );
    }

    /// wolf-lang#1641: the count of the kills in progress comes down again
    /// however a killed proc ends, or every call into C and every file call
    /// would pay for that proc for ever.
    #[test]
    fn a_kill_is_over_however_the_proc_ends() {
        type Way = (&'static str, fn(&TaskCtx) -> ProcOutcome);
        type Seen = Mutex<Vec<(&'static str, Arc<ScopeInner>)>>;
        fn until_killed(ctx: &TaskCtx) {
            while !ctx.scope.is_killed() {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        fn breach() -> ProcOutcome {
            let h = native::__wolf_rt_region_new();
            // SAFETY: fresh live handle, proc-owned.
            unsafe { native::__wolf_rt_region_set_cap(h, -1) };
            unreachable!("a negative cap traps");
        }
        let ways: [Way; 5] = [
            ("waits", |_| {
                let _ = Chan::new(0).recv();
                ProcOutcome::Value(0)
            }),
            ("answers all the same", |ctx| {
                until_killed(ctx);
                ProcOutcome::Value(3)
            }),
            ("panics", |ctx| {
                until_killed(ctx);
                panic!("killed, and then this");
            }),
            ("faults after the kill", |ctx| {
                until_killed(ctx);
                breach()
            }),
            ("faults by itself", |_| breach()),
        ];
        let scopes: Arc<Seen> = Arc::default();
        for (name, body) in ways {
            let (seen, ready) = (scopes.clone(), Chan::new(1));
            let tell = ready.clone();
            let p = spawn_proc(name, move |ctx| {
                seen.lock().unwrap().push((name, ctx.scope.clone()));
                tell.send(1).expect("the test listens");
                body(ctx)
            });
            ready.recv().expect("the proc runs");
            // Twice, and once more when it is gone: none may count twice.
            let _ = kill(p);
            let _ = kill(p);
            let _ = join(p);
            let _ = kill(p);
        }
        let end = Instant::now() + Duration::from_secs(5);
        let open = || -> Vec<&str> {
            let all = scopes.lock().unwrap();
            assert_eq!(all.len(), 5);
            assert!(all.iter().all(|(_, s)| s.is_killed()));
            let still = all.iter().filter(|(_, s)| s.kill_open.load(SeqCst));
            still.map(|&(n, _)| n).collect()
        };
        while !open().is_empty() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(open(), Vec::<&str>::new(), "kills still counted");
    }

    /// An owed proc that exits drops its record: a proc that spawns and
    /// joins many owes nothing once each is joined.
    #[test]
    fn an_owed_proc_s_record_drops_when_it_exits() {
        let p = spawn_proc("joining", |_| {
            let go = Chan::new(0);
            let rx = go.clone();
            let c = spawn_proc("owed", move |_| {
                let _ = rx.recv();
                ProcOutcome::Value(3)
            });
            owe(c);
            let owed_while_live = registry().lock().unwrap().owner_of.contains_key(&c);
            go.send(1).expect("the owed proc receives");
            let got = join(c);
            let owed_after = registry().lock().unwrap().owner_of.contains_key(&c);
            match (owed_while_live, got, owed_after) {
                (true, Ok(ProcExit::Normal { value: 3 }), false) => ProcOutcome::Value(0),
                other => panic!("record while live / join / record after: {other:?}"),
            }
        });
        let m = monitor(p).unwrap();
        assert_eq!(recv_reason(&m), ProcExit::Normal { value: 0 });
    }

    /// `[conc.proc.join]` (wolf-lang#732): a cancellation of the JOINING
    /// task is forwarded to the joined proc, and the join keeps waiting
    /// and answers that proc's own reason — here `normal(5)`, because the
    /// joined proc completes despite the cancellation.
    #[test]
    fn a_cancelled_joiner_forwards_the_cancellation_and_waits_for_the_exit() {
        let forwarded = Arc::new(AtomicBool::new(false));
        let joined = Arc::new(Mutex::new(None::<u64>));
        let (fw, slot) = (forwarded.clone(), joined.clone());
        let joiner = spawn_proc("joiner", move |_| {
            let c = spawn_proc("joined", move |_| {
                let ch = Chan::new(0);
                match ch.recv() {
                    Err(ChanErr::Cancelled) => {
                        fw.store(true, SeqCst);
                        std::thread::sleep(Duration::from_millis(30));
                        ProcOutcome::Value(5)
                    }
                    other => panic!("the joined proc expected the forwarded cancel: {other:?}"),
                }
            });
            *slot.lock().unwrap() = Some(c);
            match join(c) {
                Ok(ProcExit::Normal { value }) => ProcOutcome::Value(value),
                other => panic!("the join answered {other:?} before its proc exited"),
            }
        });
        wait_until("the joined proc being spawned", || {
            joined.lock().unwrap().is_some()
        });
        std::thread::sleep(Duration::from_millis(20)); // let the joiner park
        let m = monitor(joiner).unwrap();
        cancel(joiner).unwrap();
        assert_eq!(recv_reason(&m), ProcExit::Normal { value: 5 });
        assert!(
            forwarded.load(SeqCst),
            "the join forwards its task's cancellation"
        );
    }

    /// A panicking proc task becomes `error(TRAP_ERROR_TAG)` — trap
    /// containment at the proc boundary, not process death.
    #[test]
    fn proc_trap_becomes_error_reason() {
        let w = spawn_proc("boom", |_| -> ProcOutcome {
            panic!("contained at the proc boundary")
        });
        let m = monitor(w).unwrap();
        assert_eq!(
            recv_reason(&m),
            ProcExit::Error {
                tag: TRAP_ERROR_TAG
            }
        );
    }

    /// The whole trap-containment path, rt-level (wolf-lang#204, #187): a proc
    /// breaches its region cap — `__wolf_rt_region_alloc` fires
    /// `trap(alloc-contract)` at the site, the containment seam
    /// contains it at the proc boundary, and the monitor reads
    /// `fault(alloc-contract)` at the join. At-cap-exactly is not the
    /// breach (the 64-byte charge against cap 64 succeeds); the next
    /// charge is. Fault teardown is KILL-ordered ([mem.region.cap.3]):
    /// by delivery the breaching proc's ledger is already empty — the
    /// same no-wait assertion the kill test makes.
    #[test]
    fn region_cap_breach_contained_as_fault_at_join() {
        let w = spawn_proc("breacher", |_| {
            let h = native::__wolf_rt_region_new();
            // SAFETY: fresh live handle, proc-owned; set_cap precedes
            // any allocation (the lowering's creation-time contract).
            unsafe {
                native::__wolf_rt_region_set_cap(h, 64);
                let at_cap = native::__wolf_rt_region_alloc(h, 64);
                assert!(!at_cap.is_null(), "cap == charged is not a breach");
                // The next byte IS the breach: traps, never returns.
                native::__wolf_rt_region_alloc(h, 1);
            }
            unreachable!("the breach must trap at the allocating site");
        });
        let m = monitor(w).unwrap();
        assert_eq!(
            recv_reason(&m),
            ProcExit::Fault {
                kind: native::trap_code::ALLOC_CONTRACT
            }
        );
        // Free-then-deliver: the reclaimed charge precedes the reason.
        assert_eq!(proc_ledger(w), (0, 0));
    }

    /// The cap's domain half ([mem.region.cap.2]): a negative budget
    /// is the same allocation-contract violation, at the CREATING
    /// site — and inside a proc it is contained the same way.
    #[test]
    fn negative_cap_contained_as_fault() {
        let w = spawn_proc("neg-cap", |_| {
            let h = native::__wolf_rt_region_new();
            // SAFETY: fresh live handle.
            unsafe { native::__wolf_rt_region_set_cap(h, -1) };
            unreachable!("a negative cap must trap at the creating site");
        });
        let m = monitor(w).unwrap();
        assert_eq!(
            recv_reason(&m),
            ProcExit::Fault {
                kind: native::trap_code::ALLOC_CONTRACT
            }
        );
    }

    /// A faulted partner is a dead partner: `fault(kind)` propagates
    /// over links like every abnormal reason (`[conc.proc.2]`).
    #[test]
    fn fault_propagates_over_links() {
        let blocked = Arc::new(Mutex::new(None::<Arc<Chan>>));
        let bl = blocked.clone();
        let b = spawn_proc("partner", move |_| {
            let ch = Chan::new(0);
            *bl.lock().unwrap() = Some(ch.clone());
            let _ = ch.recv();
            ProcOutcome::Value(0)
        });
        let deadline = Instant::now() + Duration::from_secs(10);
        while blocked.lock().unwrap().is_none() {
            assert!(Instant::now() < deadline, "partner never parked");
            std::thread::sleep(Duration::from_millis(2));
        }
        let a = spawn_proc("faulter", |_| {
            let h = native::__wolf_rt_region_new();
            // SAFETY: fresh live handle.
            unsafe {
                native::__wolf_rt_region_set_cap(h, 0);
                // cap 0: every charge breaches ([mem.region.cap.2]).
                native::__wolf_rt_region_alloc(h, 1);
            }
            unreachable!("cap 0 must breach on the first charge");
        });
        let ma = monitor(a).unwrap();
        assert_eq!(
            recv_reason(&ma),
            ProcExit::Fault {
                kind: native::trap_code::ALLOC_CONTRACT
            }
        );
        let mb = monitor(b).unwrap();
        link(a, b).unwrap(); // a already faulted: propagates now
        assert_eq!(recv_reason(&mb), ProcExit::Killed);
    }

    /// Link test (acceptance, `[conc.proc.link.pair]`): killing one
    /// of a linked pair takes both down...
    #[test]
    fn link_pair_shares_fate() {
        let sleeper = |bl: Arc<Mutex<Option<Arc<Chan>>>>| {
            move |_: &TaskCtx| {
                let ch = Chan::new(0);
                *bl.lock().unwrap() = Some(ch.clone());
                let _ = ch.recv();
                ProcOutcome::Value(0)
            }
        };
        let (bla, blb) = (Arc::new(Mutex::new(None)), Arc::new(Mutex::new(None)));
        let a = spawn_proc("a", sleeper(bla.clone()));
        let b = spawn_proc("b", sleeper(blb.clone()));
        link(a, b).unwrap();
        link(a, b).unwrap(); // idempotent per pair
        let deadline = Instant::now() + Duration::from_secs(10);
        while bla.lock().unwrap().is_none() || blb.lock().unwrap().is_none() {
            assert!(Instant::now() < deadline, "procs never parked");
            std::thread::sleep(Duration::from_millis(2));
        }
        let m = monitor(b).unwrap();
        kill(a).unwrap();
        assert_eq!(recv_reason(&m), ProcExit::Killed);
    }

    /// ...unless trapped: trap converts the link kill to a message,
    /// and the trapping partner lives on to complete normally.
    #[test]
    fn link_trap_converts_kill_to_message() {
        let blocked = Arc::new(Mutex::new(None::<Arc<Chan>>));
        let bl = blocked.clone();
        let a = spawn_proc("doomed", move |_| {
            let ch = Chan::new(0);
            *bl.lock().unwrap() = Some(ch.clone());
            let _ = ch.recv();
            ProcOutcome::Value(0)
        });
        let mailbox = Chan::new(1);
        let mb = mailbox.clone();
        let b = spawn_proc("trapper", move |_| {
            // The supervisor shape: receive the partner's death as a
            // message, then finish normally.
            match mb.recv() {
                Ok(word) => match ProcExit::decode(word) {
                    ProcExit::Killed => ProcOutcome::Value(77),
                    other => ProcOutcome::Fail {
                        tag: i64::from(other.kind()),
                    },
                },
                Err(_) => ProcOutcome::Fail { tag: -9 },
            }
        });
        set_trap_exit(b, mailbox).unwrap();
        link(a, b).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while blocked.lock().unwrap().is_none() {
            assert!(Instant::now() < deadline, "proc never parked");
            std::thread::sleep(Duration::from_millis(2));
        }
        let m = monitor(b).unwrap();
        kill(a).unwrap();
        assert_eq!(recv_reason(&m), ProcExit::Normal { value: 77 });
    }

    /// Supervisor test (acceptance): a crash-looping child restarts
    /// N times within the window, then the give-up escalates to the
    /// caller; a child that recovers completes.
    #[test]
    fn supervisor_restarts_then_gives_up() {
        let policy = RestartPolicy {
            max_restarts: 3,
            window: Duration::from_secs(600),
        };
        let spawns = Arc::new(Mutex::new(0u32));
        let counter = spawns.clone();
        let verdict = supervise("crashloop", policy, move || {
            *counter.lock().unwrap() += 1;
            Box::new(|_: &TaskCtx| ProcOutcome::Fail { tag: 5 })
        });
        assert_eq!(
            verdict,
            Supervised::GaveUp {
                last: ProcExit::Error { tag: 5 },
                restarts: 3
            }
        );
        // Initial spawn + 3 restarts.
        assert_eq!(*spawns.lock().unwrap(), 4);

        // Recovery: fail once, then complete.
        let attempts = Arc::new(Mutex::new(0u32));
        let counter = attempts.clone();
        let verdict = supervise("flaky", policy, move || {
            let mut n = counter.lock().unwrap();
            *n += 1;
            let fail = *n == 1;
            Box::new(move |_: &TaskCtx| {
                if fail {
                    ProcOutcome::Fail { tag: 1 }
                } else {
                    ProcOutcome::Value(11)
                }
            })
        });
        assert_eq!(verdict, Supervised::Done(ProcExit::Normal { value: 11 }));
    }

    /// Handler atomicity (acceptance): a handler calling a blocking
    /// primitive trips the debug-assert (surfacing as the task's
    /// Panicked reason); the spawn-and-message pattern passes the
    /// same scenario.
    #[test]
    #[cfg(debug_assertions)]
    fn handler_blocking_debug_asserts_and_spawn_pattern_passes() {
        use super::super::scope;
        // The violation: block inside a handler.
        let r = scope("handler-violation", |s| {
            s.spawn("handler", |_| {
                let ch = Chan::new(0);
                with_handler(|| {
                    let _ = ch.recv(); // debug-asserts in blocking()
                });
                ExitReason::Normal
            });
        });
        assert_eq!(r, Err(ExitReason::Panicked));

        // The sanctioned shape: the handler spawns the blocking work
        // onto the scope; completion arrives as a message.
        let done = Chan::new(1);
        let tx = done.clone();
        let r = scope("handler-spawns", |s| {
            let s2 = s.clone();
            s.spawn("handler", move |_| {
                with_handler(|| {
                    // Atomic, non-blocking: spawn the long work.
                    let tx = tx.clone();
                    s2.spawn("worker", move |_| {
                        tx.send(1).unwrap();
                        ExitReason::Normal
                    });
                });
                ExitReason::Normal
            });
        });
        assert!(r.is_ok());
        assert_eq!(done.recv(), Ok(1));
    }

    /// Stale ids fault cleanly (X5 spirit): a forged id is an error
    /// value on the Rust surface (the C surface traps stale-handle).
    #[test]
    fn stale_ids_fault_cleanly() {
        let forged = pack_id(1, 0xFFFF_FF00);
        assert_eq!(kill(forged), Err(ProcErr::Stale));
        assert_eq!(cancel(forged), Err(ProcErr::Stale));
        assert!(monitor(forged).is_err());
        assert_eq!(link(forged, ROOT_DOMAIN), Err(ProcErr::Stale));
        // Wrong generation: same slot space, different word.
        let wrong_gen = 7u64 << 32;
        assert_eq!(kill(wrong_gen), Err(ProcErr::Stale));
    }

    /// Late kill on an exited proc is a no-op: the recorded reason
    /// stands.
    #[test]
    fn late_kill_is_noop() {
        let w = spawn_proc("done", |_| ProcOutcome::Value(3));
        let m = monitor(w).unwrap();
        assert_eq!(recv_reason(&m), ProcExit::Normal { value: 3 });
        kill(w).unwrap();
        let m2 = monitor(w).unwrap();
        assert_eq!(recv_reason(&m2), ProcExit::Normal { value: 3 });
    }

    /// The region ledger moves with the word (`[conc.chan.move]`
    /// ledger half): transfer detaches from the donor; adopt attaches
    /// to the receiver.
    #[test]
    fn ledger_moves_with_region_transfer() {
        let results = Chan::new(1);
        let tx = results.clone();
        let donor = spawn_proc("donor", move |_| {
            let h = native::__wolf_rt_region_new();
            // SAFETY: live handle, moved through the channel.
            unsafe {
                native::__wolf_rt_region_alloc(h, 512);
                tx.send_region(h).unwrap();
            }
            ProcOutcome::Value(0)
        });
        let dm = monitor(donor).unwrap();
        assert_eq!(recv_reason(&dm), ProcExit::Normal { value: 0 });
        // The donor exited; its ledger did NOT free the in-flight
        // region (ownership left at the send).
        let word = results.recv().unwrap();
        let h = pool::SendPtr(word as *mut core::ffi::c_void);
        let receiver = spawn_proc("receiver", move |_| {
            let moved = h;
            // SAFETY: the in-flight handle just received; adopt then
            // let proc exit bulk-free it.
            unsafe {
                __wolf_rt_region_adopt(moved.0);
            }
            let (count, _) = proc_ledger(current_proc().unwrap());
            ProcOutcome::Value(i64::try_from(count).unwrap())
        });
        let rm = monitor(receiver).unwrap();
        // The receiver's ledger counted the adopted region...
        assert_eq!(recv_reason(&rm), ProcExit::Normal { value: 1 });
        // ...and bulk-free on its exit reclaimed it (poll: crash path
        // frees after delivery).
        let deadline = Instant::now() + Duration::from_secs(10);
        while proc_ledger(receiver) != (0, 0) {
            assert!(Instant::now() < deadline, "adopted region never freed");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// The seam sees the proc kinds (spec/07 append): proc.spawn,
    /// proc.kill, proc.exit with the reason class.
    #[test]
    fn seam_observes_proc_events() {
        use super::super::hooks::test_hook;
        let _serial = test_hook::SERIAL
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let seen: Arc<Mutex<Vec<SchedEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = seen.clone();
        test_hook::set_test_hook(Some(Box::new(move |ev| {
            if matches!(
                ev,
                SchedEvent::ProcSpawn { .. }
                    | SchedEvent::ProcKill { .. }
                    | SchedEvent::ProcExit { .. }
            ) {
                sink.lock().unwrap().push(*ev);
            }
        })));
        let blocked = Arc::new(Mutex::new(None::<Arc<Chan>>));
        let bl = blocked.clone();
        let w = spawn_proc("observed", move |_| {
            let ch = Chan::new(0);
            *bl.lock().unwrap() = Some(ch.clone());
            let _ = ch.recv();
            ProcOutcome::Value(0)
        });
        let deadline = Instant::now() + Duration::from_secs(10);
        while blocked.lock().unwrap().is_none() {
            assert!(Instant::now() < deadline, "proc never parked");
            std::thread::sleep(Duration::from_millis(2));
        }
        kill(w).unwrap();
        // The exit-reason determination is asynchronous to `kill`:
        // teardown reaches the blocked recv at its next poll (the 5ms
        // backstop), so wait for proc.exit before asserting — the
        // event's EXISTENCE is the contract, not its promptness.
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if seen
                .lock()
                .unwrap()
                .contains(&SchedEvent::ProcExit { proc: w, kind: 2 })
            {
                break;
            }
            assert!(Instant::now() < deadline, "proc.exit never observed");
            std::thread::sleep(Duration::from_millis(2));
        }
        test_hook::set_test_hook(None);
        let seen = seen.lock().unwrap();
        assert!(seen.contains(&SchedEvent::ProcSpawn { proc: w }));
        assert!(seen.contains(&SchedEvent::ProcKill { proc: w }));
        assert!(seen.contains(&SchedEvent::ProcExit { proc: w, kind: 2 }));
    }

    /// The C symbol surface: spawn → self/monitor round trip; the
    /// entry's tag crosses as `error(tag)` per `[abi.err]`.
    #[test]
    fn c_surface_round_trip() {
        unsafe extern "C" fn ok_body(_env: *mut core::ffi::c_void) -> i64 {
            0
        }
        unsafe extern "C" fn err_body(_env: *mut core::ffi::c_void) -> i64 {
            13
        }
        // SAFETY: entry points used per their documented contracts.
        unsafe {
            let name = b"c-proc";
            let a = __wolf_rt_proc_spawn(ok_body, std::ptr::null_mut(), name.as_ptr(), 6);
            let ma = __wolf_rt_proc_monitor(a);
            let mut word = 0u64;
            assert_eq!(super::super::__wolf_rt_chan_recv(ma, &raw mut word), 0);
            assert_eq!(ProcExit::decode(word), ProcExit::Normal { value: 0 });
            super::super::__wolf_rt_chan_free(ma);

            let b = __wolf_rt_proc_spawn(err_body, std::ptr::null_mut(), name.as_ptr(), 6);
            let mb = __wolf_rt_proc_monitor(b);
            assert_eq!(super::super::__wolf_rt_chan_recv(mb, &raw mut word), 0);
            assert_eq!(ProcExit::decode(word), ProcExit::Error { tag: 13 });
            super::super::__wolf_rt_chan_free(mb);
        }
        // The root domain spells 0 outside any proc.
        assert_eq!(__wolf_rt_proc_self(), ROOT_DOMAIN);
    }

    /// wolf-lang#668 (wolf-lang#662): the exit words answer every index the way
    /// a plain vector would — through packing, a proc still running in
    /// a packed block, and reasons that do not repeat.
    #[test]
    fn exit_words_answer_like_a_vector() {
        let mut words = ExitWords::new();
        let mut model: Vec<u64> = Vec::new();
        let check = |words: &ExitWords, model: &[u64]| {
            for (i, &w) in model.iter().enumerate() {
                assert_eq!(words.get(i), Some(w), "index {i}");
            }
            assert_eq!(words.get(model.len()), None);
        };
        let normal0 = ProcExit::Normal { value: 0 }.encode();
        let fault = ProcExit::Fault { kind: 3 }.encode();
        // Block 0: everyone ends alike, but two stragglers and one
        // fault; exits arrive out of order.
        for _ in 0..BLOCK {
            assert_eq!(words.push_running(), model.len());
            model.push(RUNNING);
        }
        for i in (0..BLOCK).rev() {
            if i == 7 || i == 300 {
                continue;
            }
            let w = if i == 100 { fault } else { normal0 };
            words.set(i, w);
            model[i] = w;
        }
        // Block 1: a reason of its own for every proc.
        for k in 0..BLOCK {
            let i = words.push_running();
            model.push(RUNNING);
            let w = ProcExit::Normal {
                value: k as i64 + 1,
            }
            .encode();
            words.set(i, w);
            model[i] = w;
        }
        // A third block opens; the first two are full.
        let tail = words.push_running();
        model.push(RUNNING);
        check(&words, &model);
        // Block 0 packs once its last exits make it full-and-quiet:
        // the stragglers are exceptions until they exit.
        words.set(300, normal0);
        model[300] = normal0;
        assert!(
            matches!(&words.blocks[0], Block::Packed { common, others }
                if *common == normal0 && others.len() == 2),
            "a block that ended alike is one word and its exceptions"
        );
        check(&words, &model);
        words.set(7, fault);
        model[7] = fault;
        check(&words, &model);
        assert!(matches!(&words.blocks[0], Block::Packed { others, .. } if others.len() == 2));
        // Distinct reasons do not pack, and stay exact.
        assert!(matches!(&words.blocks[1], Block::Open(w) if w.len() == BLOCK));
        words.set(tail, normal0);
        model[tail] = normal0;
        check(&words, &model);
    }

    /// The bound the packing buys: a million procs that end alike keep
    /// a block entry per 512, not a word each.
    #[test]
    fn procs_that_end_alike_share_a_word() {
        let mut words = ExitWords::new();
        let normal0 = ProcExit::Normal { value: 0 }.encode();
        for _ in 0..1_000_000 {
            let i = words.push_running();
            words.set(i, normal0);
        }
        let open = words
            .blocks
            .iter()
            .filter(|b| matches!(b, Block::Open(_)))
            .count();
        assert!(open <= 1, "{open} blocks kept a word a proc");
        assert_eq!(words.get(999_999), Some(normal0));
        assert_eq!(words.get(0), Some(normal0));
    }

    /// wolf-lang#668 (wolf-lang#662): a monitor's handle is a table number, and
    /// the table lets the channel go exactly when nothing can tell —
    /// kept while the proc owes it a delivery and while the delivery
    /// sits unread, dropped once it has been received, and an ordinary
    /// (empty) channel again for any later call.
    #[test]
    fn a_monitor_channel_is_dropped_once_received() {
        use super::super::chan::monitor_held;
        use super::super::{
            __wolf_rt_chan_close, __wolf_rt_chan_free, __wolf_rt_chan_recv, __wolf_rt_chan_send,
        };
        unsafe extern "C" fn ok_body(_env: *mut core::ffi::c_void) -> i64 {
            0
        }
        // The channel goes when its LAST holder lets go — the call
        // that received, or the exit sequence a moment after its send — so
        // "dropped" is waited for, briefly.
        fn dropped(m: *mut core::ffi::c_void) -> bool {
            let deadline = Instant::now() + Duration::from_secs(10);
            while monitor_held(m) {
                if Instant::now() > deadline {
                    return false;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            true
        }
        let gate = Chan::new(0);
        let g = gate.clone();
        let parked = spawn_proc("parked", move |_| {
            let _ = g.recv();
            ProcOutcome::Value(7)
        });
        // SAFETY: entry points used per their documented contracts.
        unsafe {
            let m = __wolf_rt_proc_monitor(parked);
            assert_eq!(m as usize & 1, 1, "a monitor handle is an odd word");
            assert!(monitor_held(m), "kept while the proc runs");
            // A copy is the same number; freeing it frees nothing.
            assert_eq!(super::super::__wolf_rt_chan_clone(m), m);
            __wolf_rt_chan_free(m);
            assert!(monitor_held(m), "kept: the delivery is still owed");
            gate.send(0).unwrap();
            // The receive parks until the exit sequence delivers.
            let mut word = 0u64;
            assert_eq!(__wolf_rt_chan_recv(m, &raw mut word), 0);
            assert_eq!(ProcExit::decode(word), ProcExit::Normal { value: 7 });
            assert!(dropped(m), "dropped: received, empty, unreferenced");

            // The spent handle is an empty channel, not a dead one: a
            // word sent through it is held and comes back, then it is
            // dropped again.
            assert_eq!(__wolf_rt_chan_send(m, 42), 0);
            assert!(monitor_held(m), "kept: a word is buffered");
            assert_eq!(__wolf_rt_chan_recv(m, &raw mut word), 0);
            assert_eq!(word, 42);
            assert!(dropped(m));

            // A closed monitor stays closed (the table keeps what a
            // fresh channel would not reproduce).
            let late = __wolf_rt_proc_monitor(parked);
            assert_ne!(late, m, "a serial is never reused");
            __wolf_rt_chan_close(late);
            assert_eq!(__wolf_rt_chan_recv(late, &raw mut word), 0, "drains first");
            assert_eq!(ProcExit::decode(word), ProcExit::Normal { value: 7 });
            assert_eq!(__wolf_rt_chan_recv(late, &raw mut word), 1, "then closed");
            assert!(monitor_held(late));

            // 2,000 monitored procs: every channel is gone afterwards.
            let mut handles = Vec::new();
            for _ in 0..2_000 {
                let p = __wolf_rt_proc_spawn(ok_body, std::ptr::null_mut(), b"p".as_ptr(), 1);
                let h = __wolf_rt_proc_monitor(p);
                assert_eq!(__wolf_rt_chan_recv(h, &raw mut word), 0);
                handles.push(h);
            }
            assert!(handles.iter().all(|&h| dropped(h)));
        }
    }

    /// `current_proc` attributes nested scopes to their proc, and the
    /// root domain to none.
    #[test]
    fn current_proc_attribution() {
        assert_eq!(current_proc(), None);
        let seen = Arc::new(Mutex::new((None, None)));
        let sink = seen.clone();
        let w = spawn_proc("attributed", move |_| {
            let outer = current_proc();
            let inner = Arc::new(Mutex::new(None));
            let i2 = inner.clone();
            let r = super::super::scope("nested", |s| {
                s.spawn("child", move |_| {
                    *i2.lock().unwrap() = current_proc();
                    ExitReason::Normal
                });
            });
            assert!(r.is_ok());
            *sink.lock().unwrap() = (outer, *inner.lock().unwrap());
            ProcOutcome::Value(0)
        });
        let m = monitor(w).unwrap();
        assert_eq!(recv_reason(&m), ProcExit::Normal { value: 0 });
        assert_eq!(*seen.lock().unwrap(), (Some(w), Some(w)));
    }

    /// wolf-lang#430 (`[conc.proc.join]`, wolf-lang#110): the blocking join
    /// answers the SAME reason a monitor would, and it answers it for
    /// every class — the ok half is `normal`'s value, everything else
    /// is an abnormal class the lowering turns into a row tag.
    #[test]
    fn join_answers_every_exit_class() {
        let v = spawn_proc("joined-value", |_| ProcOutcome::Value(42));
        assert_eq!(join(v).expect("live proc"), ProcExit::Normal { value: 42 });
        let e = spawn_proc("joined-error", |_| ProcOutcome::Fail { tag: 7 });
        assert_eq!(join(e).expect("live proc"), ProcExit::Error { tag: 7 });
        let c = spawn_proc("joined-cancel", |_| ProcOutcome::Cancelled);
        assert_eq!(join(c).expect("live proc"), ProcExit::Cancelled);
    }

    /// A join AFTER the proc has already exited is not a lost wakeup:
    /// `monitor` serves the tombstone, so the join returns at once
    /// with the recorded reason. This is the property that lets a
    /// program spawn, do other work, and join last.
    #[test]
    fn join_after_exit_reads_the_tombstone() {
        let w = spawn_proc("already-gone", |_| ProcOutcome::Value(5));
        let m = monitor(w).unwrap();
        assert_eq!(recv_reason(&m), ProcExit::Normal { value: 5 });
        // The proc is provably exited before the join is issued.
        assert_eq!(join(w).expect("tombstone"), ProcExit::Normal { value: 5 });
    }

    /// A stale id is the caller's fault, exactly as `monitor`'s is —
    /// the C shim turns this into `trap(stale-handle)`.
    #[test]
    fn join_of_a_stale_id_is_stale() {
        assert_eq!(join(u64::MAX), Err(ProcErr::Stale));
    }

    /// wolf-lang#1249 step 3: a proc's reason waits for its last task.
    /// The body returns while a task it spawned still sleeps; the monitor
    /// must not hear the reason before that task has set its flag.
    #[test]
    fn the_exit_waits_for_the_last_task() {
        let flag = Arc::new(AtomicBool::new(false));
        let f = flag.clone();
        let w = spawn_proc("outlived", move |ctx| {
            pool::spawn_task(
                &ctx.scope,
                "outliving",
                Body::Rust(Box::new(move |_| {
                    std::thread::sleep(Duration::from_millis(50));
                    f.store(true, SeqCst);
                    ExitReason::Normal
                })),
            );
            ProcOutcome::Value(3)
        });
        let m = monitor(w).unwrap();
        assert_eq!(recv_reason(&m), ProcExit::Normal { value: 3 });
        assert!(
            flag.load(SeqCst),
            "the reason came before the proc's last task had ended"
        );
    }

    /// wolf-lang#1249 step 3: under load the exit runs once a proc, after
    /// its last task. A thousand procs each end eight tasks together: the
    /// body spawns seven that wait on a gate, opens it and returns, and
    /// every one of the eight counts itself out as its last act. Each
    /// monitor receives one reason, when all eight have counted, and no
    /// second one.
    #[test]
    fn the_exit_runs_once_under_load() {
        use super::super::Selected;
        use std::sync::atomic::AtomicUsize;
        const PROCS: usize = 1_000;
        const TASKS: usize = 8;
        let mut watched = Vec::with_capacity(PROCS);
        for i in 0..PROCS {
            let done = Arc::new(AtomicUsize::new(0));
            let d = done.clone();
            let w = spawn_proc(&format!("loaded{i}"), move |ctx| {
                let gate = Arc::new(super::super::Gate::new());
                for t in 1..TASKS {
                    let (g, d) = (gate.clone(), d.clone());
                    pool::spawn_task(
                        &ctx.scope,
                        &format!("loaded{i}-{t}"),
                        Body::Rust(Box::new(move |ctx| {
                            g.wait(ctx);
                            d.fetch_add(1, SeqCst);
                            ExitReason::Normal
                        })),
                    );
                }
                gate.open();
                d.fetch_add(1, SeqCst);
                ProcOutcome::Value(i as i64)
            });
            watched.push((monitor(w).unwrap(), done));
        }
        for (i, (m, done)) in watched.iter().enumerate() {
            assert_eq!(
                recv_reason(m),
                ProcExit::Normal { value: i as i64 },
                "proc {i}"
            );
            assert_eq!(
                done.load(SeqCst),
                TASKS,
                "proc {i}: the reason came before its last task had ended"
            );
        }
        std::thread::sleep(Duration::from_millis(50));
        for (i, (m, _)) in watched.iter().enumerate() {
            assert!(
                matches!(select(&[Arm::Recv(m)], None, true), Selected::Else),
                "proc {i}: a second reason"
            );
        }
    }

    /// wolf-lang#1249 step 3 (`[os.proc.fork]`): a proc's teardown keeps
    /// the fork's busy rule to its last act. In a copy of this test binary
    /// that runs this row alone, so the process-wide task count is the
    /// proc's own, the exit sequence is held at a point and a real fork is
    /// tried there; it must answer `busy`. Two windows: a proc whose body
    /// returns, held after the publish and the delivery and before the
    /// free; and a killed proc, held at the sequence's last act, after the
    /// free, the publish and the delivery. After each, the rule must clear.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn the_exit_sequence_holds_the_fork_rule() {
        const NAME: &str = "the_exit_sequence_holds_the_fork_rule";
        if std::env::var_os("WOLF_EXIT_SEAM_CHILD").is_some() {
            fork_rule_windows();
            return;
        }
        let mut child = std::process::Command::new(std::env::current_exe().expect("exe"))
            .args([
                "--exact",
                &format!("task::proc::tests::{NAME}"),
                "--nocapture",
                "--test-threads=1",
            ])
            .env("WOLF_EXIT_SEAM_CHILD", "1")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("re-exec");
        let cap = Instant::now() + Duration::from_secs(60);
        let code = loop {
            if let Some(st) = child.try_wait().expect("the child's status") {
                break st.code();
            }
            if Instant::now() > cap {
                // The child this row started, by its pid.
                let _ = child.kill();
                break None;
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        let out = child.wait_with_output().expect("the child's output");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            code,
            Some(0),
            "{NAME}, in a child of the test binary (None: killed at the 60 s cap):\n{stdout}{stderr}"
        );
        assert_eq!(
            stdout.matches("FORK-WINDOW busy").count(),
            2,
            "both windows ran and were refused:\n{stdout}{stderr}"
        );
    }

    /// The outcome of one fork attempt made off the pool.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    enum ForkTry {
        Busy,
        Refused(i64),
        Forked(i64),
        /// Past the busy rule and waiting in the fork's hold for the
        /// held sequence's worker; the fork lands once it is released.
        Waiting(std::sync::mpsc::Receiver<Result<(i64, i64), i64>>),
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn try_fork() -> ForkTry {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let r = crate::fork::fork();
            if let Ok((0, _)) = r {
                // SAFETY: the forked child ends at once.
                unsafe { libc::_exit(0) };
            }
            let _ = tx.send(r);
        });
        match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(Err(code)) if code == crate::os::proc_code::BUSY => ForkTry::Busy,
            Ok(Err(code)) => ForkTry::Refused(code),
            Ok(Ok((pid, _))) => ForkTry::Forked(pid),
            Err(_) => ForkTry::Waiting(rx),
        }
    }

    /// Reap a child a failed window forked.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn reap_forked(pid: i64) {
        let mut status = 0;
        // SAFETY: waitpid on the child this process just forked.
        unsafe { libc::waitpid(pid as libc::pid_t, &mut status, 0) };
    }

    /// [`the_exit_sequence_holds_the_fork_rule`]'s body, in its own process.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn fork_rule_windows() {
        use exit_seam::At;
        let windows = [
            (
                "a proc whose body returns, held after the delivery and before the free",
                At::BeforeFree,
                false,
            ),
            (
                "a killed proc, held at the sequence's last act",
                At::LastAct,
                true,
            ),
        ];
        let mut failed = Vec::new();
        for (what, at, killed) in windows {
            assert!(!crate::fork::busy(), "{what}: busy before the proc");
            exit_seam::arm(at);
            let parked = Arc::new(AtomicBool::new(false));
            let p = parked.clone();
            let w = spawn_proc("fork-window", move |_| {
                if !killed {
                    return ProcOutcome::Value(1);
                }
                let ch = Chan::new(0);
                p.store(true, SeqCst);
                let _ = ch.recv();
                ProcOutcome::Value(0)
            });
            let m = monitor(w).unwrap();
            if killed {
                wait_until("the proc parking", || parked.load(SeqCst));
                kill(w).unwrap();
            }
            assert!(
                exit_seam::wait_held(Duration::from_secs(10)),
                "{what}: the sequence never came to the seam"
            );
            let want = if killed {
                ProcExit::Killed
            } else {
                ProcExit::Normal { value: 1 }
            };
            assert_eq!(recv_reason(&m), want, "{what}: delivered before the seam");
            let tried = try_fork();
            exit_seam::release();
            let verdict = match tried {
                ForkTry::Busy => None,
                ForkTry::Refused(code) => Some(format!("the fork answered {code}, not busy")),
                ForkTry::Forked(pid) => {
                    reap_forked(pid);
                    Some("a fork got past the busy rule".to_string())
                }
                ForkTry::Waiting(rx) => {
                    if let Ok(Ok((pid, _))) = rx.recv_timeout(Duration::from_secs(30)) {
                        reap_forked(pid);
                    }
                    Some("a fork got past the busy rule and waited for the sequence".to_string())
                }
            };
            // Every window is tried and named, so a plant shows each one it
            // turns red; the row fails at the end.
            match verdict {
                None => println!("FORK-WINDOW busy: {what}"),
                Some(why) => {
                    println!("FORK-WINDOW RED: {what}: {why}");
                    failed.push(format!("{what}: {why}"));
                }
            }
            wait_until(&format!("{what}: the busy rule clearing"), || {
                !crate::fork::busy()
            });
        }
        assert!(failed.is_empty(), "{failed:#?}");
    }
}

/// wolf-lang#1249 step 4: the wake that a proc's teardown makes on a
/// condvar nobody waits on, and the waits that must still be woken. A
/// plant that loses a wake hangs any join or kill that sleeps, so these
/// rows keep their own deadlines and a plant's run selects this module
/// alone.
#[cfg(test)]
mod wake_rows {
    use super::super::scope::wake_seam::{self, At};
    use super::*;
    use std::sync::mpsc;

    /// Re-run this test binary with only `path` selected and `env` set,
    /// and answer its standard output; the child must exit 0 within 60 s.
    fn run_alone(path: &str, env: &str) -> String {
        let mut child = std::process::Command::new(std::env::current_exe().expect("exe"))
            .args(["--exact", path, "--nocapture", "--test-threads=1"])
            .env(env, "1")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("re-exec");
        let cap = Instant::now() + Duration::from_secs(60);
        let code = loop {
            if let Some(st) = child.try_wait().expect("the child's status") {
                break st.code();
            }
            if Instant::now() > cap {
                // The child this row started, by its pid.
                let _ = child.kill();
                break None;
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        let out = child.wait_with_output().expect("the child's output");
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        assert_eq!(
            code,
            Some(0),
            "{path}, in a child of the test binary (None: killed at the 60 s cap):\n{stdout}{}",
            String::from_utf8_lossy(&out.stderr)
        );
        stdout
    }

    fn wait_for(what: &str, mut cond: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !cond() {
            assert!(Instant::now() < deadline, "{what} never happened");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn proc_sleepers(w: u64) -> u32 {
        live_proc(w).map_or(0, |p| p.st.lock().unwrap().sleepers)
    }

    /// A proc no one waits on makes no wake: neither its scope's last
    /// child nor its publish calls `notify_all`, which on Linux is a
    /// futex syscall whether or not anyone sleeps. Alone in its own
    /// process, so the two counts are these procs' own.
    #[test]
    fn a_proc_no_one_waits_on_makes_no_wake() {
        const ENV: &str = "WOLF_WAKE_ROWS_CHILD";
        if std::env::var_os(ENV).is_some() {
            let monitors: Vec<Arc<Chan>> = (0..100)
                .map(|i| monitor(spawn_proc("unwaited", move |_| ProcOutcome::Value(i))).unwrap())
                .collect();
            for (i, m) in monitors.iter().enumerate() {
                let word = m.recv().expect("the monitor delivers");
                assert_eq!(ProcExit::decode(word), ProcExit::Normal { value: i as i64 });
            }
            let scope = wake_seam::SCOPE_WAKES.load(SeqCst);
            let publish = wake_seam::PUBLISH_WAKES.load(SeqCst);
            println!("WAKES scope={scope} publish={publish}");
            assert_eq!(
                (scope, publish),
                (0, 0),
                "100 procs no one waited on made wakes: {scope} at their scopes' last child, \
                 {publish} at their publish"
            );
            return;
        }
        let out = run_alone(
            "task::proc::wake_rows::a_proc_no_one_waits_on_makes_no_wake",
            ENV,
        );
        assert!(out.contains("WAKES scope=0 publish=0"), "{out}");
    }

    /// Every waiter that races the exit is woken: 5,000 kills racing a
    /// proc's own normal exit, then 5,000 scope joins racing their one
    /// child. A lost wake leaves its thread asleep for good, so the row
    /// fails at its deadline.
    #[test]
    fn a_waiter_racing_the_exit_is_always_woken() {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for _ in 0..5_000 {
                let w = spawn_proc("raced", |_| ProcOutcome::Value(1));
                kill(w).expect("a proc that has or has not exited");
            }
            let _ = tx.send("kill");
            for _ in 0..5_000 {
                let sc = ScopeInner::new("raced", None);
                pool::spawn_task(&sc, "one", Body::Rust(Box::new(|_| ExitReason::Normal)));
                let _ = sc.join();
            }
            let _ = tx.send("scope join");
        });
        let deadline = Instant::now() + Duration::from_secs(30);
        for half in ["kill", "scope join"] {
            let left = deadline.saturating_duration_since(Instant::now());
            assert_eq!(
                rx.recv_timeout(left).ok(),
                Some(half),
                "the {half} half did not finish within 30 s: a waiter was not woken"
            );
        }
    }

    /// The two orders of a waiter's and a waker's critical sections, each
    /// forced, at both sites. Waiter first: the waiter is shown asleep with
    /// a count of 1 before the waker may run, and must be woken. Waker
    /// first: the waiter is held before it takes the lock until the waker
    /// has finished, and must return without being woken.
    #[test]
    fn both_orders_of_the_wake_decision_wake_the_waiter() {
        let limit = Duration::from_secs(10);

        // A scope's join against its one child's `child_done`, waiter first.
        let sc = ScopeInner::new("order-waiter-first", None);
        let (go, gate) = mpsc::channel::<()>();
        pool::spawn_task(
            &sc,
            "child",
            Body::Rust(Box::new(move |_| {
                let _ = gate.recv();
                ExitReason::Normal
            })),
        );
        let (done, joined) = mpsc::channel();
        let s2 = sc.clone();
        std::thread::spawn(move || {
            let _ = s2.join();
            let _ = done.send(());
        });
        wait_for("the join asleep with a count of 1", || sc.sleepers() == 1);
        go.send(()).unwrap();
        assert!(
            joined.recv_timeout(limit).is_ok(),
            "scope, waiter first: the join was not woken"
        );

        // The same, waker first.
        let sc = ScopeInner::new("order-waker-first", None);
        wake_seam::arm(At::Join, sc.id());
        let (go, gate) = mpsc::channel::<()>();
        pool::spawn_task(
            &sc,
            "child",
            Body::Rust(Box::new(move |_| {
                let _ = gate.recv();
                ExitReason::Normal
            })),
        );
        let (done, joined) = mpsc::channel();
        let s2 = sc.clone();
        std::thread::spawn(move || {
            let _ = s2.join();
            let _ = done.send(());
        });
        assert!(
            wake_seam::wait_held(At::Join, sc.id(), limit),
            "the join never came to the hold"
        );
        go.send(()).unwrap();
        wait_for("the child finished", || sc.live() == 0);
        assert_eq!(sc.sleepers(), 0, "nothing slept on the scope");
        wake_seam::release(At::Join, sc.id());
        assert!(
            joined.recv_timeout(limit).is_ok(),
            "scope, waker first: the join did not return"
        );

        // A kill's wait against the publish, waiter first. The body blocks
        // outside the runtime, so the kill cannot end it before the gate.
        let (go, gate) = mpsc::channel::<()>();
        let w = spawn_proc("order-kill-waiter-first", move |_| {
            let _ = gate.recv();
            ProcOutcome::Value(0)
        });
        let (done, killed) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = kill(w);
            let _ = done.send(());
        });
        wait_for("the kill asleep with a count of 1", || {
            proc_sleepers(w) == 1
        });
        go.send(()).unwrap();
        assert!(
            killed.recv_timeout(limit).is_ok(),
            "proc, waiter first: the kill was not woken"
        );

        // The same, waker first.
        let (go, gate) = mpsc::channel::<()>();
        let w = spawn_proc("order-kill-waker-first", move |_| {
            let _ = gate.recv();
            ProcOutcome::Value(0)
        });
        wake_seam::arm(At::KillWait, w);
        let m = monitor(w).unwrap();
        let (done, killed) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = kill(w);
            let _ = done.send(());
        });
        assert!(
            wake_seam::wait_held(At::KillWait, w, limit),
            "the kill never came to the hold"
        );
        go.send(()).unwrap();
        assert_eq!(
            ProcExit::decode(m.recv().expect("the monitor delivers")),
            ProcExit::Killed,
            "the reason is published before the kill's wait is released"
        );
        wake_seam::release(At::KillWait, w);
        assert!(
            killed.recv_timeout(limit).is_ok(),
            "proc, waker first: the kill did not return"
        );
    }
}
