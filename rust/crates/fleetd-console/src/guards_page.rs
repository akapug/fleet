
use crate::backing::PageData;
use crate::decisions::DecisionStore;
use crate::owner_reads::read_settings_map;
use crate::owner_writes::{e400, e409, e503, set_setting, settings_product, WriteRes};
use crate::press::{form, END};
use crate::render::esc;
use fleetd_infra::guardmodes::{Mode, KEY};
use fleetd_store::settings::products::Product;
use fleetd_store::settings::products_write::{SetOpts, WordEdit};
use fleetd_store::settings::wordgrammar::OWNER_TURN_PASS_KINDS;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::LazyLock;

pub(crate) const ROUTE: &str = "/api/owner/guard";
pub(crate) const TURN_KEY: &str = "hooks.owner_turn_pass_kinds";
/// The three states of a guard, and the word on each button. On is the guard's name not standing in the setting.
fn states() -> [(&'static str, &'static str); 3] { [("on", "On"), (Mode::Note.word(), "Only a note"), (Mode::Off.word(), "Off")] }
#[derive(Deserialize)]
struct Sampled { wrong: u32, of: u32, #[serde(default)] note: String }
#[derive(Deserialize)]
pub(crate) struct Guard { pub(crate) id: String, purpose: String, lost: String, sampled: Option<Sampled>,
    /// Counted as a refusal, and no press changes it: it only shortens a long answer.
    #[serde(default)]
    fixed: bool,
    /// Its stops are not in the friction record, so the census has no number for it.
    #[serde(default)]
    uncounted: bool,
    /// One stop the sample found wrong, in our own words: anybody may read it.
    example: Option<String> }
#[derive(Deserialize)]
struct Shipped { sampled_on: String, guards: Vec<Guard>,
    /// Ids the week's record may still hold that no guard refuses under now: taken out of the code, or never a refusal.
    gone: Vec<String> }

static SHIPPED: LazyLock<Shipped> = LazyLock::new(|| {
    serde_json::from_str(fleetd_infra::tree_text!(include_str!("../../fleetd-release/src/shipped_guards.json")))
        .unwrap_or_else(|_| Shipped { sampled_on: String::new(), guards: Vec::new(), gone: Vec::new() })
});

/// The mode the setting holds for one guard. Anything but the two words is on.
fn mode_of(modes: Option<&Value>, id: &str) -> &'static str {
    let held = modes.and_then(|m| m.get(id)).and_then(Value::as_str);
    [Mode::Note, Mode::Off].into_iter().map(Mode::word).find(|w| held == Some(*w)).unwrap_or("on")
}

/// The census names a refusal by (guard, check). The list's id of it: the two hook guards hold one check per rule or part
/// of a rule, listed as `rule` or `rule/part`; a commit or push check is its own guard, its parts `guard/part`.
fn id_of(guard: &str, check: &str) -> String {
    if matches!(guard, "argv-guard" | "stop-guard") {
        let part = format!("/{check}");
        SHIPPED.guards.iter().find(|g| g.id == check || g.id.ends_with(&part)).map_or_else(|| check.to_owned(), |g| g.id.clone())
    } else if guard == "store" {
        // The store's own gate writes its row with no part name (fleetd-store store_cmd_write.rs).
        "store/guarded-loosening".to_owned()
    } else if check == "(unlabeled)" || check == guard {
        guard.to_owned()
    } else {
        format!("{guard}/{check}")
    }
}

struct Line<'a> { id: String, known: Option<&'a Guard>, refusals: u64 }

fn lines(doc: &Value) -> Vec<Line<'_>> {
    let mut counts: BTreeMap<String, u64> = BTreeMap::new();
    for (guard, checks) in doc["checks"].as_object().into_iter().flatten() {
        for (check, n) in checks.as_object().into_iter().flatten() {
            *counts.entry(id_of(guard, check)).or_default() += n.as_u64().unwrap_or(0);
        }
    }
    let mut out: Vec<Line<'_>> = SHIPPED.guards.iter().map(|g| {
        let refusals = counts.remove(&g.id).unwrap_or_default();
        Line { id: g.id.clone(), known: Some(g), refusals }
    }).collect();
    // A guard the list does not know still gets its line, so a new one cannot hide.
    out.extend(counts.into_iter().filter(|(id, _)| !SHIPPED.gone.contains(id)).map(|(id, refusals)| Line { id, known: None, refusals }));
    out.sort_by(|a, b| b.refusals.cmp(&a.refusals).then_with(|| a.id.cmp(&b.id)));
    out
}

fn grouped(n: u64) -> String {
    let digits = n.to_string();
    digits.chars().enumerate().fold(String::new(), |mut out, (i, c)| {
        if i > 0 && (digits.len() - i).is_multiple_of(3) { out.push(','); }
        out.push(c);
        out
    })
}

fn times(n: u64) -> String { format!("<b>{}</b> {}", grouped(n), if n == 1 { "refusal" } else { "refusals" }) }

/// What a press says he saw: the line's state, with the end its setting held then. Another state or another end is stale.
pub(crate) fn seen(state: &str, end: Option<f64>) -> String { json!([state, end]).to_string() }

/// When the whole value of `key` ends by itself, if it does.
pub(crate) fn key_end(product: &Product, key: &str) -> Option<f64> {
    product.lookup(key, None).and_then(|(_, source)| crate::pages_tail::end_of(&source))
}

/// The buttons of one line, the present one marked. `ask`: the word that asks once before it is pressed, and its question.
pub(crate) fn presses(out: &mut String, route: &str, key: &str, hidden: &Value, words: &[(&str, &str)], held: &str, ask: Option<(&str, String)>) {
    out.push_str(&form(route, key, hidden));
    for &(word, label) in words {
        let ask = ask.as_ref().filter(|a| a.0 == word && held != word).map_or_else(String::new, |a| format!(r#" class="risky" data-ask="{}""#, esc(&a.1)));
        let _ = write!(out, r#"<button name="mode" value="{word}" aria-pressed="{}"{ask}>{label}</button>"#, word == held);
    }
    out.push_str(END);
}

/// What each kind a directed turn may pass opens, in our words. The kinds themselves are the setting's own
/// (`OWNER_TURN_PASS_KINDS`); this order puts the four that cannot be taken back last, and a kind with no words first.
const OPENS: [(&str, &str); 8] = [
    ("cost", "heavy or very long commands on the shared computer"),
    ("file", "writing protected files and what the other file guards stop"),
    ("git", "changing the shared copy, or work another agent set aside"),
    ("landing", "rewriting the main history, or a push to an unknown address"),
    ("money", "opens paid GitHub jobs and the most expensive model"),
    ("login", "opens reading passwords and keys, and your own door"),
    ("public", "opens pushing and posting where anyone can read"),
    ("delete", "opens deleting folders and unsaved work for good"),
];

fn turn_words() -> [(&'static str, &'static str); 2] { [("on", "Still stops"), (Mode::Note.word(), "Goes on, with a note")] }

fn turn_holds(held: Option<&Value>, kind: &str) -> &'static str {
    let named = held.and_then(Value::as_array).is_some_and(|kinds| kinds.iter().any(|k| k == kind));
    if named { Mode::Note.word() } else { "on" }
}

/// The page and its stale-press check share this description. Two different sets can have the same count.
fn turn_all(held: Option<&Value>) -> String {
    let named: Vec<_> = OWNER_TURN_PASS_KINDS.into_iter().filter(|k| turn_holds(held, k) != "on").collect();
    match named.len() {
        0 => "on".to_owned(),
        n if n == OWNER_TURN_PASS_KINDS.len() => Mode::Note.word().to_owned(),
        n => format!("{n} of {} go on: {}", OWNER_TURN_PASS_KINDS.len(), named.join(", ")),
    }
}

fn turn_section(held: Option<&Value>, end: Option<f64>, press: bool) -> String {
    let mut kinds = OWNER_TURN_PASS_KINDS.to_vec();
    kinds.sort_by_key(|k| OPENS.iter().position(|o| o.0 == *k));
    let mut out = r#"<h2>When you direct a turn yourself</h2><p class="sub">When you type the order yourself, a guard of a kind set here only writes a note and lets it through. Any other turn still stops.</p><div class="gds">"#.to_owned();
    let all = turn_all(held);
    let part = if all.contains(' ') { format!(r#"<p class="gd-eg">{}</p>"#, esc(&all)) } else { String::new() };
    let _ = write!(out, r#"<article class="gd" data-turn="all"><h3>Everything below</h3>{part}"#);
    if press {
        let ask = (Mode::Note.word(), "When you order it yourself, every guard only notes: money, logins, public posts and deletes too. Yes?".to_owned());
        presses(&mut out, ROUTE, "turn:all", &json!({"id": "turn:all", "expected": seen(&all, end)}), &turn_words(), &all, Some(ask));
    }
    out.push_str("</article>");
    for kind in kinds {
        let (mode, opens) = (turn_holds(held, kind), OPENS.iter().find(|o| o.0 == kind).map_or("no words for it yet", |o| o.1));
        let _ = write!(out, r#"<article class="gd" data-turn="{kind}"><h3>{kind}</h3><p class="gd-eg">{opens}</p>"#);
        if press {
            let ask = (Mode::Note.word(), format!("When you order it yourself, {kind} guards only note: {opens}. Yes?"));
            presses(&mut out, ROUTE, &format!("turn:{kind}"), &json!({"id": format!("turn:{kind}"), "expected": seen(mode, end)}), &turn_words(), mode, Some(ask));
        }
        out.push_str("</article>");
    }
    out.push_str("</div>");
    out
}

/// One press: one kind in or out of `hooks.owner_turn_pass_kinds`. A held list keeps its end (the writer's word edit).
fn post_turn(store: &DecisionStore, kind: &str, mode: &str, expected: &str) -> WriteRes {
    let all = kind == "all";
    if !(all || OWNER_TURN_PASS_KINDS.contains(&kind)) || !turn_words().iter().any(|m| m.0 == mode) {
        return Err(e400("That is not a kind of guard the setting knows; nothing was set."));
    }
    let product = settings_product(store)?;
    let version = product.version().map_err(e503)?;
    let map = read_settings_map(store).map_err(e503)?;
    let value = map.get(TURN_KEY);
    let held = if all { turn_all(value) } else { turn_holds(value, kind).to_owned() };
    if seen(&held, key_end(&product, TURN_KEY)) != expected {
        return Err(e409("It changed since this page was read; nothing was set.", "stale"));
    }
    if mode != held {
        let one: Vec<String> = if all { OWNER_TURN_PASS_KINDS.iter().filter(|k| turn_holds(value, k) != mode).map(|k| (*k).to_owned()).collect() } else { vec![kind.to_owned()] };
        let edit = if mode == "on" { WordEdit { add: &[], drop: &one } } else { WordEdit { add: &one, drop: &[] } };
        let opts = SetOpts { because: "his press on the Guards page", word_edit: Some(edit), expected_version: Some(version), ends_elsewhere: true, ..SetOpts::default() };
        set_setting(store, &product, TURN_KEY, &Value::Null, &opts)?;
    }
    let now = turn_words().iter().find(|m| m.0 == mode).map_or(mode, |m| m.1);
    Ok(json!({"ok": true, "said": format!("{}: {now}.", if all { "Everything below" } else { kind })}))
}

/// Active store rules carrying a staged revision awaiting owner approval (e.g. guarded-loosening holds).
pub(crate) fn read_store_edits(global_dir: &std::path::Path) -> Vec<Value> {
    let now = fleetd_infra::time::UtcTimestamp::now().map_or(0.0, fleetd_infra::time::UtcTimestamp::as_unix_f64);
    let mut rows: Vec<_> = fleetd_store::store_model::load_all_rows_shared(global_dir, None, now)
        .into_iter()
        .filter(|e| {
            matches!(e.status.as_str(), fleetd_store::store_model::STATUS_LIVE | fleetd_store::store_model::STATUS_PROVISIONAL)
                && e.pending_revision().is_some()
        })
        .collect();
    rows.sort_by(|a, b| {
        let a_ts = a.pending_revision().map_or("", |(_, ts, _)| ts);
        let b_ts = b.pending_revision().map_or("", |(_, ts, _)| ts);
        a_ts.cmp(b_ts).then_with(|| a.id.cmp(&b.id))
    });
    rows.into_iter().filter_map(|e| {
        let (pending, ts, by) = e.pending_revision()?;
        let hash = fleetd_infra::crypto::sha256_hex(pending.as_bytes())[..16].to_owned();
        Some(json!({
            "id": e.id,
            "type": e.entry_type,
            "statement": e.statement,
            "pending": pending,
            "by": by,
            "ts": ts,
            "hash": hash,
        }))
    }).collect()
}

/// One line per pending owner-gated store rule edit, beside the other lines on Guards (no card). Hidden when empty.
fn store_edits_section(edits: Option<&Value>, press: bool) -> String {
    if let Some(n) = edits.and_then(Value::as_u64) {
        if n == 0 { return String::new(); }
        let noun = if n == 1 { "rule edit waits" } else { "rule edits wait" };
        return format!(r#"<h2>Rule edits waiting for you</h2><p class="sub">{n} {noun} for the owner.</p>"#);
    }
    let Some(rows) = edits.and_then(Value::as_array).filter(|r| !r.is_empty()) else {
        return String::new();
    };
    let mut out = r#"<h2>Rule edits waiting for you</h2><p class="sub">An agent proposed a wording change on a guarded rule. The old wording serves until you put the new one live.</p><div class="gds">"#.to_owned();
    for row in rows {
        let id = row["id"].as_str().unwrap_or("");
        let etype = row["type"].as_str().unwrap_or("prior");
        let stmt = row["statement"].as_str().unwrap_or("");
        let pending = row["pending"].as_str().unwrap_or("");
        let by = row["by"].as_str().unwrap_or("");
        let ts = row["ts"].as_str().unwrap_or("");
        let hash = row["hash"].as_str().unwrap_or("");
        let who = if by.is_empty() { "an agent" } else { by };
        let when = fleetd_infra::time::parse_ts_epoch(ts).map_or_else(String::new, |t| format!(" · {}", crate::outward::pacific(t)));
        let _ = write!(
            out,
            r#"<article class="gd" data-store-edit="{}"><h3>{}</h3><p class="gd-n">Staged by {}{when} <small>{}</small></p><p class="gd-eg"><b>Proposed:</b> {}</p><details><summary>Current wording</summary><p class="sub">{}</p></details>"#,
            esc(id), esc(id), esc(who), esc(etype), esc(pending), esc(stmt)
        );
        if press {
            let key = format!("store:{etype}:{id}");
            let ask = ("confirm", format!("Put the new wording of {id} live now? The old wording stays kept for undo."));
            presses(
                &mut out,
                ROUTE,
                &key,
                &json!({"id": key, "expected": hash}),
                &[("confirm", "Put live"), ("drop", "Keep old wording")],
                "",
                Some(ask),
            );
        }
        out.push_str("</article>");
    }
    out.push_str("</div>");
    out
}

/// One press on a pending owner-gated store rule edit (`store:<type>:<id>`): `confirm` puts it live (keeping
/// `previous_statement` for `--undo`), `drop` clears the staged edit and leaves the live wording unchanged.
fn post_store_edit(store: &DecisionStore, spec: &str, mode: &str, expected: &str) -> WriteRes {
    let Some((etype, eid)) = spec.split_once(':').filter(|(t, i)| !t.is_empty() && !i.is_empty()) else {
        return Err(e400("That is not a valid rule edit id; nothing was changed."));
    };
    if !matches!(mode, "confirm" | "drop") {
        return Err(e400("mode is confirm or drop"));
    }
    let now = fleetd_infra::time::UtcTimestamp::now().map_or(0.0, fleetd_infra::time::UtcTimestamp::as_unix_f64);
    let rows = fleetd_store::store_model::load_all_rows_shared(store.global_dir(), None, now);
    let Some(entry) = rows.into_iter().find(|e| e.id == eid && e.entry_type == etype) else {
        return Err(e400("That rule is not in the store; nothing was changed."));
    };
    let Some((pending, _, _)) = entry.pending_revision() else {
        return Err(e409("That edit is no longer waiting; nothing was changed.", "stale"));
    };
    let current_hash = fleetd_infra::crypto::sha256_hex(pending.as_bytes())[..16].to_owned();
    if current_hash != expected {
        return Err(e409("The staged wording changed since this page was read; nothing was changed.", "stale"));
    }
    let confirm = mode == "confirm";
    fleetd_store::owner_settle_pending_revision(store.global_dir(), None, etype, eid, confirm, store.owner_name(), now)
        .map_err(e503)?;
    let said = if confirm {
        format!("{eid}: new wording is live now (old wording kept for undo).")
    } else {
        format!("{eid}: kept old wording and dropped the staged edit.")
    };
    Ok(json!({"ok": true, "said": said}))
}

/// `press`: the reader is the owner, signed in, on a page that may write.
pub(crate) fn draw(data: &PageData, press: bool) -> String { drawn(data, press, false) }

/// The guards of the closed fold alone (`?part=rest`): each one's words and presses weigh too much to send before he opens
/// it. assets/console_parts.js puts them in their place; without script the fold's link shows them.
pub(crate) fn rest_part(data: &PageData, press: bool) -> String { drawn(data, press, true) }

fn drawn(data: &PageData, press: bool, rest_only: bool) -> String {
    let doc = data.facts.get("document").cloned().unwrap_or(Value::Null);
    let modes = doc.get("modes");
    let elsewhere: Vec<&str> = doc["elsewhere"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    let counted = doc.get("checks").is_some_and(Value::is_object);
    let line = |l: &Line<'_>| {
        let mode = mode_of(modes, &l.id);
        let mut out = format!(r#"<article class="gd" data-guard="{}" data-mode="{mode}"><h3>{}</h3>"#, esc(&l.id), esc(l.known.map_or("No description yet", |g| &g.purpose)));
        let week = match l.known {
            Some(g) if g.uncounted && l.refusals == 0 => "Not counted live yet".to_owned(),
            _ if counted => times(l.refusals),
            _ => "Refusals not read".to_owned(),
        };
        let wrong = match l.known.and_then(|g| g.sampled.as_ref()) {
            Some(s) => format!("{} of {} looked at stopped good work{}", s.wrong, s.of, if s.note.is_empty() { String::new() } else { format!(" ({})", esc(&s.note)) }),
            None => "not looked at yet".to_owned(),
        };
        let _ = write!(out, r#"<p class="gd-n">{week} · {wrong} <small>{}</small></p>"#, esc(&l.id));
        if let Some(example) = l.known.and_then(|g| g.example.as_deref()) {
            let _ = write!(out, r#"<p class="gd-eg">A wrong stop: {}</p>"#, esc(example));
        }
        let top = l.id.split('/').next().unwrap_or_default();
        if elsewhere.contains(&top) {
            out.push_str(r#"<p class="notice warn">Another setting already has this off. On here does not bring it back.</p>"#);
        }
        if let Some(g) = l.known.filter(|g| g.fixed) {
            let _ = write!(out, r#"<p class="sub">Always on. Off would mean: {}.</p>"#, esc(&g.lost));
        }
        if let (true, Some(g)) = (press, l.known.filter(|g| !g.fixed)) {
            let _ = write!(out, r#"<p class="sub">Off means: {}.</p>"#, esc(&g.lost));
            let ask = (Mode::Off.word(), format!("Off means: {}. Turn it off?", g.lost));
            presses(&mut out, ROUTE, &format!("guard:{}", l.id), &json!({"id": l.id, "expected": seen(mode, doc["ends"]["modes"].as_f64())}), &states(), mode, Some(ask));
        }
        out.push_str("</article>");
        out
    };
    // Open: the ten that refused most, and every guard he turned down. The rest stand folded under one line.
    let all = lines(&doc);
    let (mut open, mut rest, mut rest_refusals, mut top) = (String::new(), Vec::new(), 0_u64, 10);
    for l in &all {
        let among = top > 0 && l.refusals > 0;
        if among { top -= 1; }
        if among || mode_of(modes, &l.id) != "on" {
            open.push_str(&line(l));
        } else {
            rest_refusals += l.refusals;
            rest.push(l);
        }
    }
    if rest_only { return rest.into_iter().map(line).collect(); }
    if !rest.is_empty() {
        let week = if counted { format!(", {}", times(rest_refusals)) } else { String::new() };
        let _ = write!(open, r#"<details class="gd-run" data-run="rest"><summary>{} more guards{week}</summary><div id="part-rest" data-opens><p data-part-wait><a href="/guards?part=rest">Show them</a></p></div></details>"#, rest.len());
    }
    let sum = if counted {
        let refused = all.iter().filter(|l| l.refusals > 0).count();
        let turned = match all.iter().filter(|l| l.refusals > 0 && mode_of(modes, &l.id) != "on").count() {
            0 => "none of them was".to_owned(),
            1 => "1 of them was".to_owned(),
            n => format!("{n} of them were"),
        };
        // The census's count of calls, as /rainbow-compact says it: a call two checks stop is on both cards.
        let total: u64 = doc["total"].as_u64().unwrap_or_else(|| all.iter().map(|l| l.refusals).sum());
        format!(r#"<p>In the last 7 days {refused} guard{} refused {} call{}; {turned} turned into a note or off by you.</p>"#, if refused == 1 { "" } else { "s" }, grouped(total), if total == 1 { "" } else { "s" })
    } else {
        String::new()
    };
    let unread = match doc.get("why").and_then(Value::as_str) {
        Some(why) => format!(r#"<p class="notice warn">The refusals of this week were not read: {}.</p>"#, esc(why.trim_end_matches('.'))),
        None => String::new(),
    };
    let how = if press { " On: it refuses. Only a note: it lets the act through and writes it down. Off: it does nothing." } else { "" };
    format!(
        r#"<section class="panel" data-view="guards"><h1>Guards</h1>{sum}{}{}<h2>The guards</h2><p class="sub">A guard stops an agent from doing one thing. Most refusals first.{how} Wrong ones were counted by reading a sample on {}.</p>{unread}<div class="gds">{open}</div>{}</section>"#,
        store_edits_section(doc.get("store_edits"), press),
        turn_section(doc.get("turn"), doc["ends"]["turn"].as_f64(), press), esc(&SHIPPED.sampled_on), crate::outward::draw(&doc["outward"], press),
    )
}

/// One press: set or take out one id of `judge.guard_modes`. `expected` is what the page showed; anything else stands.
pub(crate) fn post(store: &DecisionStore, payload: &Map<String, Value>) -> WriteRes {
    let word = |key: &str| payload.get(key).and_then(Value::as_str).unwrap_or("");
    let (id, mode, expected) = (word("id"), word("mode"), word("expected"));
    if let Some(kind) = id.strip_prefix("turn:") { return post_turn(store, kind, mode, expected); }
    if let Some(spec) = id.strip_prefix("store:") { return post_store_edit(store, spec, mode, expected); }
    let Some(guard) = SHIPPED.guards.iter().find(|g| g.id == id && !g.fixed) else { return Err(e400("That is not a guard in the list; nothing was set.")) };
    if !states().iter().any(|m| m.0 == mode) { return Err(e400("mode is on, note or off")); }
    // The version refuses a write another settings write came before.
    let product = settings_product(store)?;
    let version = product.version().map_err(e503)?;
    let mut modes = match read_settings_map(store).map_err(e503)?.remove(KEY) {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(m)) => m,
        Some(_) => return Err(e503("Not set: judge.guard_modes does not read as a list of guards.")),
    };
    let held = Value::Object(modes.clone());
    // Unlike a word edit this rewrites the whole map. Keep the end of the map we checked,
    // or changing one guard would make every temporary exception permanent.
    let (_, source) = product.lookup(KEY, None).ok_or_else(|| e503("Guard settings could not be read."))?;
    let until = fleetd_store::settings::products::until_of(&source);
    if seen(mode_of(Some(&held), id), crate::pages_tail::end_of(&source)) != expected {
        return Err(e409("It changed since this page was read; nothing was set.", "stale"));
    }
    if mode == "on" { modes.remove(id); } else { modes.insert(id.to_owned(), json!(mode)); }
    let opts = SetOpts { because: "his press on the Guards page", until: until.as_deref(), expected_version: Some(version), ends_elsewhere: true, ..SetOpts::default() };
    set_setting(store, &product, KEY, &Value::Object(modes), &opts)?;
    let now = states().iter().find(|m| m.0 == mode).map_or(mode, |m| m.1);
    Ok(json!({"ok": true, "said": format!("{}: {now}.", guard.purpose)}))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// danger: refusal: a button on a guard the hook side does not ask would say off while it still refuses.
    #[test]
    fn a_guard_with_no_switch_draws_no_button() {
        let data = PageData::ready(Vec::new(), Map::from_iter([("document".to_owned(), json!({"checks": {}}))]));
        let page = draw(&data, true) + &rest_part(&data, true);
        for guard in SHIPPED.guards.iter().filter(|g| g.fixed) {
            let line = page.split("<article").find(|a| a.contains(&format!("data-guard=\"{}\"", guard.id))).unwrap();
            let line = line.split("</article>").next().unwrap();
            assert!(line.contains("Always on") && !line.contains("<button"), "{line}");
        }
        assert!(page.contains("48 of 56 looked at stopped good work") && page.contains("Not counted live yet"), "{page}");
    }
}
