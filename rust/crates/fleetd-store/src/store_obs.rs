//! Shared helpers for the gen3 store-observability ports (`noise`, `whispers`,
//! `coverage`, `backup`): `os.path.expanduser`, the account home lookup, and the
//! Python `repr` spellings the reports print. JSON output goes through
//! `fleetd_infra::pyjson::dumps_value` / `fleetd_infra::json::encode_compact_sorted`
//! (the base crate owns JSON emission; its `ensure_ascii` escapes non-ASCII where
//! gen3's `ensure_ascii=False` kept it raw — a byte-level, JSON-equivalent divergence).

use serde_json::Value;
pub(crate) use fleetd_infra::text::repr as py_repr_str;
use std::path::{Path, PathBuf};

/// Python `repr(float)` for the values these reports print (`2.0`, `1.5`, `0.04`).
pub(crate) fn float_repr(f: f64) -> String {
    fleetd_infra::pyjson::float_repr(f)
}

/// `repr(value)` for the JSON scalars gen3's `%r` slots carry (strings quoted, the rest plain).
pub(crate) fn py_repr_value(v: &Value) -> String {
    match v {
        Value::String(s) => py_repr_str(s),
        Value::Null => "None".to_string(),
        Value::Bool(b) => {
            if *b { "True" } else { "False" }.to_string()
        }
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

/// `os.path.expanduser`: a leading `~` or `~/` becomes the account home (`$HOME`, else passwd).
pub(crate) fn expanduser(path: &str) -> String {
    if path == "~" {
        return home_dir().unwrap_or_else(|| path.to_string());
    }
    if let Some(rest) = path.strip_prefix("~/") {
        return match home_dir() {
            Some(home) => format!("{}/{}", home.trim_end_matches('/'), rest),
            None => path.to_string(),
        };
    }
    path.to_string()
}

/// The account home: `$HOME` when set and non-empty, else the passwd entry for this uid.
pub(crate) fn home_dir() -> Option<String> {
    std::env::var_os("HOME")
        .map(|h| h.to_string_lossy().into_owned())
        .filter(|h| !h.is_empty())
        .or_else(|| {
            // The crate's safe effective-uid wrapper (gen3's getpwuid(getuid()); identical
            // unless this process itself runs setuid).
            let uid = fleetd_infra::peer::effective_uid();
            fleetd_infra::account::home(fleetd_infra::account::Account::Uid(uid))
                .ok()
                .flatten()
                .map(|h| h.to_string_lossy().into_owned())
        })
}

/// `<fleet home>` from a `<fleet home>/_global` state root (its parent), or the root itself
/// when it does not end in `_global` — the `{fleet}` placeholder's read in gen3 `home.py`.
pub(crate) fn fleet_home(state_root: &Path) -> PathBuf {
    if state_root.file_name().and_then(|n| n.to_str()) == Some("_global") {
        state_root.parent().unwrap_or(state_root).to_path_buf()
    } else {
        state_root.to_path_buf()
    }
}

/// Python `round(x, digits)` — banker's rounding on the exact .5 tie at that scale.
pub(crate) fn py_round(x: f64, digits: i32) -> f64 {
    let scale = 10f64.powi(digits);
    let scaled = x * scale;
    let floor = scaled.floor();
    let frac = scaled - floor;
    let rounded = if (frac - 0.5).abs() < f64::EPSILON {
        if (floor as i64) % 2 == 0 { floor } else { floor + 1.0 }
    } else {
        scaled.round()
    };
    rounded / scale
}

/// Python `%g` formatting (6 fractional digits, trailing zeros stripped, integer when exact).
pub(crate) fn py_g(f: f64) -> String {
    if f == f.trunc() && f.abs() < 1e16 {
        return format!("{}", f as i64);
    }
    let s = format!("{f:.6}");
    s.trim_end_matches('0').trim_end_matches('.').to_string()
}
