
use crate::backing::PageData;
use crate::decisions::DecisionStore;
use crate::owner_reads::read_settings_map;
use crate::owner_writes::{e400, e409, e503, set_setting, settings_product, WriteRes};
use crate::press::{form, END};
use crate::render::esc;
use fleetd_chat::owner_cards::PEOPLE_ANSWER;
use fleetd_infra::guardmodes::{Mode, KEY};
use fleetd_infra::regex::{python, Regex};
use fleetd_line::{Callers, Join, OwnHome, SELF};
use fleetd_room::ActorSort;
use fleetd_seats::cliprompt::{self, Prompt, TRUST_PAGES, TRUST_REPOSITORY};
use fleetd_seats::host::Settings;
use fleetd_store::settings::products::Product;
use fleetd_store::settings::products_write::{SetOpts, WordEdit};
use fleetd_store::settings::wordgrammar::{FOREIGN_TURN_KINDS, OWNER_TURN_PASS_KINDS};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::LazyLock;

pub(crate) const ROUTE: &str = "/api/owner/guard";
pub(crate) const TURN_KEY: &str = "hooks.owner_turn_pass_kinds";
pub(crate) const GUEST_KEY: &str = "hooks.foreign_turn_allows";
pub(crate) const HOSTS_KEY: &str = "judge.administered_hosts";
pub(crate) const GRANT_SCOPE_KEY: &str = "judge.task_grant_scope";
pub(crate) const PATHS_KEY: &str = "judge.protected_write_paths";
pub(crate) const JOIN_KEY: &str = "chat.join_rooms";
pub(crate) const MEMBERS_KEY: &str = "chat.members_may_ask";
/// The one word of [`PATHS_KEY`] a press here takes out or puts back; every other path of the list has no button.
const WORKFLOWS: &str = ".github/workflows/**";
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

/// Whether a press here turns the guard `id` down.
pub(crate) fn may_turn(id: &str) -> bool { SHIPPED.guards.iter().any(|g| g.id == id && !g.fixed) }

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

fn grouped(n: u64) -> String { crate::rainbow_compact::grouped(n) }

fn times(n: u64) -> String { format!("<b>{}</b> {}", grouped(n), if n == 1 { "refusal" } else { "refusals" }) }

fn slug(word: &str) -> String {
    let mut out = String::new();
    for c in word.chars() {
        if c.is_ascii_alphanumeric() { out.push(c.to_ascii_lowercase()); } else if !out.is_empty() && !out.ends_with('-') { out.push('-'); }
    }
    while out.ends_with('-') { out.pop(); }
    out
}

pub(crate) fn question(key: &str, title: &str, more: &str) -> String {
    format!(r#"id="g-{}" data-ask="{}" data-words="{}""#, slug(key), esc(title), esc(more))
}

/// Where on Guards a setting is changed, and what stands there; a setting with a question for each site or guard has no one place.
pub(crate) fn asked_at(setting: &str) -> Option<(String, &'static str)> {
    let (key, title) = match setting {
        TURN_KEY => ("turn:all", TURN.title),
        GUEST_KEY => ("guest:all", GUEST.title),
        GRANT_SCOPE_KEY => ("grant-scope:task", "Task write grants across repositories"),
        PATHS_KEY => ("files:workflows", "Agents may edit the files that tell GitHub what to run"),
        PEOPLE_ANSWER => ("answers:people", "People of a project may answer its everyday cards"),
        _ => return None,
    };
    Some((format!("/guards#g-{}", slug(key)), title))
}

/// The questions of the drawn page, for the Settings search: address, title, other words and what each says now, as HTML text.
/// Read from the page itself, so what the search finds is what stands there.
pub(crate) fn asks(data: &PageData) -> Vec<Value> {
    static ASK: LazyLock<Option<Regex>> = LazyLock::new(|| python(r#"id="(g-[^"]*)" data-ask="([^"]*)" data-words="([^"]*)"(?:[^>]* data-mode="([^"]*)")?"#).ok());
    let page = draw(data, true) + &rest_part(data, true);
    let now = |mode: &str| match mode { "yes" | "allowed" => "Yes", "no" => "No", "on" => "On", "off" => "Off", "note" => "Only a note", _ => "" }.to_owned();
    ASK.iter().flat_map(|ask| ask.captures_iter(&page)).map(|c| json!([format!("/guards#{}", &c[1]), &c[2], &c[3], c.get(4).map_or_else(String::new, |mode| now(mode.as_str()))])).collect()
}

/// What a press says he saw: the line's state, with the end its setting held then. Another state or another end is stale.
pub(crate) fn seen(state: &str, end: Option<f64>) -> String { json!([state, end]).to_string() }

/// When the whole value of `key` ends by itself, if it does.
pub(crate) fn key_end(product: &Product, key: &str) -> Option<f64> {
    product.lookup(key, None).and_then(|(_, source)| crate::pages_tail::end_of(&source))
}

/// What `key` holds now, the shipped value where he set none.
pub(crate) fn key_value(product: &Product, key: &str) -> Option<Value> {
    product.lookup(key, None).map(|(v, _)| fleetd_store::settings::val::to_serde(&v))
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

/// One owner-only list of kinds, drawn as a line with two buttons for each.
struct KindList {
    /// The first half of a line's id: `turn:cost`.
    id: &'static str,
    key: &'static str,
    /// The kinds are the setting's own; `opens` says each in our words and gives the order, a kind with no words first.
    kinds: &'static [&'static str],
    opens: &'static [(&'static str, &'static str)],
    title: &'static str,
    sub: &'static str,
    /// The word a kind that goes on is pressed and shown by, beside "on".
    goes: (&'static str, &'static str),
    stops: &'static str,
    /// A kind named in the setting goes on; else it is one that is stopped.
    named_goes: bool,
    ask_all: &'static str,
    ask_one: &'static str,
}

const TURN: KindList = KindList {
    id: "turn", key: TURN_KEY, kinds: &OWNER_TURN_PASS_KINDS,
    opens: &[
        ("cost", "heavy or very long commands on the shared computer"),
        ("file", "writing protected files and what the other file guards stop"),
        ("git", "changing the shared copy, or work another agent set aside"),
        ("landing", "rewriting the main history, or a push to an unknown address"),
        ("money", "opens paid GitHub jobs and the most expensive model"),
        ("login", "opens reading passwords and keys, and your own door"),
        ("public", "opens pushing and posting where anyone can read"),
        ("delete", "opens deleting folders and unsaved work for good"),
    ],
    title: "When you direct a turn yourself",
    sub: "When you type the order yourself, a guard of a kind set here only writes a note and lets it through. Any other turn still stops.",
    goes: ("note", "Goes on, with a note"), stops: "Still stops", named_goes: true,
    ask_all: "When you order it yourself, every guard only notes: money, logins, public posts and deletes too. Yes?",
    ask_one: "When you order it yourself, {kind} guards only note: {opens}. Yes?",
};

const GUEST: KindList = KindList {
    id: "guest", key: GUEST_KEY, kinds: &FOREIGN_TURN_KINDS,
    opens: &[
        ("read", "looking into files of the agent's own folder, never keys"),
        ("write", "changing files of the agent's own folder"),
        ("git", "looking at its own copy and committing there; no push"),
        ("test", "reading how a test of its own went; none is started"),
        ("chat", "reading and writing in the chat"),
        ("tasks", "reading, filing and commenting tasks; one filed waits for one of yours"),
        ("fleet", "asking Fleet how things stand"),
        ("helpers", "starting helpers, which may do no more than this"),
        ("repl", "Claude agents run every command through a tool called REPL, which stops here, so they answer only in their next turn. This lets go a REPL call that is one single command or one single file, and only what the lines above let go; any other code in it still stops"),
    ],
    title: "When somebody from outside asks",
    sub: "A guest of a shared room, or somebody who writes to an agent from another service. Only what stands here goes on. Landing, settings, sign-ins, money and starting or stopping agents always stop.",
    goes: ("off", "Goes on"), stops: "Stops", named_goes: true,
    ask_all: "Anybody outside who can write to an agent can then have it do all of this. Yes?",
    ask_one: "Somebody outside can then have an agent do this: {opens}. Yes?",
};

impl KindList {
    fn words(&self) -> [(&'static str, &'static str); 2] { [("on", self.stops), self.goes] }

    /// The state of one kind. A setting that does not read as a list leaves everything stopped.
    fn holds(&self, held: Option<&Value>, kind: &str) -> &'static str {
        let named = held.and_then(Value::as_array).map_or(!self.named_goes, |kinds| kinds.iter().any(|k| k == kind));
        if named == self.named_goes { self.goes.0 } else { "on" }
    }

    /// The page and its stale-press check share this description. Two different sets can have the same count.
    fn all(&self, held: Option<&Value>) -> String {
        let go: Vec<_> = self.kinds.iter().copied().filter(|k| self.holds(held, k) != "on").collect();
        match go.len() {
            0 => "on".to_owned(),
            n if n == self.kinds.len() => self.goes.0.to_owned(),
            n => format!("{n} of {} go on: {}", self.kinds.len(), go.join(", ")),
        }
    }

    fn section(&self, held: Option<&Value>, end: Option<f64>, press: bool) -> String {
        let mut kinds = self.kinds.to_vec();
        kinds.sort_by_key(|k| self.opens.iter().position(|o| o.0 == *k));
        let mut out = format!(r#"<h2>{}</h2><details class="gd-run"><summary>What this lets go, and what still stops</summary><p class="sub">{}</p></details><div class="gds">"#, self.title, self.sub);
        let all = self.all(held);
        let part = if all.contains(' ') { format!(r#"<p class="gd-eg">{}</p>"#, esc(&all)) } else { String::new() };
        let id = self.id;
        let _ = write!(out, r#"<article {} class="gd" data-{id}="all"><h3>Everything below</h3>{part}"#, question(&format!("{id}:all"), self.title, &format!("everything bypass permissions {}", self.kinds.join(" "))));
        if press {
            presses(&mut out, ROUTE, &format!("{id}:all"), &json!({"id": format!("{id}:all"), "expected": seen(&all, end)}), &self.words(), &all, Some((self.goes.0, self.ask_all.to_owned())));
        }
        out.push_str("</article>");
        let set = kinds.iter().filter(|k| self.holds(held, k) != "on").count();
        let _ = write!(out, r#"<details class="gd-run"><summary>Each kind by itself{}</summary>"#, if set == 0 { String::new() } else { format!(", {set} set") });
        for kind in kinds {
            let (mode, opens) = (self.holds(held, kind), self.opens.iter().find(|o| o.0 == kind).map_or("no words for it yet", |o| o.1));
            let _ = write!(out, r#"<article {} class="gd" data-{id}="{kind}"><h3>{kind}</h3><p class="gd-eg">{opens}</p>"#, question(&format!("{id}:{kind}"), &format!("{}: {kind}", self.title), opens));
            if press {
                let ask = self.ask_one.replace("{kind}", kind).replace("{opens}", opens);
                presses(&mut out, ROUTE, &format!("{id}:{kind}"), &json!({"id": format!("{id}:{kind}"), "expected": seen(mode, end)}), &self.words(), mode, Some((self.goes.0, ask)));
            }
            out.push_str("</article>");
        }
        out.push_str("</details></div>");
        out
    }

    /// One press: one kind, or all of them, in or out of the setting.
    fn post(&self, store: &DecisionStore, kind: &str, mode: &str, expected: &str) -> WriteRes {
        let all = kind == "all";
        let Some(said) = self.words().iter().find(|m| m.0 == mode).map(|m| m.1).filter(|_| all || self.kinds.contains(&kind)) else {
            return Err(e400("That is not a kind of guard the setting knows; nothing was set."));
        };
        press_key(store, self.key, expected, |product, _| {
            // As the page shows it: the shipped list where he set none.
            let value = key_value(product, self.key);
            let value = value.as_ref();
            let held = if all { self.all(value) } else { self.holds(value, kind).to_owned() };
            let words = self.kinds.iter().filter(|k| (all || **k == kind) && self.holds(value, k) != mode).map(|k| (*k).to_owned()).collect();
            Ok((held, if (mode == "on") == self.named_goes { Put::Drop(words) } else { Put::Add(words) }))
        })?;
        Ok(json!({"ok": true, "said": format!("{}: {said}.", if all { "Everything below" } else { kind })}))
    }
}

/// What one press changes of a setting: words in or out of its list, both at once where one word takes another's place, or its whole value where the place of a row counts
/// (`follow`: written back to the shipped value, the key follows the release again).
pub(crate) enum Put { Add(Vec<String>), Drop(Vec<String>), Swap { out: Vec<String>, put: Vec<String> }, Whole { value: Value, follow: bool } }

const GUARDS_PRESS: &str = "his press on the Guards page";

/// One press on a setting this page writes. `read` says of the held value what the page showed of it, and what the press
/// puts there. A held value keeps its end, or one press would make every temporary word in it permanent.
pub(crate) fn press_key(store: &DecisionStore, key: &str, expected: &str, read: impl Fn(&Product, Option<&Value>) -> Result<(String, Put), (u16, Value)>) -> Result<(), (u16, Value)> {
    press_key_as(store, key, GUARDS_PRESS, expected, read)
}

pub(crate) fn press_key_as(store: &DecisionStore, key: &str, because: &str, expected: &str, read: impl Fn(&Product, Option<&Value>) -> Result<(String, Put), (u16, Value)>) -> Result<(), (u16, Value)> {
    let product = settings_product(store)?;
    // The version refuses a write another settings write came before.
    let version = product.version().map_err(e503)?;
    let (held, put) = read(&product, read_settings_map(store).map_err(e503)?.get(key))?;
    let source = product.lookup(key, None).ok_or_else(|| e503(format!("Not set: {key} could not be read.")))?.1;
    if seen(&held, crate::pages_tail::end_of(&source)) != expected {
        return Err(e409("It changed since this page was read; nothing was set.", "stale"));
    }
    let opts = SetOpts { because, expected_version: Some(version), ends_elsewhere: true, ..SetOpts::default() };
    let word_edit = match &put {
        Put::Add(words) | Put::Drop(words) if words.is_empty() => return Ok(()),
        Put::Add(words) => WordEdit { add: words, drop: &[] },
        Put::Drop(words) => WordEdit { add: &[], drop: words },
        Put::Swap { out, put } => WordEdit { add: put, drop: out },
        Put::Whole { value, follow } => {
            let until = fleetd_store::settings::products::until_of(&source);
            return set_setting(store, &product, key, value, &SetOpts { until: until.as_deref(), follow_default: *follow, ..opts }).map(|_| ());
        }
    };
    set_setting(store, &product, key, &Value::Null, &SetOpts { word_edit: Some(word_edit), ..opts }).map(|_| ())
}

fn host_words() -> [(&'static str, &'static str); 2] { [("shut", "Not allowed"), ("open", "Allowed")] }

fn host_held(held: Option<&Value>, word: &str) -> bool { held.and_then(Value::as_array).is_some_and(|words| words.iter().any(|w| w == word)) }

/// One row for each machine an agent proposed in fab's registry, and for each word the setting holds that no proposal has:
/// what stands open shows here, whatever became of its proposal. A word is `name=address`.
pub(crate) fn read_machines(global: &std::path::Path, held: Option<&Value>) -> Vec<Value> {
    let proposed = fleetd_infra::fabhome::proposed_machines(&fleetd_infra::fabhome::beside(global.parent().unwrap_or(global)));
    let mut rows: Vec<(String, String, Vec<String>)> = proposed.iter().map(|m| {
        let said = if m.whose.is_empty() { m.names[0].clone() } else { format!("{} ({})", m.whose, m.names[0]) };
        (m.names[0].clone(), said, m.names.iter().map(|n| format!("{n}={}", m.address)).collect())
    }).collect();
    for word in held.and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) {
        if !rows.iter().any(|r| r.2.iter().any(|w| w == word)) { rows.push((word.to_owned(), word.split('=').next().unwrap_or(word).to_owned(), vec![word.to_owned()])); }
    }
    rows.into_iter().map(|(id, said, words)| {
        let open = words.iter().filter(|w| host_held(held, w)).count();
        let state = if open == 0 { "shut" } else if open == words.len() { "open" } else { "part" };
        json!({"id": id, "said": said, "words": words, "state": state})
    }).collect()
}

fn machine_words(row: &Value) -> Vec<&str> { row["words"].as_array().into_iter().flatten().filter_map(Value::as_str).collect() }

/// What the page showed of one computer: another name or address in its row since then makes the press stale.
fn machine_seen(row: &Value) -> String { format!("{} {}", row["state"].as_str().unwrap_or(""), machine_words(row).join(" ")) }

fn machines_section(rows: Option<&Value>, end: Option<f64>, press: bool) -> String {
    if let Some(n) = rows.and_then(Value::as_u64).filter(|n| *n > 0) {
        return format!(r#"<h2>Your other computers</h2><p class="sub">{n} {} here. Names are for the owner.</p>"#, if n == 1 { "computer stands" } else { "computers stand" });
    }
    let Some(rows) = rows.and_then(Value::as_array).filter(|r| !r.is_empty()) else { return String::new() };
    let mut out = r#"<h2>Your other computers</h2><div class="gds">"#.to_owned();
    for row in rows {
        let (id, said, state) = (row["id"].as_str().unwrap_or(""), row["said"].as_str().unwrap_or(""), row["state"].as_str().unwrap_or(""));
        let _ = write!(out, r#"<article {} class="gd" data-machine="{}" data-mode="{state}"><h3>Agents may administer {} as they do the other computers</h3><p class="gd-eg">Allowed: they may change its system settings over ssh (files under /etc), and the guard only writes a note.</p><p class="gd-eg">Still refused there: deleting files under /etc, and changing the agents’ own setup in your home folder. No other computer opens, and no fleet job runs there.</p>"#, question(&format!("machine:{id}"), &format!("Agents may administer {said} as they do the other computers"), "machine system settings ssh permission"), esc(id), esc(said));
        let words = machine_words(row);
        let names: Vec<&str> = words.iter().map(|w| w.split('=').next().unwrap_or(w)).collect();
        let at = words.first().and_then(|w| w.split_once('=')).map_or("no address", |w| w.1);
        let _ = write!(out, r#"<p class="gd-eg">Only under the name {}, at its address {}.</p>"#, esc(&names.join(" or ")), esc(at));
        if state == "part" { out.push_str(r#"<p class="gd-eg">Only some of its names are allowed now.</p>"#); }
        if press {
            let ask = ("open", format!("Agents may then change system settings on {said} over ssh. You can take it back here. Yes?"));
            presses(&mut out, ROUTE, &format!("machine:{id}"), &json!({"id": format!("machine:{id}"), "expected": seen(&machine_seen(row), end)}), &host_words(), state, Some(ask));
        }
        out.push_str("</article>");
    }
    out.push_str("</div>");
    out
}

/// One press: every name of one listed computer in or out of `judge.administered_hosts`.
fn post_machine(store: &DecisionStore, id: &str, mode: &str, expected: &str) -> WriteRes {
    let row = |held: Option<&Value>| read_machines(store.global_dir(), held).into_iter().find(|m| m["id"] == id);
    let map = read_settings_map(store).map_err(e503)?;
    let (Some(machine), Some(word)) = (row(map.get(HOSTS_KEY)), host_words().into_iter().find(|w| w.0 == mode)) else {
        return Err(e400("That is not a computer in the list; nothing was set."));
    };
    let open = mode == "open";
    press_key(store, HOSTS_KEY, expected, |_, held| {
        let (shown, words) = row(held).map_or_else(Default::default, |m| {
            (machine_seen(&m), machine_words(&m).into_iter().filter(|w| host_held(held, w) != open).map(str::to_owned).collect())
        });
        Ok((shown, if open { Put::Add(words) } else { Put::Drop(words) }))
    })?;
    Ok(json!({"ok": true, "said": format!("Agents administer {}: {}.", machine["said"].as_str().unwrap_or(id), word.1)}))
}

/// `seats.blocking_prompts` as one read gave it, for the program's own reader of its rows.
struct Questions(Value);

impl Settings for Questions {
    fn get(&self, _key: &str) -> Result<Value, String> { Ok(self.0.clone()) }
}

fn trust_words() -> [(&'static str, &'static str); 2] { [("off", "Off"), ("on", "On")] }

/// Whether the held rows answer a linked worktree's trust page, as a start's watch reads them. None: the list does not read.
fn trust_held(held: &Questions) -> Option<&'static str> {
    held.words(cliprompt::KEY).ok()?;
    Some(if cliprompt::trusts(&cliprompt::table(held), &TRUST_REPOSITORY) { "on" } else { "off" })
}

fn read_questions(product: &Product) -> Option<Questions> { product.lookup_strict(cliprompt::KEY, None).ok().map(Questions) }

/// What the page draws of it. `whole`: every wording of the trust question that may come there is answered, without which a
/// plain start is refused in front of it. Null: the list does not read.
pub(crate) fn read_trust(product: Option<&Product>) -> Value {
    let read = product.and_then(read_questions).and_then(|held| Some((trust_held(&held)?, held)));
    read.map_or(Value::Null, |(state, held)| json!({"state": state, "whole": cliprompt::answers_trust(&held, true, None).is_ok()}))
}

/// "When an agent starts in a new folder": Claude Code's question about the repository, answered for him or left to him.
fn trust_section(held: &Value, end: Option<f64>, press: bool) -> String {
    let mut out = r#"<h2>When an agent starts in a new folder</h2><div class="gds">"#.to_owned();
    let state = held["state"].as_str();
    let _ = write!(out, r#"<article {} class="gd" data-trust="repository" data-mode="{}"><h3>Trust the repository for me</h3><p class="gd-eg">When Fleet starts one of its own agents in a new folder, Claude Code can ask whether to trust the repository. On: Fleet says yes for you, only for agents it starts itself and only for the repository it starts them in.</p>"#, question("trust:repository", "Trust the repository for me", "new folder Claude Code permission"), state.unwrap_or("unread"));
    match state {
        None => out.push_str(r#"<p class="notice warn">The list of questions Fleet knows does not read, so this cannot be set now.</p>"#),
        Some(state) if press => {
            if state == "on" && held["whole"] != true { out.push_str(r#"<p class="gd-eg">Fleet does not answer every wording of this question yet, so it can still refuse to start an agent there.</p>"#); }
            if let Some(at) = end { let _ = write!(out, r#"<p class="gd-eg">The list this stands in ends {}. What stood before comes back then.</p>"#, crate::outward::pacific(at)); }
            let ask = ("on", "Files in that repository can then run code without asking. Off stops new answers; what is trusted by then stays trusted. Yes?".to_owned());
            presses(&mut out, ROUTE, "trust:repository", &json!({"id": "trust:repository", "expected": seen(state, end)}), &trust_words(), state, Some(ask));
        }
        Some(_) => {}
    }
    out.push_str("</article></div>");
    out
}

/// The held rows with the repository's question answered or only named, in its own place: the first row that reads a page
/// wins, so one at the end would change nothing. A list without the question gets it behind the other trust pages.
fn trust_put(rows: &[String], on: bool) -> Vec<String> {
    let asks = |row: &String, heading: &str| Prompt::parse(row).is_some_and(|p| p.text.trim_end_matches('?').eq_ignore_ascii_case(heading.trim_end_matches('?')));
    let (heading, yes) = TRUST_REPOSITORY;
    let word = if on { format!("{heading} => option: {yes}") } else { heading.to_owned() };
    let mut next = rows.to_vec();
    if let Some(at) = rows.iter().position(|row| asks(row, heading)) {
        next[at] = word;
    } else {
        let at = rows.iter().rposition(|row| TRUST_PAGES.iter().any(|page| asks(row, page.0))).map_or(rows.len(), |at| at + 1);
        next.insert(at, word);
    }
    next
}

/// One press: the one row of `seats.blocking_prompts` that asks about the repository, answered or only named.
fn post_trust(store: &DecisionStore, what: &str, mode: &str, expected: &str) -> WriteRes {
    let Some(word) = trust_words().into_iter().find(|w| what == "repository" && w.0 == mode) else {
        return Err(e400("That is not a question in the list; nothing was set."));
    };
    press_key(store, cliprompt::KEY, expected, |product, _| {
        let unread = || e503("Not set: the list of questions Fleet knows does not read.");
        let held = read_questions(product).ok_or_else(unread)?;
        let (state, rows) = (trust_held(&held).ok_or_else(unread)?, held.words(cliprompt::KEY).map_err(|_| unread())?);
        if state == mode { return Ok((state.to_owned(), Put::Add(Vec::new()))); }
        let next = json!(trust_put(&rows, mode == "on"));
        if trust_held(&Questions(next.clone())) != Some(mode) {
            return Err(e503("Not set: another row of that list answers this question first."));
        }
        Ok((state.to_owned(), Put::Whole { value: next, follow: true }))
    })?;
    Ok(json!({"ok": true, "said": format!("Trust the repository for me: {}.", word.1)}))
}

fn grant_scope_words() -> [(&'static str, &'static str); 2] {
    [("same-repo", "Same repository only"), ("claimed-lane", "Any claimed lane")]
}

fn grant_scope_held(held: Option<&Value>) -> &'static str {
    if held.and_then(Value::as_str) == Some("claimed-lane") { "claimed-lane" } else { "same-repo" }
}

/// "Task write grants across repositories": whether a `task=path` write grant reaches a claimed lane in another
/// repository from an agent's window, or stays bound to the window's own repository.
fn grant_scope_section(held: Option<&Value>, end: Option<f64>, press: bool) -> String {
    let mode = grant_scope_held(held);
    let mut out = format!(
        r#"<h2>Task write grants across repositories</h2><div class="gds"><article {question} class="gd" data-grant-scope="task" data-mode="{mode}"><h3>Task write grants across repositories</h3><p class="gd-eg">When a task has a write grant for a protected file (such as a workflow file), Same repository only lets it reach checkouts of the repository the agent’s window stands in. Any claimed lane lets the target lane’s own live claim decide, even when the agent’s window stands in another repository (1 refusal in all logs).</p><p class="gd-eg">Still refused either way: bare grants without a task, main or unclaimed lanes, another task’s grant, another agent’s task, hand-written git config, host files, and the lease book.</p><p class="gd-eg">What opens: while that grant is active, another agent could write the same granted file in an active claimed lane (commit and push lease-fence still hold). A task grant’s relative path also matches in any repository where that task holds a claimed lane.</p>"#,
        question = question("grant-scope:task", "Task write grants across repositories", "protected file permission"),
    );
    if press {
        if let Some(at) = end {
            let _ = write!(out, r#"<p class="gd-eg">This setting ends {}. What stood before comes back then.</p>"#, crate::outward::pacific(at));
        }
        let ask = ("claimed-lane", "A task=path write grant will then reach any lane with a live claim for that task, even from an agent window in another repository. Bare grants, unclaimed lanes, other tasks, other agents' tasks, and host files stay refused. Yes?".to_owned());
        presses(&mut out, ROUTE, "grant-scope:task", &json!({"id": "grant-scope:task", "expected": seen(mode, end)}), &grant_scope_words(), mode, Some(ask));
    }
    out.push_str("</article></div>");
    out
}

/// One press: `judge.task_grant_scope` between `same-repo` (shipped) and `claimed-lane`.
fn post_grant_scope(store: &DecisionStore, what: &str, mode: &str, expected: &str) -> WriteRes {
    let Some(word) = grant_scope_words().into_iter().find(|w| what == "task" && w.0 == mode) else {
        return Err(e400("That is not a grant scope choice; nothing was set."));
    };
    press_key(store, GRANT_SCOPE_KEY, expected, |_, value| {
        let held = grant_scope_held(value);
        if held == mode {
            return Ok((held.to_owned(), Put::Add(Vec::new())));
        }
        Ok((held.to_owned(), Put::Whole { value: json!(mode), follow: true }))
    })?;
    Ok(json!({"ok": true, "said": format!("Task write grants across repositories: {}.", word.1)}))
}

fn workflow_words() -> [(&'static str, &'static str); 2] { [("on", "No"), ("off", "Yes")] }

/// Whether the files that tell GitHub what to run are protected. A setting that does not read as a list counts as so.
fn workflows_held(held: Option<&Value>) -> &'static str {
    if held.and_then(Value::as_array).is_some_and(|words| !words.iter().any(|w| w == WORKFLOWS)) { "off" } else { "on" }
}

/// "Files that tell GitHub what to run": whether an agent may edit them without a word of his for each.
fn workflows_section(held: Option<&Value>, end: Option<f64>, press: bool) -> String {
    let mode = workflows_held(held);
    let mut out = format!(r#"<h2>Files that tell GitHub what to run</h2><div class="gds"><article {question} class="gd" data-files="workflows" data-mode="{mode}"><h3>Agents may edit the files that tell GitHub what to run, without asking you</h3><p class="gd-eg">Such a file can start a live release or use a project’s stored keys. In a project that lands through Fleet’s door, a second agent reads each change after it lands. The other protected files stay as they are.</p>"#, question = question("files:workflows", "Agents may edit the files that tell GitHub what to run, without asking you", "workflow permission"));
    if press {
        if let Some(at) = end { let _ = write!(out, r#"<p class="gd-eg">This setting ends {}. What stood before comes back then.</p>"#, crate::outward::pacific(at)); }
        let ask = ("off", "Every agent can then edit these files in every project. Such a file can start a live release or use a project’s stored keys. Yes?".to_owned());
        presses(&mut out, ROUTE, "files:workflows", &json!({"id": "files:workflows", "expected": seen(mode, end)}), &workflow_words(), mode, Some(ask));
    } else {
        // Without the buttons the heading alone reads as a fact.
        let _ = write!(out, "<p>Now: {}.</p>", workflow_words().into_iter().find(|w| w.0 == mode).map_or("No", |w| w.1));
    }
    out.push_str("</article></div>");
    out
}

/// One press: the one word in or out of `judge.protected_write_paths`, the rest of the list untouched.
fn post_workflows(store: &DecisionStore, what: &str, mode: &str, expected: &str) -> WriteRes {
    let Some(word) = workflow_words().into_iter().find(|w| what == "workflows" && w.0 == mode) else {
        return Err(e400("That is not a line of the protected files; nothing was set."));
    };
    press_key(store, PATHS_KEY, expected, |product, _| {
        // As the judge reads it: the shipped list where he set none.
        let value = key_value(product, PATHS_KEY);
        if !value.as_ref().is_some_and(Value::is_array) { return Err(e503("Not set: the list of protected files does not read.")); }
        let held = workflows_held(value.as_ref());
        let words = if held == mode { Vec::new() } else { vec![WORKFLOWS.to_owned()] };
        Ok((held.to_owned(), if mode == "off" { Put::Drop(words) } else { Put::Add(words) }))
    })?;
    Ok(json!({"ok": true, "said": format!("Agents may edit the files that tell GitHub what to run: {}.", word.1)}))
}

fn member_words() -> [(&'static str, &'static str); 2] { [("no", "No"), ("yes", "Yes")] }

/// One row for each project at another home that a line of this Fleet joined, but not for this Fleet itself; and one for each
/// word the setting holds that no such row has, so that he can take it out: he said Yes to another project than the one the
/// line opens now. `own`: this Fleet was started for that home ([`OwnHome`]), its members count already and nothing is pressed. An id is the word itself, as [`Join::pair`] writes it
/// with the id that home gave ([`fleetd_line::opened`]). `name`: what it is called there, null while its line has not
/// reached it. `who`: the people the line lets ask, null for whomever that home lets. `offers`: which agents of other projects can be
/// called over it too ([`fleetd_line::said`]), null where its word names none. `notes`: the room there that the lead's headline and the
/// morning note go to (`notes=ROOM`), null where none does.
pub(crate) fn read_members(state_root: &std::path::Path, global: &std::path::Path, own_home: &OwnHome, joined: Option<&Value>, held: Option<&Value>) -> Vec<Value> {
    let words = |list: Option<&Value>| -> Vec<String> { list.and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect() };
    let held = words(held);
    let mut homes: BTreeMap<String, (Option<String>, Callers, Option<String>)> = BTreeMap::new();
    let (mut own, mut notes): (Vec<Value>, BTreeMap<String, String>) = Default::default();
    for join in words(joined).iter().filter_map(|word| Join::read(word).ok()).filter(|join| join.url != SELF) {
        let (id, name) = fleetd_line::opened(global, &join).map_or_else(Default::default, |(id, name)| (id, Some(name)));
        let offers = fleetd_line::said(state_root, global, &join);
        if own_home.is(&join) {
            own.push(json!({"id": join.pair(&id), "own": true, "joined": true, "name": name, "offers": offers, "notes": join.notes}));
            continue;
        }
        if let Some(room) = &join.notes { notes.insert(join.pair(&id), room.clone()); }
        let (_, who, offered) = homes.entry(join.pair(&id)).or_insert_with(|| (name, Callers::Named(Vec::new()), None));
        *offered = offered.take().into_iter().chain(offers).reduce(|one, more| format!("{one}; {more}"));
        match (&mut *who, join.callers) {
            (Callers::Named(who), Callers::Named(more)) => who.extend(more),
            (Callers::Everyone, _) | (Callers::Home, Callers::Named(_)) => {}
            (_, wider) => *who = wider,
        }
    }
    // An agent is no member, whatever its home says.
    let who = |callers: Callers| match callers {
        Callers::Home => Value::from("the home's"),
        Callers::Everyone => Value::Null,
        Callers::Named(named) => named.into_iter().filter(|(sort, _)| *sort == ActorSort::Person).map(|(_, id)| id).collect(),
    };
    let is = |word: &String| homes.get(word).is_some_and(|(name, ..)| name.is_some());
    // Its line has not reached that address yet, so nobody can tell whether the word is still true.
    let waits = |word: &str| homes.iter().any(|(id, (name, ..))| name.is_none() && Join::apart(id).zip(Join::apart(word)).is_some_and(|(line, held)| (line.0, line.1) == (held.0, held.1)));
    let left: Vec<Value> = held.iter().filter(|word| !word.starts_with("!no!") && !is(word)).map(|word| json!({"id": word, "state": "yes", "joined": false, "waits": waits(word)})).collect();
    homes.into_iter().map(|(id, (name, callers, offers))| json!({"id": id, "blocked": held.contains(&format!("!no!{id}")), "state": if name.is_some() && held.contains(&id) { "yes" } else { "no" }, "joined": true, "name": name, "who": who(callers), "offers": offers, "notes": notes.get(&id)})).chain(own).chain(left).collect()
}

pub(crate) fn read_looks(global: &std::path::Path, joined: Option<&Value>, held: Option<&Value>) -> Vec<Value> {
    fn words(list: Option<&Value>) -> impl Iterator<Item = &str> { list.and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) }
    let lines = words(joined).filter_map(|word| Join::read(word).ok()).filter(|join| join.url != SELF);
    let homes: BTreeMap<String, String> = lines.filter_map(|join| fleetd_line::opened(global, &join).map(|(id, name)| (join.pair(&id), name))).collect();
    homes.iter().map(|(id, name)| json!({"id": id, "name": name, "joined": true, "blocked": words(held).any(|w| w == format!("!no!{id}")), "state": if words(held).any(|word| word == id) { "yes" } else { "no" }}))
        .chain(words(held).filter(|word| !word.starts_with("!no!") && !homes.contains_key(*word)).map(|word| json!({"id": word, "joined": false, "state": "yes"}))).collect()
}

pub(crate) fn read_own_talk(global: &std::path::Path, joined: Option<&Value>, held: Option<&Value>) -> Vec<Value> {
    read_looks(global, joined, held)
}

fn inherited(rows: &mut [Value], typed: &[Value], tag: &str) {
    for row in rows.iter_mut().filter(|r| r["joined"] == true && r["own"] != true) {
        if row["blocked"] == true { row["state"] = json!("no"); }
        if let Some(proof) = typed.iter().find(|t| t["at"] == row["id"] && t["joined"] == true) {
            if tag == "look" && proof["missing"] == true { row["missing"] = json!(true); }
            if row["blocked"] != true && proof[tag] == true && row["state"] != "yes" {
                row["state"] = json!("yes");
                row["inherited"] = json!(true);
            }
        }
    }
}

fn edit_pair(row: &Value, id: &str, mode: &str) -> Put {
    let no = format!("!no!{id}");
    if mode == "yes" {
        if row["blocked"] == true { Put::Swap { out: vec![no], put: vec![id.to_owned()] } }
        else if row["state"] == "yes" { Put::Add(vec![]) } else { Put::Add(vec![id.to_owned()]) }
    } else if row["blocked"] == true { Put::Add(vec![]) }
    else if row["state"] == "yes" && row["inherited"] != true { Put::Swap { out: vec![id.to_owned()], put: vec![no] } }
    else { Put::Add(vec![no]) }
}

fn look_seen(row: &Value) -> String { format!("{} {}", row["state"].as_str().unwrap_or(""), row["name"].as_str().unwrap_or("not joined")) }

/// The switch in the owner's words. What goes there is one picture of all his projects, on his own pages at that site.
fn look_words(home: &str) -> String { format!("Show this Fleet on your own pages at {home}, to you alone") }

/// The second line under a home: [`look_words`].
fn look_line(row: &Value, end: Option<f64>, press: bool, out: &mut String) {
    let (id, state, joined) = (row["id"].as_str().unwrap_or(""), row["state"].as_str().unwrap_or(""), row["joined"] == true);
    let (project, url, _) = Join::apart(id).unwrap_or((id, "", ""));
    let home = url.split_once("://").map_or(url, |(_, host)| host);
    let _ = write!(out, r#"<p {} data-look="{}" data-mode="{state}"><b>{}</b></p>{}"#, question(&format!("look:{id}"), &look_words(home), project), esc(id), esc(&look_words(home)),
        if joined { "" } else { r#"<p class="gd-eg">Nothing goes there: no line here opens it any more. No takes the word out.</p>"# });
    if !press {
        let _ = write!(out, "<p>Now: {}.</p>", member_words().into_iter().find(|w| w.0 == state).map_or("No", |w| w.1));
        return;
    }
    if let Some(at) = end { let _ = write!(out, r#"<p class="gd-eg">This setting ends {}. What stood before comes back then.</p>"#, crate::outward::pacific(at)); }
    let (key, words) = (format!("look:{id}"), member_words());
    let ask = ("yes", format!("The names of your agents, projects and computers, the titles of tasks, questions and landings, of all projects, and how much of each AI plan is left go to {home}, where only you see them, on Home, Agents, Activity, Machines and Signals. Open cards from agents of {project} go there whole, and your press there answers them; one about money, a key, a public post or deleting goes only as a title and a link. Where Fleet cannot reach your phone, {home} rings it for a card. No, pressed here, takes the picture away and ends the cards; what a card said stays in that room, for you and your agents alone. Yes?"));
    presses(out, ROUTE, &key, &json!({"id": key, "expected": seen(&look_seen(row), end)}), if joined { &words } else { &words[..1] }, state, Some(ask));
}

/// One press: one word of [`Join::pair`] in or out of chat.home_look. In only while a line here opens that very project; out always.
fn post_look(store: &DecisionStore, id: &str, mode: &str, expected: &str) -> WriteRes {
    let Some(word) = member_words().into_iter().find(|w| w.0 == mode) else { return Err(e400("mode is no or yes; nothing was set.")) };
    press_key(store, fleetd_line::LOOK_KEY, expected, |product, _| {
        let mut rows = read_looks(store.global_dir(), key_value(product, JOIN_KEY).as_ref(), key_value(product, fleetd_line::LOOK_KEY).as_ref());
        let typed = read_typed_there(store.global_dir(), &store.own_home, key_value(product, JOIN_KEY).as_ref(), key_value(product, fleetd_line::OWNER_WRITES_THERE).as_ref());
        inherited(&mut rows, &typed, "look");
        let Some(row) = rows.iter().find(|r| r["id"] == id && (mode == "no" || r["joined"] == true)) else {
            return Err(e400("No line of this Fleet opens that project at that address; nothing was set."));
        };
        if row["missing"] == true && mode == "yes" { return Err(e400("This site cannot show the picture.")); }
        Ok((look_seen(row), edit_pair(row, id, mode)))
    })?;
    let home = Join::apart(id).map_or(id, |(_, url, _)| url.split_once("://").map_or(url, |(_, host)| host));
    let then = if mode == "yes" { "It stands there within a minute." } else { "It goes from there within a minute, or, if that site does not answer, within a day." };
    Ok(json!({"ok": true, "said": format!("{}: {}. {then}", look_words(home), word.1)}))
}

/// The third line under a home: "Copy your own talk with agents to NAME, for you alone".
fn own_talk_line(row: &Value, end: Option<f64>, press: bool, out: &mut String) {
    let (id, state, joined) = (row["id"].as_str().unwrap_or(""), row["state"].as_str().unwrap_or(""), row["joined"] == true);
    let (project, url, _) = Join::apart(id).unwrap_or((id, "", ""));
    let (name, home) = (row["name"].as_str().unwrap_or(project), url.split_once("://").map_or(url, |(_, host)| host));
    let _ = write!(out, r#"<p {} data-own-talk="{}" data-mode="{state}"><b>Copy your own talk with agents to {}, for you alone</b></p>{}"#, question(&format!("own-talk:{id}"), &format!("Copy your own talk with agents to {name}, for you alone"), home), esc(id), esc(name),
        if joined { "" } else { r#"<p class="gd-eg">Nothing goes there: no line here opens it any more. No takes the word out.</p>"# });
    if !press {
        let _ = write!(out, "<p>Now: {}.</p>", member_words().into_iter().find(|w| w.0 == state).map_or("No", |w| w.1));
        return;
    }
    if let Some(at) = end { let _ = write!(out, r#"<p class="gd-eg">This setting ends {}. What stood before comes back then.</p>"#, crate::outward::pacific(at)); }
    let (key, words) = (format!("own-talk:{id}"), member_words());
    let ask = ("yes", format!("New DM talk between you and your agents, from when your own switch on {home} is turned on, then goes to {home} for {name}, for you alone. Messages with keys or secrets stay on this computer. You can take it back here or there. Yes?"));
    presses(out, ROUTE, &key, &json!({"id": key, "expected": seen(&look_seen(row), end)}), if joined { &words } else { &words[..1] }, state, Some(ask));
}

/// One press: one word of [`Join::pair`] in or out of `chat.own_talk_copy`. In only while a line here opens that very project;
/// out always.
fn post_own_talk(store: &DecisionStore, id: &str, mode: &str, expected: &str) -> WriteRes {
    let Some(word) = member_words().into_iter().find(|w| w.0 == mode) else { return Err(e400("mode is no or yes; nothing was set.")) };
    press_key(store, fleetd_line::OWN_TALK_KEY, expected, |product, _| {
        let rows = read_own_talk(store.global_dir(), key_value(product, JOIN_KEY).as_ref(), key_value(product, fleetd_line::OWN_TALK_KEY).as_ref());
        let Some(row) = rows.iter().find(|r| r["id"] == id && (mode == "no" || r["joined"] == true)) else {
            return Err(e400("No line of this Fleet opens that project at that address; nothing was set."));
        };
        let words = if row["state"] == mode { Vec::new() } else { vec![id.to_owned()] };
        Ok((look_seen(row), if mode == "yes" { Put::Add(words) } else { Put::Drop(words) }))
    })?;
    Ok(json!({"ok": true, "said": format!("Copy your own talk with agents to {}, for you alone: {}.", Join::apart(id).map_or(id, |word| word.0), word.1)}))
}

pub(crate) fn read_typed_there(global: &std::path::Path, own_home: &OwnHome, joined: Option<&Value>, held: Option<&Value>) -> Vec<Value> {
    use fleetd_infra::outside::{account_grant, writes_there_in};
    let list = |list: Option<&Value>| -> Vec<String> { list.and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect() };
    let held = list(held);
    let lines = list(joined).into_iter().filter_map(|word| Join::read(&word).ok()).filter(|join| join.url != SELF);
    let now: BTreeMap<_, _> = lines.filter_map(|join| {
        let (word, name) = fleetd_line::writes_as(global, &join)?;
        let missing = fleetd_line::look_missing(global, &join);
        writes_there_in(&word, std::slice::from_ref(&word)).then(|| (word, (name, own_home.is(&join), missing)))
    }).collect();
    let mut rows = Vec::new();
    for (word, (name, own, missing)) in &now {
        let (at, account) = apart_there(word);
        let grant = if *own { None } else { account_grant(word) };
        let four = grant.is_some() && fleetd_infra::outside::four_stands(word, &held);
        let declined = grant.as_ref().is_some_and(|site| held.contains(&format!("{site} four no")));
        let wide = grant.as_ref().is_some_and(|site| held.contains(site));
        let blocked = held.contains(&format!("{at} no"));
        let exact = held.contains(word);
        let state = if (!*own || exact) && writes_there_in(word, &held) { "yes" } else { "no" };
        // Version the question too: an old "no NAME" form promised that the next key would need another press.
        let scope = if grant.is_some() { "site" } else { "key" };
        let shown = format!("{scope} {wide} {blocked} {exact} {state} {name}");
        rows.push(json!({"id": word, "at": at, "account": account, "joined": true, "state": state, "shown": shown,
            "name": name, "grant": grant, "wide": wide, "four": four, "declined": declined, "missing": missing,
            "ask": four && !held.contains(&format!("{at} ask no")), "look": four && !held.contains(&format!("{at} look no")),
            "answers": four && !held.contains(&format!("{at} answers no")), "blocked": blocked, "exact": exact}));
    }
    for word in held.iter().filter(|word| !now.contains_key(*word)) {
        if [" four no", " answers no", " ask no", " look no"].iter().any(|suffix| word.ends_with(suffix)) { continue; }
        if let Some(grant) = word.strip_suffix(" four") {
            let (site, account) = apart_there(grant);
            rows.push(json!({"id":word, "site":site, "account":account, "shown":"withdraw four"}));
            continue;
        }
        if let Some(at) = word.strip_suffix(" no") {
            if !rows.iter().any(|row| row["at"] == at) {
                rows.push(json!({"id": word, "at": at, "blocked": true, "state": "no"}));
            }
            continue;
        }
        let (at, account) = apart_there(word);
        if Join::apart(at).is_some() {
            rows.push(json!({"id": word, "at": at, "account": account, "shown": "withdraw key"}));
        } else {
            // Still withdrawable even after the last line at this site has gone away.
            rows.push(json!({"id": word, "site": at, "account": account, "shown": "withdraw account"}));
        }
    }
    rows
}

fn apart_there(word: &str) -> (&str, &str) {
    let (at, who) = word.split_once(" person=").unwrap_or((word, ""));
    (at, who.split_once(" key=").map_or(who, |(account, _)| account))
}

/// Keep the address stable across project/key rotation and withdrawal. The form still
/// submits the full current proof, never the shorter address used by Find and Settings.
fn site_address(site: &str, account: &str) -> String {
    question(&format!("site:{site} person={account}"), &format!("Everything at {site}, in one Yes"),
        &format!("{account} yes to all four messages picture members work everyday cards permissions"))
}

fn typed_there_line(row: &Value, end: Option<f64>, press: bool, out: &mut String) {
    let word = |key: &str| row[key].as_str().unwrap_or("");
    let (id, state, account) = (word("id"), word("state"), word("account"));
    let key = format!("{TYPED_THERE_ID}{id}");
    let hidden = json!({"id": key, "expected": seen(word("shown"), end)});
    if let Some(at) = end { let _ = write!(out, r#"<p class="gd-eg">This setting ends {}. What stood before comes back then.</p>"#, crate::outward::pacific(at)); }
    if row["joined"] != true {
        let label = if row["shown"] == "withdraw four" {
            let site = word("site");
            let _ = write!(out, r#"<h3 {} data-mode="yes">{} at {}</h3><p>Withdrawing all four leaves separate approvals and refusals in place.</p>"#, site_address(site, account), esc(account), esc(site));
            "Withdraw all four"
        } else if let Some(site) = row["site"].as_str() {
            let _ = write!(out, "<h3 {}>{} at {}</h3><p>Account-wide Yes for all projects and new keys, except projects marked No. Withdrawing it leaves separate project and key approvals and project Nos in place.</p>", question(&key, &format!("What {account} writes at {site} counts as typed here"), "typed permission"), esc(account), esc(site));
            "Withdraw account-wide Yes"
        } else if row["blocked"] == true {
            let _ = write!(out, "<p {}>No for this project stays in place. You can change it when the site identifies the account behind the key again.</p>", question(&key, &format!("What {account} writes there counts as typed here"), "typed permission"));
            return;
        } else {
            let _ = write!(out, "<p {}>Earlier Yes for {}: no line uses this key here now. It can count again if the same key returns.</p>", question(&key, &format!("What {account} writes there counts as typed here"), "typed permission"), esc(account));
            "Withdraw this key’s Yes"
        };
        if press { presses(out, ROUTE, &key, &hidden, &[("withdraw", label)], "", None); }
        return;
    }
    let (project, url, _) = Join::apart(word("at")).unwrap_or_default();
    let home = url.split_once("://").map_or(url, |(_, host)| host);
    let name = row["name"].as_str().unwrap_or(project);
    let _ = write!(out, r#"<p {} data-typed-there="{}" data-mode="{state}"><b>What I write at {} counts as typed here</b></p><p class="gd-eg">{} made this computer’s key for {}. Now for this project: {}.</p>"#, question(&key, &format!("What I write at {home} counts as typed here"), &format!("on {name} permission bypass")), esc(id), esc(home), esc(account), esc(name), if state == "yes" { "Yes" } else { "No" });
    let site = row["grant"].is_string();
    if site && row["four"] == true {
        let _ = write!(out, "<p>On since you said that {} is you at {} and chose all four, except for your separate Nos.</p>", esc(account), esc(url));
        let state = if row["answers"] == true { "yes" } else { "no" };
        let address = question(&format!("site-answers:{}", word("at")), &format!("The owner and admins of {name} at {home} may answer everyday cards"), "members read project cards");
        let _ = write!(out, r#"<p {address} data-answers="{}" data-mode="{state}">The project’s owner and admins may answer everyday cards. Everybody in the project can read those cards.</p>"#, esc(word("at")));
        if press {
            let key = format!("site-answers:{id}");
            presses(out, ROUTE, &key, &json!({"id":key, "expected":seen(&format!("answers {state} {name}"),end)}), &member_words(), state,
                Some(("yes", "Let this project read everyday cards and its owner and admins answer? Your separate choice for everybody still applies.".into())));
        }
    }
    if row["exact"] == true { out.push_str("<p>Your earlier Yes covers only this project and key.</p>"); }
    if row["blocked"] == true { out.push_str("<p>Your No overrides every Yes for this project.</p>"); }
    if !press { return; }
    let (scope, label) = if site {
        ("all projects at this site, including future projects and new keys for this account, except projects marked No", "Yes for all projects at this site")
    } else {
        ("this project and this key only", "Yes for this project and key")
    };
    let ask = format!("{account} at {home} is you. This clears any No for {project} and counts what you write as typed here for {scope}. Whoever gets into that account, or into a chat tied to it, then speaks as you on this computer: agents work, land and set things on their word. If {account} is not yours, press No. Yes?");
    // Default No is not a persistent No, and an exact Yes is not an account Yes. Both still need a press.
    let selected = if row["blocked"] == true { "no" } else if row["wide"] == true || (!site && state == "yes") { "yes" } else { "" };
    presses(out, ROUTE, &key, &hidden, &[("no", "No for this project"), ("yes", label)], selected, Some(("yes", ask)));
}

fn four_seen(row: &Value) -> String {
    let state = if row["declined"] == true { "declined" } else if row["four"] == true { "true" } else { "false" };
    format!("four {state} {}", row["name"].as_str().unwrap_or_default())
}

/// One fresh question for each proved site and account. Never reuse a message-only form.
fn site_question(row: &Value, end: Option<f64>, out: &mut String) {
    let Some(id) = row["id"].as_str() else { return };
    let (at, account) = apart_there(id);
    let Some((_, site, _)) = Join::apart(at) else { return };
    let key = format!("site:{id}");
    let declined = row["declined"] == true;
    let shown = four_seen(row);
    let ask = format!("{account} at {site} is you. For current and future projects whose keys this account makes, including replacements:\n\n\
        1. What you write there or in linked chats counts as typed here.\n\
        2. You alone see this Fleet there, with your cards and phone notices.\n\
        3. Members may ask agents for work here by project role.\n\
        4. Project members read everyday cards. Only the owner and admins answer under this choice.\n\n\
        Anyone using that account can direct agents to work, land and change settings. Agents can read this computer. The site gets names, titles and plan limits across all projects.\n\n\
        Previously off options turn on. Recorded Nos stay No. Separate permissions and copying your talk stay unchanged. Yes to all four?");
    if declined {
        let _ = write!(out, r#"<details class="gd-run"><summary>Change your No for {} at {}</summary>"#, esc(account), esc(site));
    }
    let _ = write!(out, r#"<article {} class="gd" data-mode="no"><h3>Everything at {}, in one Yes</h3><p>{} there is you. Now and for later projects.</p>"#, site_address(site, account), esc(site), esc(account));
    presses(out, ROUTE, &key, &json!({"id":key,"expected":seen(&shown,end)}), &[("no","No"),("yes","Yes to all four")], if declined { "no" } else { "" }, Some(("yes",ask)));
    out.push_str("</article>");
    if declined { out.push_str("</details>"); }
}

/// Older Guards removed a word on No. Recover such removals before the first broad
/// approval. The display history tolerates unreadable rows; a permission change must not.
fn earlier_nos(product: &Product, owner: &str, site: &str, held: &[String]) -> std::io::Result<Vec<String>> {
    use std::io::{BufRead, BufReader, Error};
    let Some((file, _)) = fleetd_infra::fs::open_regular(&product.changes_path())? else { return Ok(Vec::new()) };
    let mut nos = std::collections::BTreeSet::new();
    for line in BufReader::new(file).lines() {
        let line = line?;
        if line.trim().is_empty() { continue; }
        let row: Value = serde_json::from_str(&line)?;
        let tag = match row["key"].as_str() {
            Some(MEMBERS_KEY) => "ask",
            Some(fleetd_line::LOOK_KEY) => "look",
            _ => continue,
        };
        // The same writer records clock lapses, reverts and other actors. Only a host-level
        // set through press_key is a choice by this owner. Accept the older ledger field names too.
        let field = |key: &str, old: &str| row.get(key).or_else(|| row.get(old)).and_then(Value::as_str);
        if row["phase"] == "refused" || !row["project"].is_null() || field("op", "action") != Some("set")
            || field("why", "because") != Some(GUARDS_PRESS) || field("who", "by") != Some(owner) { continue; }
        let pair = row["change"].as_array().filter(|c| c.len() == 2).ok_or_else(|| Error::other("missing choice history"))?;
        let words = |value: &Value| if value.is_null() { Ok(Vec::new()) } else { serde_json::from_value::<Vec<String>>(value.clone()) };
        let after = words(&pair[1])?;
        for old in words(&pair[0])? {
            if old.starts_with("!no!") || !Join::apart(&old).is_some_and(|(_,url,_)| url == site) || after.contains(&old) || after.contains(&format!("!no!{old}")) { continue; }
            let no = format!("{old} {tag} no");
            if !held.contains(&no) { nos.insert(no); }
        }
        for cur in &after {
            if !cur.starts_with("!no!") && Join::apart(cur).is_some_and(|(_,url,_)| url == site) {
                nos.remove(&format!("{cur} {tag} no"));
            }
        }
    }
    Ok(nos.into_iter().collect())
}

fn post_site(store: &DecisionStore, id: &str, mode: &str, expected: &str, answers: bool) -> WriteRes {
    use fleetd_line::OWNER_WRITES_THERE;
    if !matches!(mode, "yes" | "no") { return Err(e400("Choose No or Yes.")); }
    press_key(store, OWNER_WRITES_THERE, expected, |product, _| {
        let held = product.lookup_strict(OWNER_WRITES_THERE, None).map_err(e503)?;
        for key in [MEMBERS_KEY, fleetd_line::LOOK_KEY, JOIN_KEY] { product.lookup_strict(key, None).map_err(e503)?; }
        let rows = read_typed_there(store.global_dir(), &store.own_home, key_value(product, JOIN_KEY).as_ref(), Some(&held));
        let row = rows.iter().find(|r| r["id"] == id && r["grant"].is_string()).ok_or_else(|| e400("The site no longer confirms this account and key."))?;
        let name = row["name"].as_str().unwrap_or_default();
        let (at, _) = apart_there(id);
        if answers {
            if row["four"] != true { return Err(e400("No combined approval stands.")); }
            let state = if row["answers"] == true { "yes" } else { "no" };
            let no = vec![format!("{at} answers no")];
            return Ok((format!("answers {state} {name}"), if mode == state { Put::Add(vec![]) } else if mode == "no" { Put::Add(no) } else { Put::Drop(no) }));
        }
        if row["missing"] == true { return Err(e400("This site cannot show the picture.")); }
        let shown = four_seen(row);
        let grant = fleetd_infra::outside::four_grant(id).ok_or_else(|| e400("No site proof."))?;
        let no = format!("{grant} no");
        if row["four"] == true { return Ok((shown, Put::Add(vec![]))); }
        if mode == "no" {
            return Ok((shown, Put::Add(if row["declined"] == true { vec![] } else { vec![no] })));
        }
        let (_, site, _) = Join::apart(at).ok_or_else(|| e400("No project."))?;
        let held = serde_json::from_value::<Vec<String>>(held).map_err(|_| e503("Unreadable site choices."))?;
        let mut add = earlier_nos(product, store.owner_name(), site, &held).map_err(|_| e503("Cannot check earlier refusals. Nothing changed."))?;
        if !held.contains(&grant) { add.push(grant); }
        Ok((shown, if row["declined"] == true { Put::Swap { out: vec![no], put: add } } else { Put::Add(add) }))
    })?;
    Ok(json!({"ok":true,"said":if answers { "Project card choice checked." } else if mode == "yes" { "Yes to all four, except recorded Nos." } else { "No combined approval added." }}))
}

const TYPED_THERE_ID: &str = "typed-there:";

fn post_typed_there(store: &DecisionStore, id: &str, mode: &str, expected: &str) -> WriteRes {
    press_key(store, fleetd_line::OWNER_WRITES_THERE, expected, |product, _| {
        let rows = read_typed_there(store.global_dir(), &store.own_home, key_value(product, JOIN_KEY).as_ref(), key_value(product, fleetd_line::OWNER_WRITES_THERE).as_ref());
        let Some(row) = rows.iter().find(|r| r["id"] == id && r["shown"].is_string()) else {
            return Err(e400("That account or key is no longer shown; nothing was set."));
        };
        let shown = row["shown"].as_str().unwrap_or_default().to_owned();
        if row["joined"] != true && mode == "withdraw" {
            let out = vec![id.to_owned()];
            let edit = if shown == "withdraw four" { Put::Swap { out, put: vec![format!("{id} no")] } } else { Put::Drop(out) };
            return Ok((shown, edit));
        }
        if row["joined"] != true || !matches!(mode, "yes" | "no") { return Err(e400("Not a choice for this line; nothing was set.")); }
        let block = format!("{} no", apart_there(id).0);
        let grant = row["grant"].as_str().unwrap_or(id);
        let granted = if grant == id { row["exact"] == true } else { row["wide"] == true };
        let (out, put) = if mode == "yes" {
            ((row["blocked"] == true).then_some(block), (!granted).then(|| grant.to_owned()))
        } else {
            ((row["exact"] == true).then(|| id.to_owned()), (row["blocked"] != true).then_some(block))
        };
        let edit = match (out, put) {
            (Some(old), Some(new)) => Put::Swap { out: vec![old], put: vec![new] },
            (Some(old), None) => Put::Drop(vec![old]),
            (None, new) => Put::Add(new.into_iter().collect()),
        };
        Ok((shown, edit))
    })?;
    let said = match mode {
        "withdraw" => "Withdrew that Yes. Separate approvals and project Nos still stand.",
        "no" => "No for this project, even with an account-wide Yes.",
        _ => "Yes. What you type with this account now counts as typed here for this project.",
    };
    Ok(json!({"ok": true, "said": said}))
}

/// What the page showed of one home: others who may ask there, other agents to ask, or a line that has gone since then, make the press stale.
fn member_seen(row: &Value) -> String {
    let who = if row["joined"] != true { "not joined".to_owned() } else if row["name"].is_null() { "not reached".to_owned() } else { row["who"].as_array().map_or_else(|| row["who"].as_str().unwrap_or("everyone").to_owned(), |who| who.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(" ")) };
    let offers = row["offers"].as_str().map_or_else(String::new, |offers| format!("; {offers}"));
    format!("{} {who}{offers}", row["state"].as_str().unwrap_or(""))
}

/// The agents of other projects that can be called over this line, as a sentence of their own; nothing where it names none.
fn offered(row: &Value) -> String { row["offers"].as_str().map_or_else(String::new, |said| format!(" {}{}.", said[..1].to_uppercase(), &said[1..])) }

/// Why no headline and no morning note goes to the room the line names, and where the missing lists are made; nothing while both
/// are checked. `unchecked`: the private lists that do not read ([`DecisionStore::with_private_lists`]); one that is missing never
/// counts as an empty one.
fn unchecked(row: &Value) -> String {
    let files: Vec<&str> = row["unchecked"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    if files.is_empty() { return String::new(); }
    let folder = files[0].rsplit_once('/').map_or("", |(folder, _)| folder);
    let made: Vec<&str> = files.iter().map(|file| if file.ends_with(".json") { r#"<code>local-names.json</code>, as <code>{"private-names": ["a name"]}</code>"# } else { "<code>private-needles.txt</code>, one on each line, or empty" }).collect();
    format!(r#"<p class="gd-eg" data-unchecked>No headline and no morning note goes to its room {} yet: this Fleet has no list of private words to check them against. Make it in <code>{}</code>: {}.</p>"#, esc(row["notes"].as_str().unwrap_or("")), esc(folder), made.join("; and "))
}

/// What stands at one site now, in a few words for its fold: each word stands for a line the fold holds.
fn stands_now(id: &str, row: Option<&Value>, looks: &[Value], own_talk: &[Value], typed_there: &[Value]) -> String {
    let mut words: Vec<&'static str> = Vec::new();
    if let Some(row) = row.filter(|row| row["own"] != true) {
        let names_nobody = row["who"].as_array().is_some_and(|who| who.is_empty());
        words.push(if row["joined"] == true && row["state"] == "yes" && !names_nobody { "members may ask" } else { "members may not ask" });
    }
    let shown = |rows: &[Value]| rows.iter().any(|row| row["id"].as_str() == Some(id) && row["state"] == "yes");
    if shown(looks) { words.push("picture shown"); }
    if shown(own_talk) { words.push("own talk copied"); }
    if typed_there.iter().any(|row| row["at"].as_str() == Some(id) && row["state"] == "yes") { words.push("his words there count here"); }
    words.join(", ")
}

/// A word whose end stands within seven days of now, and not yet past.
fn soon(at: Option<f64>, now: f64) -> bool { at.is_some_and(|at| at > now && at - now < 7.0 * 86_400.0) }

/// What stands to be done at one site: a check that is missing, a line that has not reached its site (unreadable), or a word
/// that ends soon. `ends` are the ends of the words this row's own presses write.
fn stands_open(unchecked: &str, unread: bool, ends: &[Option<f64>], now: f64) -> bool {
    !unchecked.is_empty() || unread || ends.iter().any(|end| soon(*end, now))
}

fn members_section(rows: Option<&Value>, end: Option<f64>, looks: &[Value], looks_end: Option<f64>, own_talk: &[Value], own_talk_end: Option<f64>, typed_there: &[Value], typed_there_end: Option<f64>, press: bool) -> String {
    let mut out = "<h2>Members of a project may ask its agents for work</h2>".to_owned();
    if let Some(n) = rows.and_then(Value::as_u64).filter(|n| *n > 0) {
        let _ = write!(out, r#"<p class="sub">The owner answers this with No or Yes for {}. Names are for the owner.</p>"#, if n == 1 { "the 1 project here that lives on another site".to_owned() } else { format!("each of the {n} projects here that live on another site") });
        return out;
    }
    let mut rows = rows.and_then(Value::as_array).cloned().unwrap_or_default();
    let mut looks = looks.to_vec();
    inherited(&mut rows, typed_there, "ask");
    inherited(&mut looks, typed_there, "look");
    let rows = rows.as_slice();
    let mut left_ids: Vec<&str> = Vec::new();
    for item in looks.iter().chain(own_talk.iter()).map(|item| &item["id"]).chain(typed_there.iter().map(|item| &item["at"])) {
        if let Some(id) = item.as_str() {
            if !rows.iter().any(|row| row["id"] == id) && !left_ids.contains(&id) {
                left_ids.push(id);
            }
        }
    }
    if rows.is_empty() && left_ids.is_empty() && typed_there.is_empty() { return String::new(); }
    let look = |id: &str, out: &mut String| if let Some(row) = looks.iter().find(|look| look["id"] == id && (look["missing"] != true || look["state"] == "yes")) { look_line(row, looks_end, press, out); };
    let talk = |id: &str, out: &mut String| if let Some(row) = own_talk.iter().find(|talk| talk["id"] == id) {
        own_talk_line(row, own_talk_end, press, out);
    };
    let mine = |id: &str, out: &mut String| typed_there.iter().filter(|row| row["at"] == id).for_each(|row| typed_there_line(row, typed_there_end, press, out));
    let mut words = String::new();
    let each = |head: &str, more: &str, out: &mut String| {
        let _ = write!(out, r#"<details class="gd-run"><summary>{head}…</summary><p class="sub">{more}</p></details>"#);
    };
    if rows.iter().any(|row| row["own"] != true) { each("With Yes, an agent does the work when a member of the project writes to it there, signed in", "It works on this computer and can read what lies on it. Fleet still refuses such a message anything that lands, a setting, a key, and starting or ending an agent. The agent is told to leave money, public posts and deleting to you. A guest’s message then waits for its own turn and stops no work under way. With No, only those can ask whom the line names, as guests. The project can switch it off on its own site too.", &mut words); }
    if looks.iter().any(|look| look["joined"] == true) { each("With Yes to “Show this Fleet”, a site shows the owner of the line’s key a small picture", "what waits, agents, what was done lately, machines, how much of each AI plan is left. Names and titles go, no message, file or key. Your open cards of that project then stand there too, in a room that only you and your agents read, and your press there answers them; one about money, keys, public posts or deleting is only a link to On You here. With No, or when the room is left, Fleet puts an empty picture in its place there, ends the cards and sends no more; what a card said stays in that room. If the site does not answer, Fleet tries again for a day; by then the site has forgotten it by itself.", &mut words); }
    if own_talk.iter().any(|talk| talk["joined"] == true) { each("With Yes to “Copy your own talk”, and when your own switch on that site is on too, new DM talk between you and your agents from that time on goes there for you alone", "Messages with keys, tokens or secrets stay on this computer, and shared rooms never leave. Taken back here or there, it stops at once.", &mut words); }
    if typed_there.iter().any(|row| row["joined"] == true) { each("With Yes to “What I write there”, a message that you type to an agent of that project, signed in there as yourself or in a chat tied to that account, works like one you type in Fleet", "The site is asked twice whether you typed it, the second time as the agent begins. Without a clear yes, and for a message that was changed, what a program sent with your key, and everybody else, all stays as it is. A press stays a press: these pages, sign-ins and cards about money still want one.", &mut words); }
    if !words.is_empty() { out.push_str(&format!(r#"<details class="gd-run"><summary>What each Yes here does</summary>{words}</details>"#)); }
    let now = fleetd_infra::time::now_epoch();
    out.push_str(r#"<div class="gds">"#);
    for row in typed_there.iter().filter(|row| row["site"].is_string()) {
        out.push_str(r#"<article class="gd">"#);
        typed_there_line(row, typed_there_end, press, &mut out);
        out.push_str("</article>");
    }
    for row in rows {
        let (id, state, joined) = (row["id"].as_str().unwrap_or(""), row["state"].as_str().unwrap_or(""), row["joined"] == true);
        let (project, url, there) = Join::apart(id).unwrap_or((id, "no address", ""));
        let home = url.strip_prefix("https://").unwrap_or(url);
        // A home gives its project the name it likes, so its id stands beside that.
        let name = row["name"].as_str();
        // Open when something stands to be done there: a check that is missing, a line that has not reached its site,
        // or a word that ends soon. The members word ends only what a member row presses.
        let own = row["own"] == true;
        // The members word ends only what a member row presses; an own row presses the three words below.
        let ends = [if own { None } else { end }, looks_end, own_talk_end, typed_there_end];
        let unread = name.is_none() && (joined || row["waits"] == true);
        let open = stands_open(&unchecked(row), unread, &ends, now);
        let stands = stands_now(id, Some(row), looks.as_slice(), own_talk, typed_there);
        let at = question(&format!("members:{id}"), &format!("Members of {project} on {home} may ask its agents for work"), &format!("{} permission", name.unwrap_or("")));
        let _ = write!(out, r#"<details class="gd" {at} data-members="{}" data-mode="{state}"{}><summary>{}{} on {}{}</summary><p class="gd-eg">"#, esc(id), if open { " open" } else { "" }, esc(project), name.map_or_else(String::new, |name| format!(", there called {},", esc(name))), esc(home), if stands.is_empty() { String::new() } else { format!(" — {stands}") });
        if !there.is_empty() { let _ = write!(out, "Its id there is {}. ", esc(there)); }
        let who: Option<Vec<&str>> = row["who"].as_array().map(|who| who.iter().filter_map(Value::as_str).collect());
        if row["own"] == true {
            let _ = write!(out, "Its members count as yours: this Fleet was started for that site.{}</p>{}", esc(&offered(row)), unchecked(row));
            look(id, &mut out);
            talk(id, &mut out);
            mine(id, &mut out);
            out.push_str("</details>");
            continue;
        }
        let today = if state == "yes" { "may ask today" } else { "would be the ones to ask" };
        let _ = match who {
            _ if row["waits"] == true => write!(out, "You said Yes to this one. It counts again if its line, once it has reached that site, opens it. No takes it out."),
            _ if !joined => write!(out, "This lets nobody ask: no line here goes by it any more. No takes it out."),
            _ if name.is_none() => write!(out, "Not reached yet: this computer has not heard from that site which project it is. You can say Yes once it has."),
            None if row["who"].is_string() => write!(out, "The people that project lets work with its agents {today}, by its own rules."),
            None => write!(out, "Those whom that site lets {today}."),
            Some(who) if who.is_empty() => write!(out, "This line lets nobody there ask."),
            Some(who) => write!(out, "Only {} {today}.", esc(&who.join(", "))),
        };
        let _ = write!(out, "{}</p>{}", esc(&offered(row)), unchecked(row));
        // Nothing to press while it is not known which project it is.
        if press && (!joined || name.is_some()) {
            if let Some(at) = end { let _ = write!(out, r#"<p class="gd-eg">This setting ends {}. What stood before comes back then.</p>"#, crate::outward::pacific(at)); }
            let (key, words) = (format!("members:{id}"), member_words());
            let ask = ("yes", format!("Agents then do the work that members of {project}, there called {}, ask for on {home}, signed in. They work on this computer and can read what lies on it.{} You can take it back here. Yes?", name.unwrap_or_default(), offered(row)));
            presses(&mut out, ROUTE, &key, &json!({"id": key, "expected": seen(&member_seen(row), end)}), if joined { &words } else { &words[..1] }, state, Some(ask));
        } else if !press {
            let _ = write!(out, "<p>Now: {}.</p>", member_words().into_iter().find(|w| w.0 == state).map_or("No", |w| w.1));
        }
        look(id, &mut out);
        talk(id, &mut out);
        mine(id, &mut out);
        out.push_str("</details>");
    }
    for id in left_ids {
        let (project, url, _) = Join::apart(id).unwrap_or_default();
        let stands = stands_now(id, None, looks.as_slice(), own_talk, typed_there);
        let ends = [looks_end, own_talk_end, typed_there_end];
        let open = stands_open("", false, &ends, now);
        let _ = write!(out, r#"<details class="gd"{}><summary>{} on {}{}</summary>"#, if open { " open" } else { "" }, esc(project), esc(url.strip_prefix("https://").unwrap_or(url)), if stands.is_empty() { String::new() } else { format!(" — {stands}") });
        look(id, &mut out);
        talk(id, &mut out);
        mine(id, &mut out);
        out.push_str("</details>");
    }
    if press {
        let mut asked = std::collections::BTreeSet::new();
        for row in typed_there.iter().filter(|r| r["four"] == false && r["missing"] == false) {
            if row["grant"].as_str().is_some_and(|g| asked.insert(g)) { site_question(row, typed_there_end, &mut out); }
        }
    }
    out.push_str("</div>");
    out
}

/// One press: one word of [`Join::pair`] in or out of `chat.members_may_ask`. In only while a line here opens that very project;
/// out always.
fn post_members(store: &DecisionStore, id: &str, mode: &str, expected: &str) -> WriteRes {
    let Some(word) = member_words().into_iter().find(|w| w.0 == mode) else { return Err(e400("mode is no or yes; nothing was set.")) };
    press_key(store, MEMBERS_KEY, expected, |product, _| {
        let mut rows = read_members(store.state_root(), store.global_dir(), &store.own_home, key_value(product, JOIN_KEY).as_ref(), key_value(product, MEMBERS_KEY).as_ref());
        let typed = read_typed_there(store.global_dir(), &store.own_home, key_value(product, JOIN_KEY).as_ref(), key_value(product, fleetd_line::OWNER_WRITES_THERE).as_ref());
        inherited(&mut rows, &typed, "ask");
        let Some(row) = rows.iter().find(|r| r["id"] == id && r["own"] != true && (mode == "no" || r["joined"] == true && r["name"].is_string())) else {
            return Err(e400("No line of this Fleet opens that project at that address; nothing was set."));
        };
        Ok((member_seen(row), edit_pair(row, id, mode)))
    })?;
    Ok(json!({"ok": true, "said": format!("Members of {} may ask its agents for work: {}.", Join::apart(id).map_or(id, |word| word.0), word.1)}))
}

fn answers_section(held: Option<&Value>, end: Option<f64>, others: bool, press: bool) -> String {
    let state = held.and_then(Value::as_bool);
    if !press || !others && state == Some(false) { return String::new(); }
    let mut out = format!(r#"<div class="gds"><article {} class="gd" data-answers="people"><h3>People of a project may answer its everyday cards</h3><p class="gd-eg">With Yes, an everyday card that an agent files for a project also goes to those who have a role in it, here and on the site the project lives on. An owner, admin or member of it can answer, a viewer only reads, and the agent goes on by that answer as by yours. The card stands on On You too, and the first press counts. Cards about money, a sign-in, a key, something public or a deletion, and those that write a setting, stay yours.</p>"#, question("answers:people", "People of a project may answer its everyday cards", "permission"));
    let Some(on) = state else {
        out.push_str(r#"<p class="notice warn">This setting does not read, so every card is yours alone and it cannot be set now.</p></article></div>"#);
        return out;
    };
    let _ = write!(out, r#"<p class="gd-n">Now: {}</p>"#, if on { "they may answer. No takes the cards back, and no press of theirs counts after it." } else { "every card is yours alone." });
    if let Some(at) = end { let _ = write!(out, r#"<p class="gd-eg">This setting ends {}. What stood before comes back then.</p>"#, crate::outward::pacific(at)); }
    let state = if on { "yes" } else { "no" };
    let ask = ("yes", "Everybody in a project then reads the words of its everyday cards, and its owner, admins and members may answer one before you do. You can take it back here. Yes?".to_owned());
    presses(&mut out, ROUTE, "answers:people", &json!({"id": "answers:people", "expected": seen(state, end)}), &member_words(), state, Some(ask));
    out.push_str("</article></div>");
    out
}

/// One press: whether a project's people answer its everyday cards. No is the shipped value again.
fn post_answers(store: &DecisionStore, what: &str, mode: &str, expected: &str) -> WriteRes {
    let Some(word) = member_words().into_iter().find(|w| what == "people" && w.0 == mode) else { return Err(e400("mode is no or yes; nothing was set.")) };
    press_key(store, PEOPLE_ANSWER, expected, |product, _| {
        let Some(on) = key_value(product, PEOPLE_ANSWER).as_ref().and_then(Value::as_bool) else { return Err(e503("Not set: whether people answer cards does not read.")) };
        let state = if on { "yes" } else { "no" };
        Ok((state.to_owned(), if state == mode { Put::Add(Vec::new()) } else { Put::Whole { value: json!(mode == "yes"), follow: true } }))
    })?;
    Ok(json!({"ok": true, "said": format!("People of a project may answer its everyday cards: {}.", word.1)}))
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
            r#"<article {} class="gd" data-store-edit="{}"><h3>{}</h3><p class="gd-n">Staged by {}{when} <small>{}</small></p><p class="gd-eg"><b>Proposed:</b> {}</p><details><summary>Current wording</summary><p class="sub">{}</p></details>"#,
            question(&format!("store:{etype}:{id}"), &format!("The proposed wording of {id}"), "rule edit"), esc(id), esc(id), esc(who), esc(etype), esc(pending), esc(stmt)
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
        let purpose = l.known.map_or("No description yet", |g| &g.purpose);
        let mut out = format!(r#"<article {} class="gd" data-guard="{}" data-mode="{mode}"><h3>{}</h3>"#, question(&l.id, purpose, &format!("{} guard", l.id)), esc(&l.id), esc(purpose));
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
        // "more" only when a guard line stands above the fold; when none was drawn it is not more, just the rest.
        let more = if open.is_empty() { String::new() } else { " more".to_owned() };
        let _ = write!(open, r#"<details class="gd-run" data-run="rest"><summary>{}{more} guards{week}</summary><div id="part-rest" data-opens><p data-part-wait><a href="/guards?part=rest">Show them</a></p></div></details>"#, rest.len());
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
        r#"<section class="panel" data-view="guards"><h1>Guards</h1>{sum}{}{}{}{}{}{}{}<h2>The guards</h2><details class="gd-run"><summary>What a guard is, and how each mode reads</summary><p class="sub">A guard stops an agent from doing one thing. Most refusals first.{how} Wrong ones were counted by reading a sample on {}.</p></details>{unread}<div class="gds">{open}</div>{}</section>"#,
        crate::guards_back::section(&doc["back"], press, |id| all.iter().find(|l| counted && l.id == id).map(|l| l.refusals)) + &store_edits_section(doc.get("store_edits"), press),
        machines_section(doc.get("machines"), doc["ends"]["machines"].as_f64(), press),
        workflows_section(doc.get("paths"), doc["ends"]["paths"].as_f64(), press),
        grant_scope_section(doc.get("grant_scope"), doc["ends"]["grant_scope"].as_f64(), press),
        trust_section(&doc["trust"], doc["ends"]["trust"].as_f64(), press),
        crate::people::section(doc.get("visitors"), doc["ends"]["visitors"].as_f64(), press, &crate::linked::open_sites(doc.get("sign_in"))) + &answers_section(doc.get("answers"), doc["ends"]["answers"].as_f64(), ["visitors", "members"].iter().any(|key| doc[*key].as_array().is_some_and(|rows| !rows.is_empty())), press) + &members_section(doc.get("members"), doc["ends"]["members"].as_f64(), doc.get("looks").and_then(Value::as_array).map_or(&[], Vec::as_slice), doc["ends"]["looks"].as_f64(), doc.get("own_talk").and_then(Value::as_array).map_or(&[], Vec::as_slice), doc["ends"]["own_talk"].as_f64(), doc.get("typed_there").and_then(Value::as_array).map_or(&[], Vec::as_slice), doc["ends"]["typed_there"].as_f64(), press),
        crate::linked::section(doc.get("sign_in"), doc["ends"]["sign_in"].as_f64(), press) + &TURN.section(doc.get("turn"), doc["ends"]["turn"].as_f64(), press) + &GUEST.section(doc.get("guest"), doc["ends"]["guest"].as_f64(), press), esc(&SHIPPED.sampled_on), crate::outward::draw(&doc["outward"], press),
    )
}

/// One press: set or take out one id of `judge.guard_modes`. `expected` is what the page showed; anything else stands.
pub(crate) fn post(store: &DecisionStore, payload: &Map<String, Value>) -> WriteRes {
    let word = |key: &str| payload.get(key).and_then(Value::as_str).unwrap_or("");
    let (id, mode, expected) = (word("id"), word("mode"), word("expected"));
    for list in [&TURN, &GUEST] {
        if let Some(kind) = id.strip_prefix(list.id).and_then(|rest| rest.strip_prefix(':')) { return list.post(store, kind, mode, expected); }
    }
    if id == crate::guards_back::ID { return crate::guards_back::post(store, mode, expected, payload.get("apart") == Some(&Value::Bool(true))); }
    if let Some(name) = id.strip_prefix("machine:") { return post_machine(store, name, mode, expected); }
    if let Some(what) = id.strip_prefix("grant-scope:") { return post_grant_scope(store, what, mode, expected); }
    if let Some(what) = id.strip_prefix("files:") { return post_workflows(store, what, mode, expected); }
    if let Some(home) = id.strip_prefix("members:") { return post_members(store, home, mode, expected); }
    if let Some(what) = id.strip_prefix("answers:") { return post_answers(store, what, mode, expected); }
    if let Some(home) = id.strip_prefix("look:") { return post_look(store, home, mode, expected); }
    if let Some(home) = id.strip_prefix("own-talk:") { return post_own_talk(store, home, mode, expected); }
    if let Some(word) = id.strip_prefix("site:") { return post_site(store, word, mode, expected, false); }
    if let Some(word) = id.strip_prefix("site-answers:") { return post_site(store, word, mode, expected, true); }
    if let Some(word) = id.strip_prefix(TYPED_THERE_ID) { return post_typed_there(store, word, mode, expected); }
    if let Some(what) = id.strip_prefix(crate::people::ID) { return crate::people::post(store, what, payload); }
    if let Some(what) = id.strip_prefix("trust:") { return post_trust(store, what, mode, expected); }
    if let Some(spec) = id.strip_prefix("store:") { return post_store_edit(store, spec, mode, expected); }
    let Some(guard) = SHIPPED.guards.iter().find(|g| g.id == id && !g.fixed) else { return Err(e400("That is not a guard in the list; nothing was set.")) };
    if !states().iter().any(|m| m.0 == mode) { return Err(e400("mode is on, note or off")); }
    press_key(store, KEY, expected, |_, held| {
        let mut modes = match held {
            None | Some(Value::Null) => Map::new(),
            Some(Value::Object(m)) => m.clone(),
            Some(_) => return Err(e503("Not set: judge.guard_modes does not read as a list of guards.")),
        };
        if mode == "on" { modes.remove(id); } else { modes.insert(id.to_owned(), json!(mode)); }
        Ok((mode_of(held, id).to_owned(), Put::Whole { value: Value::Object(modes), follow: false }))
    })?;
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

    /// At 960 px the page was 4,306 px long: every joined site stood whole. Each site now folds into one line, and the fold
    /// stands open where something is to be done: a check that is missing, a line that has not reached its site, or a word
    /// that ends soon.
    #[test]
    fn each_joined_site_folds_into_one_line_and_stands_open_where_something_is_to_be_done() {
        let row = |id: &str, name: Option<&str>, unchecked: bool| json!({"id": id, "state": "yes", "joined": true, "name": name, "who": ["github:mia"], "offers": null, "notes": if unchecked { json!("daily") } else { json!(null) }, "unchecked": if unchecked { json!(["local-names.json"]) } else { json!([]) } });
        let rows = Value::Array(vec![row("reached=https://reached.example.net#proj:one", Some("Reached"), false), row("missing=https://missing.example.net#proj:two", None, false), row("unchecked-site=https://unchecked.example.net#proj:three", Some("Unchecked"), true), json!({"id": "nobody=https://nobody.example.net#proj:four", "state": "yes", "joined": true, "name": "Nobody", "who": [], "offers": null, "notes": json!(null), "unchecked": []})]);
        let section = members_section(Some(&rows), None, &[], None, &[], None, &[], None, true);
        assert_eq!(section.matches("<details").count(), 6, "{section}");
        assert_eq!(section.matches("</details>").count(), 6, "{section}");
        assert!(section.contains("<summary>reached, there called Reached, on reached.example.net — members may ask</summary>"), "{section}");
        // The line that has not reached its site and the check that is missing stand open; the rest stands closed.
        assert!(section.contains(r#"<details class="gd" id="g-members-missing-https-missing-example-net-proj-two" data-ask="Members of missing on missing.example.net may ask its agents for work" data-words=" permission" data-members="missing=https://missing.example.net#proj:two" data-mode="yes" open>"#), "{section}");
        assert!(section.contains(r#"<details class="gd" id="g-members-unchecked-site-https-unchecked-example-net-proj-three" data-ask="Members of unchecked-site on unchecked.example.net may ask its agents for work" data-words="Unchecked permission" data-members="unchecked-site=https://unchecked.example.net#proj:three" data-mode="yes" open>"#), "{section}");
        assert!(section.contains(r#"<details class="gd" id="g-members-reached-https-reached-example-net-proj-one" data-ask="Members of reached on reached.example.net may ask its agents for work" data-words="Reached permission" data-members="reached=https://reached.example.net#proj:one" data-mode="yes"><summary>"#), "{section}");
        // No word of the text is taken away: the fold holds what it held.
        assert!(section.contains("Only github:mia may ask today.") && section.contains("data-unchecked") && section.contains("No headline and no morning note goes to its room daily yet"), "{section}");
        assert!(section.contains("<summary>nobody, there called Nobody, on nobody.example.net — members may not ask</summary>") && section.contains("This line lets nobody there ask."), "{section}");
        // A word that ends soon stands open too.
        let one = Value::Array(vec![row("reached=https://reached.example.net#proj:one", Some("Reached"), false)]);
        let soon = members_section(Some(&one), Some(fleetd_infra::time::now_epoch() + 86_400.0), &[], None, &[], None, &[], None, true);
        assert!(soon.contains(r#" data-mode="yes" open><summary>reached"#), "{soon}");
        let far = members_section(Some(&one), Some(fleetd_infra::time::now_epoch() + 30.0 * 86_400.0), &[], None, &[], None, &[], None, true);
        assert!(far.contains(r#" data-mode="yes"><summary>reached"#), "{far}");
        // A word the owner left, whose line no longer opens it: its line says nobody can ask, so its summary says no more than that.
        let left = Value::Array(vec![json!({"id": "left-over=https://left.example.net#proj:left", "state": "yes", "joined": false, "waits": false, "who": null, "offers": null, "notes": json!(null)})]);
        let left_row = members_section(Some(&left), None, &[], None, &[], None, &[], None, true);
        assert!(left_row.contains("<summary>left-over on left.example.net") && !left_row.contains("members may ask"), "{left_row}");
        // A word of a site this Fleet left stands folded, and open only where a word of it ends soon.
        let looks = vec![json!({"id": "left=https://left.example.net#proj:left", "name": "Left", "joined": false, "state": "yes"})];
        let left = members_section(None, None, &looks, None, &[], None, &[], None, true);
        assert!(left.contains(r#"<details class="gd"><summary>left on left.example.net — picture shown</summary>"#), "{left}");
        let left_soon = members_section(None, None, &looks, Some(fleetd_infra::time::now_epoch() + 86_400.0), &[], None, &[], None, true);
        assert!(left_soon.contains(r#"<details class="gd" open><summary>left on left.example.net — picture shown</summary>"#), "{left_soon}");
    }

    /// At phone width the page was 5,600 pixels long, most of it the two lists of kinds. Each stands folded under its first line.
    #[test]
    fn the_kinds_of_a_turn_stand_folded_under_everything_below() {
        let data = PageData::ready(Vec::new(), Map::from_iter([("document".to_owned(), json!({"checks": {}, "turn": [], "guest": []}))]));
        let page = draw(&data, true);
        for list in [&TURN, &GUEST] {
            let whole = page.split(&format!("<h2>{}</h2>", list.title)).nth(1).unwrap().split("<h2>").next().unwrap();
            let (head, rest_of_page) = whole.split_once("<details").unwrap_or_else(|| panic!("nothing is folded under {}: {whole}", list.title));
            let (mid, folded) = rest_of_page.split_once("<details").unwrap_or_else(|| panic!("nothing is folded under {}: {rest_of_page}", list.title));
            assert!(mid.contains(&format!("data-{}=\"all\"", list.id)) && !mid.contains(&format!("data-{}=\"{}\"", list.id, list.kinds[0])), "{head}{rest_of_page}");
            let folded = folded.split("</details>").next().unwrap();
            assert!(list.kinds.iter().all(|kind| folded.contains(&format!("data-{}=\"{kind}\"", list.id))), "{folded}");
        }
    }
}
