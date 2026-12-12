//! Entity keys.

use uuid::Uuid;

use crate::backend::{Backend, KeyKind};

/// The value of a key or foreign key column.
///
/// All integer types are normalized to `i64`, so a foreign key of a different integer
/// width than the key it references still matches.
///
/// More kinds of key may be added, such as the key of several columns: match with a wildcard
/// arm.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Key {
    Int(i64),
    Text(String),
    Uuid(Uuid),
    /// The key of a row whose table has a composite key: the values of its columns, in the
    /// order of the key (`#[view(key = "order_id, line_no")]`). Made from a tuple:
    /// `Key::from((7_i64, 2_i32))`.
    Composite(Box<[Key]>),
}

impl Key {
    /// The values of the columns of the key: itself, or the parts of a composite key.
    pub fn parts(&self) -> &[Key] {
        match self {
            Key::Composite(parts) => parts,
            key => std::slice::from_ref(key),
        }
    }
}

macro_rules! key_from_tuple {
    ($($part:ident $index:tt),+) => {
        impl<$($part: Into<Key>),+> From<($($part,)+)> for Key {
            fn from(value: ($($part,)+)) -> Self {
                Key::Composite(Box::new([$(value.$index.into()),+]))
            }
        }
    };
}

key_from_tuple!(A 0, B 1);
key_from_tuple!(A 0, B 1, C 2);
key_from_tuple!(A 0, B 1, C 2, D 3);

/// A key column of a query result, resolved once so that reading keys does not look up
/// the column by name for every row. All rows of a result share the same columns.
#[derive(Debug, Clone)]
pub(crate) struct KeyColumn {
    ordinal: usize,
    kind: KeyKind,
    /// The other columns of a composite key, after the first.
    more: Vec<(usize, KeyKind)>,
}

impl KeyColumn {
    /// Resolve the key column with the given alias, at `ordinal` in the rows of the result.
    pub(crate) fn resolve<B: Backend>(
        row: &B::Row,
        ordinal: Option<usize>,
        alias: &str,
    ) -> Result<KeyColumn, sqlx::Error> {
        let Some(ordinal) = ordinal else {
            return Err(sqlx::Error::ColumnNotFound(alias.to_string()));
        };
        let ty = B::column_type(row, ordinal);
        let Some(kind) = B::key_kind(ty) else {
            return Err(sqlx::Error::ColumnDecode {
                index: alias.to_string(),
                source: format!("unsupported key type {}, expected an integer, text or uuid column", B::type_name(ty))
                    .into(),
            });
        };
        Ok(KeyColumn { ordinal, kind, more: Vec::new() })
    }

    /// Resolve the columns of a key: one, or those of a composite key, by their aliases and
    /// their positions in the rows of the result.
    pub(crate) fn resolve_all<B: Backend>(
        row: &B::Row,
        columns: &[(Option<usize>, String)],
    ) -> Result<KeyColumn, sqlx::Error> {
        let mut resolved = Vec::with_capacity(columns.len());
        for (ordinal, alias) in columns {
            let column = KeyColumn::resolve::<B>(row, *ordinal, alias)?;
            resolved.push((column.ordinal, column.kind));
        }
        let mut resolved = resolved.into_iter();
        let (ordinal, kind) = resolved.next().ok_or_else(|| sqlx::Error::ColumnNotFound("$key".to_string()))?;
        Ok(KeyColumn { ordinal, kind, more: resolved.collect() })
    }

    /// Read the key of a row, `None` if the value is NULL: for a composite key, if any of its
    /// columns is.
    pub(crate) fn read<B: Backend>(&self, row: &B::Row) -> Result<Option<Key>, sqlx::Error> {
        let Some(first) = B::read_key(row, self.ordinal, self.kind)? else { return Ok(None) };
        if self.more.is_empty() {
            return Ok(Some(first));
        }
        let mut parts = Vec::with_capacity(1 + self.more.len());
        parts.push(first);
        for (ordinal, kind) in &self.more {
            let Some(part) = B::read_key(row, *ordinal, *kind)? else { return Ok(None) };
            parts.push(part);
        }
        Ok(Some(Key::Composite(parts.into())))
    }
}

impl From<i16> for Key {
    fn from(value: i16) -> Self {
        Key::Int(value.into())
    }
}

impl From<i32> for Key {
    fn from(value: i32) -> Self {
        Key::Int(value.into())
    }
}

impl From<i64> for Key {
    fn from(value: i64) -> Self {
        Key::Int(value)
    }
}

impl From<String> for Key {
    fn from(value: String) -> Self {
        Key::Text(value)
    }
}

impl From<&str> for Key {
    fn from(value: &str) -> Self {
        Key::Text(value.to_string())
    }
}

impl From<Uuid> for Key {
    fn from(value: Uuid) -> Self {
        Key::Uuid(value)
    }
}

/// Keys of one type: bound as one array parameter on PostgreSQL, one parameter per key
/// elsewhere.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyList {
    Int(Vec<i64>),
    Text(Vec<String>),
    Uuid(Vec<Uuid>),
    /// Composite keys: the values of each column of the key, a list per column, all of the
    /// same length. On PostgreSQL an array per column; elsewhere the keys are bound row by row.
    Composite(Vec<KeyList>),
}

impl KeyList {
    /// The keys as values bound one by one, for MySQL and SQLite when they are bound among other
    /// values.
    pub(crate) fn into_bound(self) -> Vec<crate::filter::Bound> {
        use crate::filter::{Bound, Value};
        match self {
            KeyList::Int(keys) => keys.into_iter().map(|key| Bound::One(Value::I64(key))).collect(),
            KeyList::Text(keys) => keys.into_iter().map(|key| Bound::One(Value::Text(key))).collect(),
            KeyList::Uuid(keys) => keys.into_iter().map(|key| Bound::One(Value::Uuid(key))).collect(),
            // Row by row: the values of the first key, then of the second
            KeyList::Composite(columns) => {
                let mut columns: Vec<_> = columns.into_iter().map(|column| column.into_bound().into_iter()).collect();
                let mut bound = Vec::new();
                loop {
                    for column in &mut columns {
                        match column.next() {
                            Some(value) => bound.push(value),
                            None => return bound,
                        }
                    }
                    if columns.is_empty() {
                        return bound;
                    }
                }
            }
        }
    }

    /// The list of the one key at a position, empty beyond the end.
    #[cfg_attr(not(any(feature = "mysql", feature = "sqlite")), allow(dead_code))]
    pub(crate) fn slice(&self, index: usize) -> KeyList {
        match self {
            KeyList::Int(keys) => KeyList::Int(keys.get(index).copied().into_iter().collect()),
            KeyList::Text(keys) => KeyList::Text(keys.get(index).cloned().into_iter().collect()),
            KeyList::Uuid(keys) => KeyList::Uuid(keys.get(index).copied().into_iter().collect()),
            KeyList::Composite(columns) => KeyList::Composite(columns.iter().map(|c| c.slice(index)).collect()),
        }
    }

    /// The key at a position.
    #[cfg(test)]
    pub(crate) fn get(&self, index: usize) -> Option<Key> {
        match self {
            KeyList::Int(keys) => keys.get(index).copied().map(Key::Int),
            KeyList::Text(keys) => keys.get(index).cloned().map(Key::Text),
            KeyList::Uuid(keys) => keys.get(index).copied().map(Key::Uuid),
            KeyList::Composite(columns) => {
                let parts: Option<Vec<Key>> = columns.iter().map(|column| column.get(index)).collect();
                parts.map(|parts| Key::Composite(parts.into()))
            }
        }
    }

    /// Group keys into an array. All keys need to be of the same type.
    pub(crate) fn new(keys: Vec<Key>) -> Result<KeyList, MixedKeys> {
        let mut iter = keys.into_iter();
        let Some(first) = iter.next() else {
            return Ok(KeyList::Int(Vec::new()));
        };
        match first {
            Key::Int(v) => {
                let mut values = vec![v];
                for key in iter {
                    match key {
                        Key::Int(v) => values.push(v),
                        _ => return Err(MixedKeys),
                    }
                }
                Ok(KeyList::Int(values))
            }
            Key::Text(v) => {
                let mut values = vec![v];
                for key in iter {
                    match key {
                        Key::Text(v) => values.push(v),
                        _ => return Err(MixedKeys),
                    }
                }
                Ok(KeyList::Text(values))
            }
            Key::Uuid(v) => {
                let mut values = vec![v];
                for key in iter {
                    match key {
                        Key::Uuid(v) => values.push(v),
                        _ => return Err(MixedKeys),
                    }
                }
                Ok(KeyList::Uuid(values))
            }
            // A list per column: the keys have the same number of columns, each of one type
            Key::Composite(first) => {
                let mut columns: Vec<Vec<Key>> = first.into_vec().into_iter().map(|part| vec![part]).collect();
                for key in iter {
                    match key {
                        Key::Composite(parts) if parts.len() == columns.len() => {
                            for (column, part) in columns.iter_mut().zip(parts.into_vec()) {
                                column.push(part);
                            }
                        }
                        _ => return Err(MixedKeys),
                    }
                }
                Ok(KeyList::Composite(columns.into_iter().map(KeyList::new).collect::<Result<_, _>>()?))
            }
        }
    }

    pub(crate) fn len(&self) -> usize {
        match self {
            KeyList::Int(keys) => keys.len(),
            KeyList::Text(keys) => keys.len(),
            KeyList::Uuid(keys) => keys.len(),
            KeyList::Composite(columns) => columns.first().map_or(0, KeyList::len),
        }
    }

    /// Pad the list to `len` keys by repeating the last key, so that MySQL and SQLite run
    /// the same statement for lists of similar lengths. Repeated keys select nothing more.
    pub(crate) fn pad(&mut self, len: usize) {
        fn pad<T: Clone>(keys: &mut Vec<T>, len: usize) {
            if let Some(last) = keys.last().cloned() {
                keys.resize(len.max(keys.len()), last);
            }
        }
        match self {
            KeyList::Int(keys) => pad(keys, len),
            KeyList::Text(keys) => pad(keys, len),
            KeyList::Uuid(keys) => pad(keys, len),
            KeyList::Composite(columns) => columns.iter_mut().for_each(|column| column.pad(len)),
        }
    }

    /// Split the list into lists of at most `size` keys.
    pub(crate) fn chunks(self, size: usize) -> Vec<KeyList> {
        fn split<T>(keys: Vec<T>, size: usize, wrap: fn(Vec<T>) -> KeyList) -> Vec<KeyList> {
            let mut out = Vec::new();
            let mut keys = keys.into_iter().peekable();
            while keys.peek().is_some() {
                out.push(wrap(keys.by_ref().take(size).collect()));
            }
            out
        }
        match self {
            KeyList::Int(keys) => split(keys, size, KeyList::Int),
            KeyList::Text(keys) => split(keys, size, KeyList::Text),
            KeyList::Uuid(keys) => split(keys, size, KeyList::Uuid),
            KeyList::Composite(columns) => {
                // The chunks of each column, put back together chunk by chunk
                let mut columns: Vec<_> = columns.into_iter().map(|column| column.chunks(size).into_iter()).collect();
                let mut out = Vec::new();
                loop {
                    let chunk: Vec<KeyList> = columns.iter_mut().filter_map(Iterator::next).collect();
                    if chunk.is_empty() {
                        return out;
                    }
                    out.push(KeyList::Composite(chunk));
                }
            }
        }
    }
}

/// Keys of different types were combined.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MixedKeys;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn integer_widths_compare_equal() {
        assert_eq!(Key::from(7_i16), Key::from(7_i64));
        assert_eq!(Key::from(7_i32), Key::Int(7));
    }

    #[test]
    fn arrays_need_one_type() {
        assert_eq!(KeyList::new(vec![Key::Int(1), Key::Int(2)]), Ok(KeyList::Int(vec![1, 2])));
        assert_eq!(KeyList::new(vec![Key::Int(1), Key::from("a")]), Err(MixedKeys));
        assert_eq!(KeyList::new(vec![]), Ok(KeyList::Int(vec![])));
    }

    #[test]
    fn composite_keys_are_a_list_per_column() {
        let keys = vec![Key::from((1_i64, "a")), Key::from((2_i32, "b")), Key::from((3_i16, "c"))];
        let list = KeyList::new(keys.clone()).unwrap();
        let columns = vec![KeyList::Int(vec![1, 2, 3]), KeyList::Text(vec!["a".into(), "b".into(), "c".into()])];
        assert_eq!(list, KeyList::Composite(columns));
        assert_eq!(list.len(), 3);
        assert_eq!(list.get(1), Some(keys[1].clone()));
        // Bound row by row
        use crate::filter::{Bound, Value};
        let bound = list.clone().into_bound();
        assert_eq!(
            bound[..3],
            [Bound::One(Value::I64(1)), Bound::One(Value::Text("a".into())), Bound::One(Value::I64(2))]
        );
        assert_eq!(bound.len(), 6);
        let chunks = list.clone().chunks(2);
        assert_eq!(chunks.iter().map(KeyList::len).collect::<Vec<_>>(), [2, 1]);
        let mut padded = list;
        padded.pad(4);
        assert_eq!(padded.get(3), Some(keys[2].clone()));
        // Keys of different shapes do not mix
        assert_eq!(KeyList::new(vec![Key::from((1_i64, 2_i64)), Key::Int(1)]), Err(MixedKeys));
        assert_eq!(KeyList::new(vec![Key::from((1_i64, 2_i64)), Key::from((1_i64, "a"))]), Err(MixedKeys));
    }
}
