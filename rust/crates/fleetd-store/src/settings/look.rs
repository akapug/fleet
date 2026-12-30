
use serde_json::{json, Value as Json};

use super::val::{self, Value};

/// The areas in the order a page lists them, each with the beginnings of its keys. The longest beginning wins, so a part of
/// a prefix can stand in another area; a key that none of them begins is under [`ELSE`].
const AREAS: &[(&str, &[&str])] = &[
    ("Agents", &[
        "alive", "assistant", "beacon_doorbell", "codemode", "computer", "culture", "custody", "experts", "face", "fleet", "fleet_wake",
        "launch", "lead", "meeting", "meld", "mood", "orca", "orcaread", "pane", "places", "punt", "saiddone", "seat",
        "seat_availability", "seatevents", "seathooks", "seats", "seats_advice", "selfsense", "skills", "state_claim", "statusline", "wake",
    ]),
    ("Helpers of agents", &["classbrief", "doors", "spawn", "spawn_budget", "spawn_door", "subagent_cap", "subagents"]),
    ("Memory and folding", &[
        "actuators.compaction", "asked_before", "carry", "compaction", "contextcost", "corpus", "fold", "history", "inject", "instructions",
        "memory", "precompute", "record", "refocus", "repeat", "seatconfig", "sessions", "stale", "trace",
    ]),
    ("Phone and calls", &["alive.notifications", "console.call", "console.push", "console.voice", "notify"]),
    ("Chat and questions", &[
        "asks", "away", "chat", "chat_signing", "owed_asks", "owner_asks", "owner_directives", "post_guard", "prompt", "pull_delivery", "quote_check",
    ]),
    ("Work and tasks", &[
        "burndown", "follow", "goalloop", "goals", "lane_plan", "lanefill", "override", "projects", "runnext", "task", "tasks", "work",
    ]),
    ("Landing changes", &[
        "commit_guard", "edit_check", "export", "fire", "keeper_lag", "land", "lane_ledger", "lanes", "main_watch", "push",
        "pushhook", "shared_checkout", "shared_ff", "ship",
    ]),
    ("New versions", &["deploy", "door", "release", "upgrades", "upstream_watch"]),
    ("Models and accounts", &[
        "accounts", "agentmint", "autoswitch", "calibrate", "capacity_pool", "codex", "devin", "eval", "mcp", "models", "offpeak", "proxy",
        "proxy429", "proxyaddr", "proxydrift", "proxywatch", "quota", "superfan", "switchrule", "tuning",
    ]),
    ("Money and usage", &[
        "agentcost", "burn", "capacity", "codexbudget", "codexpace", "evenpace", "keyspend", "moneyread", "pace", "paceloop",
        "planpace", "poolfold", "proxyusage", "tokencost", "usage", "usageread", "usagestated", "utilization", "vendorread",
    ]),
    ("Machines and disks", &[
        "box_weight", "client", "disk", "fabd_node", "fleetd", "gc", "gcloop", "hub", "hub_compute", "hub_cost",
        "hub_load_guard", "map", "node", "ram", "retention", "slicelimits", "source", "storage", "store_backup",
        "tierguard", "timerhealth", "tmp_quota", "trash", "units", "vitals",
    ]),
    ("Builds and tests", &[
        "artifact", "ci", "dispatch", "dispatches", "fab", "fab_share", "fabd", "forge", "gateway", "job", "placement", "placement_health",
        "read", "routewrap", "scoreboard",
    ]),
    ("Safety and permissions", &[
        "argv", "argv_guard", "hooks", "identity_guard", "judge", "legacy_fence", "notary", "pa_hint", "private_names", "secret_guard",
        "settings", "stop_guard", "stopguard", "store", "tool_secrets",
    ]),
    ("Health and alarms", &["actuators", "bones", "friction", "frictionpilot", "heal", "incidents", "sensors", "stack"]),
    ("This console and sign-in", &["clock", "console", "consolefollow", "modules", "owner", "owner_web", "user", "web"]),
];
const ELSE: &str = "Everything else";

/// Where the key stands among [`AREAS`]; past the last for [`ELSE`].
fn place(key: &str) -> usize {
    let begins = |p: &str| key.strip_prefix(p).is_some_and(|rest| rest.is_empty() || rest.starts_with('.') || p.contains('.') && rest.starts_with('_'));
    AREAS.iter().enumerate()
        .filter_map(|(at, (_, prefixes))| prefixes.iter().filter(|p| begins(p)).map(|p| p.len()).max().map(|len| (len, at)))
        .max_by_key(|(len, _)| *len).map_or(AREAS.len(), |(_, at)| at)
}

pub fn area(key: &str) -> &'static str { AREAS.get(place(key)).map_or(ELSE, |(name, _)| name) }

/// What a page asks for: the settings that answer words, else those of one area, else those changed here. Nothing asked is
/// no row at all, only the areas with their counts.
#[derive(Clone, Copy, Debug, Default)]
pub struct Look<'a> {
    pub words: &'a str,
    pub area: &'a str,
    pub changed: bool,
    /// One key whose row is wanted beside them.
    pub key: &'a str,
}

/// One setting as the look judges it: its key, whether it was changed here, and its catalog entry.
pub struct Row<'a> { pub key: &'a str, pub changed: bool, pub entry: Option<&'a Value> }

/// The rows the look asks for, in the order to show them.
pub fn pick(rows: &[Row<'_>], look: &Look<'_>) -> Vec<usize> {
    if !look.words.trim().is_empty() { return find(rows, look.words); }
    if look.area.is_empty() && !look.changed { return Vec::new(); }
    let mut all: Vec<usize> = (0..rows.len()).filter(|&i| (rows[i].changed || !look.changed) && (look.area.is_empty() || area(rows[i].key) == look.area)).collect();
    all.sort_by_key(|&i| place(rows[i].key));
    all
}

/// Every area that holds a setting, with how many it holds and how many of them were changed here.
pub fn areas(rows: &[Row<'_>]) -> Json {
    let mut counts = vec![(0, 0); AREAS.len() + 1];
    for row in rows {
        let at = &mut counts[place(row.key)];
        *at = (at.0 + 1, at.1 + usize::from(row.changed));
    }
    let names = AREAS.iter().map(|(name, _)| *name).chain([ELSE]);
    names.zip(counts).filter(|(_, (keys, _))| *keys > 0).map(|(name, (keys, changed))| json!({"name": name, "keys": keys, "changed": changed})).collect()
}

/// Words that are in every question and say nothing of what is asked for.
const EMPTY: &str = "a about again all allowed also an and any are as at be been before being by can change changes could did do does doing \
    done during each every fleet for from get gets had happen happens has have he her here him his how i if in into is it its just keep \
    keeps kept let long lot made make makes many may might more most much must need needs no not of off often on one only or other our out \
    over own s set sets setting settings shall she should so some stay stays such t than that the their them then there these they this \
    those through to too turn turns under until up us use used uses using very want wants was way we were what when where which while who \
    whose why will with without would yes yet you your";

/// Everyday words, each with ours, where what a setting says of itself holds only ours.
const OURS: &[(&str, &str)] = &[
    ("agent", "seat"), ("computer", "machine hub host node box"), ("conversation", "transcript"), ("cost", "money dollar spend price"),
    ("deleted", "trash cleanup removed"), ("fold", "autocompaction compaction compact"), ("full", "free"), ("helper", "subagent child"),
    ("install", "upgrade follow"), ("limit", "wall cap"), ("loud", "voice speech"), ("message", "notify notification"),
    ("money", "dollar spend cost"), ("phone", "push notify"), ("signed", "login session window"), ("speak", "voice speech"), ("version", "release"),
];

/// A word without its ending, so that "folded", "folds" and "folding" are one word.
fn stem(word: &str) -> &str {
    let mut w = word;
    if w.len() > 3 && w.ends_with('s') && !w.ends_with("ss") && !w.ends_with("us") { w = &w[..w.len() - 1]; }
    w = ["ing", "ion", "ed"].iter().find_map(|end| w.strip_suffix(end).filter(|rest| rest.len() > 2)).unwrap_or(w);
    if w.len() > 3 { w = w.strip_suffix("ie").or_else(|| w.strip_suffix(['e', 'y'])).unwrap_or(w); }
    let b = w.as_bytes();
    if b.len() > 3 && b[b.len() - 1].is_ascii() && b[b.len() - 1] == b[b.len() - 2] { w = &w[..w.len() - 1]; }
    w
}

fn words(text: &str) -> impl Iterator<Item = &str> { text.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()) }

/// The first sentence of what a setting says of itself.
pub fn first_sentence(doc: &str) -> &str {
    let end = doc.match_indices([' ', '\n']).map(|(at, _)| at).find(|&at| doc[..at].ends_with('.') && !["e.g.", "i.e.", "vs."].iter().any(|short| doc[..at].ends_with(short)));
    &doc[..end.unwrap_or(doc.len())]
}

/// The words a setting offers to choose from, and what each of them does.
fn choice_words(v: &Value, out: &mut String) {
    if let Some(text) = v.as_str() { out.push(' '); out.push_str(text); }
    for one in val::as_list(v).into_iter().flatten() { choice_words(one, out); }
    for (_, one) in val::as_map(v).into_iter().flatten().filter(|(field, _)| field != "code") { choice_words(one, out); }
}

/// What a word is worth by where it stands: in the key, up to the first pause, in the choices, further on.
const WORTH: [f64; 4] = [1.0, 0.9, 0.8, 0.4];

/// The settings that hold the asked words, the best first: by how many of them, the rare ones counting more, and where.
fn find(rows: &[Row<'_>], asked: &str) -> Vec<usize> {
    let asked = asked.to_lowercase();
    let parts: Vec<&str> = asked.split_whitespace().collect();
    let named = (0..rows.len()).filter(|&i| { let key = rows[i].key.to_lowercase(); parts.iter().all(|p| key.contains(p)) });
    // A key, or a part of one, as it is typed or linked.
    if parts.len() == 1 && parts[0].contains(['.', '_']) { return named.collect(); }
    // He is the owner in what the settings say.
    let said: Vec<&str> = words(&asked).map(|w| if w == "me" || w == "my" { "owner" } else { w }).collect();
    let mut ways: Vec<Vec<&str>> = Vec::new();
    for word in said.iter().filter(|w| !EMPTY.split_whitespace().any(|e| e == **w)).map(|w| stem(w)) {
        if ways.iter().any(|way| way[0] == word) { continue; }
        let ours = OURS.iter().filter(|(his, _)| stem(his) == word).flat_map(|(_, ours)| ours.split(' ').map(stem));
        ways.push(std::iter::once(word).chain(ours).collect());
    }
    let wanted: Vec<&str> = ways.concat();
    // For each setting, the best place of each wanted word, and a little more for a short first sentence and a number asked for.
    let (many, long) = (said.iter().any(|w| matches!(*w, "many" | "much")), said.iter().any(|w| matches!(*w, "long" | "often" | "when")));
    let mut held = vec![0_usize; wanted.len()];
    let seen: Vec<(Vec<f64>, f64)> = rows.iter().map(|row| {
        let field = |name: &str| row.entry.and_then(|e| e.get(name));
        let doc = field("doc").and_then(Value::as_str).unwrap_or_default().to_lowercase();
        let (key, mut choices) = (row.key.to_lowercase(), String::new());
        // What stands before its first pause says what a setting is; the rest tells more of it.
        let first = first_sentence(&doc);
        let first = &first[..[": ", "; "].iter().filter_map(|pause| first.find(pause)).min().unwrap_or(first.len())];
        for name in ["choices", "choice"] { if let Some(v) = field(name) { choice_words(v, &mut choices); } }
        let choices = choices.to_lowercase();
        let mut best = vec![0.0_f64; wanted.len()];
        for (text, worth) in [key.as_str(), first, &choices, &doc[first.len()..]].into_iter().zip(WORTH) {
            for word in words(text).map(stem) {
                for (at, want) in wanted.iter().enumerate() { if *want == word { best[at] = best[at].max(worth); } }
            }
        }
        for (at, worth) in best.iter().enumerate() { held[at] += usize::from(*worth > 0.0); }
        let key_says = |all: &[&str]| words(&key).any(|w| all.contains(&w));
        let hints = [
            many && field("type").and_then(Value::as_str).is_some_and(|t| t == "int" || t == "number"),
            many && key_says(&["max", "cap", "ceiling", "limit", "count"]),
            long && key_says(&["s", "min", "h", "days", "hours", "ttl", "after", "every", "age", "wait", "window"]),
        ];
        let short = 1.0 - words(first).count().min(60) as f64 / 60.0;
        (best, short + 0.8 * hints.iter().filter(|h| **h).count() as f64)
    }).collect();
    let rare: Vec<f64> = held.iter().map(|n| 0.5 + ((1.0 + rows.len() as f64) / (1.0 + *n as f64)).ln()).collect();
    let mut found: Vec<(f64, usize)> = seen.iter().enumerate().filter_map(|(i, (best, more))| {
        let mut at = 0;
        let score: f64 = ways.iter().map(|way| {
            // His own word is worth a little more than ours for it.
            let top = (at..at + way.len()).map(|n| best[n] * rare[n] * if n == at { 1.0 } else { 0.9 }).fold(0.0, f64::max);
            at += way.len();
            top
        }).sum();
        (score > 0.0).then_some((score + more, i))
    }).collect();
    found.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
    // The score cutoff applies to word answers only. Keep every key containing all the typed fragments.
    let least = found.first().map_or(0.0, |(score, _)| score / 2.0);
    let mut ranked = vec![false; rows.len()];
    let mut answers = Vec::new();
    for (score, i) in found {
        if score < least { break; }
        ranked[i] = true;
        answers.push(i);
    }
    answers.extend(named.filter(|&i| !ranked[i]));
    answers
}
