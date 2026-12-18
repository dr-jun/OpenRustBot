//! An object used as a map, with its keys in the order JavaScript lists them: a key that is a whole
//! number first, in number order, then the rest in the order they were first set. The store keeps
//! themes by id in such objects, and `123` is an id.

use crate::memory_upkeep::json::array_index;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Props<V>(Vec<(String, V)>);

impl<V> Default for Props<V> {
    fn default() -> Self {
        Self(Vec::new())
    }
}

impl<V> Props<V> {
    pub fn new() -> Self {
        Self::default()
    }

    /// `object[key] = value`: a key already there keeps its place.
    pub fn set(&mut self, key: &str, value: V) {
        if let Some(slot) = self.0.iter_mut().find(|(k, _)| k == key) {
            slot.1 = value;
            return;
        }
        let at = match array_index(key) {
            Some(index) => self
                .0
                .iter()
                .position(|(k, _)| array_index(k).is_none_or(|other| other > index))
                .unwrap_or(self.0.len()),
            None => self.0.len(),
        };
        self.0.insert(at, (key.to_owned(), value));
    }

    pub fn get(&self, key: &str) -> Option<&V> {
        self.0.iter().find(|(k, _)| k == key).map(|(_, v)| v)
    }

    pub fn contains(&self, key: &str) -> bool {
        self.get(key).is_some()
    }

    /// `Object.entries(object)`.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &V)> {
        self.0.iter().map(|(k, v)| (k.as_str(), v))
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }
}
