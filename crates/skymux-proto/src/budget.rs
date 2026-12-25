//! What many people share, so that one of them cannot use it up.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

/// An amount of something, such as bytes of memory, that everyone takes from.
///
/// A person may hold as much as is still free, so one alone gets half of it at most, and the next one
/// half of the rest. Everyone always gets a little, however much the others hold. Only that can take
/// more than there is.
#[derive(Debug)]
pub struct Budget {
    most: usize,
    each: usize,
    always: usize,
    taken: AtomicUsize,
}

impl Budget {
    /// `each` is the most for one person, however much is free, and `always` the least.
    pub fn new(most: usize, each: usize, always: usize) -> Arc<Self> {
        Arc::new(Self {
            most,
            each,
            always,
            taken: AtomicUsize::new(0),
        })
    }

    /// The part of one person, which is empty at first.
    pub fn part(self: &Arc<Self>) -> Arc<Part> {
        Arc::new(Part {
            budget: self.clone(),
            taken: AtomicUsize::new(0),
        })
    }

    pub fn taken(&self) -> usize {
        self.taken.load(Ordering::Relaxed)
    }
}

/// What one person holds of a [`Budget`].
#[derive(Debug)]
pub struct Part {
    budget: Arc<Budget>,
    taken: AtomicUsize,
}

impl Part {
    /// Whether this person has to give something back before taking more.
    pub fn is_full(&self) -> bool {
        let free = self.budget.most.saturating_sub(self.budget.taken());
        let limit = free.min(self.budget.each).max(self.budget.always);
        self.taken.load(Ordering::Relaxed) >= limit
    }
}

/// Counts what one owner holds, also in a [`Part`] if there is one. Dropping it gives everything
/// back.
#[derive(Debug, Default)]
pub struct Held {
    amount: usize,
    part: Option<Arc<Part>>,
}

impl Held {
    pub fn new(part: Option<Arc<Part>>) -> Self {
        Self { amount: 0, part }
    }

    pub fn amount(&self) -> usize {
        self.amount
    }

    /// Whether the person this counts for has too much. Never so without a [`Part`].
    pub fn is_full(&self) -> bool {
        self.part.as_ref().is_some_and(|part| part.is_full())
    }

    pub fn add(&mut self, amount: usize) {
        self.amount += amount;
        if let Some(part) = &self.part {
            part.taken.fetch_add(amount, Ordering::Relaxed);
            part.budget.taken.fetch_add(amount, Ordering::Relaxed);
        }
    }

    pub fn give_back(&mut self, amount: usize) {
        self.amount -= amount;
        if let Some(part) = &self.part {
            part.taken.fetch_sub(amount, Ordering::Relaxed);
            part.budget.taken.fetch_sub(amount, Ordering::Relaxed);
        }
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        self.give_back(self.amount);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Takes one at a time until the person has to stop.
    fn fill(held: &mut Held) -> usize {
        while !held.is_full() {
            held.add(1);
        }
        held.amount()
    }

    #[test]
    fn greedy_people_leave_something_for_everyone() {
        let budget = Budget::new(1200, usize::MAX, 10);
        let mut first = Held::new(Some(budget.part()));
        assert_eq!(fill(&mut first), 600);
        let mut second = Held::new(Some(budget.part()));
        assert_eq!(fill(&mut second), 300);
        // Now the first has more than is free, and gets no more until that changes.
        assert!(first.is_full());
        let mut crowd: Vec<_> = (0..20).map(|_| Held::new(Some(budget.part()))).collect();
        assert_eq!(fill(&mut crowd[0]), 150);
        assert!(crowd[1..].iter_mut().all(|held| fill(held) >= 10));
        drop((second, crowd));
        first.give_back(1);
        assert!(!first.is_full());
        drop(first);
        assert_eq!(budget.taken(), 0);
    }

    #[test]
    fn all_that_one_person_holds_counts_together() {
        let budget = Budget::new(1000, 10, 0);
        let part = budget.part();
        let mut one = Held::new(Some(part.clone()));
        let mut other = Held::new(Some(part));
        one.add(4);
        assert_eq!(fill(&mut other), 6);
        assert!(one.is_full());
        assert!(!Held::new(Some(budget.part())).is_full());
    }
}
