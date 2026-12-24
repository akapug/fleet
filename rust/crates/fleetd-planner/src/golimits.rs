//! Rides `vendorread::Pass` on a slow clock (`golimits.poll_s`, default 6 h): writes
//! `<state>/.state/opencode-go-limits.json` at most once per `golimits.poll_s`, records model
//! arrivals/departures and limit drops/rises, and reads a record older than `2 * golimits.poll_s`
//! as UNKNOWN naming its age rather than a stale number.

use crate::settings::Settings;
use crate::vendorread::{Opener, Request};
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

pub const GO_MODELS: &str = "https://opencode.ai/inference/go/v1/models";
pub const RECORD_V: u64 = 1;
pub const RECORD_NAME: &str = "opencode-go-limits.json";
pub const PLANS: [&str; 3] = ["go", "go-plus", "go-teams"];
pub const DEFAULT_POLL_S: f64 = 21_600.0;

pub fn record_path(root: &Path) -> PathBuf {
    root.join(".state").join(RECORD_NAME)
}

/// Configured `golimits.poll_s` in seconds (default 21600, bounds 300..=604800).
pub fn poll_s(s: &Settings) -> f64 {
    s.number("golimits.poll_s")
        .filter(|v| v.is_finite())
        .unwrap_or(DEFAULT_POLL_S)
        .clamp(300.0, 604_800.0)
}

fn num_val(v: Option<&Value>) -> Value {
    match v.and_then(Value::as_f64).filter(|n| n.is_finite()) {
        Some(n) => json!(n),
        None => Value::Null,
    }
}

/// Fetch the public OpenCode Go models list with NO credential and empty `User-Agent`.
pub fn fetch(opener: &dyn Opener, timeout_s: f64) -> Result<Value, String> {
    let req = Request {
        url: GO_MODELS,
        headers: vec![
            ("User-Agent", String::new()),
            ("Accept", "application/json".to_owned()),
        ],
        timeout_s: timeout_s.max(1.0),
    };
    let (status, body) = opener
        .get(&req)
        .map_err(|e| format!("the models list did not read: {}", &e[..e.len().min(160)]))?;
    if !(200..300).contains(&status) {
        return Err(format!("the models list did not read: HTTP {status}"));
    }
    let text = String::from_utf8_lossy(&body);
    let doc: Value = serde_json::from_str(&text)
        .map_err(|e| format!("the models list is not JSON: {e}"))?;
    if !doc.get("data").is_some_and(Value::is_array) {
        return Err("the models list carries no data array".to_owned());
    }
    Ok(doc)
}

pub fn parse(doc: &Value, at: f64) -> Value {
    let mut models = Map::new();
    for row in doc.get("data").and_then(Value::as_array).into_iter().flatten() {
        let Some(id) = row.get("id").and_then(Value::as_str) else { continue };
        let usage = row.get("go").and_then(|g| g.get("monthly_usage")).and_then(Value::as_object);
        let mut monthly = Map::new();
        if let Some(u) = usage {
            for plan in PLANS {
                if let Some(v) = u.get(plan).and_then(Value::as_i64) {
                    monthly.insert(plan.to_owned(), json!(v));
                }
            }
        }
        let text = row.get("cost").and_then(|c| c.get("text"));
        let price_in = text.and_then(|t| t.get("input"));
        let price_out = text.and_then(|t| t.get("output"));
        let cache = price_in.and_then(|i| i.get("cache"));
        let multipliers = text
            .and_then(|t| t.get("multipliers"))
            .and_then(Value::as_array)
            .map_or(0, Vec::len);
        models.insert(
            id.to_owned(),
            json!({
                "family": row.get("family").cloned().unwrap_or(Value::Null),
                "monthly": monthly,
                "price_in": num_val(price_in.and_then(|i| i.get("price"))),
                "price_out": num_val(price_out.and_then(|o| o.get("price"))),
                "cache_read": num_val(cache.and_then(|c| c.get("read"))),
                "multipliers": multipliers,
            }),
        );
    }
    json!({
        "v": RECORD_V,
        "at": at,
        "source": GO_MODELS,
        "plans": PLANS,
        "models": models,
        "changes": [],
    })
}

pub fn changes(before: Option<&Value>, after: &Value) -> Vec<Value> {
    let empty = Map::new();
    let was = before.and_then(|b| b.get("models")).and_then(Value::as_object).unwrap_or(&empty);
    let now = after.get("models").and_then(Value::as_object).unwrap_or(&empty);
    let was_keys: BTreeSet<&str> = was.keys().map(String::as_str).collect();
    let now_keys: BTreeSet<&str> = now.keys().map(String::as_str).collect();
    let mut out = Vec::new();
    for m in was_keys.difference(&now_keys) {
        out.push(json!({"kind": "left", "model": *m}));
    }
    for m in now_keys.difference(&was_keys) {
        out.push(json!({"kind": "arrived", "model": *m}));
    }
    for m in was_keys.intersection(&now_keys) {
        let old_m = was[*m].get("monthly").and_then(Value::as_object);
        let new_m = now[*m].get("monthly").and_then(Value::as_object);
        let (Some(old_m), Some(new_m)) = (old_m, new_m) else { continue };
        for plan in PLANS {
            let (Some(o), Some(n)) = (old_m.get(plan).and_then(Value::as_i64), new_m.get(plan).and_then(Value::as_i64)) else {
                continue;
            };
            if n < o {
                out.push(json!({"kind": "dropped", "model": *m, "plan": plan, "was": o, "now": n}));
            } else if n > o {
                out.push(json!({"kind": "rose", "model": *m, "plan": plan, "was": o, "now": n}));
            }
        }
    }
    out
}

/// Read the held record at `now`. A record older than `2 * golimits.poll_s` returns `(Some(rec), Some(why))`
/// naming its age and the twice-poll bound so readers show UNKNOWN rather than a stale number.
pub fn read(root: &Path, s: &Settings, now: f64) -> (Option<Value>, Option<String>) {
    let path = record_path(root);
    let bytes = match fleetd_infra::filecache::read_bounded(&path, 4 << 20) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return (None, Some(format!("no opencode-go limits read yet ({RECORD_NAME})")));
        }
        Err(e) => return (None, Some(format!("the opencode-go limits record did not read: {e}"))),
    };
    let mut rec: Value = match serde_json::from_slice(&bytes) {
        Ok(v) => v,
        Err(e) => return (None, Some(format!("the opencode-go limits record did not read: {e}"))),
    };
    let valid = rec.get("v").and_then(Value::as_u64) == Some(RECORD_V)
        && rec.get("models").is_some_and(Value::is_object);
    if !valid {
        return (None, Some("the opencode-go limits record is not one this reader wrote".to_owned()));
    }
    let Some(at) = rec.get("at").and_then(Value::as_f64).filter(|n| n.is_finite()) else {
        return (None, Some("the opencode-go limits record is undated".to_owned()));
    };
    let age = (now - at).max(0.0);
    let age_rounded = age.round() as i64;
    if let Some(obj) = rec.as_object_mut() {
        obj.insert("age_s".to_owned(), json!(age_rounded));
    }
    let limit = 2.0 * poll_s(s);
    if age > limit {
        return (
            Some(rec),
            Some(format!(
                "the last opencode-go limits read is {:.0}s old (twice golimits.poll_s {:.0}s)",
                age, limit
            )),
        );
    }
    (Some(rec), None)
}

/// Each model's published monthly limit for `plan` from the held record (`goallowance.read_board` reads the `go` plan),
/// skipping models whose row carries none.
pub fn monthly_limits(rec: Option<&Value>, plan: &str) -> std::collections::BTreeMap<String, f64> {
    rec.and_then(|r| r.get("models")).and_then(Value::as_object).into_iter().flatten()
        .filter_map(|(model, got)| {
            let limit = got.get("monthly")?.get(plan)?.as_f64().filter(|n| n.is_finite());
            Some((model.clone(), limit?))
        })
        .collect()
}

/// Slow-clock tick: skips fetching while the held record's age is under `golimits.poll_s`.
/// A fetch failure preserves the held record untouched and returns the reason.
pub fn tick(
    root: &Path,
    s: &Settings,
    now: f64,
    opener: &dyn Opener,
) -> (Option<Value>, Vec<Value>, Option<String>) {
    let (held, _why) = read(root, s, now);
    let interval = poll_s(s);
    if let Some(ref rec) = held {
        if let Some(age_s) = rec.get("age_s").and_then(Value::as_f64) {
            if age_s < interval {
                return (held, Vec::new(), None);
            }
        }
    }
    let timeout_s = s.number("vendorread.timeout_s").filter(|v| v.is_finite() && *v > 0.0).unwrap_or(20.0);
    let doc = match fetch(opener, timeout_s) {
        Ok(d) => d,
        Err(why) => return (held, Vec::new(), Some(why)),
    };
    let mut rec = parse(&doc, now);
    let found = changes(held.as_ref(), &rec);
    let stamped: Vec<Value> = found
        .iter()
        .cloned()
        .map(|mut c| {
            if let Some(obj) = c.as_object_mut() {
                obj.insert("at".to_owned(), json!(now));
            }
            c
        })
        .collect();
    if let Some(obj) = rec.as_object_mut() {
        obj.insert("changes".to_owned(), Value::Array(stamped));
    }
    let path = record_path(root);
    if let Some(parent) = path.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            return (held, Vec::new(), Some(format!("create state dir: {e}")));
        }
    }
    let encoded = serde_json::to_vec(&rec).unwrap_or_default();
    if let Err(e) = fleetd_infra::fs::replace_atomic(
        &path,
        &encoded,
        fleetd_infra::fs::ReplaceOptions { mode: 0o600 },
    ) {
        return (held, Vec::new(), Some(format!("write {RECORD_NAME}: {e}")));
    }
    (Some(rec), found, None)
}

pub fn lines(rec: Option<&Value>, why: Option<&str>) -> Vec<String> {
    let Some(rec) = rec else {
        return vec![format!("  opencode-go model limits: UNKNOWN ({})", why.unwrap_or("not read"))];
    };
    let age = rec.get("age_s").and_then(Value::as_i64).map_or_else(|| "?".to_owned(), |n| n.to_string());
    let head = format!("  opencode-go model limits (monthly per plan, read {age}s ago):");
    if let Some(w) = why {
        return vec![head, format!("    UNKNOWN: {w}")];
    }
    let mut out = vec![head];
    if let Some(models) = rec.get("models").and_then(Value::as_object) {
        for (model, got) in models {
            let Some(monthly) = got.get("monthly").and_then(Value::as_object) else { continue };
            let pairs: Vec<String> = PLANS
                .iter()
                .filter_map(|p| monthly.get(*p).and_then(Value::as_i64).map(|v| format!("{p} {v}")))
                .collect();
            if !pairs.is_empty() {
                out.push(format!("    {model:<28} {}", pairs.join(", ")));
            }
        }
    }
    for change in rec.get("changes").and_then(Value::as_array).into_iter().flatten() {
        match change.get("kind").and_then(Value::as_str) {
            Some("dropped") => out.push(format!(
                "    CHANGED: {} {} limit dropped {} -> {} (row the lead)",
                change["model"].as_str().unwrap_or("?"),
                change["plan"].as_str().unwrap_or("?"),
                change["was"],
                change["now"],
            )),
            Some("left") => out.push(format!(
                "    CHANGED: {} left the list (row the lead)",
                change["model"].as_str().unwrap_or("?"),
            )),
            _ => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    fn tmp_root(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let p = std::env::temp_dir().join(format!("g5-golimits-{tag}-{}-{nanos}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    fn settings_with_poll(root: &Path, poll: i64) -> Settings {
        std::fs::write(root.join("settings.json"), json!({"golimits.poll_s": poll}).to_string()).unwrap();
        Settings::load(root).unwrap()
    }

    #[test]
    fn golimits_poll_s_controls_slow_clock_and_stale_threshold() {
        let root = tmp_root("poll");
        let s = settings_with_poll(&root, 600);
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = Arc::clone(&calls);
        let opener = move |req: &Request<'_>| -> Result<(u16, Vec<u8>), String> {
            assert_eq!(req.url, GO_MODELS);
            assert!(req.headers.iter().all(|(k, _)| !k.eq_ignore_ascii_case("Authorization")));
            let n = calls_ref.fetch_add(1, Ordering::SeqCst);
            let limit = if n == 0 { 500 } else { 400 };
            Ok((
                200,
                json!({"data": [{"id": "glm-5.3", "family": "glm", "go": {"monthly_usage": {"go": limit}}}]}).to_string().into_bytes(),
            ))
        };

        // 1. First tick fetches and writes the record (models appear as arrived against empty prior).
        let t0 = 1_700_000_000.0;
        let (rec, ch, why) = tick(&root, &s, t0, &opener);
        assert!(why.is_none() && rec.is_some() && ch.len() == 1 && ch[0]["kind"] == "arrived", "ch={ch:?} why={why:?}");
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // 2. Within golimits.poll_s (600s), a second tick skips fetching.
        let (_, _, why2) = tick(&root, &s, t0 + 300.0, &opener);
        assert!(why2.is_none());
        assert_eq!(calls.load(Ordering::SeqCst), 1, "must not re-fetch inside golimits.poll_s");

        // 3. Past golimits.poll_s (600s), tick fetches again and detects the dropped limit.
        let (_, ch3, why3) = tick(&root, &s, t0 + 601.0, &opener);
        assert!(why3.is_none());
        assert_eq!(calls.load(Ordering::SeqCst), 2, "must re-fetch once golimits.poll_s elapsed");
        assert_eq!(ch3.len(), 1);
        assert_eq!(ch3[0]["kind"], "dropped");

        // 4. Read inside 2 * poll_s (1200s) is fresh; past 2 * poll_s reads UNKNOWN naming age.
        let (fresh, fresh_why) = read(&root, &s, t0 + 601.0 + 1199.0);
        assert!(fresh.is_some() && fresh_why.is_none());
        let (stale, stale_why) = read(&root, &s, t0 + 601.0 + 1201.0);
        assert!(stale.is_some());
        let w = stale_why.expect("record past 2 * golimits.poll_s must read UNKNOWN");
        assert!(w.contains("twice golimits.poll_s 1200s"), "{w}");
        let rendered = lines(stale.as_ref(), Some(&w));
        assert!(rendered.iter().any(|l| l.contains("UNKNOWN")), "{rendered:?}");

        let _ = std::fs::remove_dir_all(&root);
    }
}
