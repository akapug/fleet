
use crate::decisions::DecisionStore;
use crate::owner_reads::read_json_opt;
use crate::owner_writes::{e400, e409, e503, set_setting, settings_product, WriteRes};
use crate::guards_page::{presses, question, seen};
use crate::render::esc;
use fleetd_infra::time::{UtcTimestamp, Zone};
use fleetd_store::settings::products_write::{SetOpts, WordEdit};
use fleetd_store::settings::{swings, timed, val};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::Path;

pub(crate) const ROUTE: &str = "/api/owner/outward";
const KEY: &str = "judge.outward_allowed";

/// The project a word of the list names: `owner/repo`, with `push:`, `public:` or `release:` taken off.
fn repo_of(word: &str) -> Option<&str> {
    let rest = word.split_once(':').map_or(word, |(_, rest)| rest);
    let repo = rest.split(['@', '#']).next()?;
    let plain = |p: &str| !p.is_empty() && p.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    repo.split_once('/').filter(|(owner, name)| plain(owner) && plain(name)).map(|_| repo)
}

/// The words a stored value holds: a list, or what a `{add, drop}` override adds.
fn words(value: &Value) -> Vec<&str> {
    value.as_array().or_else(|| value["add"].as_array()).into_iter().flatten().filter_map(Value::as_str).collect()
}

/// One entry for each project: whether its bare word stands, until when, and its other words.
pub(crate) fn read(store: &DecisionStore) -> Result<Vec<Value>, String> {
    let product = settings_product(store).map_err(|_| "this door has no settings bound".to_owned())?;
    let (live, source) = product.lookup(KEY, None).map_or((Value::Null, String::new()), |(v, s)| (val::to_serde(&v), s));
    let end = crate::pages_tail::end_of(&source);
    // What stands once a held list ends.
    let raw = read_json_opt(&store.global_dir().join("settings.json"), store.max_bytes())?.map_or(Value::Null, |(v, _)| v);
    let now = UtcTimestamp::now().map_or(0.0, UtcTimestamp::as_unix_f64);
    let after = timed::live_restore(&val::from_serde(&raw), KEY, now).map(|(prior, _)| prior.map_or(Value::Null, |p| val::to_serde(&p)));
    let after: Option<Vec<&str>> = after.as_ref().map(words);
    let past = swings::changes_of(&product.changes_path(), "fleet", KEY, None);
    let ruled = store.every_ruled_word(KEY)?;
    let live = words(&live);
    let ever = past.iter().flat_map(|row| row["change"].as_array().into_iter().flatten().flat_map(words))
        .chain(ruled.iter().map(String::as_str)).chain(after.iter().flatten().copied()).chain(live.iter().copied());
    // The live spelling comes last, so it is the one shown.
    let projects: BTreeMap<String, &str> = ever.filter_map(repo_of).map(|r| (r.to_ascii_lowercase(), r)).collect();
    Ok(projects.into_iter().map(|(low, project)| {
        let bare = |list: &[&str]| list.iter().filter(|w| !w.contains(':') && w.to_ascii_lowercase() == low).map(|w| (*w).to_owned()).collect::<Vec<_>>();
        let (now_bare, then_bare) = (bare(&live), after.as_deref().map(bare));
        let open = !now_bare.is_empty();
        let stays = then_bare.as_ref().is_none_or(|t| !t.is_empty());
        let others: Vec<&str> = live.iter().copied().filter(|w| w.contains(':') && repo_of(w).is_some_and(|r| r.eq_ignore_ascii_case(&low))).collect();
        let held: BTreeSet<String> = now_bare.into_iter().chain(then_bare.into_iter().flatten()).collect();
        json!({"project": project, "open": open, "held": held, "words": others,
            "end": end, "until": end.filter(|_| open && !stays), "again": end.filter(|_| !open && after.is_some() && stays)})
    }).collect())
}

/// A moment in Pacific time, the zone named.
pub(crate) fn pacific(at: f64) -> String {
    let zone = Zone::load(Path::new("/usr/share/zoneinfo"), "America/Los_Angeles").unwrap_or_else(|_| Zone::utc());
    let (at, now) = (at as i64, UtcTimestamp::now().map_or(0, |t| t.unix_parts().0));
    format!("{} {}", zone.day_clock(at, zone.date_at(now)), zone.abbr_at(at))
}

/// Unlike the bare name, a scoped word needs an exact match in the latest ruling (public_push.ts).
fn held(act: &str) -> &'static str {
    if act == "push" { " if your latest decision includes this exact rule, regardless of the buttons" }
    else { " if your latest decision includes this exact rule" }
}

/// One word that is not the bare one, as a person reads it. A word that does not read stands as it is.
fn said(word: &str) -> String {
    let Some((act, rest)) = word.split_once(':') else { return word.to_owned() };
    let (head, end) = rest.split_once('@').map_or((rest, None), |(h, e)| (h, Some(e)));
    let what = match act {
        "push" => "pushes by itself".to_owned(),
        "public" => "may be made public".to_owned(),
        "release" => format!("release {} by itself", head.split_once('#').map_or("", |(_, t)| t.split(':').next().unwrap_or(t))),
        _ => return word.to_owned(),
    };
    // A release word holds colons before its end.
    let end = end.or_else(|| rest.rsplit_once('@').map(|(_, e)| e));
    match end.map(|e| UtcTimestamp::parse_rfc3339(e).map(UtcTimestamp::as_unix_f64)) {
        None => format!("{what}, no end{}", held(act)),
        Some(None) => word.to_owned(),
        Some(Some(at)) if at <= UtcTimestamp::now().map_or(0.0, UtcTimestamp::as_unix_f64) => format!("{what}: ended {}", pacific(at)),
        Some(Some(at)) => format!("{what} until {}{}", pacific(at), held(act)),
    }
}

/// The section. `facts` is [`read`]'s list, or only its length for a reader who is not signed in (signed::hide).
pub(crate) fn draw(facts: &Value, press: bool) -> String {
    let mut out = r#"<h2>What goes public</h2>"#.to_owned();
    if let Some(n) = facts.as_u64() {
        let _ = write!(out, r#"<p class="sub">{n} projects stand here. Their names are for the owner.</p>"#);
    }
    let Some(rows) = facts.as_array() else {
        if let Some(why) = facts.as_str() {
            let _ = write!(out, r#"<p class="notice warn">Not read: {}.</p>"#, esc(why));
        }
        return out;
    };
    if rows.is_empty() {
        out.push_str(r#"<p class="sub">None yet. A project shows here once you have allowed a public push of it.</p>"#);
        return out;
    }
    out.push_str(r#"<p class="sub">Each time: a card asks you before a public push. By itself: it goes out after the leak checks. Times are Pacific.</p><div class="gds">"#);
    for row in rows {
        let (project, open) = (row["project"].as_str().unwrap_or(""), row["open"] == true);
        let mode = if open { "self" } else { "each" };
        let _ = write!(out, r#"<article {ask} class="gd" data-project="{p}" data-mode="{mode}"><h3>{p}</h3>"#, ask = question(&format!("outward:{project}"), &format!("A public push of {project}"), "what goes public release by itself"), p = esc(project));
        for word in row["words"].as_array().into_iter().flatten().filter_map(Value::as_str) {
            let _ = write!(out, r#"<p class="gd-eg">{}</p>"#, esc(&said(word)));
        }
        if let Some(at) = row["until"].as_f64() {
            let _ = write!(out, r#"<p class="gd-eg">By itself until {}.</p>"#, pacific(at));
        }
        if let Some(at) = row["again"].as_f64() {
            let _ = write!(out, r#"<p class="gd-eg">By itself again from {}. Press Each time to stop that.</p>"#, pacific(at));
        }
        if press {
            let ask = ("self", format!("By itself: a public push of {project} goes out after the leak checks, and nobody asks you. Yes?"));
            presses(&mut out, ROUTE, &format!("outward:{project}"), &json!({"project": project, "expected": seen(mode, row["end"].as_f64())}), &[("each", "Each time"), ("self", "By itself")], mode, Some(ask));
        }
        out.push_str("</article>");
    }
    out.push_str("</div>");
    out
}

/// One press: the bare word of one listed project goes in or out. A held list keeps its end (the writer's word edit).
pub(crate) fn post(store: &DecisionStore, payload: &Map<String, Value>) -> WriteRes {
    let word = |key: &str| payload.get(key).and_then(Value::as_str).unwrap_or("");
    let (project, mode, expected) = (word("project"), word("mode"), word("expected"));
    if !matches!(mode, "each" | "self") { return Err(e400("mode is each or self")); }
    let product = settings_product(store)?;
    let version = product.version().map_err(e503)?;
    let rows = read(store).map_err(e503)?;
    let Some(row) = rows.iter().find(|r| r["project"] == project) else { return Err(e400("That is not a project in the list; nothing was set.")) };
    if seen(if row["open"] == true { "self" } else { "each" }, row["end"].as_f64()) != expected {
        return Err(e409("It changed since this page was read; nothing was set.", "stale"));
    }
    let add = if mode == "self" { vec![project.to_owned()] } else { Vec::new() };
    let drop: Vec<String> = if mode == "self" { Vec::new() } else { words(&row["held"]).into_iter().map(str::to_owned).collect() };
    if !add.is_empty() || !drop.is_empty() {
        let opts = SetOpts { because: "his press on the Guards page", word_edit: Some(WordEdit { add: &add, drop: &drop }), expected_version: Some(version), ends_elsewhere: true, ..SetOpts::default() };
        set_setting(store, &product, KEY, &Value::Null, &opts)?;
    }
    let now = if mode == "self" { "By itself" } else { "Each time" };
    Ok(json!({"ok": true, "said": format!("{project}: {now}.")}))
}
