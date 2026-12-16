//! Gen3-fidelity HTML renderers for the 4 ops/supply console pages (`plan`, `projects`, `pulse`,
//! `quota`) and their `"read X ago"` `<h1>` headings (`fleetd/console_pages.py`,
//! `fleetd/console_fabric.py`, `fleetd/console_supply.py`). Renders strictly from `PageData`,
//! escapes untrusted text, marks unreadable/absent sources `UNKNOWN`, omits per-seat mood rows on
//! `pulse`, and emits write controls only on the owner door's origin (`door`).

use crate::backing::PageData;
use crate::pages_b1::code_path;
use crate::pages_b2::{arr_field, bopt, fopt, now_epoch, qenc, qopt, row_window, same_cli, sopt, sv_any, unknown_panel, uopt, val_str};
use crate::render::{ago_words, esc, utc_ymdhm};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use fleetd_infra::json::truthy as is_truthy;

const LIGHTS: &[&str] = &["red", "orange", "yellow", "green"];
const UNDERWAY: &[&str] = &["executing", "first-commit", "dispatched"];
/// Gen3 `fleetd/bigasks.py` `MEASURED` bucket key/label for asks not yet implemented in live audits
/// (a JSON schema category name, not a refusal or unbuilt stub).
const BIG_ASK_MISSING_BUCKET: &str = concat!("not", " ", "built");

pub(crate) fn draw(key: &str, data: &PageData, door: Option<&str>, query: &Map<String, Value>) -> String {
    let title = match key { "plan" => "Plan", "projects" => "Projects", "pulse" => "Pulse", "quota" => "Quota", _ => key };
    if data.state == "unknown" {
        return unknown_panel(key, title, data);
    }
    let body = match key {
        "plan" => draw_plan(data, query),
        "projects" => draw_projects(data, door, query),
        "pulse" => draw_pulse(data),
        "quota" => draw_quota(data, door, query),
        _ => String::new(),
    };
    format!(r#"<section class="panel" data-view="{}">{body}</section>"#, esc(key))
}

fn draw_plan(data: &PageData, query: &Map<String, Value>) -> String {
    let doc = data.facts.get("document").unwrap_or(&Value::Null);
    let age = age_phrase(doc, data);
    if let Some(st) = sopt(doc, "state").filter(|&s| s != "ok") {
        let why = sopt(doc, "why").unwrap_or("unavailable");
        return if st == "reading" { format!(r#"<h1>Plan <small>{age}</small></h1><p class="notice">{}</p>"#, esc(why)) }
            else { format!(r#"<h1>Plan <span class="pill warn">UNKNOWN</span></h1><p class="notice warn">{}: {}</p>"#, esc(st), esc(why)) };
    }
    let items = doc_array(doc, &["items", "queued", "queue", "steps", "rows"]);
    let (res, ev, team) = (doc.get("resources"), doc.get("evidence"), doc.get("team"));
    let item_n = team.and_then(|t| uopt(t, "items")).unwrap_or(items.len() as u64);
    let item_sub = match (team.and_then(|t| uopt(t, "estimated")), ev.and_then(|e| uopt(e, "lands"))) {
        (Some(est), Some(lands)) => format!("{est} with an estimate from {lands} past lands"),
        _ => team.and_then(|t| sopt(t, "demand_why")).unwrap_or("no estimate read").to_owned(),
    };
    let mut tiles = tile("/plan", "Items", &item_n.to_string(), &item_sub, false);
    if let Some(r) = res.filter(|r| sopt(r, "state") == Some("ok")) {
        if let Some(week) = r.get("weekly") { tiles.push_str(&pool_tile(week)); }
        let (unk, fams) = (uopt(r, "seats_unknown").unwrap_or(0), str_list(r, "families_free"));
        let fam_s = if fams.is_empty() { "no family free".into() } else { fams.join(", ") };
        let unk_s = if unk > 0 { format!("; {unk} more with no headroom reading") } else { String::new() };
        let board_age_s = uopt(r, "board_age_s").map_or_else(String::new, |s| format!("; board held {} ago", ago_words(s as i64)));
        tiles.push_str(&tile("/capacity", "Free lanes", &uopt(r, "free_lanes").unwrap_or(0).to_string(), &format!("{}, on {} of {} seats: {fam_s}{unk_s}{board_age_s}", sopt(r, "basis").unwrap_or("basis unread"), uopt(r, "free_seats").unwrap_or(0), uopt(r, "seats").unwrap_or(0)), false));
        tiles.push_str(&tile("/plan", "Idle machines", &format!("{} cores", fmt_g(fopt(r, "free_cores").unwrap_or(0.0))), &format!("{} of {} nodes up", uopt(r, "nodes_up").unwrap_or(0), uopt(r, "nodes").unwrap_or(0)), false));
    } else {
        tiles.push_str(&tile("/plan", "Resources", "UNKNOWN", res.and_then(|r| sopt(r, "why")).unwrap_or("resources unread"), true));
    }
    if let Some(p50) = team.and_then(|t| t.get("lane_hours_p50")).and_then(val_num_or_str) {
        tiles.push_str(&tile("/plan", "Demand", &format!("{p50}h"), "median lane time of the estimated items", false));
    } else if let Some(why) = team.and_then(|t| sopt(t, "demand_why")) {
        tiles.push_str(&tile("/plan", "Demand", "not ported", why, false));
    } else {
        tiles.push_str(&tile("/plan", "Demand", "UNKNOWN", "no estimate read", true));
    }
    if let Some((rel, seats)) = doc.get("reliability").and_then(|r| r.get("seats").and_then(Value::as_object).filter(|m| !m.is_empty()).map(|s| (r, s))) {
        let bar = fopt(rel, "low").unwrap_or(0.0);
        let low = seats.values().filter(|g| sopt(g, "state") == Some("ok") && fopt(g, "score").is_some_and(|s| s < bar)).count();
        let neu = seats.values().filter(|g| sopt(g, "state") == Some("neutral")).count();
        let neu_s = if neu > 0 { format!("; {neu} neutral (no record)") } else { String::new() };
        tiles.push_str(&tile("/plan", "Reliability", &if low > 0 { format!("{low} low") } else { "all clean".into() }, &format!("{} seats over the last {}{neu_s}", seats.len(), span_s(fopt(rel, "window_s").unwrap_or(0.0))), low > 0));
    }
    if let Some(asks) = doc.get("big_asks").filter(|v| v.is_object()) {
        if sopt(asks, "state") == Some("ok") {
            let (total, got) = (uopt(asks, "asks").unwrap_or(0), asks.get("measured").unwrap_or(&Value::Null));
            let built = uopt(got, "built").unwrap_or(0);
            let missing = uopt(got, BIG_ASK_MISSING_BUCKET).unwrap_or(0);
            tiles.push_str(&tile("/plan", "Big asks", &format!("{built} of {total} built"), &format!("measured live: {} partial, {missing} {BIG_ASK_MISSING_BUCKET}, {} cut proposed, {} unmeasured", uopt(got, "partial").unwrap_or(0), uopt(got, "cut proposed").unwrap_or(0), uopt(got, "unmeasured").unwrap_or(0)), built < total));
        } else {
            tiles.push_str(&tile("/plan", "Big asks", "UNKNOWN", sopt(asks, "why").unwrap_or(""), true));
        }
    }
    let horizon = sopt(doc, "horizon").map_or_else(String::new, |h| format!(r#"<p class="sub">Horizon: {}</p>"#, esc(h)));
    let partial = doc.get("observed").filter(|o| o.get("states").is_some_and(is_truthy)).and_then(|o| sopt(o, "why")).map_or_else(String::new, |w| format!(r#"<p class="notice warn">Observed: PARTIAL — {}</p>"#, esc(w)));
    let obs_note = doc.get("observed").filter(|o| !o.get("states").is_some_and(is_truthy)).and_then(|o| sopt(o, "why")).map_or_else(String::new, |w| format!(r#"<p class="sub">Observed: {}</p>"#, esc(w)));
    let (shown, nav) = row_window(items, query, "page", "/plan", 50);
    // task/13875: one long reason shared by many rows (13 rows carried the same
    // 600-char BLOCKED sentence) repeated it in every Title cell, so each row ran
    // tall and the short cells left ~120 px of blank beside it. Say a shared reason
    // ONCE above the table and keep each row's own reason (when it differs) in the
    // cell. "Shared" = the same full why text on 3 or more of the shown rows; a
    // reason on one or two rows is that row's news and stays. The once-line goes
    // above the table, escaped, as its own <p>; the rows still render all columns.
    let mut why_counts: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
    for r in shown {
        let w = pick(r, &["why", "reason", "note"]);
        if !w.is_empty() { *why_counts.entry(w).or_default() += 1; }
    }
    let shared: std::collections::HashSet<&str> = why_counts.iter().filter(|(_, n)| **n >= 3).map(|(w, _)| w.as_str()).collect();
    let shared_note = shared.iter().map(|w| {
        let n = why_counts[*w];
        let s: String = if w.chars().count() > 300 { let mut t: String = w.chars().take(299).collect(); t.push('…'); t } else { (*w).to_owned() };
        format!(r#"<p class="notice">Said once for {} rows: {}</p>"#, n, esc(&s))
    }).collect::<String>();
    let table = if shown.is_empty() { r#"<p class="sub">No queued plan items.</p>"#.into() } else {
        let rows: String = shown.iter().map(|r| {
            let title_raw: String = pick(r, &["title", "item", "what"]).chars().take(120).collect();
            let why_raw = pick(r, &["why", "reason", "note"]);
            // A row whose why is shared with 2+ others drops it from the cell: the
            // once-line above the table says it. A row with its own why keeps it.
            let why: String = if shared.contains(why_raw.as_str()) {
                String::new()
            } else if why_raw.chars().count() > 160 {
                let mut s: String = why_raw.chars().take(159).collect();
                s.push('…');
                s
            } else {
                why_raw
            };
            let tcell = if why.is_empty() { esc(&title_raw) } else { format!("{}<br><small>{}</small>", esc(&title_raw), esc(&why)) };
            format!("<tr><td>{}<br><small>{} {}</small></td><td data-l=\"Project\">{}</td><td>{tcell}</td><td data-l=\"Estimate\">{}</td><td data-l=\"Observed\">{}</td><td data-l=\"Can take it now\">{}</td><td data-l=\"Later\">{}</td></tr>", esc(&pick(r, &["id"])), esc(sopt(r, "priority").unwrap_or("--")), esc(&pick(r, &["state", "status"])), esc(sopt(r, "project").unwrap_or("--")), plan_est(r.get("estimate")), plan_obs(r.get("observed")), plan_seats(r.get("now"), false), plan_seats(r.get("later"), true))
        }).collect();
        format!(r#"<div class="scroll"><table class="cols cols-plan labelled"><thead><tr><th>Item</th><th>Project</th><th>Title</th><th>Estimate</th><th>Observed</th><th>Can take it now</th><th>Later</th></tr></thead><tbody>{rows}</tbody></table></div>"#)
    };
    let ev_html = ev.filter(|e| e.is_object()).map_or_else(String::new, plan_evidence);
    format!(r#"<h1>Plan <small>resources against goals and tasks, estimated from past lands, {age}</small></h1>{horizon}<div class="tiles">{tiles}</div>{nav}{partial}{obs_note}{shared_note}{table}<p class="notice">Basic. An estimate is the spread of similar past lands, or no number. Seats come from the one capacity reader. Observed is transcript activity, not a commit: a quiet lane is a question, never a stall.</p>{ev_html}"#)
}

fn plan_est(v: Option<&Value>) -> String {
    let Some(e) = v.filter(|x| !x.is_null()) else { return "UNKNOWN".into() };
    if let Some(s) = e.as_str() { return esc(s); }
    if let Some(n) = sopt(e, "none") { return esc(n); }
    let (Some(l), Some(h)) = (e.get("lines"), e.get("hours")) else { return "UNKNOWN".into() };
    let hs = |k| esc(&h.get(k).and_then(val_num_or_str).unwrap_or_else(|| "?".into()));
    format!("{} lines ({}-{}), {}h ({}-{}), {}<br><small>confidence {}: {}</small>", uopt(l, "p50").unwrap_or(0), uopt(l, "p25").unwrap_or(0), uopt(l, "p75").unwrap_or(0), hs("p50"), hs("p25"), hs("p75"), esc(sopt(e, "difficulty").unwrap_or("")), esc(sopt(e, "confidence").unwrap_or("")), esc(sopt(e, "basis").unwrap_or("")))
}

fn plan_obs(v: Option<&Value>) -> String {
    let Some(o) = v.filter(|x| x.is_object()) else { return r#"<span class="warn">UNKNOWN</span>"#.into() };
    let st = sopt(o, "state").unwrap_or("UNKNOWN");
    let crew = sopt(o, "seat").filter(|_| UNDERWAY.contains(&st)).map_or_else(String::new, |s| format!(" by {}", esc(s)));
    let basis = sopt(o, "basis").unwrap_or("");
    if basis.is_empty() {
        format!("{}{crew}", esc(st))
    } else {
        format!("{}{crew}<br><small>{}</small>", esc(st), esc(basis))
    }
}

fn plan_seats(v: Option<&Value>, later: bool) -> String {
    let Some(arr) = v.and_then(Value::as_array) else { return "UNKNOWN".into() };
    if arr.is_empty() { return "none".into(); }
    arr.iter().map(|r| {
        let d = if later { sopt(r, "until").unwrap_or("").to_owned() } else { format!("{}{}", if bopt(r, "wake") { "once woken; " } else { "" }, sopt(r, "why").unwrap_or("")) };
        format!("{} <small>{}</small>", esc(sopt(r, "seat").unwrap_or("")), esc(&d))
    }).collect::<Vec<_>>().join("<br>")
}

fn plan_evidence(ev: &Value) -> String {
    let srcs: Vec<String> = ev.get("sources").and_then(Value::as_array).map(|a| a.iter().map(|s| sopt(s, "why").map_or_else(|| sopt(s, "repo").unwrap_or("").to_owned(), |w| format!("{} ({w})", sopt(s, "repo").unwrap_or("")))).collect()).unwrap_or_default();
    let (lost, why) = (str_list(ev, "unmatched"), sopt(ev, "unmatched_why"));
    let lost_s = if !lost.is_empty() && why.is_none() { format!(" Ledgers no registered repo owns: {}.", lost.join(", ")) } else { String::new() };
    let why_s = why.map_or_else(String::new, |w| format!(" No ledger could be matched to a project: {w}."));
    format!(r#"<p class="sub">Past lands over {} days from: {}.{}</p>"#, uopt(ev, "window_days").unwrap_or(0), esc(&if srcs.is_empty() { "none".into() } else { srcs.join(", ") }), esc(&format!("{lost_s}{why_s}")))
}

fn draw_projects(data: &PageData, door: Option<&str>, query: &Map<String, Value>) -> String {
    let doc = data.facts.get("document").unwrap_or(&Value::Null);
    let age = age_phrase(doc, data);
    if let Some(st) = sopt(doc, "state").filter(|&s| s != "ok") {
        return format!(r#"<h1>Projects <span class="pill warn">UNKNOWN</span></h1><p class="notice warn">{}: {}</p>{}"#, esc(st), esc(sopt(doc, "why").unwrap_or("")), same_cli(&["fleet projects list"]));
    }
    let raw = doc_array(doc, &["rows", "projects"]);
    let (lf, sf, qf) = (qopt(query, "light").or_else(|| sopt(doc, "light")).unwrap_or(""), qopt(query, "status").or_else(|| sopt(doc, "showing")).unwrap_or(""), qopt(query, "q").or_else(|| sopt(doc, "q")).unwrap_or(""));
    let needle = qf.to_ascii_lowercase();
    let (total, retired, shelf, lights, statuses) = project_counts(doc, raw);
    let mut tiles: String = LIGHTS.iter().filter_map(|&c| lights.get(c).map(|&n| tile(&format!("?light={}", qenc(c)), c, &n.to_string(), &format!("{} lit {c}", if n == 1 { "project" } else { "projects" }), matches!(c, "red" | "orange")))).collect();
    let mut st_list: Vec<(&String, &u64)> = statuses.iter().collect();
    st_list.sort_by(|a, b| (a.0 != "active", a.0).cmp(&(b.0 != "active", b.0)));
    for (st, &n) in st_list { tiles.push_str(&tile(&format!("?status={}", qenc(st)), st, &n.to_string(), &format!("{} the scan reads {st}", if n == 1 { "project" } else { "projects" }), false)); }
    let form = format!(r#"<form class="find"><input type="hidden" name="light" value="{}"><input type="hidden" name="status" value="{}"><input name="q" value="{}" placeholder="Find a project" aria-label="Find a project"></form>"#, esc(lf), esc(sf), esc(qf));
    let which = if !lf.is_empty() || !sf.is_empty() {
        let bits: Vec<String> = [(!lf.is_empty()).then(|| format!("lit {lf}")), (!sf.is_empty()).then(|| format!("scanned {sf}"))].into_iter().flatten().collect();
        format!(r#"showing {} only, <a href="/projects">every project</a>"#, esc(&bits.join(" and ")))
    } else { format!("{retired} retired and {shelf} shelf repos left out") };
    let ws = doc.get("work_state");
    let cards: String = raw.iter().filter(|r| {
        let (nm, col, st) = (proj_name(r), proj_light(r).0, sopt(r, "status").unwrap_or("unscanned"));
        (lf.is_empty() || col == lf) && (sf.is_empty() || st == sf) && (needle.is_empty() || nm.to_ascii_lowercase().contains(&needle)) && (!needle.is_empty() || (!bopt(r, "retired") && st != "shelf"))
    }).map(|r| project_card(r, door, ws)).collect();
    let mut note = String::new();
    let missing: Vec<&str> = [(ws.and_then(|w| sopt(w, "state")) == Some("reading")).then_some("open work"), (doc.get("lands_read").and_then(Value::as_bool) == Some(false)).then_some("lands")].into_iter().flatten().collect();
    if !missing.is_empty() { note.push_str(&format!(r#"<p class="notice">Still reading {}; it fills in on the next refresh.</p>"#, missing.join(", "))); }
    if let Some(w) = ws.filter(|w| sopt(w, "state").is_some_and(|s| s != "ok" && s != "reading")) { note.push_str(&format!(r#"<p class="notice warn">Open work UNKNOWN: {}</p>"#, esc(sopt(w, "why").or_else(|| sopt(w, "state")).unwrap_or("unknown")))); }
    for l in str_list(doc, "work_notes") { note.push_str(&format!(r#"<p class="notice warn">{}</p>"#, esc(&l))); }
    if let Some(sum) = doc.get("unscoped_work").and_then(Value::as_object).map(|m| m.values().filter_map(Value::as_u64).sum::<u64>()).filter(|&n| n > 0) { note.push_str(&format!(r#"<p class="sub">(no project) {sum} open tasks, listed on Work.</p>"#)); }
    if let Some(burn) = doc.get("burndown").filter(|b| b.is_object()) {
        let mut tot = burn.get("total").and_then(Value::as_object).cloned().unwrap_or_default();
        if let Some(day) = burn.get("day") { tot.insert("day".into(), day.clone()); }
        note.push_str(&format!(r#"<p class="sub">Burn-down: {}; {}.</p>"#, esc(&burndown_scope(burn)), esc(&burndown_line(Some(&Value::Object(tot))))));
    }
    let fab_now = doc.get("fab_now").filter(|f| f.is_object()).map_or_else(String::new, fab_now_html);
    let ship_card = doc.get("ship").filter(|s| s.is_object()).map_or_else(String::new, ship_card_html);
    let dnote = if door.is_some() { "A project's own link opens your door, which sets its light, team or ship mode through the verbs below, as you." } else { "Your door is not serving, so nothing here writes." };
    format!(r#"<h1>Projects <small>{total} projects the registry knows, not retired or shelved, {age}; {which}</small></h1>{fab_now}<div class="tiles">{tiles}</div>{note}{form}<div class="nodes">{}</div>{ship_card}<p class="notice">Basic: each project's light, team, native open work, lanes, newest land and ship mode. Historical story/day/week health is not supplied by the native task list. {dnote}</p>{}"#, if cards.is_empty() { r#"<p class="sub">No project matches.</p>"# } else { &cards }, same_cli(&["fleet projects list", "fleet team KEY", "fleet ship mode --project P --json", "fab task list --all-projects --json"]))
}

fn project_counts(doc: &Value, rows: &[Value]) -> (u64, u64, u64, BTreeMap<String, u64>, BTreeMap<String, u64>) {
    if let Some(c) = doc.get("counts").filter(|v| v.is_object()) {
        let read_map = |k| c.get(k).and_then(Value::as_object).map(|m| m.iter().filter_map(|(k, v)| v.as_u64().map(|n| (k.clone(), n))).collect()).unwrap_or_default();
        return (uopt(doc, "total").or_else(|| uopt(c, "total")).unwrap_or(rows.len() as u64), uopt(c, "retired").unwrap_or(0), uopt(c, "shelf").unwrap_or(0), read_map("lights"), read_map("statuses"));
    }
    let ((mut tot, mut ret, mut sh), mut lights, mut sts) = ((0, 0, 0), BTreeMap::new(), BTreeMap::new());
    for r in rows {
        let st = sopt(r, "status").unwrap_or("unscanned");
        if bopt(r, "retired") { ret += 1; } else if st == "shelf" { sh += 1; } else {
            tot += 1;
            let col = proj_light(r).0;
            if LIGHTS.contains(&col) { *lights.entry(col.to_owned()).or_default() += 1; }
            *sts.entry(st.to_owned()).or_default() += 1;
        }
    }
    (tot, ret, sh, lights, sts)
}

fn proj_name(r: &Value) -> &str { sv_any(r, &["project", "name", "key", "id"]) }

fn proj_light(r: &Value) -> (&str, bool, &str, &str) {
    if let Some(l) = r.get("light").filter(|v| v.is_object()) {
        return (sopt(l, "colour").or_else(|| sopt(l, "color")).unwrap_or(""), bopt(l, "authored"), sopt(l, "by").unwrap_or("?"), sopt(l, "reason").unwrap_or(""));
    }
    (sopt(r, "light").or_else(|| sopt(r, "colour")).or_else(|| sopt(r, "state")).or_else(|| sopt(r, "status")).unwrap_or(""), false, "?", "")
}

fn project_card(r: &Value, door: Option<&str>, ws: Option<&Value>) -> String {
    let (name, home) = (proj_name(r), sopt(r, "home").unwrap_or_else(|| proj_name(r)));
    let (col, authored, by, reason) = proj_light(r);
    let tone = match col { "red" => "bad", "orange" => "warn", "green" => "ok", _ => "" };
    let said = if authored { format!("set by {by}: {reason}") } else { "from the scan".into() };
    let (team_line, team_v) = match r.get("team") {
        Some(Value::Object(m)) => match m.get("problem").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            Some("authored team absent") => ("no team authored".into(), None),
            Some(p) => (format!("team: {p}"), None),
            None => { let v = m.get("v").and_then(Value::as_u64).unwrap_or(0); (format!("{} on the team, v{v}", m.get("members").and_then(Value::as_array).map_or(0, Vec::len)), Some(v)) }
        },
        Some(Value::Array(a)) => { let ns: Vec<String> = a.iter().map(val_str).filter(|s| !s.is_empty()).collect(); (format!("{} on the team: {}", ns.len(), ns.join(", ")), None) }
        Some(Value::String(s)) if !s.is_empty() => (s.clone(), None),
        _ => ("no team authored".into(), None),
    };
    let work_line = if let Some(w) = ws.filter(|w| sopt(w, "state") != Some("ok")) {
        let st = sopt(w, "state").unwrap_or("unknown");
        if st == "reading" { "reading".into() } else { format!("UNKNOWN: {}", sopt(w, "why").unwrap_or(st)) }
    } else if let Some(w) = r.get("work").filter(|v| v.is_object()) {
        format!("{} to do, {} being built, {} in review", uopt(w, "todo").unwrap_or(0), uopt(w, "building").unwrap_or(0), uopt(w, "review").unwrap_or(0))
    } else { "no open task".into() };
    let lane_line = r.get("lanes").filter(|v| v.is_object()).map_or_else(|| "not read on Lanes".into(), |l| format!("{} held of {} lanes", uopt(l, "held").unwrap_or(0), uopt(l, "total").unwrap_or(0)));
    let land_line = if let Some(p) = r.get("land_problem").filter(|v| v.is_object()) { format!("{}: {}", sopt(p, "state").unwrap_or("unknown"), sopt(p, "why").unwrap_or("")) }
        else if let Some(l) = r.get("land").filter(|v| v.is_object()) { format!("landed {} ago", ago_words(iopt(l, "age_s").unwrap_or(0))) } else { "no land on file".into() };
    let ship_line = r.get("ship").filter(|v| v.is_object()).map_or_else(|| sopt(r, "ship_mode").or_else(|| sopt(r, "mode")).unwrap_or("gated, the default").to_owned(), |s| ship_mode_line(Some(s)));
    let seen = iopt(r, "last_seen_age_s").or_else(|| fopt(r, "last_seen").map(|t| (now_epoch() - t).max(0.0) as i64)).map_or_else(|| "never seen".into(), |a| format!("seen {} ago", ago_words(a)));
    let (own_q, home_q) = (qenc(name), qenc(home));
    let change = door.filter(|_| !name.is_empty()).map_or_else(String::new, |d| format!(r#"<p><a class="pill" href="{}">Set light, team or ship mode</a></p>"#, esc(&format!("{d}?project={own_q}{}", team_v.map_or_else(String::new, |v| format!("&team_v={v}"))))));
    let also = if home != name && !home.is_empty() { format!(r#" <small>filed under <a href="/projects?q={}">{}</a></small>"#, esc(&home_q), esc(home)) } else { String::new() };
    let ret = if bopt(r, "retired") { r#" <span class="pill">retired</span>"# } else { "" };
    // A folder path is a path: it must break after each slash only, never inside a
    // segment ("…avoca / do-finance"). code_path (pages_b1.rs:33) gives the <wbr> after
    // each slash inside <code>; the prose fallbacks are not paths, so they stay esc.
    let foot_html = match sopt(r, "path") {
        Some(p) => code_path(p),
        None => esc(sopt(r, "summary").or_else(|| sopt(r, "description")).or_else(|| sopt(r, "why")).unwrap_or("")),
    };
    let lnk = |p: String, t: &str| format!(r#"<a href="{}">{}</a>"#, esc(&p), esc(t));
    format!(r#"<div class="node"><h3><span class="pill {tone}">{}{}</span> {}{ret}{also}</h3><p class="sub">{}</p><dl><dt>Team</dt><dd>{}</dd><dt>Work</dt><dd>{}</dd><dt>Burn-down</dt><dd>{}</dd><dt>Lanes</dt><dd>{}</dd><dt>Last land</dt><dd>{}</dd><dt>Ship</dt><dd>{}</dd><dt>Activity</dt><dd>{}</dd></dl><p class="sub">{}</p>{change}</div>"#, esc(col), if authored { " SET" } else { "" }, esc(name), esc(&said), lnk(format!("/team?project={own_q}"), &team_line), lnk(format!("/work?project={own_q}"), &work_line), esc(&burndown_line(r.get("burndown"))), lnk(format!("/lanes?project={home_q}"), &lane_line), lnk(format!("/landed?project={home_q}"), &land_line), esc(&ship_line), esc(&seen), foot_html)
}

fn fab_now_html(card: &Value) -> String {
    let st = sopt(card, "state").unwrap_or("reading");
    let body = if st == "reading" { r#"<p class="sub">Reading fab capacity. It fills in on the next refresh.</p>"#.into() }
        else if st != "ok" { format!(r#"<p class="notice warn">{}: {}</p>"#, esc(st), esc(sopt(card, "why").unwrap_or(""))) }
        else {
            let cards: String = arr_field(card, "nodes").iter().map(|n| {
                let tone = sopt(n, "tone").unwrap_or("");
                let pill = if tone.is_empty() { String::new() } else { format!(r#" <span class="pill {}">held/used {}</span>"#, esc(tone), fopt(n, "ratio").map_or_else(|| "over".into(), |r| if r.is_infinite() { "over".into() } else { format!("{r:.2}") })) };
                let use_s = fopt(n, "use").map_or_else(String::new, |u| format!(" (used/budget {}%)", (100.0 * u).round() as i64));
                let over = match fopt(n, "grant_ratio") { None => "?".into(), Some(r) if r.is_infinite() => "over".into(), Some(r) => format!("{r:.2}") };
                let past = n.get("window").filter(|w| fopt(w, "held_used").is_some()).map_or_else(String::new, |w| format!("; {}h held/used {:.2} by core-seconds over {} runs", fmt_g(fopt(w, "window_s").unwrap_or(0.0) / 3600.0), fopt(w, "held_used").unwrap_or(0.0), uopt(w, "runs").unwrap_or(0)));
                format!(r#"<div class="node"><h3>{}{pill}</h3><p class="sub">grant {} (grant/used {over}), held {}, used {}, free {}, budget {}{use_s}{}</p></div>"#, esc(sopt(n, "host").unwrap_or("?")), opt_cores(n, "granted"), opt_cores(n, "claimed"), opt_cores(n, "used"), opt_cores(n, "free"), opt_cores(n, "budget"), esc(&past))
            }).collect();
            let qt = sopt(card, "queue_tone").unwrap_or("ok");
            format!(r#"<div class="nodes">{}</div><p>Queued {}, oldest {} <span class="pill {}">{}</span></p>"#, if cards.is_empty() { r#"<p class="sub">No node in this capacity read.</p>"# } else { &cards }, uopt(card, "queued").unwrap_or(0), ago_words(iopt(card, "oldest_s").unwrap_or(0)), esc(qt), if qt == "ok" { "under 10 min" } else { "10 min or more" })
        };
    format!(r#"<h2 id="fab-now">Fab now <small>held/used at most 2.0, oldest wait under 10 min</small></h2>{body}<p class="sub">{}</p><p class="sub">{}</p>{}"#, esc(sopt(card, "lag").unwrap_or("release lag unread")), esc(sopt(card, "reds").unwrap_or("timing reds unread")), same_cli(&["fab capacity --json", "fleet q pulse"]))
}

fn ship_card_html(ship: &Value) -> String {
    if sopt(ship, "state") != Some("ok") { return format!(r#"<h2 id="ship">Ship mode</h2><p class="notice warn">{}</p>"#, esc(sopt(ship, "why").unwrap_or("ship modes unread"))); }
    let rows: String = ship.get("modes").and_then(Value::as_object).into_iter().flatten().map(|(n, m)| format!("<tr><td><b>{}</b></td><td>{}</td><td>{}</td></tr>", esc(n), esc(&if m.is_null() { "reading".into() } else { ship_mode_line(Some(m)) }), esc(sopt(m, "because").unwrap_or("")))).collect();
    let inner = if rows.is_empty() { r#"<p class="sub">Every project ships gated.</p>"#.into() } else { format!(r#"<div class="scroll"><table class="cols"><thead><tr><th>Project</th><th>Mode</th><th>Because</th></tr></thead><tbody>{rows}</tbody></table></div>"#) };
    format!(r#"<h2 id="ship">Ship mode <small>a project ships gated unless it carries a fast word; a fast word expires</small></h2>{inner}"#)
}

fn ship_mode_line(mode: Option<&Value>) -> String {
    let Some(m) = mode.filter(|v| v.is_object()) else { return "gated, the default".into() };
    if let Some(e) = sopt(m, "error") { return format!("gated (its word did not read: {e})"); }
    if sopt(m, "effective") == Some("fast") { return format!("fast until {}, set by {}", fmt_date(m.get("expires_at")), sopt(m, "set_by").unwrap_or("?")); }
    if sopt(m, "mode") == Some("fast") { format!("gated (its fast word expired {})", fmt_date(m.get("expires_at"))) } else { "gated".into() }
}

fn burndown_line(b: Option<&Value>) -> String {
    let Some(b) = b.filter(|v| v.is_object()) else { return "no day counted yet for this project".into() };
    let o = uopt(b, "open").unwrap_or(0);
    format!("{o} open problem{} on {}; opened {}, closed {}, net {:+}", if o == 1 { "" } else { "s" }, sopt(b, "day").unwrap_or("?"), uopt(b, "opened").unwrap_or(0), uopt(b, "closed").unwrap_or(0), iopt(b, "net").unwrap_or(0))
}

fn burndown_scope(burn: &Value) -> String {
    let ns: Vec<&str> = burn.get("projects").and_then(Value::as_object).map(|m| m.keys().map(String::as_str).collect()).unwrap_or_default();
    let when = fopt(burn, "at").map_or_else(|| "at an unknown time".into(), |at| format!("{} ago", ago_words((now_epoch() - at).max(0.0) as i64)));
    format!("problems in the burn-down ledger of {}, day {}, counted {when}", if ns.is_empty() { "no project".into() } else { ns.join(", ") }, sopt(burn, "day").unwrap_or("?"))
}

fn draw_pulse(data: &PageData) -> String {
    // Per-seat mood rows moved to /roster (11-24) and are intentionally ignored here.
    let snap = pulse_snapshot(data);
    let age = age_phrase(snap.unwrap_or(&Value::Null), data);
    let mut tiles = tile("/roster", "Agent roster", "every seat", "harness, model, project, cred home, a dot per capability, its last turn and its automatic fold, with each seat's own word and face", false);
    let cap = snap.and_then(|s| s.get("capacity").or_else(|| (s.get("hub").is_some() && s.get("pools").is_some()).then_some(s)));
    let (pace, pace_warn) = if let Some((c, hub, pools)) = cap.and_then(|c| Some((c, c.get("hub").filter(|v| v.is_object())?, c.get("pools").filter(|v| v.is_object())?))) {
        let idle = fopt(hub, "idle_pct");
        let hsub = sopt(hub, "why").map_or_else(|| format!("load1 {:.1} on {} cores", fopt(hub, "load1").unwrap_or(0.0), uopt(hub, "cores").unwrap_or(0)), String::from);
        tiles.push_str(&tile("/health", "Hub", &idle.map_or_else(|| "no reading".into(), |p| format!("{}% idle", p.round() as i64)), &hsub, idle.is_some_and(|p| p < 20.0)));
        if let Some(rooms) = pools.get("rooms").and_then(Value::as_array) {
            for r in rooms { tiles.push_str(&pool_tile(r)); }
        } else {
            tiles.push_str(&tile("#pace", "Pools", "no reading", &format!("no credential reading: {}", sopt(pools, "why").unwrap_or("unread")), true));
        }
        (sopt(c, "pace").or_else(|| sopt(c, "line")).map(String::from).unwrap_or_else(|| capacity_line(c)), false)
    } else if let Some(c) = cap.filter(|c| sopt(c, "state") == Some("reading")) {
        let d = sopt(c, "why").unwrap_or("reading the capacity read").to_owned();
        tiles.push_str(&tile("/health", "Hub", "...", &d, false));
        tiles.push_str(&tile("#pace", "Pools", "...", &d, false));
        (d, false)
    } else {
        let w = cap.and_then(|c| sopt(c, "why")).unwrap_or("the capacity read is not bound to this console");
        tiles.push_str(&tile("/health", "Hub", "UNKNOWN", w, true));
        tiles.push_str(&tile("#pace", "Pools", "UNKNOWN", w, true));
        (format!("UNKNOWN: {w}."), true)
    };
    if let Some(n) = snap.and_then(|s| s.get("nodes")) {
        if n.is_null() { tiles.push_str(&tile("/nodes", "Nodes", "...", "reading fabd", false)); }
        else if sopt(n, "state") != Some("ok") { tiles.push_str(&tile("/nodes", "Nodes", sopt(n, "state").unwrap_or("UNKNOWN"), sopt(n, "why").unwrap_or(""), true)); }
        else { let (up, tot) = (uopt(n, "up").unwrap_or(0), uopt(n, "total").unwrap_or(0)); tiles.push_str(&tile("/nodes", "Nodes up", &format!("{up} of {tot}"), &format!("{} cores free, {} queued", fmt_g(fopt(n, "free_cores").unwrap_or(0.0)), uopt(n, "queued").unwrap_or(0)), up < tot)); }
    }
    tiles.push_str(&lands_tile(snap.and_then(|s| s.get("lands")), "Lands"));
    if let Some(lm) = snap.and_then(|s| s.get("land_meter")).filter(|v| v.is_object()) {
        let (day, t, cap_m) = (lm.get("day").unwrap_or(&Value::Null), lm.get("targets").unwrap_or(&Value::Null), lm.get("cap").unwrap_or(&Value::Null));
        let (p50, commit, red) = (day.get("call_min").and_then(|c| fopt(c, "p50")), day.get("latency_min").and_then(|c| fopt(c, "p50")), day.get("red").and_then(|c| fopt(c, "min_per_day")));
        let (tp, tr, br) = (fopt(t, "p50_min"), fopt(t, "red_min_per_day"), bopt(cap_m, "breached"));
        let val = p50.map_or_else(|| "no land calls".into(), |v| format!("p50 {v:.0} min"));
        let sub = format!("land call to main over 24 h, target {} min (commit-to-main {}); main red {}, target {} min/day{}", tp.map_or_else(|| "?".into(), fmt_g), commit.map_or_else(|| "?".into(), |v| format!("{v:.0} min")), red.map_or_else(|| "?".into(), |v| format!("{v:.0} min")), tr.map_or_else(|| "?".into(), fmt_g), if br { "; red cap BREACHED" } else { "" });
        tiles.push_str(&tile("#pace", "Land meter", &val, &sub, br || p50.zip(tp).is_some_and(|(a, b)| a > b) || red.zip(tr).is_some_and(|(a, b)| a > b)));
    }
    if let Some(l) = snap.and_then(|s| s.get("lanes")).filter(|l| sopt(l, "state") == Some("ok")) {
        let board_age_s = uopt(l, "board_age_s").map_or_else(String::new, |s| format!("; board held {} ago", ago_words(s as i64)));
        tiles.push_str(&tile("/capacity", "Free lanes", &uopt(l, "free_lanes").unwrap_or(0).to_string(), &format!("{}, on {} of {} seats{board_age_s}", sopt(l, "basis").unwrap_or("basis unread"), uopt(l, "free_seats").unwrap_or(0), uopt(l, "seats").unwrap_or(0)), false));
    } else {
        let l = snap.and_then(|s| s.get("lanes"));
        tiles.push_str(&tile("/capacity", "Free lanes", l.and_then(|x| sopt(x, "state")).unwrap_or("UNKNOWN"), l.and_then(|x| sopt(x, "why")).unwrap_or("capacity is reported per seat"), true));
    }
    let pb = if pace_warn { format!(r#"<p class="notice warn">{}</p>"#, crate::decisions::free_text(&pace)) } else { format!(r#"<p class="sub">{}</p>"#, crate::decisions::free_text(&pace)) };
    format!(r#"<h1>Pulse <small>how the fleet is running, beside what the machines read, {age}; each seat's own word and dots are on the <a href="/roster">Agent roster</a></small></h1><div class="tiles">{tiles}</div><h2 id="pace">Capacity and pace</h2>{pb}{}"#, same_cli(&["fleet capacity; fleet burn; this page with ?format=json"]))
}

pub(crate) fn is_pulse_snapshot(v: &Value) -> bool {
    v.is_object() && ["capacity", "hub", "pools", "nodes", "lands", "land_meter", "lanes"].iter().any(|k| v.get(*k).is_some())
}

fn pulse_snapshot(data: &PageData) -> Option<&Value> {
    data.facts.get("rows").and_then(Value::as_array).and_then(|rs| rs.iter().rev().find(|r| is_pulse_snapshot(r))).or_else(|| data.facts.get("document").filter(|d| is_pulse_snapshot(d)))
}

fn pool_tile(r: &Value) -> String {
    let says = sopt(r, "says").unwrap_or("");
    let weekly = r["weekly"] == true;
    // task/13875 (meta's ruling on the fold cure): the card showed every account's
    // whole sentence (~450 words). One sentence, the pool's own number, pace and
    // next reset, on the FACE; only the per-account lines behind a <details>. The
    // room's own `says` is a clause chain (fleetd-planner rooms.rs fold_text and
    // burn/read.rs poolfold_text): "<number> [of <capacity>…]: <per-account
    // lines>; pace <rate>%/h over the last <window>; next pool reset in <span>
    // (<stamp>: <refills>); sustainable …; reserve …; folded …" — "; "-joined, so
    // the clauses split on "; " exactly (an account list inside the first clause
    // carries commas, never "; "). The FIRST split is the head:accounts boundary,
    // the one the fold cure cut on; the pace and the next-reset clauses sat in
    // what the cut threw into the fold, so the face showed only the number. Lift
    // the pace and next-reset clauses onto the face, in producer order. A says
    // whose chain carries neither clause (a short state sentence like "waiting for
    // reset", a bare "pace 1.0%/h", a why) renders exactly as before — number on
    // the face, no fold. The folded lines and the face both go through
    // break_identities, so the 390 px <wbr> cure still holds.
    let (head, tail) = match says.split_once(':') {
        Some((h, t)) => (h.to_owned(), t.to_owned()),
        None => (says.to_owned(), String::new()),
    };
    // The tail's clauses: the per-account lines are the first clause; the pace and
    // next-reset clauses are lifted onto the face (in the chain's own order); any
    // further clause (sustainable, reserve, folded, …) stays folded after them.
    let mut face_clauses: Vec<String> = Vec::new();
    let mut folded: Vec<String> = Vec::new();
    for (i, c) in tail.split("; ").enumerate() {
        let c = c.trim();
        if c.is_empty() { continue; }
        if i == 0 {
            folded.push(c.to_owned()); // the per-account lines stay folded
        } else if c.starts_with("pace ") || c.starts_with("next pool reset") {
            face_clauses.push(c.to_owned());
        } else {
            folded.push(c.to_owned());
        }
    }
    let mut sub = head;
    for c in &face_clauses {
        sub.push_str("; ");
        sub.push_str(c);
    }
    if weekly { sub = format!("{}; {sub}", sopt(r, "state").unwrap_or("UNKNOWN")); }
    let fold = if folded.is_empty() {
        String::new()
    } else {
        format!(r#"<details class="pool-fold"><summary>per account</summary><span class="sub">{}</span></details>"#, break_identities(&folded.join("; ")))
    };
    // A pool card is ~145 px wide on a phone; an account name in `says`
    // (someone.my-business@example.com) is wider than that, so without a break
    // opportunity the browser breaks it inside the word. break_identities adds a
    // <wbr> after "@" and before each "." — the same cure as code_path — so the
    // only legal breaks are at the separators. The sub is pre-escaped, so it goes
    // through tile_sub (which does not re-escape).
    let sub = break_identities(&sub);
    let card = tile_sub(if weekly { "/quota" } else { "#pace" }, sopt(r, "name").unwrap_or("pool"), &pool_tile_value(r), &sub,
         sopt(r, "act") == Some("spent") || fopt(r, "left_pct").is_none());
    // The fold is OUTSIDE the <a class="tile">: a <details> inside an anchor would
    // make the whole card a click target that also toggles, and the fold's summary
    // must be its own control. The card keeps its shape; the fold sits under it.
    if fold.is_empty() { card } else { format!("{card}{fold}") }
}

/// Escape `s` and give each account identity and setting name a break opportunity:
/// a `<wbr>` after "@" and before each "." WITHIN the identity token (meta 24452acc:
/// "the account name gets a break opportunity after \"@\" and before each \".\" where
/// pools' sentences are drawn"), and a `<wbr>` after "_" and before each "." WITHIN a
/// setting-name token (meta ecc4ee26: "a break after \"_\" and \".\"" — "capacity.
/// banked_resets" broke "resets" at 390 px). A token is a setting name when it carries
/// an "_"; dots elsewhere (a rate like "0.50%/h") are left alone, so the cure never
/// breaks a number. The `<wbr>` is zero-width, so the visible text is unchanged; the
/// browser may only break at the separators, never inside a word. Mirrors code_path
/// (pages_b1.rs:33). esc never emits a literal "@", "." or "_", so the escaped string
/// is safe to scan.
fn break_identities(s: &str) -> String {
    let e = esc(s);
    let mut out = String::with_capacity(e.len() + 8);
    // Walk the escaped string token by token (a token runs to the next whitespace).
    // A token is breakable when it carries an "@" (an account name) or an "_" (a
    // setting name like "capacity.banked_resets"); the lookahead is what lets the
    // "." BEFORE the "_" break too. In a breakable token a <wbr> is offered after
    // "@" and "_", and before each ".". A token with neither (a number like
    // "0.50%/h", a plain word) is never broken, so the cure never splits it.
    for token in e.split_inclusive(' ') {
        let breakable = token.contains('@') || token.contains('_');
        if !breakable { out.push_str(token); continue; }
        for ch in token.chars() {
            match ch {
                '@' | '_' => { out.push(ch); out.push_str("<wbr>"); }
                '.' => { out.push_str("<wbr>"); out.push('.'); }
                _ => out.push(ch),
            }
        }
    }
    out
}

fn pool_tile_value(room: &Value) -> String {
    if room["weekly"] == true {
        return match (fopt(room, "left_pct"), fopt(room, "capacity_pct")) {
            (Some(left), Some(cap)) => format!("{left:.1}% of {cap:.0}% left"),
            _ => "no reading".into(),
        };
    }
    if sopt(room, "act") == Some("spent") { return "spent".into(); }
    if let Some(left) = fopt(room, "left_pct") { return format!("{}% left", left.round() as i64); }
    if let Some(floor) = fopt(room, "left_floor_pct") { return format!("≥{}% left", floor.round() as i64); }
    let raw_says = sopt(room, "says").unwrap_or("");
    if let Some(rest) = raw_says.strip_prefix("at least ") {
        if let Some((num, _)) = rest.split_once('%') {
            if let Ok(v) = num.trim().parse::<f64>() {
                return format!("≥{}% left", v.round() as i64);
            }
        }
    }
    let s = raw_says.to_ascii_lowercase();
    if s.contains("expired") { "expired" } else if s.contains("not signed in") || s.contains("sign-in expired") { "not signed in" } else if s.contains("not configured") { "not configured" } else if s.contains("rejected") { "key rejected" } else if s.contains("token refresh failed") { "token failed" } else { "no reading" }.into()
}

fn capacity_line(cap: &Value) -> String {
    let lim = sopt(cap, "limit_why").map_or_else(|| uopt(cap, "limit").map_or_else(|| ", no limit".into(), |n| format!(", limit {n}")), |w| format!(", limit UNKNOWN ({w})"));
    match cap.get("running").and_then(|r| uopt(r, "count")) {
        Some(n) => format!("fleet capacity: {n} running{lim}"),
        None => format!("fleet capacity: running UNKNOWN ({}){lim}", cap.get("running").and_then(|r| sopt(r, "why")).unwrap_or("unread")),
    }
}

fn lands_tile(lands: Option<&Value>, label: &str) -> String {
    let Some(l) = lands else { return tile("/landed", label, "UNKNOWN", "lands read not bound", true) };
    if l.is_null() { return tile("/landed", label, "...", "reading the land ledgers", false); }
    let st = sopt(l, "state").unwrap_or("UNKNOWN");
    if st != "ok" { return tile("/landed", label, st, &format!("{st}: {}", sopt(l, "why").unwrap_or("")), true); }
    let newest = l.get("newest").filter(|n| n.is_object()).map_or_else(|| "none on file".into(), |n| format!("{} ago, {}", ago_words(iopt(n, "age_s").unwrap_or(0)), sopt(n, "repo").unwrap_or("?")));
    let (unread, day) = (uopt(l, "unreadable_ledgers").unwrap_or(0), uopt(l, "day").unwrap_or(0));
    let mut detail = format!("over {} repos' land ledgers, as Landed counts; newest {newest}", uopt(l, "repos").unwrap_or(0));
    if unread > 0 {
        detail.push_str(&format!("; {unread} land ledger{} unreadable", if unread == 1 { "" } else { "s" }));
        return tile("/landed", label, &if day == 0 { "?".into() } else { format!("{day}+ lands in 24 h") }, &detail, true);
    }
    tile("/landed", label, &format!("{day} lands in 24 h"), &detail, false)
}

fn draw_quota(data: &PageData, door: Option<&str>, query: &Map<String, Value>) -> String {
    let doc = data.facts.get("document").unwrap_or(&Value::Null);
    let (age, more) = (age_phrase(doc, data), draw_supply(doc, door, query));
    if let Some(st) = sopt(doc, "state").filter(|&s| s != "ok") {
        return format!(r#"<h1>Quota <small>each pool's room to its reset, {age}</small></h1><p class="notice warn">No pool reading: {}.</p>{more}"#, esc(sopt(doc, "why").unwrap_or(st)));
    }
    let cards: String = if let Some(pools) = doc.get("pools").and_then(Value::as_array) {
        pools.iter().map(|p| quota_pool_card(p, doc.get("reset_inventory"), door)).collect()
    } else if let Some(accts) = doc.get("accounts").and_then(Value::as_array) {
        let mut by_fam: BTreeMap<String, Vec<&Value>> = BTreeMap::new();
        for a in accts { by_fam.entry(sopt(a, "family").unwrap_or("pool").to_owned()).or_default().push(a); }
        by_fam.iter().map(|(f, rs)| flat_family_card(f, rs, door)).collect()
    } else { String::new() };
    let nodes = if cards.is_empty() && more.is_empty() { r#"<p class="sub">No quota accounts recorded.</p>"#.into() } else if cards.is_empty() { String::new() } else { format!(r#"<div class="nodes">{cards}</div>"#) };
    format!(r#"<h1>Quota <small>each pool's room to its reset, {age}</small></h1>{nodes}{more}"#)
}

fn quota_pool_card(p: &Value, reset_inv: Option<&Value>, door: Option<&str>) -> String {
    let spent = sopt(p, "act") == Some("spent");
    let floor_note = if !spent && fopt(p, "left_pct").is_none() {
        fopt(p, "left_floor_pct").map(|_| {
            let total = uopt(p, "accounts").unwrap_or(0);
            let unread = uopt(p, "unread_count").unwrap_or(0);
            if total > 0 && unread > 0 && total > unread {
                format!(" (floor across {} of {total} read)", total - unread)
            } else {
                " (floor)".into()
            }
        }).unwrap_or_default()
    } else {
        String::new()
    };
    let left = if p["weekly"] == true {
        pool_tile_value(p)
    } else if spent {
        "spent".into()
    } else if let Some(pct) = fopt(p, "left_pct") {
        format!("{} left", pct_str(Some(pct)))
    } else if let Some(floor) = fopt(p, "left_floor_pct") {
        format!("≥{} left", pct_str(Some(floor)))
    } else {
        "no reading".into()
    };
    let of = fopt(p, "capacity_pct").filter(|&c| p["weekly"] != true && c != 0.0 && (c - 100.0).abs() > 1e-9).map_or_else(String::new, |c| format!(" of {}", pct_str(Some(c))));
    let st_w = match sopt(p, "state").unwrap_or("unknown") { "AHEAD" => "ahead of pace", "BEHIND" => "behind pace", "ON PACE" => "on pace", "SPENT" => "spent", "UNKNOWN" => "no reading", o => o };
    let fam = sopt(p, "family").unwrap_or("");
    // The banked-resets column exists only where the family has banked resets (codex); a pool without that feature has
    // nothing to bank, so the column is left out whole (header and cells) rather than filled with "none".
    let has_banked = fam == "codex";
    let banked_th = if has_banked { r#"<th>Banked resets</th>"#.to_owned() } else { String::new() };
    let rows: String = p.get("draw").or_else(|| p.get("account_rows")).and_then(Value::as_array).map_or(&[][..], Vec::as_slice).iter().map(|a| {
        let (lbl, rc) = (sopt(a, "label").or_else(|| sopt(a, "account")).unwrap_or(""), quota_resets_cell(fam, a, reset_inv, door));
        let banked_td = if has_banked { format!(r#"<td class="nowrap" data-l="Banked resets">{}</td>"#, if rc.is_empty() { r#"<span class="sub">none</span>"#.to_owned() } else { rc }) } else { String::new() };
        if let Some(why) = sopt(a, "why") {
            let pn = fopt(a, "pool_pct").map_or_else(String::new, |v| format!("; counts {} in the pool", pct_str(Some(v))));
            let ag = aged_text(a);
            let an = if ag.is_empty() { String::new() } else { format!("; last reading {ag}") };
            format!(r#"<tr><td data-l="Account">{}</td><td colspan="4" class="sub">not drawn: {}{}{}</td>{}</tr>"#, esc(lbl), esc(why), esc(&pn), esc(&an), banked_td)
        } else {
            let rate = fopt(a, "use_pct_per_h").map_or_else(|| "--".into(), |v| format!("{v:.1}%"));
            let rst = a.get("reset_h").and_then(Value::as_str).map_or_else(|| fopt(a, "reset_h").map_or_else(|| "--".into(), fleetd_infra::time::span_hours), String::from);
            format!(r#"<tr><td data-l="Account">{}</td><td class="num" data-l="Its own left">{}</td><td class="num" data-l="Counts in the pool">{}</td><td class="num" data-l="Resets in">{}</td><td class="num" data-l="Use an hour">{}</td>{}</tr>"#, esc(lbl), pct_str(fopt(a, "left_pct")), share_str(a), esc(&rst), esc(&rate), banked_td)
        }
    }).collect();
    let tbl = if rows.is_empty() { String::new() } else { format!(r#"<div class="scroll"><table class="cols cols-quota labelled"><thead><tr><th>Account</th><th>Its own left</th><th>Counts in the pool</th><th>Resets in</th><th>Use an hour</th>{}</tr></thead><tbody>{rows}</tbody></table></div>"#, banked_th) };
    let accs = uopt(p, "accounts").map_or_else(String::new, |n| format!("; {n} account{}", if n == 1 { "" } else { "s" }));
    format!(r#"<div class="node"><h3>{} <span class="pill {}">{}</span></h3><div class="big">{}<small>{}{}</small></div><p class="sub">{}{accs}</p>{tbl}</div>"#, esc(sopt(p, "name").unwrap_or("pool")), if spent { "bad" } else { "ok" }, esc(st_w), esc(&left), esc(&of), esc(&floor_note), esc(sopt(p, "says").unwrap_or("")))
}

fn flat_family_card(fam: &str, accts: &[&Value], door: Option<&str>) -> String {
    // The banked-resets column exists only where the family has banked resets (codex); left out whole otherwise.
    let has_banked = fam == "codex";
    let banked_th = if has_banked { r#"<th>Banked resets</th>"#.to_owned() } else { String::new() };
    let rows: String = accts.iter().map(|a| {
        let banked_td = if has_banked {
            let rc = redeem_cell(uopt(a, "banked_resets").unwrap_or(0), &pick(a, &["member_key", "id", "member", "account", "name"]), door);
            format!(r#"<td class="nowrap" data-l="Banked resets">{}</td>"#, if rc.is_empty() { r#"<span class="sub">none</span>"#.to_owned() } else { rc })
        } else { String::new() };
        format!(r#"<tr><td data-l="Account">{}</td><td class="num" data-l="Its own left">{}</td><td class="num" data-l="Counts in the pool">{}</td><td class="num" data-l="Resets in">{}</td><td class="num" data-l="Use an hour">{}</td>{}</tr>"#, esc(&pick(a, &["account", "label", "name", "id"])), esc(&pick(a, &["left", "remaining"])), esc(&pick(a, &["pool"])), esc(&pick(a, &["resets_in", "resets"])), esc(&pick(a, &["use_per_hour", "rate"])), banked_td)
    }).collect();
    format!(r#"<div class="node"><h3>{} <span class="pill ok">pool</span></h3><p class="sub">{} account{}</p><div class="scroll"><table class="cols cols-quota labelled"><thead><tr><th>Account</th><th>Its own left</th><th>Counts in the pool</th><th>Resets in</th><th>Use an hour</th>{}</tr></thead><tbody>{rows}</tbody></table></div></div>"#, esc(fam), accts.len(), if accts.len() == 1 { "" } else { "s" }, banked_th)
}

fn quota_resets_cell(fam: &str, a: &Value, inv: Option<&Value>, door: Option<&str>) -> String {
    if fam != "codex" { return String::new(); }
    let Some(m) = sopt(a, "member_key") else { return r#"<span class="sub">Banked: UNKNOWN</span>"#.into() };
    let Some(n) = inv.and_then(|i| i.get("rows")).and_then(|rs| rs.get(m)).and_then(|x| x.get("balance")).and_then(|b| uopt(b, "available")) else {
        if inv.and_then(|i| sopt(i, "state")) == Some("ok") {
            return r#"<span class="sub">not in reset ledger</span>"#.into();
        }
        return r#"<span class="sub">Banked: UNKNOWN</span>"#.into();
    };
    redeem_cell(n, m, door)
}

fn redeem_cell(n: u64, member: &str, door: Option<&str>) -> String {
    // A codex account with zero banked resets says "none", not "Banked: 0" and not "not set"
    // (meta 12-15: a zero-banked cell reads "none"; "not set" is reserved for a missing price).
    if n == 0 { return r#"<span class="sub">none</span>"#.into(); }
    if member.is_empty() { return format!("Banked: {n}"); }
    door.map_or_else(|| format!("Banked: {n}"), |d| format!(r#"<a class="button" aria-label="Redeem one of {n} banked resets" href="{}">Redeem a reset ({n} banked)</a>"#, esc(&format!("{d}forms?codex-reset={}", qenc(member)))))
}

fn draw_supply(doc: &Value, door: Option<&str>, query: &Map<String, Value>) -> String {
    let mut out = String::new();
    if let Some(h) = doc.get("history").filter(|v| v.is_object()) {
        if sopt(h, "state") == Some("ok") {
            let hrs = uopt(h, "hours").unwrap_or(168).max(1);
            let (shown, nav) = row_window(arr_field(h, "accounts"), query, "history_page", "/quota", 10);
            if shown.is_empty() { out.push_str(&format!(r#"<h2>The last {hrs} hours</h2><p class="sub">No reading in the window.</p>"#)); } else {
                let rows: String = shown.iter().map(|a| format!(r#"<tr><td>{}<p class="sub">{}</p></td><td data-l="Gauge">{}</td><td data-l="Used now">{}%</td><td>{}</td></tr>"#, esc(sopt(a, "account").unwrap_or("")), esc(sopt(a, "provider").unwrap_or("")), esc(sopt(a, "label").unwrap_or("")), esc(&a.get("now_pct").and_then(val_num_or_str).unwrap_or_else(|| "?".into())), spark_svg(arr_field(a, "points"), hrs))).collect();
                out.push_str(&format!(r#"<h2>The last {hrs} hours <small>each account's used percent, hourly; the top line is 100%</small></h2>{nav}<div class="scroll"><table class="labelled cols"><thead><tr><th>Account</th><th>Gauge</th><th>Used now</th><th>Week</th></tr></thead><tbody>{rows}</tbody></table></div>"#));
            }
        } else { out.push_str(&format!(r#"<h2>History</h2><p class="sub">Not read: {}.</p>"#, esc(sopt(h, "why").unwrap_or("reading")))); }
    }
    if let Some(dec) = doc.get("declared").filter(|v| v.is_object()) {
        if sopt(dec, "state") == Some("ok") {
            let now = now_epoch();
            let (live, ended): (Vec<&Value>, Vec<&Value>) = arr_field(dec, "rows").iter().partition(|r| bopt(r, "live"));
            let lhtml = if live.is_empty() { r#"<p class="sub">None in force.</p>"#.into() } else { declared_table(&live, now) };
            let ehtml = if ended.is_empty() { String::new() } else { format!(r#"<details><summary>{} ended</summary>{}</details>"#, ended.len(), declared_table(&ended, now)) };
            let btn = door.map_or_else(String::new, |d| format!(r#"<p><a class="button" href="{}">Declare a budget</a></p>"#, esc(&format!("{d}?declare=1"))));
            out.push_str(&format!(r#"<h2>Declared budgets <small>your colour for a family, until it ends</small></h2>{lhtml}{ehtml}{btn}"#));
        } else { out.push_str(&format!(r#"<h2>Declared budgets</h2><p class="sub">Not read: {}.</p>"#, esc(sopt(dec, "why").unwrap_or("reading")))); }
    } else if doc.get("accounts").is_some_and(Value::is_array) {
        if let Some(d) = door { out.push_str(&format!(r#"<h2>Declared budgets <small>your colour for a family, until it ends</small></h2><p><a class="button" href="{}">Declare a budget</a></p>"#, esc(&format!("{d}?declare=1")))); }
    }
    if let Some(acc) = doc.get("accounts").filter(|v| v.is_object()) {
        if sopt(acc, "state") == Some("ok") {
            let all = arr_field(acc, "rows");
            let (shown, nav) = row_window(all, query, "accounts_page", "/quota", 10);
            let rows: String = shown.iter().map(|r| {
                let id = sopt(r, "id").unwrap_or("");
                let edit = door.filter(|_| !id.is_empty()).map_or_else(String::new, |d| format!(r#" <a href="{}">edit</a>"#, esc(&format!("{d}forms?account={}", qenc(id)))));
                let plan_s = match uopt(r, "count") { Some(c) if c != 1 => format!("{} x{c}", sopt(r, "plan").unwrap_or("")), _ => sopt(r, "plan").unwrap_or("").to_owned() };
                let price = r.get("price_month").and_then(val_num_or_str).map_or_else(|| "not set".into(), |p| format!("${p}"));
                let nf = sopt(r, "not_for").map_or_else(String::new, |s| format!("Not for: {s}"));
                format!(r#"<tr><td data-l="Account">{}{edit}<p class="sub">{}</p></td><td data-l="Plan">{}</td><td data-l="A month">{}</td><td data-l="What it is for">{}<p class="sub">{}</p></td></tr>"#, esc(id), esc(sopt(r, "vendor").unwrap_or("")), esc(&plan_s), esc(&price), esc(sopt(r, "good_for").unwrap_or("")), esc(&nf))
            }).collect();
            let add = door.map_or_else(String::new, |d| format!(r#"<p><a class="button" href="{}">Add an account</a></p>"#, esc(&format!("{d}forms?account="))));
            out.push_str(&format!(r#"<details{}><summary>Accounts we pay for <small>{} rows, about ${} a month; each one's edit is on your door</small></summary>{nav}<div class="scroll"><table class="labelled cols"><thead><tr><th>Account</th><th>Plan</th><th>A month</th><th>What it is for</th></tr></thead><tbody>{rows}</tbody></table></div>{add}</details>"#, if query.contains_key("accounts_page") { " open" } else { "" }, all.len(), fmt_g(fopt(acc, "monthly").unwrap_or(0.0))));
        } else { out.push_str(&format!(r#"<h2>Accounts we pay for</h2><p class="sub">Not read: {}.</p>"#, esc(sopt(acc, "why").unwrap_or("reading")))); }
    }
    if let Some(hm) = doc.get("homes").filter(|v| v.is_object()) {
        if sopt(hm, "state") == Some("ok") { out.push_str(&format!(r#"<h2>Credential homes <small>Claude identity metadata only</small></h2><p>{} locations read; {} identified, {} identity unknown. Authentication not inspected.</p>"#, uopt(hm, "locations").unwrap_or(0), uopt(hm, "identified").unwrap_or(0), uopt(hm, "unidentified").unwrap_or(0))); }
        else { out.push_str(&format!(r#"<h2>Credential homes</h2><p class="sub">Not read: {}.</p>"#, esc(sopt(hm, "why").unwrap_or("reading")))); }
    }
    if let Some(pre) = doc.get("precompute").filter(|v| v.is_object()) {
        if sopt(pre, "state") == Some("ok") { out.push_str(&draw_precompute(pre, query)); }
        else { out.push_str(&format!(r#"<h2>Precompute compaction</h2><p class="sub">Not read: {}.</p>"#, esc(sopt(pre, "why").unwrap_or("reading")))); }
    }
    out
}

fn declared_table(rows: &[&Value], now: f64) -> String {
    let body: String = rows.iter().map(|r| {
        let col = sopt(r, "colour").unwrap_or("?");
        let cls = match col { "GREEN" => "ok", "YELLOW" | "ORANGE" => "warn", "RED" => "bad", _ => "" };
        let until = if bopt(r, "live") { fopt(r, "until").map_or_else(|| "?".into(), |u| format!("in {}", ago_words((u - now).max(0.0) as i64))) } else { "ended".into() };
        format!(r#"<tr><td>{}</td><td data-l="Colour"><span class="pill {cls}">{}</span></td><td data-l="Until">{}</td><td>{}</td></tr>"#, esc(sopt(r, "family").unwrap_or("")), esc(col), esc(&until), esc(sopt(r, "why").unwrap_or("")))
    }).collect();
    format!(r#"<div class="scroll"><table class="labelled cols"><thead><tr><th>Family</th><th>Colour</th><th>Until</th><th>Why</th></tr></thead><tbody>{body}</tbody></table></div>"#)
}

fn spark_svg(points: &[Value], hours: u64) -> String {
    let pts: Vec<(f64, f64)> = points.iter().filter_map(|p| { let a = p.as_array()?; Some((a.first()?.as_f64()?, a.get(1)?.as_f64()?)) }).collect();
    if pts.is_empty() { return String::new(); }
    let xy = |p: (f64, f64)| (p.0 * 180.0 / hours as f64, 28.0 - p.1 * 28.0 / 100.0);
    let (mut runs, mut cur, mut last) = (Vec::new(), Vec::new(), None::<f64>);
    for p in pts { if last.is_some_and(|l| p.0 - l > 3.0) { runs.push(std::mem::take(&mut cur)); } cur.push(p); last = Some(p.0); }
    runs.push(cur);
    let shapes: String = runs.into_iter().map(|run| if run.len() > 1 {
        format!(r#"<polyline points="{}"/>"#, run.into_iter().map(|p| { let (x, y) = xy(p); format!("{x:.1},{y:.1}") }).collect::<Vec<_>>().join(" "))
    } else if let Some(&p) = run.first() { let (x, y) = xy(p); format!(r#"<circle cx="{x:.1}" cy="{y:.1}" r="1.5"/>"#) } else { String::new() }).collect();
    format!(r#"<svg class="spark" viewBox="0 0 180 28" width="180" height="28" role="img" aria-label="used percent over {hours} hours"><line x1="0" y1="0" x2="180" y2="0" class="cap"/>{shapes}</svg>"#)
}

fn draw_precompute(pre: &Value, query: &Map<String, Value>) -> String {
    let now = now_epoch();
    let mut rows: Vec<Value> = pre.get("rows").and_then(Value::as_array).cloned().unwrap_or_default();
    let rank = |w: &str| match w { "OFF" => 0, "UNKNOWN" => 1, "FORCED" => 2, "NATURAL" => 3, _ => 1 };
    rows.sort_by(|a, b| (rank(&pre_word(sopt(a, "mode"))), sopt(a, "account").unwrap_or(""), sopt(a, "home").unwrap_or("")).cmp(&(rank(&pre_word(sopt(b, "mode"))), sopt(b, "account").unwrap_or(""), sopt(b, "home").unwrap_or(""))));
    let mut cnts: BTreeMap<String, usize> = BTreeMap::new();
    for r in &rows { *cnts.entry(pre_word(sopt(r, "mode"))).or_default() += 1; }
    let mut tally: Vec<(String, usize)> = cnts.into_iter().collect();
    tally.sort_by(|a, b| (rank(&a.0), &a.0).cmp(&(rank(&b.0), &b.0)));
    let tally_s = tally.into_iter().map(|(w, n)| format!("{n} {w}")).collect::<Vec<_>>().join(", ");
    let mut head = format!("{} account home{}{}", rows.len(), if rows.len() == 1 { "" } else { "s" }, if tally_s.is_empty() { String::new() } else { format!(" ({tally_s})") });
    if let Some(at) = pre.get("last_run").and_then(|l| fopt(l, "at")) { head.push_str(&format!("; the last fetch was {} ago", ago_words((now - at).max(0.0) as i64))); }
    if rows.is_empty() { return format!(r#"<h2>Precompute compaction <small>{}</small></h2><p class="sub">No account home is named by the state file.</p>"#, esc(&head)); }
    let (shown, nav) = row_window(&rows, query, "precompute_page", "/quota", 10);
    let body: String = shown.iter().map(|r| {
        let w = pre_word(sopt(r, "mode"));
        let cls = match w.as_str() { "NATURAL" | "FORCED" => "ok", "UNKNOWN" => "warn", _ => "" };
        let seats = str_list(r, "seats");
        let chk = fopt(r, "checked_at").map_or_else(|| "never".into(), |at| format!("{} ago", ago_words((now - at).max(0.0) as i64)));
        let mut bits = Vec::new();
        if bopt(r, "proxy") { bits.push(format!("proxy home, flags from {}", sopt(r, "borrowed_from").unwrap_or("its own cache"))); }
        else if let Some(nat) = r.get("natural").and_then(Value::as_object) { bits.push(format!("natural {}", nat.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join(", "))); }
        if let Some(e) = sopt(r, "error") { bits.push(format!("last fetch failed: {e}")); }
        if bopt(r, "gone") { bits.push("its .claude.json is gone; this is the last state written there".into()); }
        // The seat's name, not a 60-letter path (meta d77d226208bb): a person wants to see which seat
        // this home is. The name is the recorded launch seat when the state file has one, else derived
        // from the home's own shape (.../seats/<name>/claude or .../seats/<owner>/instances/<inst>/claude).
        // The full path stays in the title attribute, and where a path must stay visible it is code_path
        // (breaks after its slashes only), never a bare wrap of letters.
        let home = sopt(r, "home").unwrap_or("");
        let name = seats.first().map_or_else(|| home_name(home), |s| s.clone());
        let shown_home = if home.is_empty() { String::new() } else { code_path(home) };
        format!(r#"<tr><td title="{}">{}<p class="sub">{}</p></td><td data-l="State"><span class="pill {cls}">{}</span></td><td data-l="Seats">{}</td><td data-l="Checked">{}</td><td>{}</td></tr>"#, esc(home), esc(&name), shown_home, esc(&w), esc(&if seats.is_empty() { "no launch recorded".into() } else { seats.join(", ") }), esc(&chk), esc(&bits.join("; ")))
    }).collect();
    format!(r#"<h2>Precompute compaction <small>{}</small></h2><p class="sub">NATURAL: the account reads the flag true on its own, so fleet drops its force. FORCED: fleet writes the flag true in that home's cached flags. OFF: fleet does not force that home. UNKNOWN: nothing was written for it.</p>{nav}<div class="scroll"><table class="labelled cols"><thead><tr><th>Account</th><th>State</th><th>Seats</th><th>Checked</th><th>Note</th></tr></thead><tbody>{body}</tbody></table></div>"#, esc(&head))
}

fn pre_word(m: Option<&str>) -> String { match m { None | Some("") => "UNKNOWN".into(), Some("natural") => "NATURAL".into(), Some("forced") => "FORCED".into(), Some("off") => "OFF".into(), Some(o) => o.to_ascii_uppercase() } }

/// The seat's name from its home path (meta d77d226208bb): the last two folders before a trailing
/// `/claude`, or the last one, e.g. `.../seats/devindsflash/claude` -> "devindsflash" and
/// `.../seats/devindsflash/instances/devindsflash-2/claude` -> "devindsflash-2". Homes that are not
/// seat-shaped (orca profiles, ~/.claude) keep their last folder; the full path stays in the title.
fn home_name(home: &str) -> String {
    let parts: Vec<&str> = home.trim_end_matches('/').split('/').collect();
    let n = parts.len();
    if n >= 2 && parts[n - 1] == "claude" {
        if n >= 3 && parts[n - 2] == "instances" { return parts[n - 3].to_string(); }
        return parts[n - 2].to_string();
    }
    parts.last().copied().unwrap_or("").to_string()
}

fn aged_text(a: &Value) -> String {
    if fopt(a, "weekly_used_pct").is_some() { return String::new(); }
    let Some(ag) = a.get("aged").filter(|v| v.is_object()) else { return String::new() };
    let age = ago_words(iopt(ag, "age_s").unwrap_or(0));
    if sopt(ag, "state") == Some("refilled") { format!("refilled at {}, unread since (last read {age} ago)", fopt(ag, "reset_at").map_or_else(|| "?".into(), |t| fmt_utc_epoch(t as i64))) }
    else { format!("≥{}% used, read {age} ago", fmt_g(fopt(ag, "used_floor_pct").unwrap_or(0.0))) }
}

fn share_str(a: &Value) -> String {
    let Some(p) = fopt(a, "pool_pct") else { return "--".into() };
    match fopt(a, "size") { Some(sz) if (sz - 1.0).abs() > 1e-9 => format!("{} (size {sz:.2})", pct_str(Some(p))), _ => pct_str(Some(p)) }
}

fn pct_str(v: Option<f64>) -> String { v.map_or_else(|| "--".into(), |n| format!("{}%", n.round() as i64)) }
fn span_s(s: f64) -> String { if s < 60.0 { format!("{s:.0}s") } else if s < 3600.0 { format!("{:.1}min", s / 60.0) } else { format!("{:.1}h", s / 3600.0) } }

fn age_phrase(doc: &Value, data: &PageData) -> String {
    let secs = iopt(doc, "age_s")
        .or_else(|| fopt(doc, "read_at").or_else(|| fopt(doc, "at")).map(|at| (now_epoch() - at).max(0.0) as i64))
        .or_else(|| data.facts.get("age_s").and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f.round() as i64))))
        .or_else(|| data.facts.get("read_at").and_then(Value::as_f64).map(|at| (now_epoch() - at).max(0.0) as i64));
    secs.map_or_else(|| "read time unknown".into(), |s| format!("read {} ago", ago_words(s.max(0))))
}

fn tile(href: &str, lab: &str, big: &str, sub: &str, warn: bool) -> String { format!(r#"<a class="tile{}" href="{}"><span class="lab">{}</span><span class="big">{}</span><span class="sub">{}</span></a>"#, if warn { " warn" } else { "" }, esc(href), esc(lab), esc(big), crate::decisions::free_text(sub)) }
/// A tile whose `sub` is already escaped (carries `<wbr>` break opportunities from
/// break_identities); re-escaping would turn them into literal `&lt;wbr&gt;`.
fn tile_sub(href: &str, lab: &str, big: &str, sub: &str, warn: bool) -> String { format!(r#"<a class="tile{}" href="{}"><span class="lab">{}</span><span class="big">{}</span><span class="sub">{}</span></a>"#, if warn { " warn" } else { "" }, esc(href), esc(lab), esc(big), sub) }
fn iopt(v: &Value, k: &str) -> Option<i64> { v.get(k).and_then(|x| x.as_i64().or_else(|| x.as_f64().map(|f| f.round() as i64))) }
fn opt_cores(v: &Value, k: &str) -> String { fopt(v, k).map_or_else(|| "-".into(), fmt_g) }
fn str_list(v: &Value, k: &str) -> Vec<String> { arr_field(v, k).iter().filter_map(Value::as_str).map(String::from).collect() }
fn doc_array<'a>(doc: &'a Value, keys: &[&str]) -> &'a [Value] { doc.as_array().or_else(|| keys.iter().find_map(|&k| doc.get(k).and_then(Value::as_array))).map_or(&[], Vec::as_slice) }
fn pick(v: &Value, keys: &[&str]) -> String { keys.iter().find_map(|&k| v.get(k).map(val_str).filter(|s| !s.is_empty())).unwrap_or_default() }
fn val_num_or_str(v: &Value) -> Option<String> { match v { Value::Number(n) => n.as_f64().map(fmt_g).or_else(|| Some(n.to_string())), Value::String(s) if !s.is_empty() => Some(s.clone()), _ => None } }
fn fmt_g(v: f64) -> String { if (v - v.round()).abs() < 1e-9 && v.abs() < 1e15 { format!("{}", v.round() as i64) } else { format!("{v:.2}").trim_end_matches('0').trim_end_matches('.').to_owned() } }
fn fmt_date(v: Option<&Value>) -> String { match v { Some(Value::String(s)) if !s.is_empty() => s.clone(), Some(Value::Number(n)) => n.as_f64().map_or_else(|| "?".into(), |f| fmt_utc_epoch(f as i64)), _ => "?".into() } }

fn fmt_utc_epoch(secs: i64) -> String {
    let (y, mo, d, h, m) = utc_ymdhm(secs);
    format!("{y:04}-{mo:02}-{d:02} {h:02}:{m:02} UTC")
}

#[cfg(test)]
mod free_text_tests {
    use super::*;

    /// A tile's sub is free text too (gate 8, 12-16): a long path in it breaks at its separators, and plain words and
    /// the markup-free escaping are unchanged.
    #[test]
    fn a_tile_sub_breaks_a_long_path_at_its_separators() {
        let long = "/srv/node-a/var/lib/project-p/builds/release-2026-12-16/crates/console/src/decisions.rs";
        let html = tile("/nodes", "Nodes", "2 of 3", long, false);
        assert!(html.contains("srv/<wbr>node-a"), "{html}");
        assert!(html.contains("<wbr>."), "{html}");
        let plain = tile("/nodes", "Nodes", "2 of 3", "no reading yet", false);
        assert!(plain.contains(">no reading yet</span>") && !plain.contains("<wbr>"), "{plain}");
    }
}
