use crate::fire_stop_verb;
use fleetd_infra::{
    duty::{Call, CliAnswer, Duty, Refusal, WORDS_OP, Writes},
    fs::{HeldDirectory, exclusive_lock_is_held},
    pyjson::{self, PyJson as J},
};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Read};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

const USAGE: &str = "usage: fleet fire list [-h] [--state STATE] [--competency COMPETENCY] [--json]\n                       [--tree TREE]";
// argparse reports unknown child arguments at the parent, but missing or unexpected
// values for recognized flags at the child. Keep the pinned parent usage for that case.
const PARENT_USAGE: &str = "usage: fleet fire [-h]\n                  {list,show,why,stop,lift,stops,start,step,fork,rewind,successor,decisions,correct,event,follow,recover,cure-red,sdk-pin,inbox,inbox-row,cold-read} ...";
const FLAGS: [&str; 4] = ["--state", "--competency", "--json", "--tree"];

pub struct FireList {
    global: PathBuf,
}

impl FireList {
    pub fn new(global: &Path) -> Self {
        Self {
            global: global.to_owned(),
        }
    }
}

impl Duty for FireList {
    fn number(&self) -> u8 {
        14
    }
    fn ops(&self) -> &[&'static str] {
        &[]
    }
    fn verbs(&self) -> &[&'static str] {
        &["fire", "fire list"]
    }
    fn writes(&self, op: &str) -> Option<Writes> {
        (op == WORDS_OP).then_some(|_| false)
    }
    fn call(&self, call: &Call<'_>) -> Result<Value, Refusal> {
        if call.caller.is_none() {
            return Err(Refusal::new("authentication_required"));
        }
        let words = call.words();
        if call.op == WORDS_OP && words.first().is_some_and(|v| v == "fire") && words.get(1).is_none_or(|w| w != "list") {
            let args = &words[1..];
            return Ok(if args.first().is_some_and(|w| fire_stop_verb::WORDS.contains(&w.as_str())) || matches!(args, [flag] if flag == "--help" || flag == "-h") {
                fire_stop_verb::answer(&self.global, args, call.seat())
            } else {
                CliAnswer::refuse(2, "fleet fire: this front serves only fleet fire list, stops, stop and lift; nothing ran".into()).to_value()
            });
        }
        if call.op != WORDS_OP
            || !matches!(words.as_slice(), [verb, child, ..] if verb == "fire" && child == "list")
        {
            return Err(Refusal::new("unsupported_operation"));
        }
        Ok(match parse(&words[2..]) {
            Ok(opts) => list(&self.global, opts).unwrap_or_else(|_| {
                CliAnswer::refuse(
                    1,
                    "fleet fire list: mounted Fire state could not be read".into(),
                )
            }),
            Err(answer) => answer,
        }
        .to_value())
    }
}

struct Options<'a> {
    state: Option<&'a str>,
    competency: Option<&'a str>,
    tree: Option<&'a str>,
    json: bool,
}

fn negative_number(s: &str) -> bool {
    let Some(s) = s.strip_prefix('-') else {
        return false;
    };
    let (a, b) = s.split_once('.').unwrap_or((s, ""));
    a.bytes().all(|x| x.is_ascii_digit())
        && b.bytes().all(|x| x.is_ascii_digit())
        && if s.contains('.') {
            !b.is_empty()
        } else {
            !a.is_empty()
        }
}

fn parse(args: &[String]) -> Result<Options<'_>, CliAnswer> {
    let usage = |why| CliAnswer::refuse(2, format!("{USAGE}\nfleet fire list: error: {why}"));
    let mut opts = Options {
        state: None,
        competency: None,
        tree: None,
        json: false,
    };
    let mut args = args.iter().map(String::as_str).peekable();
    let mut extra = vec![];
    while let Some(word) = args.next() {
        if word == "--" {
            extra.push(word);
            extra.extend(args);
            break;
        }
        let (spelling, attached) = word
            .split_once('=')
            .map_or((word, None), |(a, b)| (a, Some(b)));
        if let Some(suffix) = word.strip_prefix("-h") {
            if let Some(value) = suffix.strip_prefix('=') {
                return Err(usage(format!(
                    "argument -h/--help: ignored explicit argument '{value}'"
                )));
            }
            return Err(help());
        }
        let mut hits = FLAGS.iter().copied().chain(["--help"]).filter(|flag| {
            spelling.starts_with("--") && spelling.len() > 2 && flag.starts_with(spelling)
        });
        let Some(flag) = hits.next() else {
            extra.push(word);
            continue;
        };
        if let Some(second) = hits.next() {
            return Err(usage(format!(
                "ambiguous option: {word} could match {flag}, {second}"
            )));
        }
        if matches!(flag, "--json" | "--help") {
            if let Some(value) = attached {
                let name = if flag == "--help" { "-h/--help" } else { flag };
                return Err(usage(format!(
                    "argument {name}: ignored explicit argument '{value}'"
                )));
            }
            if flag == "--help" {
                return Err(help());
            }
            opts.json = true;
            continue;
        }
        let value = attached
            .or_else(|| args.next_if(|x| !x.starts_with('-') || *x == "-" || negative_number(x)));
        let Some(value) = value else {
            return Err(usage(format!("argument {flag}: expected one argument")));
        };
        let value = (!value.is_empty()).then_some(value);
        match flag {
            "--state" => opts.state = value,
            "--competency" => opts.competency = value,
            _ => opts.tree = value,
        }
    }
    if extra.is_empty() {
        Ok(opts)
    } else {
        Err(CliAnswer::refuse(
            2,
            format!(
                "{PARENT_USAGE}\nfleet fire: error: unrecognized arguments: {}",
                extra.join(" ")
            ),
        ))
    }
}

fn help() -> CliAnswer {
    CliAnswer::out(0, format!("{USAGE}\n\noptions:\n  -h, --help            show this help message and exit\n  --state STATE\n  --competency COMPETENCY\n  --json\n  --tree TREE").lines().map(str::to_owned).collect())
}

// The daemon binds global; an argv value never becomes a path. Hold each
// directory fd as we walk a single component with O_NOFOLLOW, so replacing a
// checked directory with a link cannot escape the mount. Refuse linked files.
fn dir(path: &Path) -> io::Result<Option<HeldDirectory>> {
    let abs = std::path::absolute(path)?;
    let opened = match (abs.parent(), abs.file_name()) {
        (Some(parent), Some(name)) => std::fs::canonicalize(parent)
            .and_then(|real_parent| HeldDirectory::open(&real_parent))
            .and_then(|parent_dir| parent_dir.open_dir_child(name)),
        _ => std::fs::canonicalize(&abs).and_then(|real| HeldDirectory::open(&real)),
    };
    match opened {
        Ok(dir) => Ok(Some(dir)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn dir_child(parent: Option<&HeldDirectory>, name: &str) -> io::Result<Option<HeldDirectory>> {
    let Some(parent) = parent else {
        return Ok(None);
    };
    match parent.open_dir_child(OsStr::new(name)) {
        Ok(dir) => Ok(Some(dir)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn names(dir: Option<&HeldDirectory>) -> io::Result<Vec<String>> {
    let Some(dir) = dir else {
        return Ok(vec![]);
    };
    let mut names = Vec::new();
    for item in dir.read_dir()? {
        if let Ok(name) = item?.file_name().into_string() {
            names.push(name);
        }
    }
    names.sort_unstable();
    Ok(names)
}

fn regular(dir: &HeldDirectory, name: &str) -> io::Result<File> {
    let file = dir.open_read(OsStr::new(name))?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.nlink() != 1 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(file)
}

fn object(dir: &HeldDirectory, name: &str) -> Option<J> {
    let mut text = String::new();
    regular(dir, name).ok()?.read_to_string(&mut text).ok()?;
    pyjson::loads(&text).filter(|j| matches!(j, J::Object(_)))
}

fn str_at<'a>(j: &'a J, key: &str) -> Option<&'a str> {
    j.get(key).and_then(J::as_str)
}
fn text(j: &J, key: &str) -> String {
    j.get(key).map_or_else(|| "None".into(), py_str)
}
fn py_str(j: &J) -> String {
    match j {
        J::Str(s) => s.clone(),
        J::Null => "None".into(),
        J::Bool(b) => if *b { "True" } else { "False" }.into(),
        _ => pyjson::dumps(j),
    }
}
fn truth(j: &J) -> bool {
    match j {
        J::Null | J::Bool(false) => false,
        J::Str(s) => !s.is_empty(),
        J::Int(n) => n != "0",
        J::Float(n) => *n != 0.0,
        J::Array(a) => !a.is_empty(),
        J::Object(o) => !o.is_empty(),
        J::Bool(true) => true,
    }
}
fn nonempty<'a>(j: &'a J, key: &str) -> Option<&'a J> {
    j.get(key).filter(|v| truth(v))
}
fn array<'a>(j: &'a J, key: &str) -> &'a [J] {
    match j.get(key) {
        Some(J::Array(items)) => items,
        _ => &[],
    }
}
fn pairs(j: Option<&J>) -> &[(String, J)] {
    match j {
        Some(J::Object(pairs)) => pairs,
        _ => &[],
    }
}

fn record(dir: Option<&HeldDirectory>, id: &str) -> J {
    let Some(mut rec) = dir.and_then(|dir| object(dir, "record.json")) else {
        return J::obj([("id", J::str(id)), ("state", J::str("unreadable"))]);
    };
    if let J::Object(fields) = &mut rec {
        if !fields.iter().any(|(k, _)| k == "kids") {
            let mut given = BTreeMap::new();
            if let Some(pos) = fields.iter().position(|(k, _)| k == "given") {
                if let J::Object(g) = fields.remove(pos).1 {
                    given.extend(g);
                }
            }
            if let Some(pos) = fields.iter().position(|(k, _)| k == "children") {
                if let J::Array(children) = fields.remove(pos).1 {
                    for id in children
                        .into_iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                    {
                        given.entry(id).or_insert(J::Null);
                    }
                }
            }
            let kids = given
                .into_iter()
                .map(|(id, g)| {
                    let g = if truth(&g) {
                        g
                    } else {
                        J::obj([("tokens", J::int(0)), ("requests", J::int(0))])
                    };
                    (
                        id,
                        J::obj([("role", J::str("fork")), ("batch", J::Null), ("given", g)]),
                    )
                })
                .collect();
            fields.push(("kids".into(), J::Object(kids)));
        }
    }
    rec
}

fn held(dir: Option<&HeldDirectory>) -> Option<String> {
    let f = regular(dir?, "step.lock").ok()?;
    if !exclusive_lock_is_held(&f).ok()? {
        return None;
    }
    let mut bytes = Vec::new();
    f.take(200).read_to_end(&mut bytes).ok()?;
    let who = String::from_utf8_lossy(&bytes).trim().to_owned();
    Some(if who.is_empty() {
        "a process".into()
    } else {
        who
    })
}

fn alive(j: &J) -> bool {
    // Only a numeric pid may name the fixed procfs node; never read a process's contents.
    py_str(j)
        .parse::<u32>()
        .is_ok_and(|pid| Path::new("/proc").join(pid.to_string()).is_dir())
}

fn parent_chain<'a>(id: &'a str, parents: &BTreeMap<&'a str, &'a str>) -> BTreeSet<&'a str> {
    let mut under = BTreeSet::new();
    let mut walk = Some(id);
    while let Some(id) = walk {
        if !under.insert(id) {
            break;
        }
        walk = parents.get(id).copied();
    }
    under
}

fn rel(j: &J, k: &str, fallback: &str) -> String {
    nonempty(j, k).map_or_else(|| fallback.into(), py_str)
}
fn budget(j: &J, outer: &str, key: &str) -> String {
    j.get(outer)
        .and_then(|v| v.get(key))
        .map_or_else(|| "0".into(), py_str)
}

fn record_line(
    rec: &J,
    id: &str,
    stops: &[J],
    parents: &BTreeMap<&str, &str>,
    held: Option<&str>,
) -> String {
    if str_at(rec, "state") == Some("unreadable") {
        return format!("{id}  UNREADABLE record");
    }
    let mut line = format!(
        "{id}  {:<9} {:<11}{} evoked by {}; login {}:{}; {}; tokens {}/{} requests {}/{}",
        text(rec, "state"),
        text(rec, "competency"),
        nonempty(rec, "role").map_or_else(String::new, |v| format!(" ({})", py_str(v))),
        text(rec, "evoked_by"),
        text(rec, "host"),
        rel(rec, "login", "-"),
        text(rec, "model"),
        budget(rec, "spent", "tokens"),
        budget(rec, "budget", "tokens"),
        budget(rec, "spent", "requests"),
        budget(rec, "budget", "requests")
    );
    let joins: BTreeMap<_, _> = pairs(rec.get("joins"))
        .iter()
        .map(|(k, v)| (k, v))
        .collect();
    if !joins.is_empty() {
        let parts: Vec<_> = joins
            .into_iter()
            .map(|(b, j)| {
                let state = text(j, "state");
                let stands = if state == "joined" {
                    format!(" ({} stands)", rel(j, "stands", "none"))
                } else {
                    String::new()
                };
                format!("{b} {state}{stands}")
            })
            .collect();
        line += &format!("; joins {}", parts.join(", "));
    }
    let waits: Vec<_> = array(rec, "pending")
        .iter()
        .filter(|p| nonempty(p, "resolved").is_none())
        .map(|p| {
            let follower = nonempty(p, "follower_pid").map_or_else(String::new, |pid| {
                format!(
                    " (follower pid {} {})",
                    py_str(pid),
                    if alive(pid) { "alive" } else { "gone" }
                )
            });
            format!("{} {}{follower}", text(p, "kind"), text(p, "key"))
        })
        .collect();
    if !waits.is_empty() {
        line += &format!("; waits on {}", waits.join(", "));
    }
    if let Some(held) = held {
        line += &format!("; RUNNING in {held}");
    }
    if let Some(stop) = stops.iter().find(|s| match str_at(s, "scope") {
        Some("all") => true,
        Some("one") => str_at(s, "target") == Some(id),
        Some("tree") => {
            str_at(s, "target").is_some_and(|target| parent_chain(id, parents).contains(target))
        }
        _ => false,
    }) {
        line += &format!("; STOPPED by {}", text(stop, "id"));
    }
    line
}

/// Every stop in force under the fire home: an unreadable file as the stop on everything it is, and one whose file is
/// gone while the ledger holds it.
fn stops_under(fire: Option<&HeldDirectory>) -> io::Result<Vec<J>> {
    let stops_dir = dir_child(fire, "stops")?;
    let active = dir_child(stops_dir.as_ref(), "active")?;
    let mut stops = Vec::new();
    for name in names(active.as_ref())? {
        if let Some(id) = name.strip_suffix(".json") {
            stops.push(
                active
                    .as_ref()
                    .and_then(|a| object(a, &name))
                    .unwrap_or_else(|| {
                        J::obj([
                            ("id", J::str(id)),
                            ("scope", J::str("all")),
                            ("by", J::str("?")),
                            ("why", J::str("an unreadable stop file holds everything")),
                        ])
                    }),
            );
        }
    }
    let gone = match stops_dir.as_ref().map(|dir| regular(dir, "ledger.jsonl")) {
        Some(Ok(mut file)) => {
            let mut rows = Vec::new();
            file.read_to_end(&mut rows)?;
            fleetd_infra::fire_stops::standing(&rows)
        }
        Some(Err(e)) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => Vec::new(),
    };
    for stop in gone.into_iter().filter_map(|row| pyjson::loads(&Value::Object(row).to_string())) {
        if stops.iter().all(|s| str_at(s, "id") != str_at(&stop, "id")) {
            stops.push(stop);
        }
    }
    Ok(stops)
}

/// [`stops_under`] for `fleet fire stops`.
pub(crate) fn active_stops(global: &Path) -> io::Result<Vec<J>> {
    stops_under(dir_child(dir(global)?.as_ref(), "fire")?.as_ref())
}

/// The last ten stops that ended by themselves, a line each: why, and the work given up with it.
pub(crate) fn ended_lines(global: &Path) -> Vec<String> {
    let rows = || {
        let fire = dir_child(dir(global)?.as_ref(), "fire")?;
        let mut rows = Vec::new();
        if let Some(stops) = dir_child(fire.as_ref(), "stops")? {
            regular(&stops, "ledger.jsonl")?.read_to_end(&mut rows)?;
        }
        Ok::<_, io::Error>(rows)
    };
    let rows = rows().unwrap_or_default();
    let ended: Vec<String> = rows
        .split(|b| *b == b'\n')
        .filter_map(|line| serde_json::from_slice::<Value>(line).ok())
        .filter(|row| row["kind"] == "ended")
        .map(|row| {
            let text = |key: &str| row[key].as_str().unwrap_or("?").to_owned();
            let dead: Vec<&str> = row["dead"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
            let dead = if dead.is_empty() { String::new() } else { format!(" (given up: {})", dead.join(", ")) };
            format!("{}  ended by itself at {}: {}{dead}", text("id"), text("at"), text("why"))
        })
        .collect();
    ended[ended.len().saturating_sub(10)..].to_vec()
}

pub(crate) fn stop_line(s: &J) -> String {
    format!(
        "{}  {} {}  by {} at {}: {}",
        text(s, "id"),
        text(s, "scope"),
        rel(s, "target", ""),
        text(s, "by"),
        rel(s, "at", "?"),
        rel(s, "why", "")
    )
}

fn list(global: &Path, opts: Options<'_>) -> io::Result<CliAnswer> {
    let global_fd = dir(global)?;
    let fire = dir_child(global_fd.as_ref(), "fire")?;
    let traj = dir_child(fire.as_ref(), "traj")?;
    let mut records = Vec::new();
    let mut holders = BTreeMap::new();
    let mut processes = Vec::new();
    for name in names(traj.as_ref())? {
        let dir = if name.starts_with('.') {
            None
        } else {
            dir_child(traj.as_ref(), &name).ok().flatten()
        };
        let rec = record(dir.as_ref(), &name);
        if !opts.json {
            let id = str_at(&rec, "id").unwrap_or(&name);
            if let Some(owner) = held(dir.as_ref()) {
                processes.push(format!("  process  step of {id}: {owner}"));
                holders.insert(id.to_owned(), owner);
            }
            for p in array(&rec, "pending") {
                if let Some(pid) = nonempty(p, "follower_pid").filter(|pid| alive(pid)) {
                    let (key, kind) = (text(p, "key"), text(p, "kind"));
                    let who = if kind == "child" {
                        format!("stepper of {key}, started by {id}")
                    } else {
                        format!("follower of {id} for {kind} {key}")
                    };
                    processes.push(format!("  process  {who}: pid {}", py_str(pid)));
                }
            }
        }
        records.push(rec);
    }
    let parents: BTreeMap<_, _> = records
        .iter()
        .filter_map(|r| Some((str_at(r, "id")?, str_at(r, "parent")?)))
        .collect();
    let selected: Vec<_> = records
        .iter()
        .filter(|r| {
            opts.state.is_none_or(|s| str_at(r, "state") == Some(s))
                && opts
                    .competency
                    .is_none_or(|s| str_at(r, "competency") == Some(s))
                && opts.tree.is_none_or(|root| {
                    str_at(r, "id").is_some_and(|id| parent_chain(id, &parents).contains(root))
                })
        })
        .collect();
    if opts.json {
        return Ok(CliAnswer::out(
            0,
            pyjson::dumps_indented(&J::Array(selected.into_iter().cloned().collect()), 1)
                .lines()
                .map(str::to_owned)
                .collect(),
        ));
    }
    let stops = stops_under(fire.as_ref())?;
    let live = selected
        .iter()
        .filter(|r| !matches!(str_at(r, "state"), Some("done" | "failed" | "declined")))
        .count();
    let mut out = vec![format!(
        "fire home {}: {} trajectories, {live} not finished; {} processes running for them",
        global.join("fire").display(),
        selected.len(),
        processes.len()
    )];
    out.extend(processes);
    for s in &stops {
        out.push(format!(
            "  stop     {}  {} {} by {}: {}",
            text(s, "id"),
            text(s, "scope"),
            rel(s, "target", ""),
            text(s, "by"),
            rel(s, "why", "")
        ));
    }
    let selected: BTreeMap<_, _> = selected
        .into_iter()
        .filter_map(|r| Some((str_at(r, "id")?, r)))
        .collect();
    let parents: BTreeMap<_, _> = parents
        .into_iter()
        .filter(|(id, _)| selected.contains_key(id))
        .collect();
    let mut children = BTreeMap::<Option<&str>, Vec<&str>>::new();
    for (id, parent) in selected.keys().map(|id| {
        (
            *id,
            parents
                .get(id)
                .copied()
                .filter(|p| selected.contains_key(p)),
        )
    }) {
        children.entry(parent).or_default().push(id);
    }
    let mut stack: Vec<_> = children
        .get(&None)
        .into_iter()
        .flatten()
        .rev()
        .map(|id| (*id, 0))
        .collect();
    if stack.is_empty() {
        out.push(String::new());
    }
    while let Some((id, depth)) = stack.pop() {
        out.push(format!(
            "{}{}",
            "  ".repeat(depth),
            record_line(
                selected[id],
                id,
                &stops,
                &parents,
                holders.get(id).map(String::as_str)
            )
        ));
        stack.extend(
            children
                .get(&Some(id))
                .into_iter()
                .flatten()
                .rev()
                .map(|id| (*id, depth + 1)),
        );
    }
    Ok(CliAnswer::out(0, out))
}
