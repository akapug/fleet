//! Exact port of Gen3's `cli.run` write/read classifier (`rust/crates/fleetd-seats/src/writes.rs`).
//!
//! Order is branch-for-branch identical to Gen3:
//! - `proxywatch addr` is checked BEFORE the generic `--dry-run` gate (`--restart` takes the next
//!   word literally; `--restart` with no value or an unknown flag is a parse error -> `false`).
//! - Generic gate: empty, `--help`/`-h` before `--`, or `--dry-run` anywhere -> `false`.
//! - `vitals collect` writes iff `!words.contains("--dry")` (bare `vitals` and `vitals record` are `false`).
//! - `WRITES` + `APPLIED` table (2-word prefix before 1-word prefix):
//!   - `incidents dark` and `upstream-watch` are in `WRITES` (not `APPLIED`).
//!   - `gc` and `memory gc` are in both `WRITES` and `APPLIED` (writes iff `--apply` is present).
//!   - `doctor`, `seat doctor`, `session doctor`, `store doctor`, `prune`, `tmp-quota`, `incidents`
//!     (without `dark`) are NOT in `WRITES` -> `false`.

use serde_json::{Map, Value};

const HELP: [&str; 2] = ["--help", "-h"];

pub use fleetd_infra::argv::asks_help;

#[derive(Debug, Clone, PartialEq, Eq)]
enum FlagVal {
    Switch,
    Value(String),
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct Seen {
    pairs: Vec<(String, FlagVal)>,
}

impl Seen {
    fn get(&self, key: &str) -> Option<&FlagVal> {
        self.pairs
            .iter()
            .find(|(k, _)| k.as_str() == key)
            .map(|(_, v)| v)
    }

    fn contains(&self, key: &str) -> bool {
        self.get(key).is_some()
    }

    fn insert(&mut self, key: &str, val: FlagVal) {
        if let Some(slot) = self.pairs.iter_mut().find(|(k, _)| k.as_str() == key) {
            slot.1 = val;
        } else {
            self.pairs.push((key.to_string(), val));
        }
    }
}

/// `proxyaddr._parse`: `--restart` takes the next word literally (even a `--flag`, last wins);
/// `--json` and `--configs` are switches; any other `-` word is an error; the rest are positionals.
fn proxyaddr_parse(args: &[String]) -> (Vec<String>, Seen, Option<String>) {
    let mut out = Vec::new();
    let mut seen = Seen::default();
    let mut at = 0;
    while at < args.len() {
        let word = &args[at];
        if word == "--restart" {
            if at + 1 >= args.len() {
                return (
                    Vec::new(),
                    Seen::default(),
                    Some("--restart wants one seat".to_string()),
                );
            }
            seen.insert("--restart", FlagVal::Value(args[at + 1].clone()));
            at += 2;
        } else if word == "--json" || word == "--configs" {
            seen.insert(word, FlagVal::Switch);
            at += 1;
        } else if word.starts_with('-') {
            return (
                Vec::new(),
                Seen::default(),
                Some(format!("unknown flag {word}")),
            );
        } else {
            out.push(word.clone());
            at += 1;
        }
    }
    (out, seen, None)
}

fn verbs_parse(
    args: &[String],
    valued: &[&str],
    flag_names: &[&str],
) -> Result<(Vec<String>, Seen), ()> {
    let mut out = Vec::new();
    let mut seen = Seen::default();
    let mut i = 0;
    while i < args.len() {
        let word = &args[i];
        if HELP.contains(&word.as_str()) {
            return Err(());
        }
        if valued.contains(&word.as_str()) {
            if i + 1 >= args.len() || seen.contains(word) {
                return Err(());
            }
            seen.insert(word, FlagVal::Value(args[i + 1].clone()));
            i += 2;
        } else if flag_names.contains(&word.as_str()) {
            seen.insert(word, FlagVal::Switch);
            i += 1;
        } else if word.starts_with("--") {
            return Err(());
        } else {
            out.push(word.clone());
            i += 1;
        }
    }
    Ok((out, seen))
}

const EXPERTS_WRITES: [&str; 4] = ["--register", "--refresh", "--retire", "--drift-apply"];

/// Gen3 `ops.WRITES`: every `cli.run` verb tuple that writes.
const WRITES: &[&[&str]] = &[
    &["seat", "add"], &["seat", "set"], &["seat", "rehome"], &["seat", "rest"], &["seat", "archive"],
    &["seat", "freeze"], &["seat", "thaw"], &["seat", "up"], &["seat", "down"], &["seat", "launch"],
    &["seat", "supervise"], &["seat", "rebind"], &["seat", "succeed"], &["seat", "stop"], &["seat", "spawn"],
    &["seat", "resume"], &["seat", "relaunch"], &["seat", "recut"], &["seat", "molt"],
    &["seat", "helper"], &["seat", "role"], &["seat", "rename"], &["seat", "grant"], &["seat", "park"],
    &["seat", "unpark"], &["seat", "silent-drop"], &["seat", "model"], &["seat", "face"], &["harness", "stop"],
    &["handoff", "write"], &["handoff", "recover"], &["now", "capture"], &["now", "carry"],
    &["session", "ask"], &["note", "set"], &["note", "retire"], &["note", "restore"], &["note", "rm"],
    &["store", "backup"], &["projects", "move"], &["projects", "state"], &["projects", "residency"],
    &["projects", "credhome"], &["projects", "add"], &["projects", "forget"], &["projects", "restore"],
    &["projects", "repoint"], &["projects", "publish"], &["pieces", "uninstall"], &["pieces", "restore"],
    &["slice-limits"], &["reflex", "add"], &["reflex", "retire"], &["inject"], &["configs", "edit"],
    &["configs", "restore"], &["notify", "push"],
    &["lanes", "set"], &["capacity", "set"], &["capacity", "probe"], &["friction", "autopilot"],
    &["friction", "record"], &["gc"], &["memory", "gc"], &["chat", "retire-rooms"], &["reboot"], &["shared-ff"],
    &["secrets", "put"], &["secrets", "bind"], &["secrets", "unbind"], &["secrets", "rotate"],
    &["secrets", "remove"], &["secrets", "admin-grant"], &["accounts", "set"], &["accounts", "rm"],
    &["accounts", "seed"], &["accounts", "store"], &["incidents", "dark"], &["index", "cap"],
    &["precompute", "refresh"], &["stale", "sweep"], &["offpeak"], &["score", "refresh"],
    &["throughput", "expect"], &["task", "mirror"], &["autoswitch"], &["burn", "certify"],
    &["upstream-watch"], &["heal", "judge"], &["landlease", "pass"], &["landlease", "release"],
];

/// Gen3 `ops.APPLIED`: WRITES verbs that only preview until `--apply` is passed.
const APPLIED: &[&[&str]] = &[
    &["seat", "supervise"], &["seat", "rebind"], &["seat", "succeed"], &["seat", "role"], &["seat", "rename"],
    &["accounts", "seed"], &["accounts", "store"], &["projects", "move"], &["projects", "state"],
    &["projects", "residency"], &["projects", "credhome"], &["projects", "add"], &["projects", "forget"],
    &["projects", "restore"], &["projects", "repoint"], &["pieces", "uninstall"], &["pieces", "restore"],
    &["slice-limits"], &["gc"], &["memory", "gc"], &["chat", "retire-rooms"], &["reboot"],
    &["shared-ff"], &["offpeak"], &["task", "mirror"],
];

fn words_start_with(words: &[String], prefix: &[&str]) -> bool {
    words.len() >= prefix.len()
        && words[..prefix.len()]
            .iter()
            .zip(prefix.iter())
            .all(|(w, p)| w == p)
}

fn head2(words: &[String], a: &str, b: &str) -> bool {
    words.len() >= 2 && words[0] == a && words[1] == b
}

fn head1(words: &[String], a: &str) -> bool {
    !words.is_empty() && words[0] == a
}

/// Exact Gen3 `writes(words)` classifier.
pub fn writes(words: &[String]) -> bool {
    // `proxywatch addr` is checked BEFORE the generic `--dry-run` gate.
    if head2(words, "proxywatch", "addr") {
        if asks_help(&words[2..]) {
            return false;
        }
        let (positional, flags, error) = proxyaddr_parse(&words[2..]);
        return error.is_none() && positional.is_empty() && flags.contains("--restart");
    }
    if head2(words, "proxywatch", "vendor-reset") {
        return words
            .get(2)
            .map(|w| w == "set" || w == "clear")
            .unwrap_or(false);
    }
    if head1(words, "proxywatch") {
        let tail = &words[1..];
        return ["--post", "--force", "--dark-only"]
            .iter()
            .any(|f| tail.iter().any(|w| w == f))
            && !asks_help(tail);
    }
    if head1(words, "beacons") {
        let tail = &words[1..];
        return tail.iter().any(|w| w == "--post") && !asks_help(tail);
    }
    if head1(words, "reboot") {
        let Ok((positional, flags)) = verbs_parse(&words[1..], &["--because"], &["--apply"]) else {
            return false;
        };
        return positional.is_empty() && flags.contains("--apply");
    }

    // Generic gate: empty, help word before `--`, or `--dry-run` anywhere reads.
    if words.is_empty() || asks_help(words) || words.iter().any(|w| w == "--dry-run") {
        return false;
    }

    if head2(words, "seat", "launch") {
        let before = match words.iter().position(|w| w == "--") {
            Some(at) => &words[..at],
            None => words,
        };
        return !before.iter().any(|w| w == "--print");
    }
    if head1(words, "ship") {
        return words_start_with(words, &["ship", "mode", "set"]);
    }
    if (head2(words, "seat", "up") || head2(words, "seat", "down"))
        && words.iter().any(|w| w == "--print")
    {
        return false;
    }
    if head2(words, "vitals", "collect") {
        return !words.iter().any(|w| w == "--dry");
    }
    if head2(words, "superfan", "run") {
        return !words.iter().any(|w| w == "--dry-run");
    }
    if head2(words, "superfan", "outcome") {
        return true;
    }
    if head2(words, "seat", "model") {
        return words[2..].iter().filter(|w| !w.starts_with('-')).count() >= 2;
    }
    if head2(words, "seat", "mood") {
        return words.len() > 2 && (words[2] == "set" || words[2] == "kudos");
    }
    if head2(words, "accounts", "short") {
        return words.len() > 2 && ["add", "alias", "bind"].contains(&words[2].as_str());
    }
    if head2(words, "capacity", "probe") && words.iter().any(|w| w == "--dry") {
        return false;
    }
    if head2(words, "capacity", "stated") {
        return words
            .get(2)
            .map(|w| w == "add" || w == "paste")
            .unwrap_or(false);
    }
    if head1(words, "actuators") {
        let args: Vec<&String> = words[1..].iter().filter(|w| *w != "--json").collect();
        return !args.is_empty() && ["ack", "adjudicate", "approve"].contains(&args[0].as_str());
    }
    if head1(words, "undo") {
        return true;
    }
    if head1(words, "toggle") {
        let args: Vec<&String> = words[1..].iter().filter(|w| *w != "--json").collect();
        return args.len() == 2 && (args[1] == "on" || args[1] == "off");
    }
    if head2(words, "seat", "toggle") {
        let args: Vec<&String> = words[2..].iter().filter(|w| *w != "--json").collect();
        return args.len() == 2 && (args[1] == "on" || args[1] == "off");
    }
    if head2(words, "session", "experts") {
        return words.iter().any(|w| EXPERTS_WRITES.contains(&w.as_str()));
    }
    if head2(words, "handoff", "check") && words.iter().any(|w| w == "--hook-json") {
        return true;
    }

    // WRITES table, longest prefix first: a 2-word verb wins over its 1-word head.
    for n in [2usize, 1] {
        if words.len() >= n {
            let prefix: Vec<&str> = words[..n].iter().map(String::as_str).collect();
            if WRITES.iter().any(|t| t.len() == n && t[..] == prefix[..]) {
                let applied = APPLIED.iter().any(|t| t.len() == n && t[..] == prefix[..]);
                return !applied || words.iter().any(|w| w == "--apply");
            }
        }
    }
    false
}

/// Convenience wrapper for `&[&str]` slices.
pub fn writes_slice(words: &[&str]) -> bool {
    let owned: Vec<String> = words.iter().map(|s| (*s).to_string()).collect();
    writes(&owned)
}

/// Classifier for `Duty::writes` (`cli.run` JSON request map).
pub fn writes_request(request: &Map<String, Value>) -> bool {
    let words = fleetd_infra::duty::words(request).unwrap_or_default();
    writes(&words)
}
