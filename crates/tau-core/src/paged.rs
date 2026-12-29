//! Indexed append storage for lifetime agent projections.

use std::collections::BTreeMap;
use std::ops::{Index, IndexMut};

use crate::semantic_persistence::fold_memory::btree_growth;

const PAGE: usize = 32;

/// Stable ordinal access without reallocating older entries at append time.
/// A recovered contiguous prefix can be adopted without copying it.
#[derive(Debug, PartialEq)]
pub(crate) struct Paged<T> {
    /// Immutable until eviction or replacement.
    prefix: Vec<T>,
    /// Full pages except possibly the last, keyed by suffix page number.
    pages: BTreeMap<usize, Vec<T>>,
    /// Total number of entries including the prefix.
    len: usize,
}

impl<T> From<Vec<T>> for Paged<T> {
    fn from(prefix: Vec<T>) -> Self {
        Self {
            len: prefix.len(),
            prefix,
            pages: BTreeMap::new(),
        }
    }
}

impl<T> Default for Paged<T> {
    fn default() -> Self {
        Vec::new().into()
    }
}

impl<T: Clone> Clone for Paged<T> {
    fn clone(&self) -> Self {
        // Preserve the spare capacity assumed by growth().
        let mut copy = Self::from(self.prefix.clone());
        for item in self.iter_from(self.prefix.len()) {
            copy.push(item.clone());
        }
        copy
    }
}

impl<T> Paged<T> {
    /// Returns the number of entries.
    pub fn len(&self) -> usize {
        self.len
    }

    /// Reports whether the sequence is empty.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Looks up an absolute ordinal.
    pub fn get(&self, index: usize) -> Option<&T> {
        if index < self.prefix.len() {
            return self.prefix.get(index);
        }
        let i = index - self.prefix.len();
        self.pages.get(&(i / PAGE))?.get(i % PAGE)
    }

    /// Returns the newest entry.
    pub fn last(&self) -> Option<&T> {
        self.get(self.len.checked_sub(1)?)
    }

    /// Visits entries in append order.
    pub fn iter(&self) -> impl DoubleEndedIterator<Item = &T> + Clone {
        self.into_iter()
    }

    /// Starts directly at the containing page without scanning older entries.
    pub(crate) fn iter_from(&self, start: usize) -> impl DoubleEndedIterator<Item = &T> + Clone {
        let offset = start.min(self.len).saturating_sub(self.prefix.len());
        self.prefix[start.min(self.prefix.len())..].iter().chain(
            self.pages
                .range(offset / PAGE..)
                .flat_map(move |(&page, entries)| {
                    entries[offset.saturating_sub(page * PAGE)..].iter()
                }),
        )
    }

    /// Releases the prefix, moving the remaining entries without cloning
    /// payloads.
    pub(crate) fn discard_before(&mut self, count: usize) {
        let old = std::mem::take(self);
        let mut kept = Vec::with_capacity(old.len - count);
        kept.extend(
            old.prefix
                .into_iter()
                .chain(old.pages.into_values().flatten())
                .skip(count),
        );
        *self = kept.into();
    }

    /// Looks up a mutable entry for fold updates.
    pub(crate) fn get_mut(&mut self, index: usize) -> Option<&mut T> {
        if index < self.prefix.len() {
            return self.prefix.get_mut(index);
        }
        let i = index - self.prefix.len();
        self.pages.get_mut(&(i / PAGE))?.get_mut(i % PAGE)
    }

    /// Appends without relocating any existing page.
    pub(crate) fn push(&mut self, value: T) {
        let page = (self.len - self.prefix.len()) / PAGE;
        self.pages
            .entry(page)
            .or_insert_with(|| Vec::with_capacity(PAGE))
            .push(value);
        self.len += 1;
    }

    /// Bounds new pages and directory splits for this fold.
    pub(crate) fn growth(&self, additional: usize) -> usize {
        let suffix = self.len - self.prefix.len();
        let pages = suffix.saturating_add(additional).div_ceil(PAGE) - self.pages.len();
        pages
            .saturating_mul(PAGE)
            .saturating_mul(size_of::<T>())
            .saturating_add(btree_growth::<usize, Vec<T>>(self.pages.len(), pages))
    }
}

impl<T> Index<usize> for Paged<T> {
    type Output = T;
    fn index(&self, i: usize) -> &T {
        self.get(i).expect("entry in range")
    }
}
impl<T> IndexMut<usize> for Paged<T> {
    fn index_mut(&mut self, i: usize) -> &mut T {
        self.get_mut(i).expect("entry in range")
    }
}

/// Ordered traversal of the adopted prefix and appended pages.
pub(crate) type Iter<'a, T> = std::iter::Chain<
    std::slice::Iter<'a, T>,
    std::iter::Flatten<std::collections::btree_map::Values<'a, usize, Vec<T>>>,
>;
impl<'a, T> IntoIterator for &'a Paged<T> {
    type Item = &'a T;
    type IntoIter = Iter<'a, T>;
    fn into_iter(self) -> Self::IntoIter {
        self.prefix.iter().chain(self.pages.values().flatten())
    }
}
