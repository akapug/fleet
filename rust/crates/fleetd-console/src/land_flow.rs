//! A file that is missing, older than [`STALE_S`], not JSON or without a .scoreboard object makes the whole section
//! UNKNOWN with its reason, never 0. A field the scoreboard leaves null or does not carry makes its cell UNKNOWN.

use crate::backing::{read_cached_bounded_bytes, ReadError};
use crate::render::esc;
use serde_json::{json, Value};
use std::path::Path;

/// The board setting (<global>/settings.json) naming the file; ~, {global} and {fleet} expand as for the console pass.
pub(crate) const FILE_KEY: &str = "console.land_flow_file";
/// Where scripts/land-flow writes it (its OUT, under XDG_CACHE_HOME's default).
pub(crate) const FILE_DEFAULT: &str = "~/.cache/pack-vitals/land-flow.json";
/// The producer writes every minute; past this age it has stopped, and its numbers are withheld rather than shown as now.
pub(crate) const STALE_S: f64 = 600.0;
/// The file carries the driver's log tail and ticket rows beside the scoreboard.
const CAP: usize = 8 << 20;

fn unknown(why: String) -> Value {
    json!({"state": "UNKNOWN", "why": why})
}

/// The scoreboard file read whole: its document, its age in seconds and what that age is read from (its .now, else
/// its mtime); Err names why not (missing, unread, not JSON, no .scoreboard object, no age, or past [`STALE_S`]).
/// The board's section and fleetd fab-alarm's land-flow leg both read the file through it.
pub fn load(path: &Path, basis: &str, now: f64) -> Result<(Value, f64, &'static str), String> {
    let shown = path.display();
    let bytes = match read_cached_bounded_bytes(path, CAP) {
        Ok(b) => b,
        Err(ReadError::NotFound) => return Err(format!("{shown} not found ({basis}): scripts/land-flow has not written it here")),
        Err(e) => return Err(format!("{shown} unread ({basis}): {e}")),
    };
    let doc: Value = serde_json::from_slice(&bytes).map_err(|e| format!("{shown} is not JSON ({basis}): {e}"))?;
    if !doc.get("scoreboard").is_some_and(Value::is_object) {
        return Err(format!("{shown} carries no .scoreboard object ({basis})"));
    }
    let mtime = || std::fs::metadata(path).ok()?.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok().map(|d| d.as_secs_f64());
    let (at, age_basis) = match (doc.get("now").and_then(Value::as_f64), mtime()) {
        (Some(t), _) => (t, "its .now"),
        (None, Some(t)) => (t, "the file's mtime (it names no .now)"),
        (None, None) => return Err(format!("{shown} names no .now and its mtime is unread ({basis})")),
    };
    let age = (now - at).max(0.0).round();
    if age > STALE_S {
        return Err(format!("{shown} is {} min old (by {age_basis}), past the {} min bar: scripts/land-flow stopped writing it, so its numbers are withheld ({basis})",
            (age / 60.0).round(), STALE_S / 60.0));
    }
    Ok((doc, age, age_basis))
}

/// The section's reading: the file's scoreboard with its age and unread list, or UNKNOWN and why.
pub(crate) fn read(path: &Path, basis: &str, now: f64) -> Value {
    let (doc, age, age_basis) = match load(path, basis, now) {
        Ok(read) => read,
        Err(why) => return unknown(why),
    };
    json!({"path": path.display().to_string(), "basis": basis, "age_s": age, "age_basis": age_basis, "generated": doc.get("generated"),
        "stale_after_s": STALE_S, "unread": doc.get("unread").cloned().unwrap_or(Value::Null), "scoreboard": doc["scoreboard"]})
}

/// The scoreboard's numbers at `ptrs`, or why not: a field land-flow left null or does not carry is named, never 0.
fn need(sb: &Value, ptrs: &[&str]) -> Result<Vec<f64>, String> {
    let missing: Vec<&str> = ptrs.iter().copied().filter(|p| sb.pointer(p).and_then(Value::as_f64).is_none()).collect();
    if !missing.is_empty() {
        return Err(format!("the land-flow scoreboard leaves {} null or absent", missing.join(", ")));
    }
    Ok(ptrs.iter().map(|p| sb.pointer(p).and_then(Value::as_f64).unwrap_or_default()).collect())
}

/// A number as the scoreboard spells it: 10 not 10.0, 15.5 as is.
fn num(x: f64) -> String {
    format!("{x}")
}

fn row(label: &str, cell: Result<String, String>) -> String {
    match cell {
        Ok(text) => format!("<tr><th>{}</th><td data-l=\"{}\">{}</td></tr>", esc(label), esc(label), esc(&text)),
        Err(why) => format!("<tr><th>{}</th><td data-l=\"{}\" class=\"warn\">UNKNOWN: {}</td></tr>", esc(label), esc(label), esc(&why)),
    }
}

/// The section as HTML: its heading, then one row per KPI, or one UNKNOWN notice for the whole file.
pub(crate) fn draw(v: &Value, owner: &str) -> String {
    let head = format!("<h2>Land{}</h2>", esc(owner));
    if v.get("state").and_then(Value::as_str) == Some("UNKNOWN") || !v.is_object() {
        let why = v.get("why").and_then(Value::as_str).unwrap_or("the board drew no reading");
        return format!("{head}<p class=\"notice warn\">Land UNKNOWN: {}</p>", esc(why));
    }
    let sb = &v["scoreboard"];
    let mut rows = String::new();
    rows.push_str(&row("queue", need(sb, &["/depth", "/open_tickets", "/oldest_min"]).map(|n| {
        format!("{} in the queue ({} not yet run), oldest waiting {} min", num(n[0]), num(n[1]), num(n[2]))
    })));
    rows.push_str(&row("landed vs in, 24 h", need(sb, &["/landed_per_h", "/tickets_per_h", "/distinct_per_h"]).map(|n| {
        format!("landed {}/h vs in {}/h ({}/h distinct lanes): net {:+.1}/h", num(n[0]), num(n[1]), num(n[2]), n[0] - n[1])
    })));
    rows.push_str(&row("landed vs in, 6 h", need(sb, &["/h6/landed_per_h", "/h6/landed"]).map(|n| {
        let landed = format!("landed {}/h ({} landings)", num(n[0]), num(n[1]));
        match sb.pointer("/h6/tickets_per_h").and_then(Value::as_f64) {
            Some(t) => format!("{landed} vs in {}/h: net {:+.1}/h", num(t), n[0] - t),
            None => format!("{landed} vs in UNKNOWN/h: land-flow's 6 h window counts landings and static reds only"),
        }
    })));
    rows.push_str(&row("re-queue share", need(sb, &["/reintake"]).map(|n| {
        format!("{}% of the last 24 h's tickets re-queue a lane already seen", num((n[0] * 100.0).round()))
    })));
    rows.push_str(&row("static reds per landing", need(sb, &["/static_reds_per_landing", "/h6/static_reds_per_landing", "/h6/static_reds", "/h6/landed"]).map(|n| {
        format!("24 h {}; 6 h {} ({} of {} landings)", num(n[0]), num(n[1]), num(n[2]), num(n[3]))
    })));
    let unread: Vec<String> = v["unread"].as_array().map(|a| a.iter().map(|u| u.as_str().map(str::to_owned).unwrap_or_else(|| u.to_string())).collect()).unwrap_or_default();
    let mut file = format!("{} s old (by {}), {} ({})", num(v["age_s"].as_f64().unwrap_or_default()), v["age_basis"].as_str().unwrap_or("?"),
        v["path"].as_str().unwrap_or("?"), v["basis"].as_str().unwrap_or("?"));
    if v["unread"].is_null() {
        file.push_str("; it names no .unread list");
    } else if !unread.is_empty() {
        file.push_str(&format!("; land-flow could not read: {}", unread.join("; ")));
    }
    rows.push_str(&row("land-flow file", Ok(file)));
    format!("{head}<table>{rows}</table>")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    const NOW: f64 = 1_797_803_362.0;
    const FIXTURE: &str = r#"{"schema":1,"generated":"2026-12-20T21:49:22Z","now":1797803362,
        "unread":["settings defaults: fab/fleet settings get gave nothing here (no seat key)"],
        "scoreboard":{"zeros_open":1,"zero_min_open":7.2,"zeros_braked":0,"brake_h":0,"refused":15,"depth":11,"open_tickets":11,
        "oldest_min":118,"landed_per_h":10,"tickets_per_h":15.5,"distinct_per_h":9.4,"reintake":0.39,"static_reds_per_landing":0.2,
        "h6":{"landed":54,"landed_per_h":9,"static_reds":6,"static_reds_per_landing":0.11}}}"#;

    fn tmp(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos();
        let d = std::env::temp_dir().join(format!("landflow-{tag}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn planted(tag: &str, text: &str) -> PathBuf {
        let p = tmp(tag).join("land-flow.json");
        std::fs::write(&p, text).unwrap();
        p
    }

    #[test]
    fn the_fixture_draws_its_numbers() {
        let p = planted("fixture", FIXTURE);
        let v = read(&p, "test", NOW + 60.0);
        assert_eq!(v["age_s"], json!(60.0), "{v}");
        assert_eq!(v["scoreboard"]["depth"], json!(11), "{v}");
        let html = draw(&v, "");
        for want in [
            "<h2>Land</h2>",
            "11 in the queue (11 not yet run), oldest waiting 118 min",
            "landed 10/h vs in 15.5/h (9.4/h distinct lanes): net -5.5/h",
            "landed 9/h (54 landings) vs in UNKNOWN/h",
            "39% of the last 24 h",
            "24 h 0.2; 6 h 0.11 (6 of 54 landings)",
            "60 s old (by its .now)",
            "land-flow could not read: settings defaults",
        ] {
            assert!(html.contains(want), "missing {want:?} in {html}");
        }
        assert!(!html.contains("Land UNKNOWN"), "{html}");
    }

    #[test]
    fn a_missing_file_is_unknown_never_zero() {
        let p = tmp("missing").join("land-flow.json");
        let v = read(&p, "default", NOW);
        assert_eq!(v["state"], json!("UNKNOWN"), "{v}");
        assert!(v["why"].as_str().unwrap_or("").contains("not found"), "{v}");
        let html = draw(&v, "");
        assert!(html.contains("Land UNKNOWN:") && html.contains("not found"), "{html}");
        assert!(!html.contains("in the queue") && !html.contains("net "), "{html}");
    }

    #[test]
    fn a_stale_file_withholds_its_numbers() {
        let p = planted("stale", FIXTURE);
        let fresh = read(&p, "test", NOW + STALE_S);
        assert!(fresh.get("scoreboard").is_some(), "at the bar it still reads: {fresh}");
        let v = read(&p, "test", NOW + STALE_S + 1.0);
        assert_eq!(v["state"], json!("UNKNOWN"), "{v}");
        assert!(v["why"].as_str().unwrap_or("").contains("past the 10 min bar"), "{v}");
        let html = draw(&v, "");
        assert!(html.contains("Land UNKNOWN:") && !html.contains("in the queue"), "{html}");
    }

    #[test]
    fn an_unparsable_or_shapeless_file_is_unknown() {
        let bad = read(&planted("bad", "{not json"), "test", NOW);
        assert_eq!(bad["state"], json!("UNKNOWN"), "{bad}");
        assert!(bad["why"].as_str().unwrap_or("").contains("not JSON"), "{bad}");
        let bare = read(&planted("bare", r#"{"now": 1797803362}"#), "test", NOW);
        assert_eq!(bare["state"], json!("UNKNOWN"), "{bare}");
        assert!(bare["why"].as_str().unwrap_or("").contains("no .scoreboard"), "{bare}");
    }

    #[test]
    fn a_null_field_is_its_cell_unknown_not_zero() {
        let doc = FIXTURE.replace("\"depth\":11", "\"depth\":null").replace("\"reintake\":0.39,", "");
        let html = draw(&read(&planted("null", &doc), "test", NOW), "");
        assert!(html.contains("UNKNOWN: the land-flow scoreboard leaves /depth null or absent"), "{html}");
        assert!(html.contains("UNKNOWN: the land-flow scoreboard leaves /reintake null or absent"), "{html}");
        assert!(html.contains("landed 10/h vs in 15.5/h"), "the other rows still draw: {html}");
    }

    /// Through the board itself: the setting names the file, the section lands in the facts and on /progress.
    #[test]
    fn the_board_reads_the_setting_and_draws_the_section() {
        use crate::console_board::{ConsoleBoard, ConsoleSources};
        let root = tmp("board");
        let global = root.join("global");
        std::fs::create_dir_all(&global).unwrap();
        std::fs::write(global.join("lf.json"), FIXTURE).unwrap();
        std::fs::write(global.join("settings.json"), json!({FILE_KEY: "{global}/lf.json"}).to_string()).unwrap();
        let src = ConsoleSources { global: global.clone(), proc_root: root.join("proc"), proc_self: root.join("proc/self"),
            cgroup_root: root.join("cg"), home: Some(root.join("home")), state_home: None };
        let health = crate::backing::PageData { state: "unknown".into(), sources: Vec::new(), facts: serde_json::Map::new() };
        let page = ConsoleBoard::new(src.clone(), false).read_at_with_seats(&health, None, None, NOW + 30.0, false);
        assert_eq!(page.facts["land_flow"]["scoreboard"]["oldest_min"], json!(118), "{}", page.facts["land_flow"]);
        assert!(page.facts["land_flow"]["basis"].as_str().unwrap_or("").contains(FILE_KEY), "{}", page.facts["land_flow"]);
        let html = crate::console_board::draw(&page);
        assert!(html.contains("<h2>Land") && html.contains("11 in the queue"), "{html}");

        // Unset, the default under HOME is read; absent there, the section is UNKNOWN naming it.
        std::fs::remove_file(global.join("settings.json")).unwrap();
        let page = ConsoleBoard::new(src, false).read_at_with_seats(&health, None, None, NOW + 30.0, false);
        let why = page.facts["land_flow"]["why"].as_str().unwrap_or("").to_owned();
        assert!(why.contains(".cache/pack-vitals/land-flow.json") && why.contains("not found"), "{why}");
    }
}
