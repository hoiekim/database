//! Conversions between this crate's [`Json`] and `serde_json::Value`, for an
//! application that keeps its JSON in `serde_json`: a value of either kind
//! can be written to a column, and a JSON column read as either. Each
//! conversion walks the value once. A `serde_json` object holds its keys
//! in its own order (sorted, unless `serde_json`'s `preserve_order` feature
//! is on), so that is the order a value read as one comes back in. Where
//! some crate turns on `serde_json`'s `arbitrary_precision` feature, an
//! integer outside `i64` and `u64` becomes the nearest `f64` on the way
//! in, and a number too large for an `f64` becomes `null`.

use crate::error::DbResult;
use crate::json::{Json, Map, Number};
use crate::value::{FromValue, Value};

impl From<serde_json::Value> for Json {
    fn from(v: serde_json::Value) -> Json {
        match v {
            serde_json::Value::Null => Json::Null,
            serde_json::Value::Bool(b) => Json::Bool(b),
            serde_json::Value::Number(n) => {
                if let Some(u) = n.as_u64() {
                    Json::Number(Number::from(u))
                } else if let Some(i) = n.as_i64() {
                    Json::Number(Number::from(i))
                } else {
                    n.as_f64().and_then(Number::from_f64).map_or(Json::Null, Json::Number)
                }
            }
            serde_json::Value::String(s) => Json::String(s),
            serde_json::Value::Array(items) => Json::Array(items.into_iter().map(Json::from).collect()),
            serde_json::Value::Object(entries) => {
                let mut map = Map::with_capacity(entries.len());
                for (key, value) in entries {
                    map.insert(key, Json::from(value));
                }
                Json::Object(map)
            }
        }
    }
}

impl From<Json> for serde_json::Value {
    fn from(v: Json) -> serde_json::Value {
        match v {
            Json::Null => serde_json::Value::Null,
            Json::Bool(b) => serde_json::Value::Bool(b),
            Json::Number(n) => serde_json::Value::Number(if let Some(u) = n.as_u64() {
                u.into()
            } else if let Some(i) = n.as_i64() {
                i.into()
            } else {
                // A `Number` that is not an integer is a finite float.
                serde_json::Number::from_f64(n.as_f64().unwrap_or_default()).unwrap_or_else(|| 0.into())
            }),
            Json::String(s) => serde_json::Value::String(s),
            Json::Array(items) => serde_json::Value::Array(items.into_iter().map(serde_json::Value::from).collect()),
            Json::Object(map) => serde_json::Value::Object(map.into_iter().map(|(k, v)| (k, serde_json::Value::from(v))).collect()),
        }
    }
}

impl From<serde_json::Value> for Value {
    fn from(v: serde_json::Value) -> Value {
        Value::Json(v.into())
    }
}

impl FromValue for serde_json::Value {
    fn from_value(v: Value) -> DbResult<Self> {
        Json::from_value(v).map(serde_json::Value::from)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::value::store_json;

    fn sample() -> serde_json::Value {
        serde_json::json!({
            "zz": 1,
            "a": [true, null, {"k": "ünïcödé \"quoted\"\n"}],
            "big": u64::MAX,
            "low": i64::MIN,
            "neg": -7,
            "f": 0.1,
            "tiny": 5e-324,
            "e": 1e300,
            "nested": {"y": [], "x": {}}
        })
    }

    #[test]
    fn a_value_goes_through_and_back_unchanged() {
        let sv = sample();
        let json = Json::from(sv.clone());
        assert_eq!(json.to_string(), serde_json::to_string(&sv).unwrap());
        assert_eq!(serde_json::Value::from(json), sv);
    }

    #[test]
    fn numbers_keep_their_kind() {
        let json = Json::from(sample());
        assert!(json["big"].is_u64() && json["big"].as_u64() == Some(u64::MAX));
        assert_eq!(json["low"].as_i64(), Some(i64::MIN));
        assert_eq!(json["neg"].as_i64(), Some(-7));
        assert!(json["f"].is_f64() && json["f"].as_f64() == Some(0.1));
        assert!(json["zz"].is_u64());
    }

    #[test]
    fn a_column_takes_and_gives_either_kind() {
        let sv = sample();
        let value = Value::from(sv.clone());
        let mut stored = match value.clone() {
            Value::Json(j) => j,
            other => panic!("{other:?}"),
        };
        store_json(&mut stored).unwrap();
        let back = serde_json::Value::from_value(Value::Json(stored)).unwrap();
        // Stored, the keys are in stored order; the values are the same.
        assert_eq!(back, sv);
        assert_eq!(Option::<serde_json::Value>::from_value(Value::Null).unwrap(), None);
        assert!(serde_json::Value::from_value(Value::from("text")).is_err());
        // As a query takes it.
        let _ = crate::expr::Expr::from(sv);
    }
}
