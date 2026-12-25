//! Rows a statement brings with it: what each key came to over every
//! shard of a sharded database, for a statement that reads them beside
//! its shard's own tables (`docs/SCALING.md`, section 6, "A query
//! answered in steps").
//!
//! A given table is read one way only, by all the columns of its key,
//! as a query inside an expression reads a row of another table. It has
//! a name that no table of a database can have (`GIVEN`), and is part of
//! no version of the database: it is there for the one statement.

use std::collections::HashMap;

use database_protocol::query::{Access, Bound, Query};
use database_protocol::schema::ColumnDef;
use database_protocol::value::{Type, Value};

use crate::catalog::{Column, Table, TableMeta};
use crate::error::{Error, Result};
use crate::eval::{self, eval, Ctx, Scope};
use crate::exec::row_key;
use crate::row::Row;

/// What the name of every given table begins with: a character that
/// `catalog::check_name` refuses in the name of a table.
pub const GIVEN: char = '\0';

/// The name of column `n` of a given table's key: one that no column
/// has, so that it stands for none of another table.
pub fn key_column(n: usize) -> String {
    format!("{GIVEN}key {n}")
}

/// The name of the column after the key, for a table that has one.
pub const VALUE: &str = "\0value";

/// About how many bytes rows take in memory: what each value and row is
/// itself, and what the values hold beside.
pub fn weight(rows: &[Vec<Value>]) -> u64 {
    fn beside(value: &Value) -> usize {
        match value {
            Value::Text(text) => text.len(),
            Value::Bytes(bytes) => bytes.len(),
            Value::List(items) => items.iter().map(of).sum(),
            // Its parts are values of its own kind, each several times
            // the bytes that write it.
            Value::Json(json) => json.to_string().len() * 8,
            _ => 0,
        }
    }
    fn of(value: &Value) -> usize {
        std::mem::size_of::<Value>() + beside(value)
    }
    rows.iter().map(|row| std::mem::size_of::<Vec<Value>>() + row.iter().map(of).sum::<usize>()).sum::<usize>() as u64
}

/// A given table, ready to be looked up in.
pub struct Given {
    table: Table,
    keys: Vec<Vec<Value>>,
    rows: Vec<Row>,
    /// Where each key is, by the bytes that are equal exactly when the
    /// keys are, among keys of these kinds.
    places: HashMap<Vec<u8>, usize>,
    /// The kind of value each column of the key holds: `None` where it
    /// holds several.
    kinds: Vec<Option<std::mem::Discriminant<Value>>>,
}

fn invalid(message: &str) -> Error {
    Error::Db(database_protocol::error::DbError::invalid(message))
}

impl Given {
    /// A table of these rows, whose first `keys` columns are its key.
    pub fn new(name: &str, keys: usize, rows: Vec<Vec<Value>>) -> Result<Given> {
        let width = rows.first().map_or(keys, Vec::len);
        if !name.starts_with(GIVEN) || keys == 0 || width < keys || width > keys + 1 || rows.iter().any(|row| row.len() != width) {
            return Err(invalid("a given table has a name that no table can have, a key, and rows of one length"));
        }
        // The type a column is declared with is asked for by nothing:
        // each stored value says its own.
        let columns: Vec<String> = (0..keys).map(key_column).chain([VALUE.to_string()]).collect();
        let cols: Vec<Column> = columns.iter().map(|name| Column { def: ColumnDef::new(name, Type::Json), fill: Value::Null, dropped: false }).collect();
        let meta = TableMeta {
            id: 0,
            name: name.to_string(),
            cols,
            by_name: columns.into_iter().enumerate().map(|(i, name)| (name, i)).collect(),
            pk: (0..keys).collect(),
            indexes: Vec::new(),
            foreign_keys: Vec::new(),
            checks: Vec::new(),
            volatile: true,
            pk_parts: Default::default(),
        };
        let mut given = Given { table: Table::empty(meta), keys: Vec::with_capacity(rows.len()), rows: Vec::with_capacity(rows.len()), places: HashMap::with_capacity(rows.len()), kinds: Vec::new() };
        given.kinds = (0..keys)
            .map(|i| {
                let mut kinds = rows.iter().map(|row| std::mem::discriminant(&row[i]));
                let first = kinds.next()?;
                kinds.all(|kind| kind == first).then_some(first)
            })
            .collect();
        for (at, mut row) in rows.into_iter().enumerate() {
            given.rows.push(Row::from_values(&row));
            row.truncate(keys);
            given.places.insert(row_key(&row), at);
            given.keys.push(row);
        }
        Ok(given)
    }

    pub(crate) fn table(&self) -> &Table {
        &self.table
    }

    /// The row whose key equals these values, as a filter compares
    /// them: a NULL equals nothing.
    fn find(&self, key: &[Value]) -> Result<Option<usize>> {
        if self.keys.is_empty() || key.iter().any(Value::is_null) {
            return Ok(None);
        }
        // Of the kinds the key's columns hold, equal values have equal
        // bytes. Values of other kinds may be equal and have others (a
        // text and the date it says), so then each key is compared.
        if key.iter().zip(&self.kinds).all(|(value, kind)| Some(std::mem::discriminant(value)) == *kind && !matches!(value, Value::Json(_) | Value::List(_))) {
            return Ok(self.places.get(&row_key(key)).copied());
        }
        let mut found = None;
        for (at, held) in self.keys.iter().enumerate() {
            let mut equal = true;
            for (held, value) in held.iter().zip(key) {
                equal &= eval::compare(held, value)? == Some(std::cmp::Ordering::Equal);
                if !equal {
                    break;
                }
            }
            if equal && found.replace(at).is_some() {
                return Err(invalid("a value compared with keys of another type equals several of them: convert it to the type of the key"));
            }
        }
        Ok(found)
    }

    /// The row a query of this table names by its key, if there is one.
    pub(crate) fn row(&self, ctx: &Ctx, q: &Query, outer: &Scope) -> Result<Option<&Row>> {
        let by_key = match &q.access {
            Access::Primary { ranges, .. } => match &ranges[..] {
                [range] => match (&range.lower, &range.upper) {
                    (Bound::Included(lower), Bound::Included(upper)) if lower == upper && lower.len() == self.kinds.len() => Some(lower),
                    _ => None,
                },
                _ => None,
            },
            _ => None,
        };
        let by_key = by_key.ok_or_else(|| invalid("a given table is read by its whole key"))?;
        let key = by_key.iter().map(|e| eval(ctx, outer, e)).collect::<Result<Vec<_>>>()?;
        Ok(self.find(&key)?.map(|at| &self.rows[at]))
    }
}

impl<'a> Ctx<'a> {
    /// The given table of this name, for a statement that brought one.
    pub(crate) fn given(&self, name: &str) -> Option<&'a Given> {
        if !name.starts_with(GIVEN) {
            return None;
        }
        self.given.iter().find(|given| given.table.name == name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use database_protocol::decimal::Decimal;

    fn given(rows: Vec<Vec<Value>>) -> Given {
        Given::new("\0given 0", 1, rows).unwrap()
    }

    #[test]
    fn a_key_is_found_where_a_comparison_would_say_it_is_equal() {
        let numbers = given((0..100).map(|n| vec![Value::Int(n), Value::Int(n * 2)]).collect());
        assert_eq!(numbers.find(&[Value::Int(7)]).unwrap(), Some(7));
        assert_eq!(numbers.find(&[Value::Int(100)]).unwrap(), None);
        assert_eq!(numbers.find(&[Value::Null]).unwrap(), None);
        // Of another type, and equal all the same.
        assert_eq!(numbers.find(&[Value::Float(7.0)]).unwrap(), Some(7));
        assert_eq!(numbers.find(&[Value::Float(7.5)]).unwrap(), None);
        assert_eq!(numbers.find(&[Value::Decimal(Decimal::from(9))]).unwrap(), Some(9));
        assert!(numbers.find(&[Value::Text("7".into())]).is_err(), "a comparison of text with a number is an error");
        let halves = given(vec![vec![Value::Decimal("0.5".parse().unwrap())], vec![Value::Decimal("1.5".parse().unwrap())]]);
        assert_eq!(halves.find(&[Value::Float(1.5)]).unwrap(), Some(1));
        let days = given(vec![vec![Value::Date(0)], vec![Value::Date(1)]]);
        assert_eq!(days.find(&[Value::Text("1970-01-02".into())]).unwrap(), Some(1));
        // A NULL among the keys equals nothing, and hides no other.
        let some = given(vec![vec![Value::Null], vec![Value::Int(3)]]);
        assert_eq!(some.find(&[Value::Null]).unwrap(), None);
        assert_eq!(some.find(&[Value::Int(3)]).unwrap(), Some(1));
    }

    #[test]
    fn a_given_table_is_one_no_database_has() {
        assert!(crate::catalog::check_name("table", "\0given 0").is_err());
        assert!(Given::new("orders", 1, vec![]).is_err());
        assert!(Given::new("\0given 0", 0, vec![]).is_err());
        assert!(Given::new("\0given 0", 1, vec![vec![Value::Int(1)], vec![]]).is_err());
        assert_eq!(given(vec![]).find(&[Value::Int(1)]).unwrap(), None);
    }
}
