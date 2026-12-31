//! Private accounting for the checked evaluator's shadow backing.
//!
//! Capacity is what the Rust containers own, not what their elements
//! model or what the process has resident. The public budget is still
//! cumulative; only tests can put a ceiling on this incomplete ledger.

use std::mem::size_of;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Error {
    Overflow,
    /// No room for the block below the last 64-bit address.
    Addresses,
    Host,
    #[cfg(test)]
    Ceiling,
}

impl Error {
    pub(super) fn reason(self) -> &'static str {
        match self {
            Self::Overflow => "checked shadow backing size overflow",
            Self::Addresses => "checked address space is exhausted",
            Self::Host => "host could not reserve checked shadow backing",
            #[cfg(test)]
            Self::Ceiling => "private shadow backing test ceiling exhausted",
        }
    }
}

type Result<T> = std::result::Result<T, Error>;

pub(super) fn extent<T>(capacity: usize) -> Result<u64> {
    let bytes = capacity
        .checked_mul(size_of::<T>())
        .filter(|&n| n <= isize::MAX as usize)
        .ok_or(Error::Overflow)?;
    u64::try_from(bytes).map_err(|_| Error::Overflow)
}

pub(super) fn sum<const N: usize>(parts: [u64; N]) -> Result<u64> {
    parts
        .into_iter()
        .try_fold(0_u64, |n, part| n.checked_add(part).ok_or(Error::Overflow))
}

pub(super) fn reserve<T>(capacity: usize) -> Result<Vec<T>> {
    extent::<T>(capacity)?;
    let mut buffer = Vec::new();
    buffer
        .try_reserve_exact(capacity)
        .map_err(|_| Error::Host)?;
    Ok(buffer)
}

/// A table grows geometrically. Plan the full new buffer, not just the
/// difference: the old and new backing overlap during a replacement.
fn growth<T>(len: usize, capacity: usize) -> Result<usize> {
    let needed = len.checked_add(1).ok_or(Error::Overflow)?;
    if needed <= capacity {
        return Ok(0);
    }
    let floor = if size_of::<T>() == 1 { 8 } else { 4 };
    let doubled = capacity.checked_mul(2).ok_or(Error::Overflow)?;
    Ok(needed.max(doubled).max(floor))
}

#[derive(Default)]
pub(super) struct Ledger {
    occupied: u64,
    #[cfg(test)]
    ceiling: Option<u64>,
}

impl Ledger {
    fn peak(&self, additional: u64) -> Result<u64> {
        let peak = sum([self.occupied, additional])?;
        #[cfg(test)]
        if self.ceiling.is_some_and(|limit| peak > limit) {
            return Err(Error::Ceiling);
        }
        Ok(peak)
    }

    /// Before constructing a payload, check its planned charge plus any
    /// table replacement. No existing buffer or counter is changed here.
    pub(super) fn preflight_push<T>(&self, table: &Vec<T>, payload: u64) -> Result<()> {
        let target = growth::<T>(table.len(), table.capacity())?;
        self.peak(sum([payload, extent::<T>(target)?])?)?;
        Ok(())
    }

    /// Publish a value and its already reserved payload. Reconcile both
    /// actual capacities before moving anything out of the old table:
    /// Vec reserves at least the request, not necessarily exactly it.
    pub(super) fn push<T>(&mut self, table: &mut Vec<T>, value: T, payload: u64) -> Result<()> {
        self.preflight_push(table, payload)?;
        let target = growth::<T>(table.len(), table.capacity())?;
        if target == 0 {
            let peak = self.peak(payload)?;
            table.push(value);
            self.occupied = peak;
            return Ok(());
        }
        let mut next = reserve::<T>(target)?;
        let peak = self.peak(sum([payload, extent::<T>(next.capacity())?])?)?;
        let retired = extent::<T>(table.capacity())?;
        next.append(table);
        *table = next;
        table.push(value);
        self.occupied = peak;
        self.release(retired);
        Ok(())
    }

    pub(super) fn release(&mut self, bytes: u64) {
        self.occupied = self
            .occupied
            .checked_sub(bytes)
            .expect("released shadow backing was accounted once");
    }

    #[cfg(test)]
    pub(super) fn occupied(&self) -> u64 {
        self.occupied
    }

    #[cfg(test)]
    pub(super) fn set_ceiling(&mut self, bytes: u64) {
        self.ceiling = Some(bytes);
    }
}

#[cfg(test)]
mod tests {
    use super::{Error, Ledger, extent};

    #[test]
    fn overflow_refuses_before_any_growth() {
        assert_eq!(extent::<u64>(usize::MAX), Err(Error::Overflow));
        let mut ledger = Ledger {
            occupied: u64::MAX,
            ceiling: None,
        };
        let mut table = Vec::new();
        assert_eq!(ledger.push(&mut table, 1_u64, 0), Err(Error::Overflow));
        assert_eq!((ledger.occupied(), table.capacity()), (u64::MAX, 0));
    }

    #[test]
    fn replacement_checks_peak_then_releases_old_capacity() {
        let mut ledger = Ledger::default();
        let mut table = Vec::new();
        ledger.push(&mut table, 1_u64, 0).unwrap();
        while table.len() < table.capacity() {
            ledger.push(&mut table, 2, 0).unwrap();
        }
        let old = ledger.occupied();
        let len = table.len();
        let requested = extent::<u64>(2 * table.capacity()).unwrap();
        ledger.set_ceiling(requested);
        assert_eq!(ledger.push(&mut table, 3, 0), Err(Error::Ceiling));
        assert_eq!((ledger.occupied(), table.len()), (old, len));
        ledger.set_ceiling(old + requested);
        ledger.push(&mut table, 3, 0).unwrap();
        assert_eq!(ledger.occupied(), extent::<u64>(table.capacity()).unwrap());
        assert_eq!(table.len(), len + 1);
    }
}
