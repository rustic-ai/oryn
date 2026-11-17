//! Out-of-line storage for node state that almost no node has.
//!
//! A DOM node record is allocated for every element, text node and attribute
//! node, and copied whenever a shared record is first mutated. State that is
//! empty on nearly every node is therefore kept behind one pointer: a node
//! without any reads a shared immutable empty value and allocates nothing.

use std::ops::{Deref, DerefMut};

/// State whose empty value can be shared by every node that has none.
pub trait SparseNodeState: Clone + PartialEq + 'static {
    /// The value read through a [`Sparse`] that holds nothing. It must equal
    /// the state a freshly created node has.
    fn empty() -> &'static Self;
}

/// Optional boxed state that reads as `T::empty()` while absent.
///
/// Reading goes through `Deref` and never allocates. The first mutable access
/// through `DerefMut` allocates a copy of the empty value. Code that visits
/// arbitrary nodes only to reset, remap or inspect state must use
/// [`Sparse::is_allocated`] or [`Sparse::allocated_mut`] first, so that it
/// does not allocate for the nodes that have none.
///
/// Equality compares the values read, so an absent state equals an allocated
/// state that has been returned to its empty value.
#[derive(Debug, Clone)]
pub struct Sparse<T: SparseNodeState>(Option<Box<T>>);

impl<T: SparseNodeState> Sparse<T> {
    pub const fn new() -> Self {
        Self(None)
    }

    /// Whether state has been stored for this node (it may equal the empty value).
    pub fn is_allocated(&self) -> bool {
        self.0.is_some()
    }

    /// Mutable access that never allocates: `None` when nothing is stored.
    pub fn allocated_mut(&mut self) -> Option<&mut T> {
        self.0.as_deref_mut()
    }
}

impl<T: SparseNodeState> Default for Sparse<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T: SparseNodeState> Deref for Sparse<T> {
    type Target = T;

    fn deref(&self) -> &T {
        match &self.0 {
            Some(state) => &**state,
            None => T::empty(),
        }
    }
}

impl<T: SparseNodeState> DerefMut for Sparse<T> {
    fn deref_mut(&mut self) -> &mut T {
        &mut **self.0.get_or_insert_with(|| Box::new(T::empty().clone()))
    }
}

impl<T: SparseNodeState> PartialEq for Sparse<T> {
    fn eq(&self, other: &Self) -> bool {
        **self == **other
    }
}

impl<T: SparseNodeState + Eq> Eq for Sparse<T> {}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Clone, Default, PartialEq, Eq)]
    struct Counter {
        value: u32,
        names: Vec<String>,
    }

    impl SparseNodeState for Counter {
        fn empty() -> &'static Self {
            static EMPTY: Counter = Counter {
                value: 0,
                names: Vec::new(),
            };
            &EMPTY
        }
    }

    #[test]
    fn reads_do_not_allocate_and_the_first_write_does() {
        let mut state = Sparse::<Counter>::new();
        assert_eq!(state.value, 0);
        assert!(state.names.is_empty());
        assert!(!state.is_allocated());
        assert!(state.allocated_mut().is_none());
        assert!(!state.is_allocated());

        state.value = 7;
        assert!(state.is_allocated());
        assert_eq!(state.value, 7);
        state.allocated_mut().unwrap().names.push("a".into());
        assert_eq!(state.names, ["a"]);
    }

    #[test]
    fn clones_are_independent_and_equality_ignores_allocation() {
        let mut state = Sparse::<Counter>::new();
        state.value = 3;
        let mut copy = state.clone();
        copy.value = 4;
        assert_eq!(state.value, 3);
        assert_ne!(state, copy);

        state.value = 0;
        assert!(state.is_allocated());
        assert_eq!(state, Sparse::<Counter>::new());
        assert_eq!(Sparse::<Counter>::default(), Sparse::<Counter>::new());
    }
}
