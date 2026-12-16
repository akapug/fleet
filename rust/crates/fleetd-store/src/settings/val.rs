//! Python-faithful JSON value helpers over `fleetd_infra::pyjson::PyJson`.
//! Keeps insertion order, exact integer strings, Python `repr()`, and `float_repr`
//! without hand-rolling any JSON parser or emitter outside `fleetd-infra`.

pub use fleetd_infra::pyjson::PyJson as Value;
use fleetd_infra::pyjson;
use fleetd_infra::text::repr;
use serde_json::{Map as SerdeMap, Number as SerdeNumber, Value as SerdeValue};

pub fn map(pairs: Vec<(&str, Value)>) -> Value {
    Value::Object(pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}

pub fn loads_strict(text: &str) -> Result<Value, String> {
    pyjson::loads(text).ok_or_else(|| "invalid JSON".to_string())
}

pub fn dumps_compact(v: &Value) -> String {
    pyjson::dumps(v)
}

pub fn dumps_pretty(v: &Value) -> String {
    let sv = to_serde(v);
    serde_json::to_string_pretty(&sv).unwrap_or_else(|_| pyjson::dumps(v))
}

pub fn from_serde(v: &SerdeValue) -> Value {
    Value::from(v)
}

pub fn to_serde(v: &Value) -> SerdeValue {
    match v {
        Value::Null => SerdeValue::Null,
        Value::Bool(b) => SerdeValue::Bool(*b),
        Value::Int(s) => {
            if let Ok(n) = s.parse::<i64>() {
                SerdeValue::Number(SerdeNumber::from(n))
            } else if let Ok(n) = s.parse::<u64>() {
                SerdeValue::Number(SerdeNumber::from(n))
            } else if let Ok(f) = s.parse::<f64>() {
                SerdeNumber::from_f64(f)
                    .map(SerdeValue::Number)
                    .unwrap_or(SerdeValue::Null)
            } else {
                SerdeValue::Null
            }
        }
        Value::Float(f) => SerdeNumber::from_f64(*f)
            .map(SerdeValue::Number)
            .unwrap_or(SerdeValue::Null),
        Value::Str(s) => SerdeValue::String(s.clone()),
        Value::Array(items) => SerdeValue::Array(items.iter().map(to_serde).collect()),
        Value::Object(pairs) => {
            let mut m = SerdeMap::new();
            for (k, val) in pairs {
                m.insert(k.clone(), to_serde(val));
            }
            SerdeValue::Object(m)
        }
    }
}

pub fn as_bool(v: &Value) -> Option<bool> {
    match v {
        Value::Bool(b) => Some(*b),
        _ => None,
    }
}

pub fn as_i64(v: &Value) -> Option<i64> {
    match v {
        Value::Int(s) => s.parse::<i64>().ok(),
        _ => None,
    }
}

pub fn as_f64(v: &Value) -> Option<f64> {
    match v {
        Value::Float(f) if f.is_finite() => Some(*f),
        Value::Int(s) => s.parse::<f64>().ok().filter(|f| f.is_finite()),
        _ => None,
    }
}

pub fn is_exact_int(v: &Value) -> bool {
    matches!(v, Value::Int(_))
}

pub fn is_finite_number(v: &Value) -> bool {
    match v {
        Value::Int(_) => true,
        Value::Float(f) => f.is_finite(),
        _ => false,
    }
}

pub fn as_list(v: &Value) -> Option<&[Value]> {
    match v {
        Value::Array(xs) => Some(xs),
        _ => None,
    }
}

pub fn as_map(v: &Value) -> Option<&[(String, Value)]> {
    match v {
        Value::Object(pairs) => Some(pairs),
        _ => None,
    }
}

/// Python `==` over JSON values (with `True != 1` where callers need strict type checks,
/// or Python's numeric equivalence for Int/Float).
pub fn py_eq(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Null, Value::Null) => true,
        (Value::Bool(x), Value::Bool(y)) => x == y,
        (Value::Int(x), Value::Int(y)) => x == y,
        (Value::Float(x), Value::Float(y)) => x == y,
        (Value::Int(x), Value::Float(y)) | (Value::Float(y), Value::Int(x)) => {
            x.parse::<f64>().ok().is_some_and(|xf| xf == *y)
        }
        (Value::Str(x), Value::Str(y)) => x == y,
        (Value::Array(x), Value::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y.iter()).all(|(u, v)| py_eq(u, v))
        }
        (Value::Object(x), Value::Object(y)) => {
            if x.len() != y.len() {
                return false;
            }
            x.iter().all(|(k, xv)| {
                y.iter()
                    .find(|(yk, _)| yk == k)
                    .is_some_and(|(_, yv)| py_eq(xv, yv))
            })
        }
        _ => false,
    }
}

/// Python `repr()` over JSON values, matching CPython's formatting for CLI output and error messages.
pub fn repr_py(v: &Value) -> String {
    match v {
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::Int(s) => s.clone(),
        Value::Float(f) => pyjson::float_repr(*f),
        Value::Str(s) => repr(s),
        Value::Array(items) => {
            let inner: Vec<String> = items.iter().map(repr_py).collect();
            format!("[{}]", inner.join(", "))
        }
        Value::Object(pairs) => {
            let inner: Vec<String> = pairs
                .iter()
                .map(|(k, val)| format!("{}: {}", repr(k), repr_py(val)))
                .collect();
            format!("{{{}}}", inner.join(", "))
        }
    }
}

/// Python's `type(v).__name__` for a JSON value as `json.loads` holds it.
pub fn type_name_py(v: &Value) -> &'static str {
    match v {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Int(_) => "int",
        Value::Float(_) => "float",
        Value::Str(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}

pub fn str_py(v: &Value) -> String {
    match v {
        Value::Str(s) => s.clone(),
        other => repr_py(other),
    }
}

pub fn map_remove(pairs: &mut Vec<(String, Value)>, key: &str) -> Option<Value> {
    pairs
        .iter()
        .position(|(k, _)| k == key)
        .map(|pos| pairs.remove(pos).1)
}
