//! A queue in which documents take turns, so that one with a great deal to do holds up another by one
//! piece of work and not by all of it.

use std::collections::VecDeque;

/// Things waiting, each belonging to a render owner (see `set_render_owner`).
pub struct Turns<T> {
    /// In the order of their next turn. One with nothing waiting isn't here.
    owners: VecDeque<(u64, VecDeque<T>)>,
}

impl<T> Default for Turns<T> {
    fn default() -> Self {
        Self { owners: VecDeque::new() }
    }
}

impl<T> Turns<T> {
    /// Adds `item` after everything else of its owner's.
    pub fn push(&mut self, owner: u64, item: T) {
        match self.owners.iter_mut().find(|(o, _)| *o == owner) {
            Some((_, items)) => items.push_back(item),
            None => self.owners.push_back((owner, VecDeque::from([item]))),
        }
    }

    /// What `pop` would take.
    pub fn next(&self) -> Option<&T> {
        self.owners.front()?.1.front()
    }

    /// Takes the next item. If its owner has more, they wait for everyone else's turn.
    pub fn pop(&mut self) -> Option<T> {
        let (owner, mut items) = self.owners.pop_front()?;
        let item = items.pop_front();
        if !items.is_empty() {
            self.owners.push_back((owner, items));
        }
        item
    }
}

impl<T: PartialEq> Turns<T> {
    /// Takes `item` out, wherever it is.
    pub fn remove(&mut self, item: &T) {
        self.owners.iter_mut().for_each(|(_, items)| items.retain(|i| i != item));
        self.owners.retain(|(_, items)| !items.is_empty());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owners_take_turns_and_keep_their_own_order() {
        let mut t = Turns::default();
        for i in 0..4 {
            t.push(1, format!("a{i}"));
        }
        t.push(2, "b0".into());
        t.push(3, "c0".into());
        t.push(2, "b1".into());
        t.remove(&"a2".to_string());
        t.remove(&"c0".to_string());
        assert_eq!(t.next().map(String::as_str), Some("a0"));
        let order: Vec<_> = std::iter::from_fn(|| t.pop()).collect();
        assert_eq!(order, ["a0", "b0", "a1", "b1", "a3"]);
        assert!(t.next().is_none());
    }
}
