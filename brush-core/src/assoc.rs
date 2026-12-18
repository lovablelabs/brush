//! The elements of an associative array, kept in the order bash lists them in.
//!
//! bash keeps an associative array in a hash table and lists its elements as they lie in
//! the table: bucket by bucket, and in a bucket the element added last first. Scripts
//! see that order in `${!name[@]}`, `${name[@]}` and `declare -p`, so this reproduces it.

use std::collections::BTreeMap;

/// The number of buckets bash gives the hash table of a new associative array.
const INITIAL_BUCKETS: usize = 1024;

/// bash grows the table when it holds this many elements for each bucket.
const GROW_AT_ELEMENTS_PER_BUCKET: usize = 2;

/// The factor bash grows the table by.
const GROWTH_FACTOR: usize = 4;

#[derive(Clone, Debug)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
struct Element {
    /// Orders the elements of one bucket: the higher was put in later, and comes first.
    stamp: u64,
    value: String,
}

/// The elements of an associative array.
#[derive(Clone, Debug)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct AssociativeArray {
    elements: BTreeMap<String, Element>,
    next_stamp: u64,
    buckets: usize,
}

impl Default for AssociativeArray {
    fn default() -> Self {
        Self {
            elements: BTreeMap::new(),
            next_stamp: 0,
            buckets: INITIAL_BUCKETS,
        }
    }
}

impl AssociativeArray {
    /// Returns an array without elements.
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the number of elements.
    pub fn len(&self) -> usize {
        self.elements.len()
    }

    /// Returns whether the array has no elements.
    pub fn is_empty(&self) -> bool {
        self.elements.is_empty()
    }

    /// Returns the value of the element with the given key.
    pub fn get(&self, key: &str) -> Option<&String> {
        self.elements.get(key).map(|element| &element.value)
    }

    /// Returns whether the array has an element with the given key.
    pub fn contains_key(&self, key: &str) -> bool {
        self.elements.contains_key(key)
    }

    /// Sets the value of the element with the given key, and returns the value it had.
    pub fn insert(&mut self, key: String, value: String) -> Option<String> {
        if let Some(element) = self.elements.get_mut(&key) {
            return Some(std::mem::replace(&mut element.value, value));
        }

        if self.elements.len() >= self.buckets * GROW_AT_ELEMENTS_PER_BUCKET {
            self.grow();
        }
        let stamp = self.next_stamp;
        self.next_stamp += 1;
        self.elements.insert(key, Element { stamp, value });
        None
    }

    /// Removes the element with the given key, and returns its value.
    pub fn remove(&mut self, key: &str) -> Option<String> {
        self.elements.remove(key).map(|element| element.value)
    }

    /// Returns the keys and values in the order bash lists them in.
    pub fn iter(&self) -> impl Iterator<Item = (&String, &String)> {
        self.ordered()
            .into_iter()
            .map(|(key, element)| (key, &element.value))
    }

    /// Returns the keys in the order bash lists them in.
    pub fn keys(&self) -> impl Iterator<Item = &String> {
        self.iter().map(|(key, _)| key)
    }

    /// Returns the values in the order bash lists them in.
    pub fn values(&self) -> impl Iterator<Item = &String> {
        self.iter().map(|(_, value)| value)
    }

    fn ordered(&self) -> Vec<(&String, &Element)> {
        let mut elements: Vec<_> = self.elements.iter().collect();
        elements.sort_by_key(|(key, element)| {
            (bucket(key, self.buckets), std::cmp::Reverse(element.stamp))
        });
        elements
    }

    /// Grows the table as bash does: it moves the elements over in the order they lie in,
    /// which puts the ones that share a new bucket in the reverse of that order.
    fn grow(&mut self) {
        let moved: Vec<String> = self
            .ordered()
            .into_iter()
            .map(|(key, _)| key.clone())
            .collect();
        for key in moved {
            if let Some(element) = self.elements.get_mut(&key) {
                element.stamp = self.next_stamp;
                self.next_stamp += 1;
            }
        }
        self.buckets *= GROWTH_FACTOR;
    }
}

impl<'a> IntoIterator for &'a AssociativeArray {
    type Item = (&'a String, &'a String);
    type IntoIter = std::vec::IntoIter<(&'a String, &'a String)>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter().collect::<Vec<_>>().into_iter()
    }
}

impl FromIterator<(String, String)> for AssociativeArray {
    fn from_iter<I: IntoIterator<Item = (String, String)>>(elements: I) -> Self {
        let mut array = Self::new();
        for (key, value) in elements {
            array.insert(key, value);
        }
        array
    }
}

/// Returns the bucket bash puts a key in: by its FNV-1 hash, as bash computes it.
fn bucket(key: &str, buckets: usize) -> usize {
    const OFFSET: u32 = 2_166_136_261;
    const PRIME: u32 = 16_777_619;

    let hash = key.bytes().fold(OFFSET, |hash, byte| {
        // bash reads a byte as a signed `char`, which a byte above 127 widens with ones.
        #[expect(clippy::cast_possible_wrap, clippy::cast_sign_loss)]
        let widened = i32::from(byte as i8) as u32;
        hash.wrapping_mul(PRIME) ^ widened
    });
    hash as usize & (buckets - 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(array: &AssociativeArray) -> Vec<&str> {
        array.keys().map(String::as_str).collect()
    }

    #[test]
    fn lists_keys_in_the_order_bash_does() {
        let array: AssociativeArray =
            ["songs", "milit", "cuba", "divia", "malev", "donka", "kviff"]
                .into_iter()
                .map(|key| (key.to_owned(), String::new()))
                .collect();
        assert_eq!(
            keys(&array),
            ["malev", "donka", "cuba", "milit", "songs", "divia", "kviff"]
        );
    }

    #[test]
    fn a_new_value_keeps_the_place_and_a_new_element_does_not() {
        let mut array = AssociativeArray::new();
        for key in ["a", "b", "c"] {
            array.insert(key.to_owned(), String::new());
        }
        let before: Vec<String> = array.keys().cloned().collect();

        assert_eq!(
            array.insert("b".to_owned(), "new".to_owned()),
            Some(String::new())
        );
        assert_eq!(array.keys().cloned().collect::<Vec<_>>(), before);
        assert_eq!(array.get("b").map(String::as_str), Some("new"));

        assert_eq!(array.remove("b"), Some("new".to_owned()));
        assert_eq!(array.len(), 2);
        assert!(!array.contains_key("b"));
    }

    #[test]
    fn keeps_every_element_when_the_table_grows() {
        let count = INITIAL_BUCKETS * GROW_AT_ELEMENTS_PER_BUCKET + 10;
        let array: AssociativeArray = (0..count)
            .map(|n| (format!("key{n}"), n.to_string()))
            .collect();
        assert_eq!(array.len(), count);
        assert_eq!(array.buckets, INITIAL_BUCKETS * GROWTH_FACTOR);
        assert_eq!(array.keys().count(), count);
    }
}
