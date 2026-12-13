//! JSON: the value a `json` column holds, the text it travels and is
//! stored as, and the parser that reads that text into the form it is
//! stored in.
//!
//! Only what the database does with JSON is here: a value to build,
//! read and compare, compact text, and a parser that puts each object's
//! keys in stored order as it reads them. The text is on the wire and on
//! disk, so it does not change: the tests hold it, byte for byte, to
//! what `serde_json` writes and reads.

use std::cmp::Ordering;
use std::fmt;
use std::ops::{Index, IndexMut};

use crate::error::{DbError, DbResult, ErrorCode};

/// A JSON value.
#[derive(Clone, PartialEq, Default)]
pub enum Json {
    #[default]
    Null,
    Bool(bool),
    Number(Number),
    String(String),
    Array(Vec<Json>),
    Object(Map),
}

/// A JSON number: an integer when it was written as one and fits 64
/// bits, otherwise a float. Never infinite and never NaN.
#[derive(Clone, Copy, PartialEq)]
pub struct Number(N);

#[derive(Clone, Copy, PartialEq)]
enum N {
    PosInt(u64),
    /// Always below zero.
    NegInt(i64),
    /// Always finite.
    Float(f64),
}

impl Number {
    /// The number for `f`, or `None` if it is infinite or NaN, which JSON
    /// cannot hold.
    pub fn from_f64(f: f64) -> Option<Number> {
        f.is_finite().then_some(Number(N::Float(f)))
    }

    pub fn is_i64(&self) -> bool {
        self.as_i64().is_some()
    }

    pub fn is_u64(&self) -> bool {
        matches!(self.0, N::PosInt(_))
    }

    pub fn is_f64(&self) -> bool {
        matches!(self.0, N::Float(_))
    }

    pub fn as_i64(&self) -> Option<i64> {
        match self.0 {
            N::PosInt(n) => i64::try_from(n).ok(),
            N::NegInt(n) => Some(n),
            N::Float(_) => None,
        }
    }

    pub fn as_u64(&self) -> Option<u64> {
        match self.0 {
            N::PosInt(n) => Some(n),
            _ => None,
        }
    }

    /// The number as a float, rounded if it is an integer too large to
    /// be one exactly. Always `Some`.
    pub fn as_f64(&self) -> Option<f64> {
        Some(match self.0 {
            N::PosInt(n) => n as f64,
            N::NegInt(n) => n as f64,
            N::Float(f) => f,
        })
    }
}

macro_rules! number_from_unsigned {
    ($($t:ty)*) => {$(
        impl From<$t> for Number {
            fn from(n: $t) -> Self {
                Number(N::PosInt(n as u64))
            }
        }
    )*};
}
macro_rules! number_from_signed {
    ($($t:ty)*) => {$(
        impl From<$t> for Number {
            fn from(n: $t) -> Self {
                if n < 0 { Number(N::NegInt(n as i64)) } else { Number(N::PosInt(n as u64)) }
            }
        }
    )*};
}
number_from_unsigned!(u8 u16 u32 u64 usize);
number_from_signed!(i8 i16 i32 i64 isize);

impl fmt::Display for Number {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let mut out = Vec::new();
        write_number(self, &mut out);
        f.write_str(std::str::from_utf8(&out).expect("a number is written in ASCII"))
    }
}

impl fmt::Debug for Number {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "Number({self})")
    }
}

/// The order object keys are stored in: by length, then by bytes. The
/// order Postgres' `jsonb` keeps them in.
pub(crate) fn stored_order(a: &str, b: &str) -> Ordering {
    a.len().cmp(&b.len()).then_with(|| a.as_bytes().cmp(b.as_bytes()))
}

/// A JSON object: its entries in the order they were put in, each key
/// once.
///
/// A key is looked for from the first entry on in a map of up to `SCAN`
/// entries. In a larger one whose keys are in stored order (all that the
/// parser makes, and all that `store_json` has put in that order) it is
/// found by halving, and in any other by a table of hashes of the keys:
/// so a lookup costs a few comparisons whatever the size, and a map
/// built a key at a time costs time in proportion to its keys.
#[derive(Clone)]
pub struct Map {
    entries: Vec<(String, Json)>,
    /// Where each key is, by its hash. Past `SCAN` entries the map has a
    /// table exactly when its keys were found out of stored order; up to
    /// `SCAN` it has none.
    hashed: Option<Box<Hashed>>,
}

/// The positions of a map's entries in a table of hashes of their keys,
/// found by probing from a key's hash to the next free slot. The keys
/// are hashed with a key of this table's own, drawn at random, so that
/// keys chosen to collide cannot be chosen ahead.
#[derive(Clone)]
struct Hashed {
    hasher: std::hash::RandomState,
    /// A power of two, at least twice the entries; `FREE` where empty.
    slots: Vec<u32>,
}

const FREE: u32 = u32::MAX;

impl Hashed {
    fn of(entries: &[(String, Json)]) -> Hashed {
        let mut hashed = Hashed { hasher: std::hash::RandomState::new(), slots: Vec::new() };
        hashed.fill(entries);
        hashed
    }

    /// Makes the table again, for all of `entries`.
    fn fill(&mut self, entries: &[(String, Json)]) {
        let size = (entries.len() * 2).next_power_of_two().max(4 * SCAN);
        self.slots.clear();
        self.slots.resize(size, FREE);
        for (i, (key, _)) in entries.iter().enumerate() {
            self.put(key, i);
        }
    }

    fn slot(&self, key: &str) -> usize {
        std::hash::BuildHasher::hash_one(&self.hasher, key) as usize & (self.slots.len() - 1)
    }

    /// Notes that the key at `i` is there; the key is not in the table.
    fn put(&mut self, key: &str, i: usize) {
        let mask = self.slots.len() - 1;
        let mut at = self.slot(key);
        while self.slots[at] != FREE {
            at = (at + 1) & mask;
        }
        self.slots[at] = i as u32;
    }

    fn find(&self, entries: &[(String, Json)], key: &str) -> Option<usize> {
        let mask = self.slots.len() - 1;
        let mut at = self.slot(key);
        loop {
            let i = self.slots[at];
            if i == FREE {
                return None;
            }
            if entries[i as usize].0 == key {
                return Some(i as usize);
            }
            at = (at + 1) & mask;
        }
    }
}

fn in_order(entries: &[(String, Json)]) -> bool {
    entries.windows(2).all(|w| stored_order(&w[0].0, &w[1].0) == Ordering::Less)
}

/// Up to this many entries a key is looked for from the first, which
/// costs less than halving would.
const SCAN: usize = 16;

impl Map {
    pub fn new() -> Map {
        Map { entries: Vec::new(), hashed: None }
    }

    pub fn with_capacity(capacity: usize) -> Map {
        Map { entries: Vec::with_capacity(capacity), hashed: None }
    }

    /// A map of entries whose keys are strictly in stored order.
    pub(crate) fn from_stored(entries: Vec<(String, Json)>) -> Map {
        debug_assert!(in_order(&entries));
        Map { entries, hashed: None }
    }

    /// Whether the keys are strictly in stored order.
    pub(crate) fn in_stored_order(&mut self) -> bool {
        if self.entries.len() > SCAN && self.hashed.is_none() {
            return true;
        }
        let sorted = in_order(&self.entries);
        if sorted {
            self.hashed = None;
        }
        sorted
    }

    /// The entries, and the map left empty.
    pub(crate) fn take_entries(&mut self) -> Vec<(String, Json)> {
        self.hashed = None;
        std::mem::take(&mut self.entries)
    }

    fn position(&self, key: &str) -> Option<usize> {
        if let Some(hashed) = &self.hashed {
            hashed.find(&self.entries, key)
        } else if self.entries.len() > SCAN {
            self.entries.binary_search_by(|(k, _)| stored_order(k, key)).ok()
        } else {
            self.entries.iter().position(|(k, _)| k == key)
        }
    }

    /// Makes, makes again or drops the table of hashes, for the entries
    /// as they are, whose order the table's presence no longer tells.
    fn rehash(&mut self) {
        if self.entries.len() <= SCAN || in_order(&self.entries) {
            self.hashed = None;
        } else if let Some(hashed) = &mut self.hashed {
            hashed.fill(&self.entries);
        } else {
            self.hashed = Some(Box::new(Hashed::of(&self.entries)));
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn get(&self, key: &str) -> Option<&Json> {
        self.position(key).map(|i| &self.entries[i].1)
    }

    pub fn get_mut(&mut self, key: &str) -> Option<&mut Json> {
        self.position(key).map(|i| &mut self.entries[i].1)
    }

    pub fn contains_key(&self, key: &str) -> bool {
        self.position(key).is_some()
    }

    /// Puts `value` under `key`: in the place of the value the key had,
    /// which is returned, or after the last entry.
    pub fn insert(&mut self, key: String, value: Json) -> Option<Json> {
        if let Some(i) = self.position(&key) {
            return Some(std::mem::replace(&mut self.entries[i].1, value));
        }
        self.push(key, value);
        None
    }

    /// Adds an entry whose key the map does not hold.
    fn push(&mut self, key: String, value: Json) {
        let len = self.entries.len();
        if let Some(hashed) = &mut self.hashed {
            if (len + 1) * 2 <= hashed.slots.len() {
                hashed.put(&key, len);
                self.entries.push((key, value));
            } else {
                self.entries.push((key, value));
                hashed.fill(&self.entries);
            }
            return;
        }
        // Past `SCAN` and with no table, the keys are in stored order.
        let follows = len <= SCAN || stored_order(&self.entries[len - 1].0, &key) == Ordering::Less;
        self.entries.push((key, value));
        if !follows || (len == SCAN && !in_order(&self.entries)) {
            self.hashed = Some(Box::new(Hashed::of(&self.entries)));
        }
    }

    /// Takes the entry of `key` out, leaving the others in their order.
    pub fn remove(&mut self, key: &str) -> Option<Json> {
        let i = self.position(key)?;
        let (_, value) = self.entries.remove(i);
        if self.hashed.is_some() {
            self.rehash();
        }
        Some(value)
    }

    pub fn retain(&mut self, mut keep: impl FnMut(&String, &mut Json) -> bool) {
        let len = self.entries.len();
        self.entries.retain_mut(|(k, v)| keep(k, v));
        if self.hashed.is_some() && self.entries.len() != len {
            self.rehash();
        }
    }

    pub fn iter(&self) -> impl DoubleEndedIterator<Item = (&String, &Json)> + ExactSizeIterator + Clone {
        self.entries.iter().map(|(k, v)| (k, v))
    }

    pub fn iter_mut(&mut self) -> impl DoubleEndedIterator<Item = (&String, &mut Json)> + ExactSizeIterator {
        self.entries.iter_mut().map(|(k, v)| (&*k, v))
    }

    pub fn keys(&self) -> impl DoubleEndedIterator<Item = &String> + ExactSizeIterator + Clone {
        self.entries.iter().map(|(k, _)| k)
    }

    pub fn values(&self) -> impl DoubleEndedIterator<Item = &Json> + ExactSizeIterator + Clone {
        self.entries.iter().map(|(_, v)| v)
    }

    pub fn values_mut(&mut self) -> impl DoubleEndedIterator<Item = &mut Json> + ExactSizeIterator {
        self.entries.iter_mut().map(|(_, v)| v)
    }

    /// The object of `a`'s entries, each with `b`'s value where `b` has
    /// the key, and then `b`'s entries whose keys `a` does not have:
    /// Postgres' `jsonb || jsonb` on two objects.
    pub fn merged(a: &Map, b: &Map) -> Map {
        let mut out = Map::with_capacity(a.len() + b.len());
        out.entries.extend(a.entries.iter().map(|(k, v)| (k.clone(), b.get(k).unwrap_or(v).clone())));
        out.hashed = a.hashed.clone();
        for (k, v) in &b.entries {
            if !a.contains_key(k) {
                out.push(k.clone(), v.clone());
            }
        }
        out
    }
}

impl Default for Map {
    fn default() -> Map {
        Map::new()
    }
}

/// Two maps are equal when they hold the same keys with equal values,
/// in whatever order.
impl PartialEq for Map {
    fn eq(&self, other: &Map) -> bool {
        self.len() == other.len() && self.entries.iter().all(|(k, v)| other.get(k) == Some(v))
    }
}

/// Of a key given twice, the place is the first one's and the value the
/// last one's.
impl FromIterator<(String, Json)> for Map {
    fn from_iter<I: IntoIterator<Item = (String, Json)>>(entries: I) -> Map {
        let mut map = Map::new();
        map.extend(entries);
        map
    }
}

impl Extend<(String, Json)> for Map {
    fn extend<I: IntoIterator<Item = (String, Json)>>(&mut self, entries: I) {
        for (k, v) in entries {
            self.insert(k, v);
        }
    }
}

impl IntoIterator for Map {
    type Item = (String, Json);
    type IntoIter = std::vec::IntoIter<(String, Json)>;
    fn into_iter(self) -> Self::IntoIter {
        self.entries.into_iter()
    }
}

impl<'a> IntoIterator for &'a Map {
    type Item = (&'a String, &'a Json);
    type IntoIter = std::iter::Map<std::slice::Iter<'a, (String, Json)>, fn(&'a (String, Json)) -> (&'a String, &'a Json)>;
    fn into_iter(self) -> Self::IntoIter {
        self.entries.iter().map(|(k, v)| (k, v))
    }
}

impl Index<&str> for Map {
    type Output = Json;
    fn index(&self, key: &str) -> &Json {
        self.get(key).expect("no entry of that key in the JSON object")
    }
}

impl fmt::Debug for Map {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_map().entries(self.iter()).finish()
    }
}

static NULL: Json = Json::Null;

impl Json {
    pub fn is_null(&self) -> bool {
        matches!(self, Json::Null)
    }
    pub fn is_boolean(&self) -> bool {
        matches!(self, Json::Bool(_))
    }
    pub fn is_number(&self) -> bool {
        matches!(self, Json::Number(_))
    }
    pub fn is_i64(&self) -> bool {
        self.as_i64().is_some()
    }
    pub fn is_u64(&self) -> bool {
        matches!(self, Json::Number(n) if n.is_u64())
    }
    pub fn is_f64(&self) -> bool {
        matches!(self, Json::Number(n) if n.is_f64())
    }
    pub fn as_number(&self) -> Option<&Number> {
        match self {
            Json::Number(n) => Some(n),
            _ => None,
        }
    }
    pub fn is_string(&self) -> bool {
        matches!(self, Json::String(_))
    }
    pub fn is_array(&self) -> bool {
        matches!(self, Json::Array(_))
    }
    pub fn is_object(&self) -> bool {
        matches!(self, Json::Object(_))
    }
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Json::Bool(b) => Some(*b),
            _ => None,
        }
    }
    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Json::Number(n) => n.as_i64(),
            _ => None,
        }
    }
    pub fn as_u64(&self) -> Option<u64> {
        match self {
            Json::Number(n) => n.as_u64(),
            _ => None,
        }
    }
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Json::Number(n) => n.as_f64(),
            _ => None,
        }
    }
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Json::String(s) => Some(s),
            _ => None,
        }
    }
    pub fn as_array(&self) -> Option<&Vec<Json>> {
        match self {
            Json::Array(items) => Some(items),
            _ => None,
        }
    }
    pub fn as_array_mut(&mut self) -> Option<&mut Vec<Json>> {
        match self {
            Json::Array(items) => Some(items),
            _ => None,
        }
    }
    pub fn as_object(&self) -> Option<&Map> {
        match self {
            Json::Object(map) => Some(map),
            _ => None,
        }
    }
    pub fn as_object_mut(&mut self) -> Option<&mut Map> {
        match self {
            Json::Object(map) => Some(map),
            _ => None,
        }
    }

    /// The value under `key` of an object, or `None` if this is not an
    /// object or has no such key.
    pub fn get(&self, key: &str) -> Option<&Json> {
        self.as_object()?.get(key)
    }

    /// The value, and `Null` left in its place.
    pub fn take(&mut self) -> Json {
        std::mem::take(self)
    }
}

/// The value under the key of an object; `Null` for a key it does not
/// have, or for what is not an object.
impl Index<&str> for Json {
    type Output = Json;
    fn index(&self, key: &str) -> &Json {
        self.get(key).unwrap_or(&NULL)
    }
}

/// The item at `i` of an array; `Null` past its end, or for what is not
/// an array.
impl Index<usize> for Json {
    type Output = Json;
    fn index(&self, i: usize) -> &Json {
        self.as_array().and_then(|items| items.get(i)).unwrap_or(&NULL)
    }
}

/// The value under the key of an object, put there as `Null` if the
/// object did not have it. `Null` itself becomes an empty object first.
///
/// # Panics
///
/// On what is neither an object nor `Null`.
impl IndexMut<&str> for Json {
    fn index_mut(&mut self, key: &str) -> &mut Json {
        if self.is_null() {
            *self = Json::Object(Map::new());
        }
        let Json::Object(map) = self else { panic!("cannot index into JSON that is not an object with a key") };
        let i = match map.position(key) {
            Some(i) => i,
            None => {
                map.push(key.to_string(), Json::Null);
                map.entries.len() - 1
            }
        };
        &mut map.entries[i].1
    }
}

/// # Panics
///
/// On what is not an array, or past its end.
impl IndexMut<usize> for Json {
    fn index_mut(&mut self, i: usize) -> &mut Json {
        match self {
            Json::Array(items) => &mut items[i],
            _ => panic!("cannot index into JSON that is not an array with a number"),
        }
    }
}

impl From<bool> for Json {
    fn from(b: bool) -> Json {
        Json::Bool(b)
    }
}
impl From<Number> for Json {
    fn from(n: Number) -> Json {
        Json::Number(n)
    }
}
macro_rules! json_from_integer {
    ($($t:ty)*) => {$(
        impl From<$t> for Json {
            fn from(n: $t) -> Json {
                Json::Number(n.into())
            }
        }
    )*};
}
json_from_integer!(u8 u16 u32 u64 usize i8 i16 i32 i64 isize);
/// `Null` for an infinite or NaN float, which JSON cannot hold.
impl From<f64> for Json {
    fn from(f: f64) -> Json {
        Number::from_f64(f).map_or(Json::Null, Json::Number)
    }
}
impl From<f32> for Json {
    fn from(f: f32) -> Json {
        Json::from(f64::from(f))
    }
}
impl From<String> for Json {
    fn from(s: String) -> Json {
        Json::String(s)
    }
}
impl From<&str> for Json {
    fn from(s: &str) -> Json {
        Json::String(s.to_string())
    }
}
/// A copy of what is behind the reference: so that `json!` takes a value
/// or a reference to one alike.
impl<T: Clone + Into<Json>> From<&T> for Json {
    fn from(v: &T) -> Json {
        v.clone().into()
    }
}
impl From<Map> for Json {
    fn from(map: Map) -> Json {
        Json::Object(map)
    }
}
impl<T: Into<Json>> From<Vec<T>> for Json {
    fn from(items: Vec<T>) -> Json {
        Json::Array(items.into_iter().map(Into::into).collect())
    }
}
impl<T: Into<Json> + Clone> From<&[T]> for Json {
    fn from(items: &[T]) -> Json {
        Json::Array(items.iter().cloned().map(Into::into).collect())
    }
}
impl<T: Into<Json>> From<Option<T>> for Json {
    fn from(v: Option<T>) -> Json {
        v.map_or(Json::Null, Into::into)
    }
}
impl From<()> for Json {
    fn from(_: ()) -> Json {
        Json::Null
    }
}
impl<T: Into<Json>> FromIterator<T> for Json {
    fn from_iter<I: IntoIterator<Item = T>>(items: I) -> Json {
        Json::Array(items.into_iter().map(Into::into).collect())
    }
}

impl PartialEq<str> for Json {
    fn eq(&self, other: &str) -> bool {
        self.as_str() == Some(other)
    }
}
impl PartialEq<&str> for Json {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == Some(*other)
    }
}
impl PartialEq<String> for Json {
    fn eq(&self, other: &String) -> bool {
        self.as_str() == Some(other.as_str())
    }
}
impl PartialEq<bool> for Json {
    fn eq(&self, other: &bool) -> bool {
        self.as_bool() == Some(*other)
    }
}
impl PartialEq<i64> for Json {
    fn eq(&self, other: &i64) -> bool {
        self.as_i64() == Some(*other)
    }
}
impl PartialEq<f64> for Json {
    fn eq(&self, other: &f64) -> bool {
        self.as_f64() == Some(*other)
    }
}

/// Reads JSON text into the form it is stored in (`parse`), refusing
/// what nests deeper than `value::MAX_JSON_DEPTH`.
impl std::str::FromStr for Json {
    type Err = DbError;
    fn from_str(text: &str) -> DbResult<Json> {
        crate::value::parse_stored_json(text.as_bytes())
    }
}

/// Compact JSON text: no space anywhere.
impl fmt::Display for Json {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let mut out = Vec::new();
        write_json(self, &mut out);
        // Only whole characters of the strings are copied between ASCII.
        f.write_str(&String::from_utf8(out).expect("JSON text is UTF-8"))
    }
}

impl fmt::Debug for Json {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Json::Null => f.write_str("Null"),
            Json::Bool(b) => write!(f, "Bool({b})"),
            Json::Number(n) => fmt::Debug::fmt(n, f),
            Json::String(s) => write!(f, "String({s:?})"),
            Json::Array(items) => {
                f.write_str("Array ")?;
                f.debug_list().entries(items).finish()
            }
            Json::Object(map) => {
                f.write_str("Object ")?;
                fmt::Debug::fmt(map, f)
            }
        }
    }
}

/// Builds a [`Json`] value from JSON written in Rust: `null`, arrays,
/// objects whose keys are strings, and where a value goes any Rust
/// expression a value converts from, which is copied and not moved.
///
/// ```
/// use hoie_database_protocol::json;
/// let name = "ann";
/// let doc = json!({ "name": name, "tags": ["a", "b"], "age": 30 + 1, "note": null });
/// assert_eq!(doc.to_string(), r#"{"name":"ann","tags":["a","b"],"age":31,"note":null}"#);
/// ```
#[macro_export]
macro_rules! json {
    (null) => { $crate::json::Json::Null };
    ([]) => { $crate::json::Json::Array(::std::vec::Vec::new()) };
    ([ $($tt:tt)+ ]) => { $crate::json::Json::Array($crate::json!(@array [] [] $($tt)+)) };
    ({}) => { $crate::json::Json::Object($crate::json::Map::new()) };
    ({ $($tt:tt)+ }) => {{
        let mut map = $crate::json::Map::new();
        $crate::json!(@object map [] $($tt)+);
        $crate::json::Json::Object(map)
    }};
    ($other:expr) => { $crate::json::Json::from(&$other) };

    // An array's items, one at a time: those done, the tokens of the
    // one being read, and what is left.
    (@array [$($done:expr,)*] [] ) => { ::std::vec![$($done),*] };
    (@array [$($done:expr,)*] [$($item:tt)+] ) => { ::std::vec![$($done,)* $crate::json!($($item)+)] };
    (@array [$($done:expr,)*] [$($item:tt)+] , $($rest:tt)*) => {
        $crate::json!(@array [$($done,)* $crate::json!($($item)+),] [] $($rest)*)
    };
    (@array [$($done:expr,)*] [$($item:tt)*] $next:tt $($rest:tt)*) => {
        $crate::json!(@array [$($done,)*] [$($item)* $next] $($rest)*)
    };

    // An object's entries: the key's tokens until `:`, then the value's
    // until `,` or the end.
    (@object $map:ident [$($key:tt)+] : $($rest:tt)+) => {
        $crate::json!(@value $map [$($key)+] [] $($rest)+)
    };
    (@object $map:ident [$($key:tt)*] $next:tt $($rest:tt)*) => {
        $crate::json!(@object $map [$($key)* $next] $($rest)*)
    };
    (@object $map:ident []) => {};
    (@value $map:ident [$($key:tt)+] [$($value:tt)+]) => {
        $map.insert(::std::string::String::from($($key)+), $crate::json!($($value)+));
    };
    (@value $map:ident [$($key:tt)+] [$($value:tt)+] , $($rest:tt)*) => {
        $map.insert(::std::string::String::from($($key)+), $crate::json!($($value)+));
        $crate::json!(@object $map [] $($rest)*);
    };
    (@value $map:ident [$($key:tt)+] [$($value:tt)*] $next:tt $($rest:tt)*) => {
        $crate::json!(@value $map [$($key)+] [$($value)* $next] $($rest)*)
    };
}

// Writing.

/// Appends `v` to `out` as compact JSON text.
pub fn write_json(v: &Json, out: &mut Vec<u8>) {
    match v {
        Json::Null => out.extend_from_slice(b"null"),
        Json::Bool(true) => out.extend_from_slice(b"true"),
        Json::Bool(false) => out.extend_from_slice(b"false"),
        Json::Number(n) => write_number(n, out),
        Json::String(s) => write_string(s, out),
        Json::Array(items) => {
            out.push(b'[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(b',');
                }
                write_json(item, out);
            }
            out.push(b']');
        }
        Json::Object(map) => {
            out.push(b'{');
            for (i, (k, item)) in map.entries.iter().enumerate() {
                if i > 0 {
                    out.push(b',');
                }
                write_string(k, out);
                out.push(b':');
                write_json(item, out);
            }
            out.push(b'}');
        }
    }
}

fn write_number(n: &Number, out: &mut Vec<u8>) {
    match n.0 {
        N::PosInt(n) => write_u64(n, false, out),
        N::NegInt(n) => write_u64(n.unsigned_abs(), true, out),
        N::Float(f) => write_float(f, out),
    }
}

fn write_u64(mut n: u64, negative: bool, out: &mut Vec<u8>) {
    let mut digits = [0u8; 20];
    let mut at = digits.len();
    loop {
        at -= 1;
        digits[at] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    if negative {
        out.push(b'-');
    }
    out.extend_from_slice(&digits[at..]);
}

/// A finite float in the fewest digits that read back as it, and of
/// those the digits nearest it: in positional notation from 1e-5 up to
/// below 1e16, with `.0` after a whole number, and otherwise as a
/// mantissa and a signed exponent (`1e+16`, `1.5e-7`). `zmij` lays a
/// float out so, and does nothing else.
fn write_float(f: f64, out: &mut Vec<u8>) {
    out.extend_from_slice(zmij::Buffer::new().format_finite(f).as_bytes());
}

/// What a byte of a string is written as: 0 for itself, `u` for
/// `\u00XX`, or the letter after a backslash.
const ESCAPE: [u8; 256] = {
    let mut table = [0u8; 256];
    let mut b = 0;
    while b < 0x20 {
        table[b] = b'u';
        b += 1;
    }
    table[0x08] = b'b';
    table[0x09] = b't';
    table[0x0A] = b'n';
    table[0x0C] = b'f';
    table[0x0D] = b'r';
    table[b'"' as usize] = b'"';
    table[b'\\' as usize] = b'\\';
    table
};

pub(crate) fn write_string(s: &str, out: &mut Vec<u8>) {
    let bytes = s.as_bytes();
    out.reserve(bytes.len() + 2);
    out.push(b'"');
    let mut start = 0;
    let mut i = 0;
    while i < bytes.len() {
        i += plain_run(&bytes[i..]);
        let Some(&b) = bytes.get(i) else { break };
        let escape = ESCAPE[b as usize];
        if escape == 0 {
            i += 1;
            continue;
        }
        out.extend_from_slice(&bytes[start..i]);
        if escape == b'u' {
            const HEX: &[u8; 16] = b"0123456789abcdef";
            out.extend_from_slice(&[b'\\', b'u', b'0', b'0', HEX[(b >> 4) as usize], HEX[(b & 0xF) as usize]]);
        } else {
            out.extend_from_slice(&[b'\\', escape]);
        }
        i += 1;
        start = i;
    }
    out.extend_from_slice(&bytes[start..]);
    out.push(b'"');
}

/// How many bytes from the start are neither `"`, `\` nor below 0x20:
/// eight at a time, and the last few one by one. Those bytes are what a
/// string is mostly made of, as written and as read.
fn plain_run(bytes: &[u8]) -> usize {
    const ONES: u64 = 0x0101_0101_0101_0101;
    const HIGHS: u64 = 0x8080_8080_8080_8080;
    let zero_in = |x: u64| x.wrapping_sub(ONES) & !x & HIGHS;
    let mut i = 0;
    while let Some(chunk) = bytes.get(i..i + 8) {
        let v = u64::from_le_bytes(chunk.try_into().expect("eight bytes"));
        let special = zero_in(v ^ (ONES * u64::from(b'"'))) | zero_in(v ^ (ONES * u64::from(b'\\'))) | (v.wrapping_sub(ONES * 0x20) & !v & HIGHS);
        if special != 0 {
            // The lowest flag is exact; those above it may not be.
            return i + (special.trailing_zeros() / 8) as usize;
        }
        i += 8;
    }
    while i < bytes.len() && ESCAPE[bytes[i] as usize] == 0 {
        i += 1;
    }
    i
}

// Reading.

/// Why text was not read: what it was, or that it nested too deep.
pub(crate) enum ParseError {
    Invalid(&'static str, usize),
    TooDeep,
}

/// Parses JSON text into the form it is stored in: each object's keys
/// in stored order, of a key written twice the value written last, and
/// arrays and objects no more than `levels` deep. Only the whole text,
/// with nothing but white space after the value, is accepted.
pub(crate) fn parse(text: &[u8], levels: usize) -> Result<Json, ParseError> {
    let mut p = Parser { text, at: 0 };
    let value = p.value(levels)?;
    p.space();
    if p.at != text.len() {
        return Err(p.invalid("trailing characters"));
    }
    Ok(value)
}

/// Parses JSON text (`parse`), with the database's errors.
pub(crate) fn parse_stored(text: &[u8], levels: usize, too_deep: impl FnOnce() -> DbError) -> DbResult<Json> {
    parse(text, levels).map_err(|e| match e {
        ParseError::TooDeep => too_deep(),
        ParseError::Invalid(what, at) => DbError::new(ErrorCode::InvalidRequest, format!("invalid JSON: {what} at byte {at}")),
    })
}

struct Parser<'a> {
    text: &'a [u8],
    at: usize,
}

impl Parser<'_> {
    fn invalid(&self, what: &'static str) -> ParseError {
        ParseError::Invalid(what, self.at)
    }

    fn peek(&self) -> Option<u8> {
        self.text.get(self.at).copied()
    }

    fn space(&mut self) {
        while let Some(b' ' | b'\t' | b'\n' | b'\r') = self.peek() {
            self.at += 1;
        }
    }

    fn literal(&mut self, word: &[u8], value: Json) -> Result<Json, ParseError> {
        if self.text[self.at..].starts_with(word) {
            self.at += word.len();
            Ok(value)
        } else {
            Err(self.invalid("expected a value"))
        }
    }

    fn value(&mut self, levels: usize) -> Result<Json, ParseError> {
        self.space();
        match self.peek() {
            Some(b'n') => self.literal(b"null", Json::Null),
            Some(b't') => self.literal(b"true", Json::Bool(true)),
            Some(b'f') => self.literal(b"false", Json::Bool(false)),
            Some(b'"') => {
                self.at += 1;
                Ok(Json::String(self.string()?))
            }
            Some(b'-' | b'0'..=b'9') => self.number(),
            Some(b'[') => {
                let levels = levels.checked_sub(1).ok_or(ParseError::TooDeep)?;
                self.at += 1;
                let mut items = Vec::new();
                self.space();
                if self.peek() == Some(b']') {
                    self.at += 1;
                    return Ok(Json::Array(items));
                }
                loop {
                    items.push(self.value(levels)?);
                    self.space();
                    match self.peek() {
                        Some(b',') => self.at += 1,
                        Some(b']') => {
                            self.at += 1;
                            return Ok(Json::Array(items));
                        }
                        _ => return Err(self.invalid("expected `,` or `]`")),
                    }
                }
            }
            Some(b'{') => {
                let levels = levels.checked_sub(1).ok_or(ParseError::TooDeep)?;
                self.at += 1;
                let mut entries: Vec<(String, Json)> = Vec::new();
                self.space();
                if self.peek() == Some(b'}') {
                    self.at += 1;
                    return Ok(Json::Object(Map::new()));
                }
                loop {
                    self.space();
                    if self.peek() != Some(b'"') {
                        return Err(self.invalid("expected a key"));
                    }
                    self.at += 1;
                    let key = self.string()?;
                    self.space();
                    if self.peek() != Some(b':') {
                        return Err(self.invalid("expected `:`"));
                    }
                    self.at += 1;
                    entries.push((key, self.value(levels)?));
                    self.space();
                    match self.peek() {
                        Some(b',') => self.at += 1,
                        Some(b'}') => {
                            self.at += 1;
                            return Ok(Json::Object(stored_map(entries)));
                        }
                        _ => return Err(self.invalid("expected `,` or `}`")),
                    }
                }
            }
            _ => Err(self.invalid("expected a value")),
        }
    }

    /// The rest of a string whose opening quote was read.
    fn string(&mut self) -> Result<String, ParseError> {
        let mut out = String::new();
        loop {
            let start = self.at;
            self.at += plain_run(&self.text[start..]);
            let run = std::str::from_utf8(&self.text[start..self.at]).map_err(|e| ParseError::Invalid("invalid UTF-8", start + e.valid_up_to()))?;
            out.push_str(run);
            match self.peek() {
                Some(b'"') => {
                    self.at += 1;
                    return Ok(out);
                }
                Some(b'\\') => {
                    self.at += 1;
                    self.escape(&mut out)?;
                }
                Some(_) => return Err(self.invalid("control character in a string")),
                None => return Err(self.invalid("unterminated string")),
            }
        }
    }

    /// What follows a backslash.
    fn escape(&mut self, out: &mut String) -> Result<(), ParseError> {
        let Some(b) = self.peek() else { return Err(self.invalid("unterminated string")) };
        self.at += 1;
        let c = match b {
            b'"' => '"',
            b'\\' => '\\',
            b'/' => '/',
            b'b' => '\u{8}',
            b'f' => '\u{C}',
            b'n' => '\n',
            b'r' => '\r',
            b't' => '\t',
            b'u' => {
                let first = self.hex4()?;
                match first {
                    0xD800..=0xDBFF => {
                        if !self.text[self.at..].starts_with(b"\\u") {
                            return Err(self.invalid("lone leading surrogate in hex escape"));
                        }
                        self.at += 2;
                        let second = self.hex4()?;
                        if !(0xDC00..=0xDFFF).contains(&second) {
                            return Err(self.invalid("lone leading surrogate in hex escape"));
                        }
                        char::from_u32(0x10000 + ((first - 0xD800) << 10) + (second - 0xDC00)).expect("a surrogate pair is a character")
                    }
                    0xDC00..=0xDFFF => return Err(self.invalid("lone trailing surrogate in hex escape")),
                    _ => char::from_u32(first).expect("outside the surrogates, a character"),
                }
            }
            _ => return Err(self.invalid("invalid escape")),
        };
        out.push(c);
        Ok(())
    }

    fn hex4(&mut self) -> Result<u32, ParseError> {
        let digits = self.text.get(self.at..self.at + 4).ok_or_else(|| self.invalid("unterminated hex escape"))?;
        let mut n = 0;
        for &d in digits {
            let v = match d {
                b'0'..=b'9' => d - b'0',
                b'a'..=b'f' => d - b'a' + 10,
                b'A'..=b'F' => d - b'A' + 10,
                _ => return Err(self.invalid("invalid hex escape")),
            };
            n = n * 16 + u32::from(v);
        }
        self.at += 4;
        Ok(n)
    }

    /// A number: an integer when written as one that fits 64 bits, and
    /// otherwise the float nearest it.
    fn number(&mut self) -> Result<Json, ParseError> {
        let start = self.at;
        let negative = self.peek() == Some(b'-');
        if negative {
            self.at += 1;
        }
        // The digits, before the point and after it, as one integer, as
        // far as 19 of them fit in one.
        let mut mantissa = 0u64;
        let mut digits = 0usize;
        let mut scan = |p: &mut Self| {
            let from = p.at;
            while let Some(d @ b'0'..=b'9') = p.peek() {
                if digits < 19 {
                    mantissa = mantissa * 10 + u64::from(d - b'0');
                }
                digits += 1;
                p.at += 1;
            }
            p.at - from
        };
        let int_start = self.at;
        match scan(self) {
            0 => return Err(self.invalid("invalid number")),
            n if n > 1 && self.text[int_start] == b'0' => return Err(ParseError::Invalid("invalid number", int_start + 1)),
            _ => {}
        }
        let int_end = self.at;
        let mut fraction = 0;
        if self.peek() == Some(b'.') {
            self.at += 1;
            fraction = scan(self);
            if fraction == 0 {
                return Err(self.invalid("invalid number"));
            }
        }
        let mut exponent: i64 = 0;
        let mut has_exponent = false;
        if let Some(b'e' | b'E') = self.peek() {
            has_exponent = true;
            self.at += 1;
            let minus = match self.peek() {
                Some(b'-') => {
                    self.at += 1;
                    true
                }
                Some(b'+') => {
                    self.at += 1;
                    false
                }
                _ => false,
            };
            let from = self.at;
            while let Some(d @ b'0'..=b'9') = self.peek() {
                exponent = (exponent * 10 + i64::from(d - b'0')).min(1 << 32);
                self.at += 1;
            }
            if self.at == from {
                return Err(self.invalid("invalid number"));
            }
            if minus {
                exponent = -exponent;
            }
        }
        if fraction == 0 && !has_exponent {
            let magnitude = self.text[int_start..int_end].iter().try_fold(0u64, |n, &d| n.checked_mul(10)?.checked_add(u64::from(d - b'0')));
            match (magnitude, negative) {
                (Some(n), false) => return Ok(Json::Number(Number(N::PosInt(n)))),
                // `-0` is a float, negative zero, so that it is read back as written.
                (Some(n), true) if n != 0 && n <= i64::MIN.unsigned_abs() => return Ok(Json::Number(Number(N::NegInt((n as i64).wrapping_neg())))),
                _ => {}
            }
        }
        // Where the digits and the power of ten they are scaled by are
        // both floats exactly, the one rounding of their product or
        // quotient is the float nearest the number.
        const EXACT: [f64; 23] = [1e0, 1e1, 1e2, 1e3, 1e4, 1e5, 1e6, 1e7, 1e8, 1e9, 1e10, 1e11, 1e12, 1e13, 1e14, 1e15, 1e16, 1e17, 1e18, 1e19, 1e20, 1e21, 1e22];
        let scale = exponent - fraction as i64;
        if digits <= 19 && mantissa <= 1 << 53 && (-22..=22).contains(&scale) {
            let m = mantissa as f64;
            let f = if scale < 0 { m / EXACT[(-scale) as usize] } else { m * EXACT[scale as usize] };
            return Ok(Json::Number(Number(N::Float(if negative { -f } else { f }))));
        }
        // Only ASCII digits, signs, a point and an `e` are in the text.
        let text = std::str::from_utf8(&self.text[start..self.at]).expect("a number is ASCII");
        let f: f64 = text.parse().map_err(|_| ParseError::Invalid("invalid number", start))?;
        Number::from_f64(f).map(Json::Number).ok_or(ParseError::Invalid("number out of range", start))
    }
}

/// An object of the entries as written, in stored order: sorted stably,
/// so that of a key written twice the value written last is kept.
fn stored_map(mut entries: Vec<(String, Json)>) -> Map {
    if entries.windows(2).all(|w| stored_order(&w[0].0, &w[1].0) == Ordering::Less) {
        return Map::from_stored(entries);
    }
    sort_entries(&mut entries);
    let mut kept: Vec<(String, Json)> = Vec::with_capacity(entries.len());
    for entry in entries {
        match kept.last_mut() {
            Some(last) if last.0 == entry.0 => *last = entry,
            _ => kept.push(entry),
        }
    }
    Map::from_stored(kept)
}

/// Entries put in stored order, stably: the one sort of entries there
/// is, so that it is compiled once.
pub(crate) fn sort_entries(entries: &mut [(String, Json)]) {
    entries.sort_by(|a, b| stored_order(&a.0, &b.0));
}

/// The value of a `serde_json` value, for tests that check this JSON
/// against that library's.
#[cfg(test)]
pub(crate) fn from_serde(v: serde_json::Value) -> Json {
    match v {
        serde_json::Value::Null => Json::Null,
        serde_json::Value::Bool(b) => Json::Bool(b),
        serde_json::Value::Number(n) => match (n.as_u64(), n.as_i64()) {
            (Some(u), _) => Json::from(u),
            (_, Some(i)) => Json::from(i),
            _ => Json::from(n.as_f64().expect("a finite number")),
        },
        serde_json::Value::String(s) => Json::String(s),
        serde_json::Value::Array(items) => Json::Array(items.into_iter().map(from_serde).collect()),
        serde_json::Value::Object(map) => Json::Object(map.into_iter().map(|(k, v)| (k, from_serde(v))).collect()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A random number below `n`, from a fixed start, so a failure
    /// happens again.
    fn rng() -> impl FnMut(u64) -> u64 {
        let mut state = 0x2545_F491_4F6C_DD1Du64;
        move |n| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state % n.max(1)
        }
    }

    #[test]
    fn floats_are_written_as_serde_json_writes_them_and_read_as_it_reads_them() {
        let mut next = rng();
        for i in 0..200_000u64 {
            let f = match i % 4 {
                0 => f64::from_bits(next(u64::MAX)),
                1 => (next(1 << 53) as f64) / 10f64.powi(next(25) as i32),
                2 => (next(1 << 20) as f64) * 10f64.powi(next(40) as i32 - 20),
                _ => next(1_000_000) as f64 / 1000.0 - 500.0,
            };
            if !f.is_finite() {
                continue;
            }
            let ours = Json::from(f).to_string();
            let theirs = serde_json::Value::from(f).to_string();
            assert_eq!(ours, theirs, "{f:e}");
            let read = parse(theirs.as_bytes(), 1).ok().and_then(|j| j.as_f64());
            assert_eq!(read.map(f64::to_bits), Some(f.to_bits()), "{theirs}");
            let text = format!("{f:e}");
            assert_eq!(parse(text.as_bytes(), 1).ok(), Some(from_serde(serde_json::from_str(&text).unwrap())), "{text}");
        }
    }

    #[test]
    fn strings_are_written_as_serde_json_writes_them() {
        let mut next = rng();
        let pieces = ["a", "é", "€", "😀", "\\", "\"", "\n", "\u{1}", "\u{1f}", "\u{7f}", " ", "plain text ", "/"];
        for _ in 0..20_000 {
            let s: String = (0..next(30)).map(|_| pieces[next(pieces.len() as u64) as usize]).collect();
            assert_eq!(Json::from(s.as_str()).to_string(), serde_json::Value::from(s.as_str()).to_string(), "{s:?}");
        }
    }

    #[test]
    fn what_serde_json_refuses_is_refused_and_what_it_reads_is_read_alike() {
        let texts = [
            "", " ", "nul", "nulll", "[", "]", "[1", "[1,]", "[,1]", "{", "{\"a\"}", "{\"a\":1,}", "{a:1}", "{\"a\" : 1 , \"b\":[ ]}",
            "\"\\u0041\"", "\"\\uD83D\\uDE00\"", "\"\\uDE00\"", "\"\t\"", "1 2", "  {}  ", "-", "-01", "1.0e", "1E5", "1e-5", "-1.5E+3",
            "123456789012345678901234567890", "0.000000000000000000000000000001", "[true,false,null]", "\"\\/\"",
        ];
        for text in texts {
            let ours = parse(text.as_bytes(), 100).ok();
            let theirs = serde_json::from_str::<serde_json::Value>(text).ok().map(from_serde);
            assert_eq!(ours, theirs, "{text}");
        }
    }

    #[test]
    fn the_macro_builds_what_it_is_written_as() {
        let name = "ann";
        let n = 4;
        let doc = json!({"name": name, "n": n + 1, "list": [1, -2, 2.5, null, true, {"k": [[]]}, "x".repeat(2)], "empty": {}, "e": []});
        assert_eq!(doc.to_string(), r#"{"name":"ann","n":5,"list":[1,-2,2.5,null,true,{"k":[[]]},"xx"],"empty":{},"e":[]}"#);
        assert_eq!(json!(null), Json::Null);
        assert_eq!(json!([1, 2,]).to_string(), "[1,2]");
        assert_eq!(json!({"a": 1, "a": 2}).to_string(), r#"{"a":2}"#);
    }

    #[test]
    fn maps_compare_as_sets_of_entries_and_find_keys_however_they_are_ordered() {
        assert_eq!(json!({"a": 1, "b": [2]}), json!({"b": [2], "a": 1}));
        assert_ne!(json!({"a": 1}), json!({"a": 1, "b": 2}));
        assert_ne!(json!({"a": 1}), json!({"a": 2}));
        // Many keys, in stored order and then out of it.
        let keys: Vec<String> = (0..200).map(|i| format!("k{i:03}")).collect();
        let mut map: Map = keys.iter().map(|k| (k.clone(), Json::from(k.as_str()))).collect();
        assert!(map.in_stored_order());
        for k in &keys {
            assert_eq!(map.get(k), Some(&Json::from(k.as_str())), "{k}");
        }
        assert_eq!(map.get("k200"), None);
        map.insert("a".into(), Json::Null);
        assert!(!map.in_stored_order());
        for k in keys.iter().chain([&"a".to_string()]) {
            assert!(map.contains_key(k), "{k}");
        }
        assert_eq!(map.remove("k007"), Some(Json::from("k007")));
        assert_eq!(map.get("k007"), None);
        assert_eq!(map.len(), 200);
    }

    #[test]
    fn sixteen_keys_out_of_order_and_one_after_the_last_are_all_found() {
        let mut map = Map::new();
        for i in (0..SCAN).rev() {
            map.insert(format!("k{i:02}"), Json::from(i as i64));
        }
        // After the last key, "k00", but the sixteen before it are not in order.
        map.insert(format!("k{SCAN:02}"), Json::from(SCAN as i64));
        for i in 0..=SCAN {
            assert_eq!(map.get(&format!("k{i:02}")), Some(&Json::from(i as i64)), "k{i:02}");
        }
        assert!(!map.in_stored_order());
        let mut json = Json::Object(map);
        crate::value::store_json(&mut json).unwrap();
        let keys: Vec<&String> = json.as_object().unwrap().keys().collect();
        assert!(keys.windows(2).all(|w| stored_order(w[0], w[1]) == Ordering::Less), "{keys:?}");
        assert_eq!(keys.len(), SCAN + 1);
    }

    #[test]
    fn a_large_map_out_of_stored_order_costs_its_keys_and_not_their_square() {
        // Keys of mixed lengths, given in reverse: never in stored order.
        let n = 100_000;
        let keys: Vec<String> = (0..n).rev().map(|i| if i % 2 == 0 { format!("{i}") } else { format!("key-{i}") }).collect();
        let started = std::time::Instant::now();
        let mut map: Map = keys.iter().map(|k| (k.clone(), Json::from(k.as_str()))).collect();
        let mut other = Map::new();
        for k in keys.iter().step_by(2) {
            other.insert(k.clone(), Json::Null);
        }
        other.insert("z".into(), Json::Bool(true));
        let merged = Map::merged(&map, &other);
        let mut extended = map.clone();
        extended.extend(other.iter().map(|(k, v)| (k.clone(), v.clone())));
        assert_eq!(merged, extended);
        assert_eq!(merged.len(), n + 1);
        assert_eq!(merged.get("z"), Some(&Json::Bool(true)));
        assert_eq!(merged.get(&keys[0]), Some(&Json::Null));
        assert_eq!(merged.get(&keys[1]), Some(&Json::from(keys[1].as_str())));
        // Scanned, each of these would take minutes; hashed, well under a
        // second, and this bound leaves room for a slow machine.
        assert!(started.elapsed() < std::time::Duration::from_secs(20), "{:?}", started.elapsed());
        // The table follows removals and what is kept.
        assert_eq!(map.remove(&keys[5]), Some(Json::from(keys[5].as_str())));
        assert_eq!(map.get(&keys[5]), None);
        assert_eq!(map.get(&keys[6]), Some(&Json::from(keys[6].as_str())));
        map.retain(|k, _| k.starts_with('k'));
        assert_eq!(map.len(), n / 2);
        assert!(map.keys().all(|k| map.get(k).is_some_and(|v| v.as_str() == Some(k.as_str()))));
        assert_eq!(map.get("1000"), None);
        // Put in stored order, it is found by halving again.
        let mut entries = map.take_entries();
        sort_entries(&mut entries);
        let sorted = Map::from_stored(entries);
        assert!(sorted.keys().all(|k| sorted.contains_key(k)));
    }

    #[test]
    fn a_merge_keeps_the_first_objects_order_and_the_second_ones_values() {
        let a = json!({"b": 1, "a": 2, "c": 3});
        let b = json!({"c": 30, "d": 40, "a": 20});
        assert_eq!(Json::Object(Map::merged(a.as_object().unwrap(), b.as_object().unwrap())).to_string(), r#"{"b":1,"a":20,"c":30,"d":40}"#);
    }

    #[test]
    fn floats_are_written_in_the_fewest_digits_in_the_layout_they_always_had() {
        let cases: [(f64, &str); 22] = [
            (0.0, "0.0"),
            (-0.0, "-0.0"),
            (1.0, "1.0"),
            (2.5, "2.5"),
            (-2.5, "-2.5"),
            (0.1, "0.1"),
            (1e15, "1000000000000000.0"),
            (1e16, "1e+16"),
            (1.5e16, "1.5e+16"),
            (123456789012345680.0, "1.2345678901234568e+17"),
            (1234567890123456.7, "1234567890123456.8"),
            (1e-5, "0.00001"),
            (1.25e-5, "0.0000125"),
            (1e-6, "1e-6"),
            (1.5e-7, "1.5e-7"),
            (1.5e300, "1.5e+300"),
            (f64::MAX, "1.7976931348623157e+308"),
            (f64::MIN_POSITIVE, "2.2250738585072014e-308"),
            (5e-324, "5e-324"),
            (100.0, "100.0"),
            (0.3, "0.3"),
            (123.456, "123.456"),
        ];
        for (f, text) in cases {
            assert_eq!(Json::from(f).to_string(), text, "{f:e}");
            assert_eq!(parse(text.as_bytes(), 1).ok().and_then(|j| j.as_f64()), Some(f), "{text}");
        }
        assert_eq!(Json::from(f64::NAN), Json::Null);
        assert_eq!(Json::from(f64::INFINITY), Json::Null);
    }

    #[test]
    fn strings_are_escaped_only_where_json_requires() {
        let s: String = (0u8..0x80).map(char::from).chain("é€😀".chars()).collect();
        let text = Json::String(s.clone()).to_string();
        assert!(text.starts_with(r#""\u0000\u0001"#), "{text}");
        assert!(text.contains(r#"\b\t\n\u000b\f\r\u000e"#), "{text}");
        assert!(text.contains(r##" !\"#$"##), "{text}");
        assert!(text.contains(r#"[\\]"#), "{text}");
        assert!(text.ends_with("\u{7f}é€😀\""), "{text}");
        assert_eq!(parse(text.as_bytes(), 1).ok(), Some(Json::String(s)));
    }

    #[test]
    fn numbers_are_read_as_integers_where_they_fit_and_floats_elsewhere() {
        let read = |text: &str| parse(text.as_bytes(), 1).ok();
        assert_eq!(read("18446744073709551615"), Some(Json::from(u64::MAX)));
        assert_eq!(read("-9223372036854775808"), Some(Json::from(i64::MIN)));
        assert_eq!(read("18446744073709551616"), Some(Json::from(18446744073709551616.0)));
        assert_eq!(read("-9223372036854775809"), Some(Json::from(-9223372036854775809.0)));
        assert!(read("-0").is_some_and(|j| j.as_f64().is_some_and(|f| f == 0.0 && f.is_sign_negative()) && j.as_i64().is_none()));
        assert_eq!(read("1e2"), Some(Json::from(100.0)));
        for wrong in ["01", "-", "1.", ".5", "1e", "1e+", "+1", "1e400", "-1e400", "0x10", "NaN", "Infinity"] {
            assert!(read(wrong).is_none(), "{wrong}");
        }
        assert_eq!(read("1e-400"), Some(Json::from(0.0)));
    }

    #[test]
    fn strings_are_read_whole_and_refused_when_broken() {
        let read = |text: &[u8]| parse(text, 1).ok();
        assert_eq!(read(br#""a\"b\\c\/d\u00e9\ud83d\ude00""#), Some(Json::from("a\"b\\c/dé😀")));
        assert_eq!(read("\"long and plain, past eight bytes é\"".as_bytes()), Some(Json::from("long and plain, past eight bytes é")));
        for wrong in [&b"\"a"[..], b"\"\x01\"", b"\"\\x\"", br#""\ud800""#, br#""\ud800\u0041""#, br#""\udc00""#, br#""\u12""#, b"\"\xff\"", b"\"\xc3\""] {
            assert!(read(wrong).is_none(), "{}", String::from_utf8_lossy(wrong));
        }
    }
}
