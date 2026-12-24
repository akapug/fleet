
use crate::http::HttpRequest;
use fleetd_infra::time::{civil_from_days, UtcTimestamp, Zone};
use serde_json::{json, Map, Value};
use std::path::Path;
use std::time::Duration;

/// Is this request a person opening a page? A browser asks for a page as `text/html`; the page's own refresh, streams and
/// JSON reads ask as `fetch` does (`*/*`), a reload says `max-age=0`, a prefetch names its purpose, and a walk names itself.
pub(crate) fn is_open(request: &HttpRequest) -> bool {
    request.method == "GET"
        && request.header("accept").is_some_and(|a| a.contains("text/html"))
        && !request.header("cache-control").is_some_and(|c| c.contains("max-age=0"))
        && ["purpose", "sec-purpose", crate::http::WALK_HEADER].iter().all(|h| request.header(h).is_none())
}

fn day_on(at: i64, zone: &Zone) -> i64 { (at + zone.offset_at(at)).div_euclid(86_400) }

fn day_name(day: i64) -> String {
    let (y, m, d) = civil_from_days(day);
    format!("{y:04}-{m:02}-{d:02}")
}

/// The counts as held; an absent file is no opens yet, and one that does not read is never written over.
fn held(path: &Path) -> Result<Map<String, Value>, String> {
    match fleetd_infra::fs::read_regular(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| format!("{} does not read: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Map::new()),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

/// Count one open of `page` at `at`, and drop the days past `keep`.
pub(crate) fn note(path: &Path, page: &str, phone: bool, at: i64, zone: &Zone, keep: u64) -> Result<(), String> {
    let lock = path.with_extension("json.lock");
    let _held = crate::owner_writes::lock_path_wait(&lock, Duration::from_millis(200))?;
    let mut doc = held(path)?;
    doc.entry("since").or_insert_with(|| json!(at));
    let today = day_on(at, zone);
    let oldest = day_name(today - i64::try_from(keep).unwrap_or(0) + 1);
    let pages = doc.entry("pages").or_insert_with(|| json!({}));
    let pages = pages.as_object_mut().ok_or("pages is not an object")?;
    let row = pages.entry(page).or_insert_with(|| json!({"days": {}}));
    row["last"] = json!(at);
    let day = &mut row["days"][day_name(today)][if phone { "phone" } else { "wide" }];
    *day = json!(day.as_u64().unwrap_or(0) + 1);
    for row in pages.values_mut() {
        if let Some(days) = row["days"].as_object_mut() { days.retain(|d, _| *d >= oldest); }
    }
    crate::owner_writes::write_json_raw(path, &Value::Object(doc), 0o600)
}

/// The reading: each opened page's opens in the last 7 days (and how many of them on a phone) with its last open, then
/// the menu's pages nobody opened in those days.
pub(crate) fn read(path: &Path, at: i64, zone: &Zone) -> Result<Value, String> {
    let doc = held(path)?;
    let week = day_name(day_on(at, zone) - 6);
    let when = |t: i64| {
        let clock = UtcTimestamp::from_unix_parts(t, 0).map_or_else(String::new, |ts| crate::render::local_clock_12h(ts, zone));
        format!("{} {clock}", day_name(day_on(t, zone)))
    };
    let mut lines = Vec::new();
    let mut opened = std::collections::BTreeSet::new();
    let mut rows: Vec<(u64, u64, &str, i64)> = Vec::new();
    for (page, row) in doc.get("pages").and_then(Value::as_object).into_iter().flatten() {
        let (mut all, mut phone) = (0, 0);
        for (_, day) in row["days"].as_object().into_iter().flatten().filter(|(d, _)| **d >= week) {
            let on_phone = day["phone"].as_u64().unwrap_or(0);
            phone += on_phone;
            all += on_phone + day["wide"].as_u64().unwrap_or(0);
        }
        if all > 0 { opened.insert(page.as_str()); }
        rows.push((all, phone, page, row["last"].as_i64().unwrap_or(0)));
    }
    rows.sort_by(|a, b| b.0.cmp(&a.0).then(a.2.cmp(b.2)));
    let Some(since) = doc.get("since").and_then(Value::as_i64) else {
        return Ok(json!({"lines": ["no page has been opened by a signed-in person since counting started (or counting is off)"]}));
    };
    lines.push(format!("signed-in opens, counting since {}", when(since)));
    lines.push(format!("{:<16} {:>7} {:>6}  last opened", "page", "7 days", "phone"));
    lines.extend(rows.iter().map(|(all, phone, page, last)| format!("{page:<16} {all:>7} {phone:>6}  {}", when(*last))));
    let unopened: Vec<&str> = crate::navplan::ROWS
        .iter()
        .flat_map(|r| std::iter::once(r.page).chain(r.tabs.iter().map(|(key, _)| *key)))
        .filter(|key| !key.is_empty() && !opened.contains(key))
        .collect();
    lines.push(format!("in the menu with 0 in 7 days: {}", if unopened.is_empty() { "none".to_owned() } else { unopened.join(", ") }));
    Ok(json!({"lines": lines}))
}
