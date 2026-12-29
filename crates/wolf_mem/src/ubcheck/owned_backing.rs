//! Shared checked text and ownership tickets for evaluator values.
use std::fmt;
use std::mem::size_of;
use std::ops::{Deref, DerefMut, Range};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, OnceLock};

use super::shadow_backing::{self, Error};

#[derive(Default)]
pub(super) struct Meter {
    live: OnceLock<Arc<AtomicU64>>,
    #[cfg(test)]
    ceiling: Option<u64>,
}

impl Meter {
    fn next(&self, used: u64, bytes: u64) -> Result<u64, Error> {
        let next = used.checked_add(bytes).ok_or(Error::Overflow)?;
        #[cfg(test)]
        if self.ceiling.is_some_and(|limit| next > limit) {
            return Err(Error::Ceiling);
        }
        Ok(next)
    }

    fn acquire(&self, bytes: u64) -> Result<Ticket, Error> {
        let live = self.live.get_or_init(|| Arc::new(AtomicU64::new(0)));
        live.fetch_update(Relaxed, Relaxed, |used| self.next(used, bytes).ok())
            .map_err(|used| self.next(used, bytes).unwrap_err())?;
        Ok(Ticket {
            live: Arc::clone(live),
            bytes,
        })
    }

    pub(super) fn check_text(&self, len: usize) -> Result<(), Error> {
        self.next(self.occupied(), Text::charge_for_capacity(len)?)?;
        Ok(())
    }

    pub(super) fn occupied(&self) -> u64 {
        self.live.get().map_or(0, |live| live.load(Relaxed))
    }

    #[cfg(test)]
    pub(super) fn set_ceiling(&mut self, bytes: u64) {
        self.ceiling = Some(bytes);
    }
}

struct Ticket {
    live: Arc<AtomicU64>,
    bytes: u64,
}

impl Drop for Ticket {
    fn drop(&mut self) {
        let prior = self.live.fetch_sub(self.bytes, Relaxed);
        debug_assert!(prior >= self.bytes);
    }
}

struct Backing {
    bytes: String,
    charge: OnceLock<Ticket>,
}

#[derive(Clone)]
pub(super) struct Text {
    backing: Arc<Backing>,
    lo: usize,
    hi: usize,
}

impl Text {
    fn charge_for_capacity(capacity: usize) -> Result<u64, Error> {
        shadow_backing::sum([
            shadow_backing::extent::<u8>(capacity)?,
            (size_of::<Backing>() + 2 * size_of::<usize>()) as u64,
        ])
    }

    pub(super) fn account(&self, meter: &Meter) -> Result<(), Error> {
        if self.backing.charge.get().is_none() {
            let bytes = Self::charge_for_capacity(self.backing.bytes.capacity())?;
            let charge = meter.acquire(bytes)?;
            // Checked evaluation is serial, but values can be moved between
            // worker threads. If a ticket is already installed, drop ours.
            let _ = self.backing.charge.set(charge);
        }
        Ok(())
    }

    pub(super) fn as_str(&self) -> &str {
        &self.backing.bytes[self.lo..self.hi]
    }

    pub(super) fn view(&self, range: Range<usize>) -> Self {
        assert!(self.as_str().get(range.clone()).is_some());
        Self {
            backing: Arc::clone(&self.backing),
            lo: self.lo + range.start,
            hi: self.lo + range.end,
        }
    }

    pub(super) fn subview(&self, contents: &str) -> Self {
        if contents.is_empty() {
            return self.view(0..0);
        }
        let at = contents.as_ptr() as usize - self.as_str().as_ptr() as usize;
        self.view(at..at + contents.len())
    }
}

impl From<String> for Text {
    fn from(bytes: String) -> Self {
        let hi = bytes.len();
        Self {
            backing: Arc::new(Backing {
                bytes,
                charge: OnceLock::new(),
            }),
            lo: 0,
            hi,
        }
    }
}

impl From<&str> for Text {
    fn from(s: &str) -> Self {
        s.to_owned().into()
    }
}

impl Deref for Text {
    type Target = str;

    fn deref(&self) -> &str {
        self.as_str()
    }
}

impl PartialEq for Text {
    fn eq(&self, other: &Self) -> bool {
        self.as_str() == other.as_str()
    }
}

impl PartialEq<str> for Text {
    fn eq(&self, other: &str) -> bool {
        self.as_str() == other
    }
}

impl fmt::Debug for Text {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.as_str(), f)
    }
}

impl fmt::Display for Text {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The vector and its ticket move together, including into an iterator.
pub(super) struct Slots<T> {
    items: Vec<T>,
    charge: Option<Ticket>,
}

impl<T> From<Vec<T>> for Slots<T> {
    fn from(items: Vec<T>) -> Self {
        Self {
            items,
            charge: None,
        }
    }
}

impl<T: fmt::Debug> fmt::Debug for Slots<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.items, f)
    }
}

impl<T: Clone> Clone for Slots<T> {
    fn clone(&self) -> Self {
        self.items.clone().into()
    }
}

impl<T> Slots<T> {
    pub(super) fn capacity(&self) -> usize {
        self.items.capacity()
    }

    pub(super) fn account(&mut self, meter: &Meter, extra: u64) -> Result<(), Error> {
        if self.charge.is_none() {
            let bytes =
                shadow_backing::sum([shadow_backing::extent::<T>(self.capacity())?, extra])?;
            self.charge = Some(meter.acquire(bytes)?);
        }
        Ok(())
    }
}

impl<T> Deref for Slots<T> {
    type Target = [T];
    fn deref(&self) -> &[T] {
        &self.items
    }
}

impl<T> DerefMut for Slots<T> {
    fn deref_mut(&mut self) -> &mut [T] {
        &mut self.items
    }
}

pub(super) struct IntoSlots<T> {
    values: std::vec::IntoIter<T>,
    _charge: Option<Ticket>,
}

impl<T> Iterator for IntoSlots<T> {
    type Item = T;
    fn next(&mut self) -> Option<T> {
        self.values.next()
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.values.size_hint()
    }
}

impl<T> IntoIterator for Slots<T> {
    type Item = T;
    type IntoIter = IntoSlots<T>;
    fn into_iter(self) -> Self::IntoIter {
        IntoSlots {
            values: self.items.into_iter(),
            _charge: self.charge,
        }
    }
}

impl<'a, T> IntoIterator for &'a Slots<T> {
    type Item = &'a T;
    type IntoIter = std::slice::Iter<'a, T>;
    fn into_iter(self) -> Self::IntoIter {
        self.items.iter()
    }
}

impl<'a, T> IntoIterator for &'a mut Slots<T> {
    type Item = &'a mut T;
    type IntoIter = std::slice::IterMut<'a, T>;
    fn into_iter(self) -> Self::IntoIter {
        self.items.iter_mut()
    }
}
