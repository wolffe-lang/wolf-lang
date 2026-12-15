//! Counted work for the resolve rung (wolf-lang#1416).
//!
//! Resolving a module must cost work in proportion to the module. These
//! counters say how much work it did: units counted where the work
//! happens, never a clock reading, so two machines count the same for
//! the same input. They are always on, and each count is one
//! thread-local add.
//!
//! A module resolves on one thread from start to end: the parallel unit
//! is the module, and nothing inside a module's resolution runs in
//! parallel. So what a module's resolution adds to its thread's counters
//! is exactly its own work: the difference between the counters'
//! readings (`now`) before and after.

use std::cell::Cell;
use std::fmt;
use std::ops::{AddAssign, Sub};

/// What resolving a package did, counted per part of the resolve rung,
/// so a part whose work outgrows the program names itself.
/// [`crate::Resolution::work`] carries the sum over every module.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ResolveWork {
    /// Syntax nodes the resolver's walk visits (items, statements,
    /// expressions and types), the nodes its row-tag, row-alias and
    /// operator scans read, and the table items each file's declarations
    /// read.
    pub resolver_nodes: u64,
    /// Root nodes stepped over to reach an item's declaration from its
    /// ordinal (`sig::item_node`).
    pub item_steps: u64,
    /// Syntax nodes the `let`-immutability check visits.
    pub letcheck_nodes: u64,
    /// Syntax nodes the lint wave visits, its per-function scans
    /// included.
    pub wave_nodes: u64,
    /// Items the binder-variant analysis reads.
    pub variant_items: u64,
}

impl ResolveWork {
    const NONE: ResolveWork = ResolveWork {
        resolver_nodes: 0,
        item_steps: 0,
        letcheck_nodes: 0,
        wave_nodes: 0,
        variant_items: 0,
    };

    /// Every counter with its name, in a fixed order.
    pub fn counters(&self) -> [(&'static str, u64); 5] {
        [
            ("resolver_nodes", self.resolver_nodes),
            ("item_steps", self.item_steps),
            ("letcheck_nodes", self.letcheck_nodes),
            ("wave_nodes", self.wave_nodes),
            ("variant_items", self.variant_items),
        ]
    }
}

impl AddAssign for ResolveWork {
    fn add_assign(&mut self, o: ResolveWork) {
        self.resolver_nodes += o.resolver_nodes;
        self.item_steps += o.item_steps;
        self.letcheck_nodes += o.letcheck_nodes;
        self.wave_nodes += o.wave_nodes;
        self.variant_items += o.variant_items;
    }
}

impl Sub for ResolveWork {
    type Output = ResolveWork;

    fn sub(self, o: ResolveWork) -> ResolveWork {
        ResolveWork {
            resolver_nodes: self.resolver_nodes - o.resolver_nodes,
            item_steps: self.item_steps - o.item_steps,
            letcheck_nodes: self.letcheck_nodes - o.letcheck_nodes,
            wave_nodes: self.wave_nodes - o.wave_nodes,
            variant_items: self.variant_items - o.variant_items,
        }
    }
}

impl fmt::Display for ResolveWork {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, (name, n)) in self.counters().iter().enumerate() {
            if i > 0 {
                f.write_str(" ")?;
            }
            write!(f, "{name}={n}")?;
        }
        Ok(())
    }
}

thread_local! {
    /// This thread's running totals.
    static WORK: Cell<ResolveWork> = const { Cell::new(ResolveWork::NONE) };
}

/// Count work on this thread's counters.
pub(crate) fn count(f: impl FnOnce(&mut ResolveWork)) {
    WORK.with(|w| {
        let mut now = w.get();
        f(&mut now);
        w.set(now);
    });
}

/// This thread's running totals. What a stretch of work counted is the
/// difference between two readings on the thread that did it.
pub(crate) fn now() -> ResolveWork {
    WORK.with(Cell::get)
}
