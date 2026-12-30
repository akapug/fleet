
use crate::backing::PageData;
use crate::decisions::DecisionStore;
use crate::owner_reads::read_settings_map;
use crate::owner_writes::{e400, e409, e503, set_setting, settings_product, WriteRes};
use crate::press::{form, END};
use crate::render::esc;
use fleetd_infra::guardmodes::{Mode, KEY};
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
        let mut out = format!(r#"<h2>{}</h2><p class="sub">{}</p><div class="gds">"#, self.title, self.sub);
        let all = self.all(held);
        let part = if all.contains(' ') { format!(r#"<p class="gd-eg">{}</p>"#, esc(&all)) } else { String::new() };
        let id = self.id;
        let _ = write!(out, r#"<article class="gd" data-{id}="all"><h3>Everything below</h3>{part}"#);
        if press {
            presses(&mut out, ROUTE, &format!("{id}:all"), &json!({"id": format!("{id}:all"), "expected": seen(&all, end)}), &self.words(), &all, Some((self.goes.0, self.ask_all.to_owned())));
        }
        out.push_str("</article>");
        for kind in kinds {
            let (mode, opens) = (self.holds(held, kind), self.opens.iter().find(|o| o.0 == kind).map_or("no words for it yet", |o| o.1));
            let _ = write!(out, r#"<article class="gd" data-{id}="{kind}"><h3>{kind}</h3><p class="gd-eg">{opens}</p>"#);
            if press {
                let ask = self.ask_one.replace("{kind}", kind).replace("{opens}", opens);
                presses(&mut out, ROUTE, &format!("{id}:{kind}"), &json!({"id": format!("{id}:{kind}"), "expected": seen(mode, end)}), &self.words(), mode, Some((self.goes.0, ask)));
            }
            out.push_str("</article>");
        }
        out.push_str("</div>");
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
            let value = product.lookup(self.key, None).map(|(v, _)| fleetd_store::settings::val::to_serde(&v));
            let value = value.as_ref();
            let held = if all { self.all(value) } else { self.holds(value, kind).to_owned() };
            let words = self.kinds.iter().filter(|k| (all || **k == kind) && self.holds(value, k) != mode).map(|k| (*k).to_owned()).collect();
            Ok((held, if (mode == "on") == self.named_goes { Put::Drop(words) } else { Put::Add(words) }))
        })?;
        Ok(json!({"ok": true, "said": format!("{}: {said}.", if all { "Everything below" } else { kind })}))
    }
}

/// What one press changes of a setting: words in or out of its list, or its whole value where the place of a row counts
/// (`follow`: written back to the shipped value, the key follows the release again).
enum Put { Add(Vec<String>), Drop(Vec<String>), Whole { value: Value, follow: bool } }

/// One press on a setting this page writes. `read` says of the held value what the page showed of it, and what the press
/// puts there. A held value keeps its end, or one press would make every temporary word in it permanent.
fn press_key(store: &DecisionStore, key: &str, expected: &str, read: impl Fn(&Product, Option<&Value>) -> Result<(String, Put), (u16, Value)>) -> Result<(), (u16, Value)> {
    let product = settings_product(store)?;
    // The version refuses a write another settings write came before.
    let version = product.version().map_err(e503)?;
    let (held, put) = read(&product, read_settings_map(store).map_err(e503)?.get(key))?;
    let source = product.lookup(key, None).ok_or_else(|| e503(format!("Not set: {key} could not be read.")))?.1;
    if seen(&held, crate::pages_tail::end_of(&source)) != expected {
        return Err(e409("It changed since this page was read; nothing was set.", "stale"));
    }
    let opts = SetOpts { because: "his press on the Guards page", expected_version: Some(version), ends_elsewhere: true, ..SetOpts::default() };
    let word_edit = match &put {
        Put::Add(words) | Put::Drop(words) if words.is_empty() => return Ok(()),
        Put::Add(words) => WordEdit { add: words, drop: &[] },
        Put::Drop(words) => WordEdit { add: &[], drop: words },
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

/// What the page showed of one machine: another name or address in its row since then makes the press stale.
fn machine_seen(row: &Value) -> String { format!("{} {}", row["state"].as_str().unwrap_or(""), machine_words(row).join(" ")) }

fn machines_section(rows: Option<&Value>, end: Option<f64>, press: bool) -> String {
    if let Some(n) = rows.and_then(Value::as_u64).filter(|n| *n > 0) {
        return format!(r#"<h2>Your other machines</h2><p class="sub">{n} {} here. Names are for the owner.</p>"#, if n == 1 { "machine stands" } else { "machines stand" });
    }
    let Some(rows) = rows.and_then(Value::as_array).filter(|r| !r.is_empty()) else { return String::new() };
    let mut out = r#"<h2>Your other machines</h2><div class="gds">"#.to_owned();
    for row in rows {
        let (id, said, state) = (row["id"].as_str().unwrap_or(""), row["said"].as_str().unwrap_or(""), row["state"].as_str().unwrap_or(""));
        let _ = write!(out, r#"<article class="gd" data-machine="{}" data-mode="{state}"><h3>Agents may administer {} as they do the other machines</h3><p class="gd-eg">Allowed: they may change its system settings over ssh (files under /etc), and the guard only writes a note.</p><p class="gd-eg">Still refused there: deleting files under /etc, and changing the agents’ own setup in your home folder. No other machine opens, and no fleet job runs there.</p>"#, esc(id), esc(said));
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

/// One press: every name of one listed machine in or out of `judge.administered_hosts`.
fn post_machine(store: &DecisionStore, id: &str, mode: &str, expected: &str) -> WriteRes {
    let row = |held: Option<&Value>| read_machines(store.global_dir(), held).into_iter().find(|m| m["id"] == id);
    let map = read_settings_map(store).map_err(e503)?;
    let (Some(machine), Some(word)) = (row(map.get(HOSTS_KEY)), host_words().into_iter().find(|w| w.0 == mode)) else {
        return Err(e400("That is not a machine in the list; nothing was set."));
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
    let _ = write!(out, r#"<article class="gd" data-trust="repository" data-mode="{}"><h3>Trust the repository for me</h3><p class="gd-eg">When Fleet starts one of its own agents in a new folder, Claude Code can ask whether to trust the repository. On: Fleet says yes for you, only for agents it starts itself and only for the repository it starts them in.</p>"#, state.unwrap_or("unread"));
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
        r#"<h2>Task write grants across repositories</h2><div class="gds"><article class="gd" data-grant-scope="task" data-mode="{mode}"><h3>Task write grants across repositories</h3><p class="gd-eg">When a task has a write grant for a protected file (such as a workflow file), Same repository only lets it reach checkouts of the repository the agent’s window stands in. Any claimed lane lets the target lane’s own live claim decide, even when the agent’s window stands in another repository (1 refusal in all logs).</p><p class="gd-eg">Still refused either way: bare grants without a task, main or unclaimed lanes, another task’s grant, another seat’s task, hand-written git config, host files, and the lease book.</p><p class="gd-eg">What opens: while that grant is active, another seat could write the same granted file in an active claimed lane (commit and push lease-fence still hold). A task grant’s relative path also matches in any repository where that task holds a claimed lane.</p>"#
    );
    if press {
        if let Some(at) = end {
            let _ = write!(out, r#"<p class="gd-eg">This setting ends {}. What stood before comes back then.</p>"#, crate::outward::pacific(at));
        }
        let ask = ("claimed-lane", "A task=path write grant will then reach any lane with a live claim for that task, even from an agent window in another repository. Bare grants, unclaimed lanes, other tasks, other seats' tasks, and host files stay refused. Yes?".to_owned());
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
    let mut out = format!(r#"<h2>Files that tell GitHub what to run</h2><div class="gds"><article class="gd" data-files="workflows" data-mode="{mode}"><h3>Agents may edit the files that tell GitHub what to run, without asking you</h3><p class="gd-eg">Such a file can start a live release or use a project’s stored keys. In a project that lands through Fleet’s door, a second agent reads each change after it lands. The other protected files stay as they are.</p>"#);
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
        let value = product.lookup(PATHS_KEY, None).map(|(v, _)| fleetd_store::settings::val::to_serde(&v));
        if !value.as_ref().is_some_and(Value::is_array) { return Err(e503("Not set: the list of protected files does not read.")); }
        let held = workflows_held(value.as_ref());
        let words = if held == mode { Vec::new() } else { vec![WORKFLOWS.to_owned()] };
        Ok((held.to_owned(), if mode == "off" { Put::Drop(words) } else { Put::Add(words) }))
    })?;
    Ok(json!({"ok": true, "said": format!("Agents may edit the files that tell GitHub what to run: {}.", word.1)}))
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
        r#"<section class="panel" data-view="guards"><h1>Guards</h1>{sum}{}{}{}{}{}{}<h2>The guards</h2><p class="sub">A guard stops an agent from doing one thing. Most refusals first.{how} Wrong ones were counted by reading a sample on {}.</p>{unread}<div class="gds">{open}</div>{}</section>"#,
        store_edits_section(doc.get("store_edits"), press),
        machines_section(doc.get("machines"), doc["ends"]["machines"].as_f64(), press),
        workflows_section(doc.get("paths"), doc["ends"]["paths"].as_f64(), press),
        grant_scope_section(doc.get("grant_scope"), doc["ends"]["grant_scope"].as_f64(), press),
        trust_section(&doc["trust"], doc["ends"]["trust"].as_f64(), press),
        TURN.section(doc.get("turn"), doc["ends"]["turn"].as_f64(), press) + &GUEST.section(doc.get("guest"), doc["ends"]["guest"].as_f64(), press), esc(&SHIPPED.sampled_on), crate::outward::draw(&doc["outward"], press),
    )
}

/// One press: set or take out one id of `judge.guard_modes`. `expected` is what the page showed; anything else stands.
pub(crate) fn post(store: &DecisionStore, payload: &Map<String, Value>) -> WriteRes {
    let word = |key: &str| payload.get(key).and_then(Value::as_str).unwrap_or("");
    let (id, mode, expected) = (word("id"), word("mode"), word("expected"));
    for list in [&TURN, &GUEST] {
        if let Some(kind) = id.strip_prefix(list.id).and_then(|rest| rest.strip_prefix(':')) { return list.post(store, kind, mode, expected); }
    }
    if let Some(name) = id.strip_prefix("machine:") { return post_machine(store, name, mode, expected); }
    if let Some(what) = id.strip_prefix("grant-scope:") { return post_grant_scope(store, what, mode, expected); }
    if let Some(what) = id.strip_prefix("files:") { return post_workflows(store, what, mode, expected); }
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
}
