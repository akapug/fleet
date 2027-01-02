
use crate::decisions::DecisionStore;
use crate::guards_page::{key_end, key_value, may_turn, press_key_as, question, seen, Put, ROUTE};
use crate::owner_writes::{e400, e409, e503, WriteRes};
use crate::press::{form, END};
use crate::rainbow_compact::grouped;
use crate::render::esc;
use fleetd_infra::guardmodes::{Mode, KEY};
use fleetd_store::settings::products::Product;
use fleetd_store::settings::swings;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::fmt::Write as _;
use std::sync::LazyLock;

pub(crate) const ID: &str = "back:all";
/// Why a row of the settings history was written: by the press, and by the one that takes it back.
const PRESSED: &str = "his one press on the Guards page: the checks on agents as they were";
const TAKEN: &str = "his one press on the Guards page: taken back";
/// What no list turns down, whatever it says: what a guest's words can set off, keys and passwords, money, what goes out in public, the only copy of something,
/// who counts as him, and the checks on the checks. A name covers its parts.
const KEPT: [&str; 25] = ["foreign-turn", "credential-read", "secret", "owner-door", "actions", "fable-spawn", "public-push", "push-checks", "never-track", "private-name", "public-trailers",
    "shared-history", "force-push", "stop-quiet", "stash-lane", "chat-own-call", "identity-fence", "store", "file-write/destructive-git", "file-write/destructive-path",
    "file-write/unread-disk", "file-write/unread-delete", "file-write/protected-write", "file-write/hub-kept", "shared-checkout/"];

#[derive(Deserialize, Default)]
#[serde(default)]
pub(crate) struct Plan { day: String, why: String,
    /// When that time was over. A Fleet whose settings history begins later never stood as the list says, and is not offered it.
    until: String, rows: Vec<Row>,
    /// One more that the press sets only where he ticked it: its world is another than on that day (strangers can write to us now).
    apart: Option<Row> }

#[derive(Deserialize, Default)]
#[serde(default)]
struct Row { guard: String, to: String, says: String,
    /// What it lets happen that he should know before he presses, the harm on record, and its refusals in that week.
    opens: String, harm: String, then_week: u64 }

static PLAN: LazyLock<Plan> = LazyLock::new(|| serde_json::from_str(include_str!("guards_back.json")).unwrap_or_default());

impl Row {
    fn may(&self) -> bool {
        let kept = |name: &str| self.guard == name || self.guard.strip_prefix(name).is_some_and(|rest| name.ends_with('/') || rest.starts_with('/'));
        !KEPT.into_iter().any(kept) && self.turns()
    }
    fn turns(&self) -> bool { may_turn(&self.guard) && [Mode::Note, Mode::Off].into_iter().any(|m| m.word() == self.to) }
    fn stands(&self, now: &Map<String, Value>) -> bool { now.get(&self.guard).and_then(Value::as_str) == Some(&self.to) }
}

fn modes(held: Option<&Value>) -> Map<String, Value> { held.and_then(Value::as_object).cloned().unwrap_or_default() }

/// Each guard that stands as the press set it, with what stood before. One that anybody changed since is theirs, and stays.
fn pressed(product: &Product, now: &Map<String, Value>) -> Map<String, Value> {
    let mut ours: Map<String, Value> = Map::new();
    for row in swings::changes_of(&product.changes_path(), "fleet", KEY, None) {
        let why = row.get("why").or_else(|| row.get("because")).and_then(Value::as_str).unwrap_or("");
        if why == TAKEN { ours.clear(); continue; }
        let (was, new) = (modes(row["change"].get(0)), modes(row["change"].get(1)));
        for id in was.keys().chain(new.keys()).filter(|id| was.get(*id) != new.get(*id)) {
            if why != PRESSED { ours.remove(id); } else if !ours.contains_key(id) { ours.insert(id.clone(), json!([was.get(id), new.get(id)])); }
        }
    }
    ours.retain(|id, change| now.get(id) == Some(&change[1]));
    ours
}

/// Whether this Fleet's settings history reaches back to before `until`.
fn stood_then(product: &Product, until: &str) -> Result<bool, String> {
    use std::io::BufRead;
    let mut first = String::new();
    match fleetd_infra::fs::open_no_follow(&product.changes_path(), std::fs::OpenOptions::new().read(true), true).and_then(|file| std::io::BufReader::new(file).read_line(&mut first)) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(format!("the settings history was not read: {e}")),
        Ok(_) => {}
    }
    // Both are the same form of time, so the text compares.
    Ok(serde_json::from_str::<Value>(&first).is_ok_and(|row| row["ts"].as_str().is_some_and(|ts| ts < until)))
}

/// What his page showed of it: another list, another value or another way back makes a press stale.
fn shown(plan: &Plan, now: &Map<String, Value>, ours: &Map<String, Value>) -> String {
    let list: Vec<_> = plan.rows.iter().chain(&plan.apart).map(|row| (&row.guard, &row.to)).collect();
    fleetd_infra::crypto::sha256_hex(json!([list, now, ours]).to_string().as_bytes())[..16].to_owned()
}

fn read_plan(product: &Product, plan: &Plan) -> Value {
    let now = modes(key_value(product, KEY).as_ref());
    let ours = pressed(product, &now);
    let rows: Vec<Value> = plan.rows.iter().map(|row| json!({"says": row.says, "opens": row.opens, "harm": row.harm, "then": row.then_week, "guard": row.guard,
        "code": row.guard.starts_with("edit-checks/"), "stands": row.stands(&now)})).collect();
    let apart = plan.apart.as_ref().filter(|row| !row.stands(&now)).map(|row| json!({"says": row.says, "opens": row.opens, "guard": row.guard}));
    json!({"day": plan.day, "why": plan.why, "rows": rows, "apart": apart, "taken": !ours.is_empty(), "seen": seen(&shown(plan, &now, &ours), key_end(product, KEY))})
}

pub(crate) fn read(product: Option<&Product>) -> Value {
    let Some(product) = product else { return Value::Null };
    let doc = read_plan(product, &PLAN);
    if doc["taken"] == true { return doc; }
    match stood_then(product, &PLAN.until) { Ok(true) => doc, Ok(false) => Value::Null, Err(why) => json!({"unread": why}) }
}

/// The list and its one button, for him alone. Empty without a list. `week`: how often a guard refused in the last seven days, where that was read.
pub(crate) fn section(doc: &Value, press: bool, week: impl Fn(&str) -> Option<u64>) -> String {
    let text = |key: &str| doc[key].as_str().unwrap_or("");
    let head = format!("<h2>All checks on agents back to {}</h2>", esc(text("day")));
    if press && !text("unread").is_empty() { return format!(r#"{head}<p class="notice warn">The list was not read: {}.</p>"#, esc(text("unread"))); }
    let rows = doc["rows"].as_array().map_or(&[][..], Vec::as_slice);
    if !press || rows.is_empty() { return String::new(); }
    let open = rows.iter().filter(|row| row["stands"] == false).count();
    let taken = doc["taken"] == true;
    let mut out = format!(r#"{head}<div class="gds"><article {} class="gd" data-back="{}"><p class="sub">{}</p>"#,
        question(ID, "All checks on agents back to how they were", "loosen permissions one button"), if open == 0 { "on" } else if taken { "part" } else { "off" }, esc(text("why")));
    let _ = match (open, taken) {
        (0, _) => write!(out, r#"<p class="gd-n">All {} stand as on {}.</p>"#, rows.len(), esc(text("day"))),
        (n, true) => write!(out, r#"<p class="notice warn">{n} of {} do not stand as on {}. Finish it, or take all of it back.</p>"#, rows.len(), esc(text("day"))),
        (n, false) => write!(out, r#"<p class="gd-n">One press sets {n}, as on {}. One more takes all of it back.</p>"#, esc(text("day"))),
    };
    out.push_str(&form(ROUTE, ID, &json!({"id": ID, "expected": text("seen")})));
    if open > 0 && doc["apart"].is_object() {
        let word = |key: &str| esc(doc["apart"][key].as_str().unwrap_or(""));
        let now = week(doc["apart"]["guard"].as_str().unwrap_or("")).map_or_else(String::new, |n| format!("Stopped {} times in the last seven days, no harm on record. ", grouped(n)));
        let _ = write!(out, r#"<label class="tick"><input type="checkbox" name="apart"> {}</label><p class="sub">{now}It opens: {}. Not ticked, this stop stays.</p>"#, word("says"), word("opens"));
    }
    if open > 0 { let _ = write!(out, r#"<button name="mode" value="on">{}</button>"#, if taken { "Finish it" } else { "Set all of it" }); }
    if taken { out.push_str(r#"<button name="mode" value="back" class="soft">Take all of it back</button>"#); }
    out.push_str(END);
    let line = |row: &Value| {
        let word = |key: &str| esc(row[key].as_str().unwrap_or(""));
        let warn = [("opens", "It opens: "), ("harm", "On record: ")].map(|(key, says)| if word(key).is_empty() { String::new() } else { format!(r#"<br><small class="by late">{says}{}.</small>"#, word(key)) }).concat();
        let now = week(row["guard"].as_str().unwrap_or("")).map_or_else(String::new, |n| format!(", {} in the last seven days", grouped(n)));
        format!("<li>{} <small>{}Stopped {} times that week{now}.</small>{warn}</li>", word("says"), if row["stands"] == true { "Set. " } else { "" }, row["then"])
    };
    let (code, work): (Vec<&Value>, Vec<&Value>) = rows.iter().partition(|row| row["code"] == true);
    // Open until he has pressed: he reads it before.
    let _ = write!(out, r#"<details class="gd-run"{}><summary>Agents may again, and Fleet only notes it</summary><ul>{}</ul></details>"#, if open > 0 { " open" } else { "" }, work.into_iter().map(line).collect::<String>());
    if !code.is_empty() {
        let _ = write!(out, r#"<details class="gd-run"><summary>And save code that {} checks would stop; the landing still judges it</summary><ul>{}</ul></details>"#, code.len(), code.iter().map(|row| line(row)).collect::<String>());
    }
    out.push_str(r#"<p class="sub">As it is stay: passwords and keys, money, what goes out in public, deleting work, and who counts as you.</p>"#);
    out.push_str("</article></div>");
    out
}

pub(crate) fn post(store: &DecisionStore, mode: &str, expected: &str, apart: bool) -> WriteRes { post_plan(store, &PLAN, mode, expected, apart) }

/// The press: one write, of the value his page showed, or none.
fn post_plan(store: &DecisionStore, plan: &Plan, mode: &str, expected: &str, apart: bool) -> WriteRes {
    let on = match mode { "on" => true, "back" => false, _ => return Err(e400("mode is on or back")) };
    if let Some(row) = plan.rows.iter().find(|row| !row.may()) { return Err(e503(format!("Nothing was set: {} is not one that a list may turn down.", row.guard))); }
    let ticked = plan.apart.as_ref().filter(|row| apart && row.turns());
    press_key_as(store, KEY, if on { PRESSED } else { TAKEN }, expected, |product, _| {
        let mut now = modes(key_value(product, KEY).as_ref());
        let ours = pressed(product, &now);
        let showed = shown(plan, &now, &ours);
        // One value, one end: the list would end with it, or what he set for a time would stay for good.
        if key_end(product, KEY).is_some() { return Err(e409("Nothing was set: a guard below is set for a time only. Set that one for good or put it back first.", "timed")); }
        if on { for row in plan.rows.iter().chain(ticked) { now.insert(row.guard.clone(), json!(row.to)); } }
        else { for (id, change) in ours { if change[0].is_null() { now.remove(&id); } else { now.insert(id, change[0].clone()); } } }
        Ok((showed, Put::Whole { value: Value::Object(now), follow: !on }))
    })?;
    Ok(json!({"ok": true, "said": if on { format!("All {} stand as on {}. One press takes it back.", plan.rows.len(), plan.day) } else { "All of it is taken back.".to_owned() }}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::owner_writes::settings_product;

    /// danger: refusal: a press that half stands, or whose way back loses what he had set himself, leaves the checks as nobody chose.
    #[test]
    fn one_press_sets_the_whole_list_and_one_more_puts_back_exactly_what_stood() {
        let root = std::env::temp_dir().join(format!("guards-back-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let global = root.join("_global");
        std::fs::create_dir_all(&global).unwrap();
        std::fs::write(global.join("settings.json"), json!({KEY: {"row-guard": "off", "pkill-pattern": "note"}}).to_string()).unwrap();
        let store = DecisionStore::new(global.clone(), root.join("chat"), root.clone());
        let list = |guards: &[&str]| -> Plan { serde_json::from_value(json!({"day": "May 1", "until": "2026-05-02", "apart": {"guard": "foreign-turn", "to": "note", "says": "a"}, "rows": guards.iter().map(|g| json!({"guard": g, "to": "note", "says": "s"})).collect::<Vec<_>>()})).unwrap() };
        let plan = list(&["row-guard", "hub-cost", "owing-stop"]);
        let held = || key_value(&settings_product(&store).unwrap(), KEY).unwrap();
        let page = || read_plan(&settings_product(&store).unwrap(), &plan);
        let mark = || page()["seen"].as_str().unwrap().to_owned();
        let press = |mode: &str| post_plan(&store, &plan, mode, &mark(), false);
        let by_hand = |id: &str, mode: &str| crate::guards_page::post(&store, json!({"id": id, "mode": mode, "expected": seen(held()[id].as_str().unwrap_or("on"), None)}).as_object().unwrap()).unwrap();
        let drawn = || section(&page(), true, |_| Some(1_234));

        let (first, old) = (held(), mark());
        assert!(drawn().contains("One press sets 3") && drawn().contains("1,234 in the last") && !drawn().contains("value=\"back\"") && section(&page(), false, |_| None).is_empty());
        for kept in ["foreign-turn", "credential-read", "public-push/no-such-remote", "file-write/destructive-git", "shared-checkout/rooms", "store/guarded-loosening", "no-such-guard"] {
            assert!(post_plan(&store, &list(&["hub-cost", kept]), "on", &old, true).is_err(), "{kept}");
        }
        press("on").unwrap();
        assert_eq!(held(), json!({"row-guard": "note", "hub-cost": "note", "owing-stop": "note", "pkill-pattern": "note"}));
        assert!(drawn().contains("All 3 stand") && !drawn().contains("value=\"on\""));
        // A second press of the same page, as from two windows at once.
        assert_eq!(post_plan(&store, &plan, "on", &old, false).unwrap_err().0, 409);
        press("back").unwrap();
        assert_eq!(held(), first);

        // The one apart goes along only where he ticked it, and comes back with the rest.
        assert!(drawn().contains(r#"name="apart">"#) && !drawn().contains("checked"));
        post_plan(&store, &plan, "on", &mark(), true).unwrap();
        assert_eq!((&held()["foreign-turn"], &held()["hub-cost"]), (&json!("note"), &json!("note")));
        press("back").unwrap();
        assert_eq!(held(), first);

        // What he changes himself after the press is his, also where he comes back to the very word the press had set.
        press("on").unwrap();
        by_hand("hub-cost", "on");
        by_hand("hub-cost", "note");
        by_hand("owing-stop", "on");
        assert!(drawn().contains("1 of 3 do not stand") && drawn().contains("value=\"on\"") && drawn().contains("value=\"back\""), "{}", drawn());
        press("back").unwrap();
        assert_eq!(held(), json!({"row-guard": "off", "hub-cost": "note", "pkill-pattern": "note"}));

        // A Fleet whose history begins after that day is not offered the list.
        let product = settings_product(&store).unwrap();
        assert_eq!((stood_then(&product, "2026-05-02"), stood_then(&product, "9999")), (Ok(false), Ok(true)));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// danger: money, login: the shipped list may not reach what stays his alone, and a list that does not read would hide the button.
    #[test]
    fn the_shipped_list_reads_and_every_line_of_it_may_be_turned_down() {
        let plan: Plan = serde_json::from_str(include_str!("guards_back.json")).unwrap();
        let wrong: Vec<_> = plan.rows.iter().filter(|row| !row.may() || row.says.is_empty()).map(|row| &row.guard).collect();
        assert!(plan.rows.len() > 20 && wrong.is_empty() && plan.apart.is_some_and(|row| row.turns()), "{wrong:?}");
    }
}
