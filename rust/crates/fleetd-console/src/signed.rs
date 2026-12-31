//! What a page shows a reader without a signed-in session: titles, names, states, counts and ages, and no words: of
//! a transcript, a command, a chat row, a task beyond its title, or a reason somebody gave. The rule is closed. A
//! text stays only under a name on SAFE; every other text goes, wherever it sits, so a new field is hidden until
//! somebody says it is a title. The data itself loses the words, after the hold and before the page is drawn. A
//! JSON answer needs a session, whole ([`refusal`]), but for the one probes read ([`PROBE`]).

use crate::backing::PageData;
use crate::http::HttpResponse;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{LazyLock, Mutex, PoisonError};

/// Names under which a text is a title, a name, a state, an age or a line of the product itself. In order.
const SAFE: &[&str] = &[
    "account", "age", "caption", "cli", "cpu", "doc", "face", "gpu", "group", "heading", "kind", "kinds", "label", "last_turn",
    "last_used", "mode", "mood", "mount", "name", "p25", "p75", "path", "pillar", "plan", "project", "role", "size", "stage",
    "state", "status", "subject", "tip", "title", "track", "url",
];

/// Safe names that hold somebody's words in the rows of one list: a helper's task and title are its brief, a chosen option's label is
/// the owner's answer, a map region is named by the first line of what it holds, and one entry of a signed record is a command whole.
const WORDS_IN: &[(&str, &str)] = &[("agents", "task"), ("agents", "title"), ("also", "holder"), ("answered_by", "who"), ("card_booking", "holder"), ("options", "label"), ("parts", "host"), ("record", "line"), ("record", "values"), ("regions", "name"), ("rows", "home"), ("rows", "path"), ("projects", "home"), ("projects", "path"), ("sent", "label"), ("task_health", "why"), ("verdict", "label")];

/// State lines the console makes itself, under a name that holds somebody's words elsewhere.
const STATES: &[(&str, &str)] = &[("", "constitution_md"), ("bar", "text"), ("can_work", "text"), ("hours", "when"), ("lands", "text"), ("record", "command"), ("signals", "signal"), ("task_health", "line"), ("task_health", "lines"), ("task_health", "old"), ("task_health", "old_lines"), ("task_health", "scope")];

/// Byte counts and file paths in the rows a session was fed, which a visitor does not read.
const COUNTS: &[(&str, &str)] = &[("chat", "bytes"), ("feed", "read_bytes"), ("feed", "tail_bytes"), ("hooks", "bytes"), ("items", "bytes"), ("items", "elided"), ("items", "parts"), ("notices", "bytes"), ("prompts", "bytes"), ("value", "read_bytes")];

/// Names that hold somebody's words even where they hold only one: a one-word note is no state.
const WORDS: &[&str] = &[
    "answer", "ask", "asked_before", "because", "body", "comment", "comments", "content", "context", "description", "detail", "excerpt", "gist",
    // The account that holds a box or signed a rule: it can be named for a person, or for a project of another house.
    "attest_by", "holder_name", "message",
    "messages", "next", "next_text", "note", "notes", "options", "output", "prompt", "prompts", "quotes", "reason", "result", "said",
    "snippet", "spoke", "stderr", "stdout", "summary", "text", "words",
    // A command and what it is started with.
    "agent_cmd", "argv", "cmd", "cmdline", "command", "commands", "launch_args", "launch_env", "post_cmd", "require_cmd",
    // What runs on a card, by name and number, and the folder a session ran in.
    "cwd", "procs",
    // A row's raw record: tool ids, token counts, rooms and session ids, never drawn for a visitor.
    "args",
];

/// Whether a value is text: more than one word, or a word in no ASCII. An id, a time, a path or a one-word state is none.
pub(crate) fn is_text(s: &str) -> bool {
    let s = s.trim();
    s.chars().any(|c| c.is_whitespace() || (!c.is_ascii() && c.is_alphanumeric()))
}

/// Text of this very field: its own, or in its list. What an object holds has names of its own.
fn has(v: &Value, test: fn(&str) -> bool) -> bool {
    match v {
        Value::String(s) => test(s),
        Value::Array(a) => a.iter().any(|v| has(v, test)),
        _ => false,
    }
}

fn hidden(parent: &str, key: &str, v: &Value) -> bool {
    if STATES.contains(&(parent, key)) { return false; }
    // A count under such a name says nothing: "last": 40, "comments": 3.
    if WORDS.contains(&key) || WORDS_IN.contains(&(parent, key)) { return v.is_object() || has(v, |s| !s.is_empty()); }
    is_text(key) || has(v, is_text) && SAFE.binary_search(&key).is_err()
}

/// The text without what it quotes: somebody's words, or a command in backticks. None when nothing changes. A quote that
/// is not closed on its line goes to the line's end.
fn without_quotes(s: &str) -> Option<String> {
    const OPEN: [char; 5] = ['"', '\u{201c}', '\'', '\u{2018}', '`'];
    if !s.contains(OPEN) { return None; }
    let (mut out, mut changed) = (String::with_capacity(s.len()), false);
    for line in s.split_inclusive('\n') {
        let mut rest = line;
        let mut before = ' ';
        while let Some((at, open)) = rest.char_indices().find(|&(i, c)| {
            // An apostrophe inside a word opens nothing.
            OPEN.contains(&c) && (c != '\'' || !rest[..i].chars().next_back().unwrap_or(before).is_alphanumeric())
        }) {
            let inner = &rest[at + open.len_utf8()..];
            let close = match open { '\u{201c}' => '\u{201d}', '\u{2018}' => '\u{2019}', c => c };
            let end = inner.char_indices().find(|&(i, c)| {
                c == close && (!matches!(close, '\'' | '\u{2019}') || !inner[i + c.len_utf8()..].starts_with(|n: char| n.is_alphanumeric()))
            }).map(|(i, _)| i);
            let quoted = &inner[..end.unwrap_or(inner.trim_end_matches('\n').len())];
            out.push_str(&rest[..at]);
            out.push(open);
            // One word in quotes is a name or a value.
            if quoted.split_whitespace().nth(1).is_some() { out.push('\u{2026}'); changed = true; } else { out.push_str(quoted); }
            rest = &inner[quoted.len()..];
            if end.is_some() { out.push(close); rest = &rest[close.len_utf8()..]; }
            before = close;
        }
        out.push_str(rest);
    }
    changed.then_some(out)
}

/// Whether a setting's value names a place: a web address, a file, or where a key is kept.
fn names_a_place(v: &Value) -> bool {
    const ENDS: [&str; 10] = [".env", ".json", ".jsonl", ".key", ".md", ".pem", ".sh", ".toml", ".txt", ".yaml"];
    match v {
        Value::String(s) => s.contains('/') || s.ends_with(".yml") || ENDS.iter().any(|end| s.ends_with(end)),
        Value::Array(a) => a.iter().any(names_a_place),
        Value::Object(o) => o.iter().any(|(k, v)| names_a_place(&Value::from(k.as_str())) || names_a_place(v)),
        _ => false,
    }
}

/// A row of the settings whose value is such a place. A key that says it holds one counts whatever the value looks like.
fn setting_of_a_place(o: &Map<String, Value>) -> bool {
    let (Some(key), Some(value), true) = (o.get("key").and_then(Value::as_str), o.get("value"), o.contains_key("doc")) else { return false };
    names_a_place(value) || ["_dir", "_file", "_path", "_url"].iter().any(|end| key.ends_with(end)) && value.as_str().is_some_and(|s| !s.is_empty())
}

/// Judge every field by its own name, and by the list it is a row of only to hide more. True when something went.
fn pass(o: &mut Map<String, Value>, parent: &str) -> bool {
    let before = o.len();
    if setting_of_a_place(o) { o.remove("value"); }
    if parent == "cures" { o.retain(|key, v| !matches!(key.as_str(), "job" | "why") || !v.as_str().is_some_and(|s| s.contains('/'))); }
    if o.contains_key("transcript") { for key in ["transcript", "session", "bytes"] { o.remove(key); } }
    for (_, key) in COUNTS.iter().filter(|(of, _)| *of == parent) { o.remove(*key); }
    o.retain(|key, v| !hidden(parent, key, v));
    let mut hid = o.len() < before;
    for (key, v) in o.iter_mut() { hid |= inside(v, key); }
    hid
}

fn inside(v: &mut Value, key: &str) -> bool {
    match v {
        Value::Object(o) => pass(o, key),
        Value::Array(a) => a.iter_mut().fold(false, |hid, v| inside(v, key) | hid),
        Value::String(s) => without_quotes(s).map(|kept| *s = kept).is_some(),
        _ => false,
    }
}

/// A pool of accounts, or one account, as this process has named it: (a pool, its family, its own name), in the order seen.
/// Both are named by whoever set them up, for a person or with a mail address in it, so a reader without a session gets the
/// family and a number. A number once given stays, so it is the same on every page.
static NAMED: Mutex<Vec<(bool, String, String)>> = Mutex::new(Vec::new());

/// The fields of one account's row that say which account it is.
const ACCOUNT_KEYS: &[&str] = &["account", "borrowed_from", "email", "home", "id", "label", "member", "name"];

/// What a row is, by where it stands: under `key`, inside `parent`.
fn roles(parent: &str, key: &str, o: &Map<String, Value>) -> (bool, &'static [&'static str]) {
    let family = o.contains_key("family");
    match (parent, key) {
        (_, "pools") => (true, &[]),
        // The capacity board's rooms are a pool's or an account's; a chat room has no family.
        (_, "rooms") if family => (true, &["account", "label"]),
        ("supply", "shared" | "lowest" | "claude" | "families") => (true, &[]),
        (_, "draw" | "account_rows") => (false, &["account", "label"]),
        // There "label" names the gauge.
        ("history", "accounts") => (false, &["account"]),
        (_, "accounts") | ("accounts" | "precompute", "rows") => (false, ACCOUNT_KEYS),
        _ => (false, &[]),
    }
}

fn family_of(o: &Map<String, Value>) -> Option<&str> {
    ["family", "provider", "vendor"].iter().find_map(|k| o.get(*k).and_then(Value::as_str).filter(|f| !f.is_empty()))
}

/// The family words of the product itself: the shipped catalog's model, vendor and provider lists, the seat adapters'
/// names, OpenCode's own plan, and the two words the console writes where a family goes. Any other family is one somebody made up and named,
/// and it can be named for a person. The estate's own settings are not asked: a word added there is such a word.
fn known_family(word: &str) -> bool {
    const ANGLE_FAMILIES: &[&str] = &[
        "claude=claude", "opus=claude", "sonnet=claude", "haiku=claude", "fable=claude",
        "codex=openai", "gpt=openai", "openai=openai", "gemini=google", "agy=google",
        "grok=xai", "devin=devin", "morph=morph", "kimi=moonshot", "qwen=qwen",
        "deepseek=deepseek", "glm=zhipu", "mistral=mistral", "llama=meta",
    ];
    static KNOWN: LazyLock<BTreeSet<String>> = LazyLock::new(|| {
        let catalog = fleetd_infra::json::compiled_in(fleetd_store::settings::catalog::shipped_fleet_json());
        let listed = ["capacity.provider_families", "seats.name_families"].iter()
            .flat_map(|key| catalog["keys"][*key]["default"].as_array().into_iter().flatten().filter_map(Value::as_str))
            .chain(ANGLE_FAMILIES.iter().copied())
            .flat_map(|pair| pair.split('='));
        let adapters = fleetd_seats::recipe::FAMILIES.iter().map(|row| row.name);
        listed.chain(adapters).chain(["fleet", "opencode-go", "pool", fleetd_infra::seatfamily::UNKNOWN_WORD, "?"]).map(str::to_ascii_lowercase).collect()
    });
    word.is_empty() || KNOWN.contains(&word.to_ascii_lowercase())
}

/// What a visitor reads for a family somebody made up.
const OTHER: &str = "other";

/// A family word as a visitor reads it.
pub(crate) fn family_shown(word: &str) -> &str { if known_family(word) { word } else { OTHER } }

/// The fields that hold a family word.
const FAMILY_KEYS: &[&str] = &["family", "provider", "vendor"];

/// Each account folder a text stands in, as (start, end, its name): the path up to and with the folder under a
/// `...-homes` directory (`~/.claude-homes/<name>`, `codex-homes/<name>`). The folder is named for its account.
fn account_folders(s: &str) -> Vec<(usize, usize, &str)> {
    let stops = |c: char| c.is_whitespace() || "\"'`,;:()[]{}<>=?&#|".contains(c);
    let mut found: Vec<(usize, usize, &str)> = Vec::new();
    for (at, root) in s.match_indices("-homes/") {
        let mut from = at + root.len();
        if s[from..].starts_with(".archive/") { from += ".archive/".len(); }
        let end = s[from..].find(|c| c == '/' || stops(c)).map_or(s.len(), |n| from + n);
        let start = s[..at].char_indices().rev().find(|&(_, c)| stops(c)).map_or(0, |(i, c)| i + c.len_utf8());
        // "*" is a pattern over the folders, not one of them.
        if end > from && &s[from..end] != "*" && found.last().is_none_or(|&(_, last, _)| start >= last) {
            found.push((start, end, &s[from..end]));
        }
    }
    found
}

/// A table by family: its keys are family words. A list of rows under the same name is none.
fn family_table<'a>(key: &str, v: &'a Value) -> Option<&'a Map<String, Value>> { v.as_object().filter(|_| key == "families" || key == "by_family") }

/// What one walk over a page's data met.
#[derive(Default)]
struct Met {
    /// Pool and account names: (a pool, its family, its own name).
    names: BTreeSet<(bool, String, String)>,
    families: BTreeSet<String>,
    /// A seat's name is public on every page, also where a family word is the same word.
    seats: BTreeSet<String>,
    folders: BTreeSet<String>,
}

fn collect(v: &Value, parent: &str, key: &str, family: &str, met: &mut Met) {
    match v {
        Value::String(s) => {
            if key == "seat" || key == "seats" { met.seats.insert(s.clone()); }
            met.folders.extend(account_folders(s).into_iter().map(|(_, _, folder)| folder.to_owned()));
        }
        Value::Array(a) => a.iter().for_each(|v| collect(v, parent, key, family, met)),
        Value::Object(o) => {
            let (pool, keys) = roles(parent, key, o);
            let family = family_of(o).unwrap_or(family);
            // "vendor" and "provider" say who made a card or carries a transport too: they are a family only on the row of
            // a pool or an account.
            let of_row = if pool || !keys.is_empty() { family } else { o.get("family").and_then(Value::as_str).unwrap_or("") };
            if !of_row.is_empty() { met.families.insert(of_row.to_owned()); }
            let found = pool.then_some((true, "name")).into_iter().chain(keys.iter().map(|k| (false, *k)));
            for (pool, k) in found {
                // A folder is numbered as a folder, not as one more account.
                if let Some(name) = o.get(k).and_then(Value::as_str).filter(|n| !n.is_empty() && *n != "?" && account_folders(n).is_empty()) {
                    met.names.insert((pool, family.to_owned(), name.to_owned()));
                }
            }
            for (k, v) in o {
                if let Some(table) = family_table(k, v) { met.families.extend(table.keys().cloned()); }
                met.folders.extend(account_folders(k).into_iter().map(|(_, _, folder)| folder.to_owned()));
                collect(v, key, k, family, met);
            }
        }
        _ => {}
    }
}

/// One name a page holds, and what a visitor reads for it. `made_up`: it is a family word.
struct Alias { pool: bool, made_up: bool, name: String, shown: String }

/// The aliases of one page, the longest first, and each one's place under the first byte of its name.
struct Aliases { all: Vec<Alias>, by_first: Vec<Vec<usize>> }

impl Aliases {
    fn new(mut all: Vec<Alias>) -> Self {
        // The longest first: one name can stand inside another.
        all.sort_by_key(|a| std::cmp::Reverse(a.name.len()));
        let mut by_first = vec![Vec::new(); 256];
        for (i, a) in all.iter().enumerate() { if let Some(&b) = a.name.as_bytes().first() { by_first[usize::from(b)].push(i); } }
        Self { all, by_first }
    }

    /// The aliases whose name begins as this text does.
    fn like<'a>(&'a self, s: &str) -> impl Iterator<Item = &'a Alias> {
        s.as_bytes().first().map_or(&[][..], |&b| &self.by_first[usize::from(b)]).iter().map(|&i| &self.all[i])
    }

    /// Whether a name begins anywhere in the text where a word can begin.
    fn may_stand_in(&self, s: &str) -> bool {
        let mut word_before = false;
        s.char_indices().any(|(at, c)| {
            let begins = !std::mem::replace(&mut word_before, c.is_alphanumeric());
            begins && self.like(&s[at..]).any(|a| s[at..].starts_with(a.name.as_str()))
        })
    }
}

/// The text with `name` replaced wherever it stands as a word of its own. `joined`: what else makes one word with it.
fn replace_word(s: &mut String, name: &str, shown: &str, joined: &[char]) -> bool {
    let edge = |c: Option<char>| c.is_none_or(|c| !c.is_alphanumeric() && !joined.contains(&c));
    let hits: Vec<usize> = s.match_indices(name).map(|(at, _)| at).filter(|&at| edge(s[..at].chars().next_back()) && edge(s[at + name.len()..].chars().next())).collect();
    for &at in hits.iter().rev() { s.replace_range(at..at + name.len(), shown); }
    !hits.is_empty()
}

/// Every name inside a sentence. A pool's name of one plain word ("accounts", "Gemini") is a word of the product, so only
/// the field that names the pool changes for it. A family word joined to more by a dash is another name, a seat's.
fn in_sentence(s: &mut String, aliases: &Aliases) -> bool {
    if !aliases.may_stand_in(s) { return false; }
    aliases.all.iter().filter(|a| !a.pool || !a.name.chars().all(char::is_alphabetic))
        .fold(false, |hit, a| replace_word(s, &a.name, &a.shown, if a.made_up { &['-', '_'] } else { &[] }) | hit)
}

/// Put each account folder's mark where its path stands. The mark is one word, so [`pass`] keeps it as it keeps a path;
/// [`spell_folders`] writes it out after.
fn mark_folders(s: &mut String, numbers: &BTreeMap<String, usize>) -> bool {
    let spans: Vec<(usize, usize, usize)> = account_folders(s).into_iter().filter_map(|(from, to, folder)| numbers.get(folder).map(|n| (from, to, *n))).collect();
    for &(from, to, n) in spans.iter().rev() { s.replace_range(from..to, &format!("\u{1}{n}\u{1}")); }
    !spans.is_empty()
}

fn spell_folders(s: &mut String) -> bool {
    if !s.contains('\u{1}') { return false; }
    *s = s.split('\u{1}').enumerate().map(|(i, part)| if i % 2 == 1 { format!("an account's folder {part}") } else { part.to_owned() }).collect();
    true
}

/// Change the keys of an object where `change` changes them. Two keys that come to read the same are both kept.
fn rekey(o: &mut Map<String, Value>, change: impl Fn(&mut String) -> bool) -> bool {
    if !o.keys().any(|k| change(&mut k.clone())) { return false; }
    for (mut key, v) in std::mem::take(o) {
        change(&mut key);
        let mut free = key.clone();
        let mut n = 1;
        while o.contains_key(&free) { n += 1; free = format!("{key}-{n}"); }
        o.insert(free, v);
    }
    true
}

/// Every string of the data, its keys too.
fn every_string(v: &mut Value, change: &impl Fn(&mut String) -> bool) -> bool {
    match v {
        Value::String(s) => change(s),
        Value::Array(a) => a.iter_mut().fold(false, |hit, v| every_string(v, change) | hit),
        Value::Object(o) => o.values_mut().fold(false, |hit, v| every_string(v, change) | hit) | rekey(o, change),
        _ => false,
    }
}

fn rekey_families(table: &mut Value) -> bool {
    table.as_object_mut().is_some_and(|table| rekey(table, |k| !known_family(k) && { OTHER.clone_into(k); true }))
}

fn rename(v: &mut Value, parent: &str, key: &str, aliases: &Aliases, made_up: &BTreeSet<String>) -> bool {
    match v {
        Value::Array(a) => a.iter_mut().fold(false, |hid, v| rename(v, parent, key, aliases, made_up) | hid),
        Value::Object(o) => {
            let (pool, keys) = roles(parent, key, o);
            let mut hid = false;
            for (k, v) in o.iter_mut() {
                if family_table(k, v).is_some() { hid |= rekey_families(v); }
                // "member_key" is what a row is looked up by, never drawn.
                if k == "member_key" { continue; }
                if FAMILY_KEYS.contains(&k.as_str()) && v.is_string() {
                    if v.as_str().is_some_and(|f| made_up.contains(f)) { *v = Value::from(OTHER); hid = true; }
                    continue;
                }
                // Seats keep their names.
                if (k == "seat" || k == "seats") && has(v, |_| true) { continue; }
                let of_pool = pool && k == "name";
                let of_account = keys.contains(&k.as_str());
                if let Some(s) = v.as_str().filter(|_| of_pool || of_account) {
                    if let Some(a) = aliases.like(s).find(|a| !a.made_up && a.pool == of_pool && a.name == s) {
                        *v = Value::from(a.shown.clone());
                        hid = true;
                        continue;
                    }
                }
                hid |= rename(v, key, k, aliases, made_up);
            }
            // Keys are what rows are looked up by: only a made-up family word or a mail address is changed in one.
            hid | rekey(o, |k| aliases.like(k).find(|a| (a.made_up || a.name.contains('@')) && a.name == *k).map(|a| k.clone_from(&a.shown)).is_some())
        }
        Value::String(s) => match aliases.like(s).find(|a| !a.pool && a.name == *s) {
            Some(a) => { s.clone_from(&a.shown); true }
            None => in_sentence(s, aliases),
        },
        _ => false,
    }
}

/// The number of one name of the list: its place among those a visitor reads by the same words.
fn number(named: &[(bool, String, String)], at: usize) -> usize {
    let (pool, family) = (named[at].0, family_shown(&named[at].1));
    named[..=at].iter().filter(|(p, f, _)| *p == pool && family_shown(f) == family).count()
}

fn place(named: &mut Vec<(bool, String, String)>, pool: bool, family: &str, name: &str) -> usize {
    named.iter().position(|(p, _, n)| *p == pool && n == name).unwrap_or_else(|| {
        named.push((pool, family.to_owned(), name.to_owned()));
        named.len() - 1
    })
}

/// Put family and number where a pool or an account is named, anywhere in the data; "other" where a family somebody made
/// up stands; and the number of its account where an account's folder stands.
fn unname(data: &mut PageData) -> bool {
    let mut met = Met::default();
    for (key, v) in &data.facts {
        if let Some(table) = family_table(key, v) { met.families.extend(table.keys().cloned()); }
        collect(v, "", key, "", &mut met);
    }
    for source in &data.sources {
        for s in std::iter::once(&source.path).chain(source.why.as_ref()) {
            met.folders.extend(account_folders(s).into_iter().map(|(_, _, folder)| folder.to_owned()));
        }
    }
    let Met { mut names, families, seats, folders } = met;
    names.retain(|(_, _, name)| !(families.contains(name) && known_family(name)));
    let made_up: BTreeSet<String> = families.into_iter().filter(|f| !known_family(f)).collect();
    let mut aliases = Vec::with_capacity(names.len() + made_up.len());
    let mut numbers = BTreeMap::new();
    {
        let mut named = NAMED.lock().unwrap_or_else(PoisonError::into_inner);
        for (pool, family, name) in names {
            let at = place(&mut named, pool, &family, &name);
            let family = family_shown(&named[at].1);
            let shown = format!("{family}{}{} {}", if family.is_empty() { "" } else { " " }, if pool { "pool" } else { "account" }, number(&named, at));
            aliases.push(Alias { pool, made_up: false, name, shown });
        }
        for folder in folders {
            // The account this folder is named for, when its address was read: the same letters and digits.
            let slug = fleetd_seats::record::token(&folder);
            let account = named.iter().position(|(pool, _, n)| !pool && n.contains('@') && fleetd_seats::record::token(n) == slug);
            let at = account.unwrap_or_else(|| place(&mut named, false, "", &folder));
            numbers.insert(folder, number(&named, at));
        }
    }
    aliases.extend(made_up.iter().filter(|f| !seats.contains(*f)).map(|name| Alias { pool: false, made_up: true, name: name.clone(), shown: OTHER.to_owned() }));
    let aliases = Aliases::new(aliases);
    let mut hid = false;
    for (key, v) in &mut data.facts {
        hid |= every_string(v, &|s| mark_folders(s, &numbers));
        if family_table(key, v).is_some() { hid |= rekey_families(v); }
        hid |= rename(v, "", key, &aliases, &made_up);
    }
    for source in &mut data.sources {
        hid |= mark_folders(&mut source.path, &numbers);
        if let Some(why) = source.why.as_mut() { hid |= mark_folders(why, &numbers) | in_sentence(why, &aliases); }
    }
    hid
}

/// A title stays for a visitor, and a title can hold a mail address, or half of one.
fn no_address(s: &mut String) -> bool {
    if !s.contains('@') { return false; }
    let mut without = crate::sensors::each_email(s, |_| "a mail address".to_owned());
    // "from your ann@ account" reads "from your mail address account", not "your a mail address".
    for before in ["your", "the", "a", "an", "his", "her", "my", "our", "their"] {
        without = without.replace(&format!(" {before} a mail address"), &format!(" {before} mail address"));
    }
    let changed = without != *s;
    *s = without;
    changed
}

/// A drive's mount that is a home folder is a place: a visitor reads the disk's own name (`source`) instead, and a
/// mount with no device name is gone. Only /drives' disk rows carry `mount`, so this touches nothing else.
fn home_mounts(o: &mut Map<String, Value>) -> bool {
    let mut hid = false;
    if let Some(mount) = o.get("mount").and_then(Value::as_str) {
        if mount.starts_with("~/") || mount.starts_with("/home/") || mount.starts_with("/Users/") {
            match o.get("source").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned) {
                Some(src) => { o.insert("mount".into(), Value::from(src)); }
                None => { o.remove("mount"); }
            }
            hid = true;
        }
    }
    for v in o.values_mut() {
        hid |= match v {
            Value::Object(inner) => home_mounts(inner),
            Value::Array(a) => a.iter_mut().fold(false, |h, v| home_mounts_value(v) | h),
            _ => false,
        };
    }
    hid
}

fn home_mounts_value(v: &mut Value) -> bool {
    match v {
        Value::Object(o) => home_mounts(o),
        Value::Array(a) => a.iter_mut().fold(false, |h, v| home_mounts_value(v) | h),
        _ => false,
    }
}

/// Take the words off a page's data: its facts, and what the reason a source did not read quotes of it. The page then says
/// so ([`line`]). Returns true when any field or reason changed.
pub(crate) fn hide(data: &mut PageData) -> bool {
    // Health's reasons keep their number: each is a line it counts, and Home counts them before the words are off.
    let reasons = data.facts.get("reasons").and_then(Value::as_array).map(Vec::len);
    let mut hid = unname(data);
    if let Some(list) = data.facts.get_mut("document").and_then(|d| d.get_mut("outward")) {
        *list = list.as_array().map_or_else(|| Value::from("project count unavailable"), |rows| Value::from(rows.len()));
        hid = true;
    }
    // The Guards page's pending owner-gated store edits, his machines and the homes it joined: a visitor reads how many, never ids, names or text.
    for key in ["store_edits", "machines", "members", "looks", "own_talk", "sign_in"] {
        if let Some(list) = data.facts.get_mut("document").and_then(|d| d.get_mut(key)) {
            // Of the homes only those he has something to answer for.
            let count = list.as_array().map_or(0, |rows| rows.iter().filter(|row| row["own"] != true).count());
            *list = Value::from(count);
            hid |= count > 0;
        }
    }
    if let Some(st) = data.facts.get_mut("said_twice").and_then(Value::as_object_mut) {
        let mut took = false;
        for key in ["week_corrects", "week_judged", "week_messages"] {
            took |= st.remove(key).is_some();
        }
        if took {
            hid = true;
        }
    }
    // The daily keyed-post audit carries missing row IDs and room names (including DM names) for
    // authenticated readers; a visitor without a session gets the counts alone.
    if let Some(audit) = data.facts.get_mut("chat_key_audit").and_then(Value::as_object_mut) {
        if let Some(removed) = audit.remove("missing_samples") {
            if removed.as_array().is_none_or(|a| !a.is_empty()) {
                hid = true;
            }
        }
        if let Some(removed) = audit.remove("line") {
            if removed.as_str().is_none_or(|s| !s.is_empty()) {
                hid = true;
            }
        }
    }
    // Shared-room votes carry the room's question, choices and counts; a visitor reads none of them.
    if let Some(room) = data.facts.get_mut("room").and_then(Value::as_object_mut) {
        if let Some(removed) = room.remove("votes") {
            if removed.as_array().is_none_or(|a| !a.is_empty()) {
                hid = true;
            }
        }
        room.remove("vote_write");
    }
    hid |= pass(&mut data.facts, "");
    hid |= home_mounts(&mut data.facts);
    if let Some(n) = reasons.filter(|_| !data.facts.contains_key("reasons")) {
        data.facts.insert("reasons".into(), vec![Value::from(""); n].into());
    }
    for v in data.facts.values_mut() {
        every_string(v, &spell_folders);
        hid |= every_string(v, &no_address);
    }
    for source in &mut data.sources {
        spell_folders(&mut source.path);
        hid |= no_address(&mut source.path);
        if let Some(why) = source.why.as_mut() {
            spell_folders(why);
            hid |= no_address(why);
            if let Some(kept) = without_quotes(why) { *why = kept; hid = true; }
        }
    }
    if hid { data.facts.insert("hidden".into(), Value::Bool(true)); }
    hid
}

/// `fleet seat check` is asked over the local socket by an agent, who needs each reason to mend a seat: it loses only what
/// the seat's agent said and what its helpers were told.
pub(crate) fn hide_said(data: &mut PageData) {
    fn forget(agents: Option<&mut Value>) {
        for helper in agents.and_then(Value::as_array_mut).into_iter().flatten().filter_map(Value::as_object_mut) {
            helper.retain(|key, _| key != "task" && key != "title");
        }
    }
    for rec in data.facts.get_mut("records").and_then(Value::as_array_mut).into_iter().flatten().filter_map(Value::as_object_mut) {
        rec.remove("said");
        if let Some(mood) = rec.get_mut("mood").and_then(Value::as_object_mut) {
            mood.remove("said");
            if mood.contains_key("unread") {
                mood.insert("unread".into(), Value::String("did not read".into()));
            }
            for item in mood.get_mut("series_24h").and_then(Value::as_array_mut).into_iter().flatten().filter_map(Value::as_object_mut) {
                item.remove("said");
            }
        }
        forget(rec.get_mut("agents"));
        for swarm in rec.get_mut("swarms").and_then(Value::as_array_mut).into_iter().flatten() { forget(swarm.get_mut("agents")); }
    }
}

/// What stands in place of a withheld text, on every page. A thing that did not read is another matter: it says "not read"
/// and its reason, and where only that reason is withheld, [`SIGN_IN_WHY`].
pub(crate) const SIGN_IN: &str = "sign in to read it";
pub(crate) const SIGN_IN_WHY: &str = "for the reason, sign in to read it";

/// Whether this page's data lost any text to [`hide`].
pub(crate) fn withheld(data: &PageData) -> bool { data.facts.contains_key("hidden") }

/// The first text a row holds under `keys`. A field that is there and empty has nothing to say: None. One that is gone from
/// a page that hid something was taken off, and says so.
pub(crate) fn said<'a>(withheld: bool, row: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|k| row.get(*k).and_then(Value::as_str).filter(|s| !s.is_empty()))
        .or_else(|| (withheld && keys.iter().any(|k| row.get(*k).is_none())).then_some(SIGN_IN))
}

/// A table's column of such texts. A column no row says anything in goes; where its texts are withheld, one line above the
/// table says so.
pub(crate) struct Column<'h> { head: &'h str, gone: bool, hidden: bool }

impl<'h> Column<'h> {
    pub(crate) fn of<'t>(head: &'h str, texts: impl IntoIterator<Item = Option<&'t str>>) -> Self {
        let (mut read, mut hidden) = (false, false);
        for text in texts.into_iter().flatten() { if text == SIGN_IN { hidden = true } else { read |= !text.is_empty() } }
        Column { head, gone: !read, hidden: hidden && !read }
    }
    pub(crate) fn line(&self) -> String {
        if self.hidden { format!("<p class=\"sub\">{}: {SIGN_IN}.</p>", crate::render::esc(self.head)) } else { String::new() }
    }
    /// A row of the table, its heads too, without this column's cell when the column is gone.
    pub(crate) fn row<T>(&self, mut cells: Vec<T>, at: usize) -> Vec<T> {
        if self.gone { cells.remove(at); }
        cells
    }
}

/// The one line that says why, where something was hidden.
pub(crate) fn line(data: &PageData) -> Option<&'static str> {
    withheld(data)
        .then_some(r#"<p class="sub">What was said, run and written is hidden here until you sign in. Titles, names and counts stay.</p>"#)
}

/// What a request without a session gets where nothing may be told: every JSON answer, the change streams, the door's reads.
pub(crate) fn refusal() -> HttpResponse {
    HttpResponse::plain(401, "Sign in to read this: run fleet door on this computer, or sign in on your device.")
}

/// The page whose JSON answers without a session: the land's live probe, the staging fleet and the front's own checks read
/// `/health?format=json` for whether the console is up.
pub(crate) const PROBE: &str = "health";

/// What the probe gets: numbers and states, and none of the seats. A gauge names each call it counts and why it failed.
pub(crate) fn probe(data: &mut PageData, own: Option<&str>) {
    data.facts.retain(|key, _| ["bars", "console", "degraded", "gauges"].contains(&key.as_str()));
    data.sources.clear();
    for v in data.facts.values_mut() { every_string(v, &|s| no_address(s) | crate::home_path::said(s, own)); }
}

/// The owner's session for the unit tests of pages: the cookie "fleet_owner=owner".
#[cfg(test)]
pub(crate) struct SignedIn;

#[cfg(test)]
impl crate::http::OwnerAuthority for SignedIn {
    fn valid_owner_session(&self, token: &str) -> bool { token == "owner" }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn left(facts: Value) -> Value {
        let mut data = PageData { state: "ok".into(), sources: Vec::new(), facts: facts.as_object().unwrap().clone() };
        hide(&mut data);
        Value::Object(data.facts)
    }

    #[test]
    fn a_visitor_reads_no_file_of_a_cure() {
        let got = left(json!({"cures": [{"job": "/home/op/rooms/x.types.txt"}, {"job": "job_1"}]}));
        assert_eq!(got["cures"], json!([{}, {"job": "job_1"}]));
    }

    #[test]
    fn titles_states_counts_and_ages_stay_and_every_other_text_goes() {
        let got = left(json!({"rows": [{"id": "task/1", "title": "Fix the door", "state": "not read", "last_used": "2m ago", "n": 3, "at": "2026-12-22T13:00:00Z", "path": "/srv/x", "up": true,
            "why": "somebody wrote this", "came_later": "in words", "list": ["one", "two words"], "other": "\u{65e5}\u{672c}", "note": "one", "comments": 4, "a name in words": 1}]}));
        assert_eq!(got["rows"], json!([{"id": "task/1", "title": "Fix the door", "state": "not read", "last_used": "2m ago", "n": 3, "at": "2026-12-22T13:00:00Z", "up": true, "comments": 4}]));
        assert_eq!(got["hidden"], json!(true));
        assert_eq!(left(json!({"records": [{"op": "create", "attest_by": "sam"}]}))["records"], json!([{"op": "create"}]), "who signed is a person's name");
        assert_eq!(left(json!({"rows": [{"host": "n", "note": "", "text": null}]})), json!({"rows": [{"host": "n", "note": "", "text": null}]}), "nothing hidden, nothing said");
    }

    /// The list a row stands in never makes a field of it safe, whatever the list is called.
    #[test]
    fn a_row_is_judged_by_its_own_fields() {
        for list in ["projects", "sources", "faces", "edges", "title", "anything"] {
            let got = left(json!({list: [{"name": "x", "came_later": "in words"}]}));
            assert_eq!(got[list], json!([{"name": "x"}]), "{list}");
        }
        let got = left(json!({"closed": [{"title": "Which day?", "verdict": {"label": "Not on Monday, ever", "choice": "b"}, "sent": [{"label": "Not on Monday, ever", "at": 1}], "options": [{"key": "a", "label": "On Monday, then"}]}],
            "seats": [{"can_work": {"text": "can work now"}, "said": {"text": "w"}, "agents": [{"id": "h", "title": "read the plan"}]}], "regions": [{"name": "he said so", "count": 2}, {"name": "lanes"}]}));
        assert_eq!(got["closed"], json!([{"title": "Which day?", "verdict": {"choice": "b"}, "sent": [{"at": 1}], "options": [{"key": "a"}]}]));
        assert_eq!(got["seats"], json!([{"can_work": {"text": "can work now"}, "agents": [{"id": "h"}]}]));
        assert_eq!(got["regions"], json!([{"count": 2}, {}]));
    }

    /// danger: secret: a process, a folder, a machine's window and a setting's address or key file were drawn for a visitor.
    #[test]
    fn a_visitor_reads_no_process_folder_window_or_place_in_a_setting() {
        let got = left(json!({"cards": [{"procs": ["shell[4280]"]}], "rows": [{"cwd": "/work/kit/repo"},
                // The raw record goes, the row's own words stay.
                {"ph": "X", "name": "Bash", "seat": "kit-seat", "cat": "tool", "dur": 1200, "args": {"tool_use_id": "toolu_kit", "model": "kit-model", "output": 40}}],
            "parts": [{"host": "kit-laptop", "role": "client"}],
            "settings": [{"key": "a.rpc_url", "value": "https://h.example/rpc", "doc": "d"}, {"key": "a.key_file", "value": "kit-key", "doc": "d"},
                {"key": "a.runs", "value": ["p:staging.yml"], "doc": "d"}, {"key": "a.mode", "value": "auto", "doc": "d"}],
            // /projects: the folder goes, the project's name stays.
            "projects": [{"name": "kit", "home": "~/dev/kit", "path": "~/.fleet/kit", "status": "active"}],
            // /drives: a mount that is a home folder reads as the disk's own name; one with no name goes.
            "disks": [{"mount": "~/fabd-rb/hot", "source": "nvme0n1p2", "used_pct": 40}, {"mount": "/home/op/data", "source": "", "used_pct": 10}, {"mount": "/mnt/big", "source": "sda1", "used_pct": 5}]}));
        let drawn = got.to_string();
        for word in ["shell[", "/work/kit", "kit-laptop", "h.example", "kit-key", "staging.yml", "dev/kit", ".fleet/kit", "toolu_kit", "kit-model", "fabd-rb", "/home/op"] { assert!(!drawn.contains(word), "{word}: {drawn}"); }
        assert_eq!(got["settings"][3]["value"], json!("auto"), "a state stays: {drawn}");
        assert_eq!(got["projects"], json!([{"name": "kit", "status": "active"}]), "the project's name stays: {drawn}");
        assert_eq!(got["rows"][1], json!({"ph": "X", "name": "Bash", "seat": "kit-seat", "cat": "tool", "dur": 1200}), "tool, seat, kind and seconds stay: {drawn}");
        assert_eq!(got["disks"], json!([{"mount": "nvme0n1p2", "source": "nvme0n1p2", "used_pct": 40}, {"source": "", "used_pct": 10}, {"mount": "/mnt/big", "source": "sda1", "used_pct": 5}]), "the disk's name stays, a mount that is no home folder too: {drawn}");
    }

    /// danger: secret: a task's title is kept for a visitor, and somebody had written a mail address into one.
    #[test]
    fn a_title_keeps_its_words_and_no_mail_address() {
        let got = left(json!({"rows": [{"title": "Clean the inbox of kit.person@example.invalid. Today"}, {"title": "Ask @builder at 5"}]}));
        assert_eq!(got["rows"], json!([{"title": "Clean the inbox of a mail address. Today"}, {"title": "Ask @builder at 5"}]));
        // Half an address: a title said "your NAME@ account". The end of a cut title too, and why a source did not read.
        for (title, want) in [("Chats from your kit.person@ account move", "Chats from your mail address account move"), ("The same way kit@ was done, by kit@", "The same way a mail address was done, by a mail address"),
            ("Mail to kit@exam\u{2026}", "Mail to a mail address\u{2026}"), ("Is it (kit@)?", "Is it (a mail address)?")] {
            assert_eq!(left(json!({"rows": [{"title": title}]}))["rows"], json!([{"title": want}]));
        }
        for title in ["Ask @builder, then @seat.", "@media print", "the model small-9b@8082", "HEAD@{1} is older", "one @ two", "5@ each", "pkg@1.2.3"] {
            assert_eq!(left(json!({"rows": [{"title": title}]}))["rows"], json!([{"title": title}]));
        }
        let mut data = PageData::unknown(crate::backing::SourceReport::unknown("asks", std::path::Path::new("/x"), true, "no row for kit@example.invalid"));
        hide(&mut data);
        assert_eq!(data.sources[0].why.as_deref(), Some("no row for a mail address"));
    }

    #[test]
    fn why_a_source_did_not_read_keeps_no_word_it_met() {
        let why = "line 2: invalid type: string \"a word said\", expected a number";
        let mut data = PageData::unknown(crate::backing::SourceReport::unknown("asks", std::path::Path::new("/x"), true, why));
        hide(&mut data);
        assert_eq!(data.sources[0].why.as_deref(), Some("line 2: invalid type: string \"\u{2026}\", expected a number"));
        assert!(line(&data).is_some());
    }

    /// danger: secret: a family somebody made up and an account's folder can each be named for a person, as a value or a key.
    #[test]
    fn a_made_up_family_and_an_account_folder_are_named_neither_as_value_nor_as_key() {
        const MADE: &str = "ocgo-demoperson-ds41f";
        const FOLDER: &str = "~/.claude-homes/keyperson-example-invalid";
        let got = left(json!({"families": {MADE: {"left": 1}}, "homes": {FOLDER: {"n": 2}}, "seats": [{"seat": MADE, "family": MADE}],
            "rows": [{"id": format!("/x?family={MADE}"), "path": format!("{FOLDER}/settings.json"), "real": "/u/.codex-homes/.archive/keyperson2", "name": "claude"}]}));
        assert_eq!(got["families"], json!({"other": {"left": 1}}));
        let homes: Vec<&String> = got["homes"].as_object().unwrap().keys().collect();
        assert!(homes.len() == 1 && homes[0].starts_with("an account's folder "), "{homes:?}");
        assert_eq!(got["seats"], json!([{"seat": MADE, "family": "other"}]), "a seat keeps its name");
        assert!(got["rows"][0].get("path").is_none(), "{got}");
        assert!(!got["rows"].to_string().contains("keyperson-example") && !got["rows"].to_string().contains("keyperson2"), "{got}");
        let got = left(json!({"rows": [{"id": format!("/x?family={MADE}"), "family": MADE}]}));
        assert_eq!(got["rows"], json!([{"id": "/x?family=other", "family": "other"}]), "also in a link, where no seat has that name");
        for family in ["anthropic", "claude", "codex", "antigravity", "devin", "gemini", "opencode", "opencode-go", "fleet", "zai"] {
            assert!(known_family(family), "{family}");
        }
    }

    #[test]
    fn a_safe_name_is_on_one_list() {
        assert!(SAFE.windows(2).all(|w| w[0] < w[1]), "the list is looked up by halves");
        assert!(SAFE.iter().all(|name| !WORDS.contains(name)) && WORDS_IN.iter().all(|(_, name)| !WORDS.contains(name)));
    }

    #[test]
    fn quoted_words_and_commands_leave_a_text_and_the_rest_of_it_stays() {
        let cut = |s: &str| without_quotes(s).unwrap_or_else(|| s.to_owned());
        assert_eq!(cut("parked since noon"), "parked since noon");
        assert_eq!(cut("Sam said \u{201c}not today\u{201d}, then 'do it now' at the lead's desk"), "Sam said \u{201c}\u{2026}\u{201d}, then '\u{2026}' at the lead's desk");
        assert_eq!(cut("owner: \"it never ends\nnext line"), "owner: \"\u{2026}\nnext line");
        assert_eq!(cut("the owner's key \"console.port\" isn't set"), "the owner's key \"console.port\" isn't set");
        assert_eq!(cut("pid 9 `run --as me 'now'` is `busy`"), "pid 9 `\u{2026}` is `busy`");
    }

    /// danger: false-green: unsigned /work and /burndown pass through `signed::hide` before drawing;
    /// stripping `task_health` aggregate count/trend lines hid the health line on live unsigned pages,
    /// while `task_health.why` error text (including single-token paths) must still stay redacted.
    #[test]
    fn task_health_counts_stay_for_visitors_and_error_why_goes() {
        let now = 1_798_260_500.0;
        let sample = json!({"id": "task/9", "kind": "task", "title": "Check latch", "owner": "seat-b", "state": "open", "created": now - 7_200.0, "touched": now - 7_200.0, "project": "fleet"});
        let snap = fleetd_tasks::health::snapshot_rows(std::iter::once(sample.as_object().unwrap()), now, &[], None);
        let want_all = fleetd_tasks::health::line("all projects", &snap.all);
        let want_proj = fleetd_tasks::health::line("fleet", &snap.for_project("fleet"));
        let reader: crate::home_work::TaskHealth = std::sync::Arc::new(move || Ok(snap.clone()));

        let mut data = PageData::ready(Vec::new(), {
            let mut m = Map::new();
            m.insert("document".into(), json!({"state": "ok", "tasks": []}));
            m.insert("task_health".into(), crate::work_page::health_fact(&reader));
            m
        });
        assert!(!hide(&mut data), "ok task_health carries only aggregate counts and should not mark hidden: {:?}", data.facts);
        let work_html = crate::work_page::draw(&data, None, &Map::new(), &crate::settings::ConsoleSettings::default(), false);
        assert!(work_html.contains(r#"class="sub task-health""#), "unsigned /work must draw task-health: {work_html}");
        assert!(work_html.contains(&crate::render::esc(&want_all)), "unsigned /work must keep aggregate line: {work_html}");
        let burn_html = crate::work_page::burndown_health_html(&data.facts, "");
        assert!(burn_html.contains(r#"class="sub task-health""#), "unsigned /burndown must draw task-health: {burn_html}");
        assert!(burn_html.contains(&crate::render::esc(&want_proj)), "unsigned /burndown must keep per-project lines: {burn_html}");

        // Every project's own line stays too, while sibling private fields still hide.
        let mut scoped = PageData::ready(Vec::new(), {
            let mut m = Map::new();
            m.insert("document".into(), json!({"state": "ok", "tasks": [{"id": "task/9", "title": "Check latch", "note": "private memo"}]}));
            m.insert("task_health".into(), crate::work_page::health_fact(&reader));
            m
        });
        assert!(hide(&mut scoped), "private task note must still be hidden");
        assert!(scoped.facts["document"]["tasks"][0].get("note").is_none());
        assert_eq!(scoped.facts["task_health"]["lines"], json!([want_proj]));

        // Error strings in `task_health.why` (multi-word or single-token path) must be redacted.
        for secret in ["ledger unreadable at /home/op/private", "/home/op/private/tasks.jsonl"] {
            let err_msg = secret.to_owned();
            let failing: crate::home_work::TaskHealth = std::sync::Arc::new(move || Err(err_msg.clone()));
            let mut err_data = PageData::ready(Vec::new(), {
                let mut m = Map::new();
                m.insert("task_health".into(), crate::work_page::health_fact(&failing));
                m
            });
            assert!(hide(&mut err_data), "task_health.why must be hidden for {secret}");
            assert!(err_data.facts["task_health"].get("why").is_none(), "why must be stripped: {:?}", err_data.facts);
            let html = crate::work_page::health_line_html(&err_data.facts, "");
            assert!(!html.contains(secret) && html.contains("Task health did not read:"), "{html}");
        }
    }
}
