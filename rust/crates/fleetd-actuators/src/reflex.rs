
use crate::atomic_write;
use fleetd_infra::argv::asks_help;
use fleetd_infra::duty::{Call, CliAnswer, Duty, Refusal, Writes, WORDS_OP};
use fleetd_infra::fs::read_regular;
use fleetd_infra::regex::python as compile_python_regex;
use fleetd_infra::time::{strict_ts_epoch, UtcTimestamp};
use serde_json::{json, Map, Value};
use std::collections::{hash_map::Entry, BTreeSet, HashMap};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::UNIX_EPOCH;

type SettingReader = Arc<dyn Fn(&str) -> Option<Value> + Send + Sync>;

const USAGE: &str = "usage: fleet reflex list [--all] | add <id> | <steer> [--signal prompt|act] [--pattern RE] \
[--verb \"<fleet verb> [--flag]\"] [--project P] | retire <id> | smoke [--session S] [--project P] \
| audit [--all] [--project P] | tune [--dry] [--history N]";

const ADD_USAGE: &str = "usage: fleet reflex add <id> | <steer> [--signal prompt|act] [--pattern RE] \
[--verb \"<fleet verb> [--flag]\"] [--project P]";

const CUT_WHY: &str = "cut 11-07: no call in the 14 days measured";

const ADD_CUT_FLAGS: &[&str] = &[
    "--marker",
    "--counter",
    "--threshold",
    "--escalate",
    "--window",
    "--observation",
    "--route",
    "--latch",
];
const ADD_SIGNALS: &[&str] = &["prompt", "act"];
const ADD_FLAGS: &[&str] = &["--signal", "--pattern", "--verb", "--project"];
const TUNE_CUT: &[&str] = &["--json", "--apply", "--revert", "--install-timer"];
const PROGRAMS: &[&str] = &["fleet", "fab", "arc", "legacy-cli", "meld"];
const CLI_NAMES: &[&str] = &["fab", "fleet"];
const OBSERVATIONS: &[&str] = &["zero-result", "silenced-error", "mechanism-claim-unbound"];
const SPAWN_SIGNAL: &str = "nested-spawn";
const STEER_CAP: usize = 280;
const REFUSAL_STREAK_THRESHOLD: i64 = 5;
const UNCHANGED_TAIL: &str = "nothing was written and nobody was told";

const COUNTER_SIGNALS: &[(&str, Option<&str>, i64, i64)] = &[
    ("counter", None, 0, 0),
    ("stalled", Some("stalled-turns"), 6, 0),
    ("thrash", Some("loop-streak"), 3, 0),
    ("drift", Some("dirty-streak"), 8, 0),
    ("stuck", Some("stuck-streak"), 3, 3),
    ("refused", Some("refusal-streak"), REFUSAL_STREAK_THRESHOLD, 0),
];

/// Duty 14's served `fleet reflex` door (`cli.run`).
pub struct Reflex {
    global: PathBuf,
    setting: Option<SettingReader>,
    shipped_fleet: OnceLock<fleetd_store::settings::catalog::Catalog>,
}

impl Reflex {
    pub fn new(global: &Path) -> Self {
        Self {
            global: global.to_owned(),
            setting: None,
            shipped_fleet: OnceLock::new(),
        }
    }

    pub fn with_setting(mut self, reader: SettingReader) -> Self {
        self.setting = Some(reader);
        self
    }
}

fn words_write(request: &Map<String, Value>) -> bool {
    let Some(words) = fleetd_infra::duty::words(request) else {
        return false;
    };
    if words.first().map(String::as_str) != Some("reflex") {
        return false;
    }
    let tail: Vec<&str> = words[1..].iter().map(String::as_str).collect();
    if asks_help(&tail) {
        return false;
    }
    matches!(tail.first().copied(), Some("add" | "retire"))
}

impl Duty for Reflex {
    fn number(&self) -> u8 {
        14
    }
    fn ops(&self) -> &[&'static str] {
        &[]
    }
    fn verbs(&self) -> &[&'static str] {
        &["reflex"]
    }
    fn writes(&self, op: &str) -> Option<Writes> {
        (op == WORDS_OP).then_some(words_write as Writes)
    }
    fn call(&self, call: &Call<'_>) -> Result<Value, Refusal> {
        if call.caller.is_none() {
            return Err(Refusal::new("authentication_required"));
        }
        let words = call.words();
        if call.op != WORDS_OP || words.first().map(String::as_str) != Some("reflex") {
            return Err(Refusal::new("unsupported_operation"));
        }
        let args: Vec<&str> = words[1..].iter().map(String::as_str).collect();
        let now = UtcTimestamp::now().unwrap_or_else(|| UtcTimestamp::from_unix_parts(0, 0).unwrap());
        let setting = |key: &str| -> Option<Value> {
            if let Some(reader) = &self.setting {
                reader(key)
            } else {
                self.shipped_fleet
                    .get_or_init(fleetd_store::settings::catalog::Catalog::shipped_fleet)
                    .default_of(key)
                    .map(fleetd_store::settings::val::to_serde)
            }
        };
        let answer = serve(&self.global, &args, &setting, now);
        Ok(answer.to_value())
    }
}

struct ReflexAnswer {
    cli: CliAnswer,
    unchanged: Option<String>,
}

impl ReflexAnswer {
    fn out(rc: i32, lines: Vec<String>) -> Self {
        Self { cli: CliAnswer::out(rc, lines), unchanged: None }
    }

    fn refuse(rc: i32, note: String) -> Self {
        let notes = note.split('\n').map(str::to_owned).collect();
        Self { cli: CliAnswer { lines: Vec::new(), notes, rc }, unchanged: None }
    }

    fn unchanged(subject: &str, state: &str) -> Self {
        let line = format!("{subject}: already {state}: {UNCHANGED_TAIL}");
        Self { cli: CliAnswer::out(0, vec![line.clone()]), unchanged: Some(line) }
    }

    fn to_value(&self) -> Value {
        match &self.unchanged {
            Some(line) => json!({
                "lines": self.cli.lines,
                "notes": self.cli.notes,
                "rc": self.cli.rc,
                "unchanged": line,
            }),
            None => self.cli.to_value(),
        }
    }
}

#[derive(Clone, Debug)]
struct ReflexEntry {
    id: String,
    steer: String,
    signal: String,
    pattern: String,
    marker: String,
    counter: String,
    threshold: String,
    latch: String,
    escalate: String,
    window: String,
    observation: String,
    status: String,
    stated_ts: String,
    notes: String,
    source: String,
    project: String,
    arrival: String,
    route: String,
    path: PathBuf,
}

impl Default for ReflexEntry {
    fn default() -> Self {
        Self {
            id: String::new(),
            steer: String::new(),
            signal: "prompt".to_owned(),
            pattern: String::new(),
            marker: String::new(),
            counter: String::new(),
            threshold: String::new(),
            latch: String::new(),
            escalate: String::new(),
            window: String::new(),
            observation: String::new(),
            status: "live".to_owned(),
            stated_ts: String::new(),
            notes: String::new(),
            source: String::new(),
            project: String::new(),
            arrival: String::new(),
            route: String::new(),
            path: PathBuf::new(),
        }
    }
}

fn serve(global: &Path, args: &[&str], setting: &dyn Fn(&str) -> Option<Value>, now: UtcTimestamp) -> ReflexAnswer {
    if asks_help(args) {
        let usage = if args.first().copied() == Some("add") { ADD_USAGE } else { USAGE };
        return ReflexAnswer::out(0, vec![usage.to_owned()]);
    }
    let (sub, rest): (&str, &[&str]) = match args.first().copied() {
        Some(word) => (word, &args[1..]),
        None => ("list", &[]),
    };
    if sub == "rescope" {
        return ReflexAnswer::refuse(
            2,
            format!("fleet reflex rescope is {CUT_WHY}; a reflex records its project at `add --project P`"),
        );
    }
    match sub {
        "list" => cmd_list(global, rest),
        "add" => cmd_add(global, rest, now),
        "retire" => cmd_retire(global, rest),
        "smoke" => cmd_smoke(global, rest, now),
        "audit" => cmd_audit(global, rest, now),
        "tune" => cmd_tune(global, rest, setting),
        other => ReflexAnswer::refuse(2, format!("fleet reflex: unknown subcommand '{other}'")),
    }
}


fn pk_slug(s: &str) -> String {
    let mapped: String = s
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '-' })
        .collect();
    let trimmed = mapped.trim_matches('-').to_ascii_lowercase();
    let capped: String = trimmed.chars().take(60).collect();
    if capped.is_empty() { "default".to_owned() } else { capped }
}

fn collapse_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn chars_take(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

fn cut_marked(text: &str, keep: usize) -> String {
    let total = text.chars().count();
    if total <= keep {
        return text.to_owned();
    }
    let head: String = text.chars().take(keep).collect();
    format!("{head} \u{2026} [cut: {keep} of {total} chars]")
}

fn safe_component(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains('\0')
}

fn flag_value<'a>(args: &[&'a str], flag: &str) -> Option<&'a str> {
    args.iter().position(|a| *a == flag).and_then(|i| args.get(i + 1).copied())
}

fn unknown_arg(verb: &str, args: &[&str], flags: &[&str], valued: &[&str], allow_positional: bool) -> Option<String> {
    let body = USAGE.strip_prefix("usage: ").unwrap_or(USAGE);
    let mut i = 0;
    while i < args.len() {
        let a = args[i];
        if valued.contains(&a) {
            i += 2;
            continue;
        }
        let bad_flag = a.starts_with('-') && !flags.contains(&a);
        let bad_pos = !a.starts_with('-') && !allow_positional;
        if bad_flag || bad_pos {
            return Some(format!("fleet reflex {verb}: unknown arg '{a}' ({body})"));
        }
        i += 1;
    }
    None
}

fn csv_tokens(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    for tok in raw.split(',').map(str::trim).filter(|t| !t.is_empty()) {
        if !out.iter().any(|existing: &String| existing == tok) {
            out.push(tok.to_owned());
        }
    }
    out
}

fn signals(e: &ReflexEntry) -> Vec<String> {
    let out = csv_tokens(&e.signal);
    if out.is_empty() { vec!["prompt".to_owned()] } else { out }
}

fn observations(e: &ReflexEntry) -> Vec<String> {
    csv_tokens(&e.observation)
}

fn truthy_field(v: &str) -> bool {
    matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on")
}

fn parse_int(v: &str, default: i64) -> i64 {
    v.trim().parse::<i64>().unwrap_or(default)
}

fn is_word(s: &str) -> bool {
    let bytes = s.as_bytes();
    matches!(bytes.first(), Some(b'a'..=b'z'))
        && bytes[1..].iter().all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-'))
}

fn is_act_route(s: &str) -> bool {
    let Some(rest) = s.strip_prefix("act.") else { return false };
    let bytes = rest.as_bytes();
    matches!(bytes.first(), Some(b'a'..=b'z' | b'0'..=b'9'))
        && bytes[1..].iter().all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'.' | b'-'))
}

fn normalize_route(raw: &str) -> Option<String> {
    let r = raw.trim().to_ascii_lowercase();
    if !is_act_route(&r) {
        return None;
    }
    let parts: Vec<&str> = r.splitn(4, '.').collect();
    if parts.len() >= 3 && parts[0] == "act" && CLI_NAMES.contains(&parts[1]) && is_word(parts[2]) {
        return Some(format!("act.fleet.{}", parts[2..].join(".")));
    }
    Some(r)
}

fn act_routes(e: &ReflexEntry) -> BTreeSet<String> {
    e.route.split(',').filter_map(normalize_route).collect()
}

fn counter_spec(e: &ReflexEntry) -> Option<(String, i64, i64)> {
    let sigs = signals(e);
    let (sig, dcn, dth, desc) = sigs.iter().find_map(|s| {
        COUNTER_SIGNALS.iter().find(|(k, _, _, _)| *k == s.as_str()).copied()
    })?;
    let cn = if sig == "counter" {
        e.counter.trim().to_owned()
    } else {
        dcn.unwrap_or_default().to_owned()
    };
    let th = parse_int(&e.threshold, dth);
    let esc = parse_int(&e.escalate, desc);
    if cn.is_empty() || th <= 0 {
        return None;
    }
    Some((cn, th, esc))
}

fn sig_desc(e: &ReflexEntry) -> String {
    let sig = if e.signal.is_empty() { "prompt" } else { e.signal.as_str() };
    if let Some((cn, th, esc)) = counter_spec(e) {
        let mut s = format!("{cn}>={th}");
        if esc != 0 {
            let _ = write!(s, " esc{esc}");
        }
        if truthy_field(&e.latch) {
            s.push_str(" latch");
        }
        return format!("{sig}:{s}");
    }
    let mut fields: Vec<String> = Vec::new();
    for val in [&e.pattern, &e.marker, &e.observation] {
        if !val.is_empty() {
            fields.push(val.clone());
        }
    }
    let routes = act_routes(e);
    if !routes.is_empty() {
        fields.push(routes.into_iter().collect::<Vec<_>>().join(","));
    }
    if fields.is_empty() {
        sig.to_owned()
    } else {
        format!("{sig}:{}", fields.join(";"))
    }
}

fn entry_project(e: &ReflexEntry) -> &str {
    let own = e.project.trim();
    if own.is_empty() { "*" } else { own }
}

fn scope_label(e: &ReflexEntry) -> String {
    let own = e.project.trim();
    if own.is_empty() { "* (derived)".to_owned() } else { own.to_owned() }
}

fn injects_into(e: &ReflexEntry, project: Option<&str>, seat: bool) -> bool {
    let owner = entry_project(e);
    match project.filter(|p| !p.is_empty()) {
        None => !seat || owner == "*",
        Some(proj) => owner == "*" || owner == proj,
    }
}

fn rendered_width(e: &ReflexEntry) -> usize {
    "REFLEX: ".len() + e.steer.len()
}

fn reflex_dirs(global: &Path, project: Option<&str>, every: bool) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(proj) = project.filter(|p| !p.is_empty()) {
        let fleet_home = global.parent().unwrap_or(global);
        let dir = fleet_home.join(proj).join("reflexes");
        if every || dir.is_dir() {
            out.push(dir);
        }
    }
    out.push(global.join("reflexes"));
    out
}

fn reflex_path(global: &Path, rid: &str, project: Option<&str>) -> PathBuf {
    let base = reflex_dirs(global, project, true)
        .into_iter()
        .next()
        .unwrap_or_else(|| global.join("reflexes"));
    base.join(format!("reflex-{}.md", pk_slug(rid)))
}

fn parse_frontmatter(raw: &str) -> ReflexEntry {
    let mut e = ReflexEntry::default();
    let mut in_fm = false;
    for line in raw.lines() {
        if line.trim() == "---" {
            if in_fm {
                break;
            }
            in_fm = true;
            continue;
        }
        if !in_fm {
            continue;
        }
        let trimmed = line.trim_start();
        let Some((k, rest)) = trimmed.split_once(':') else {
            continue;
        };
        let bytes = k.as_bytes();
        let valid_key = matches!(bytes.first(), Some(b'A'..=b'Z' | b'a'..=b'z' | b'_'))
            && bytes[1..].iter().all(|b| b.is_ascii_alphanumeric() || *b == b'_');
        if !valid_key {
            continue;
        }
        let val = rest.trim().trim_matches('"').to_owned();
        match k.to_ascii_lowercase().as_str() {
            "id" => e.id = val,
            "steer" => e.steer = val,
            "signal" => e.signal = val,
            "pattern" => e.pattern = val,
            "marker" => e.marker = val,
            "counter" => e.counter = val,
            "threshold" => e.threshold = val,
            "latch" => e.latch = val,
            "escalate" => e.escalate = val,
            "window" => e.window = val,
            "observation" => e.observation = val,
            "status" => e.status = val,
            "stated_ts" => e.stated_ts = val,
            "notes" => e.notes = val,
            "source" => e.source = val,
            "project" => e.project = val,
            "arrival" => e.arrival = val,
            "route" => e.route = val,
            _ => {}
        }
    }
    e
}

fn load_all(global: &Path, project: Option<&str>, include_retired: bool, seat: bool) -> Vec<ReflexEntry> {
    let mut entries: Vec<ReflexEntry> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    for dir in reflex_dirs(global, project, false).into_iter().rev() {
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        let mut names: Vec<String> = rd
            .filter_map(Result::ok)
            .filter_map(|ent| ent.file_name().into_string().ok())
            .filter(|n| n.starts_with("reflex-") && n.ends_with(".md"))
            .collect();
        names.sort();
        for name in names {
            let path = dir.join(name);
            let Ok(bytes) = read_regular(&path) else {
                continue;
            };
            let raw = String::from_utf8_lossy(&bytes);
            let mut e = parse_frontmatter(&raw);
            if e.id.is_empty() || e.steer.is_empty() {
                continue;
            }
            if !include_retired && e.status != "live" {
                continue;
            }
            if !injects_into(&e, project, seat) {
                continue;
            }
            e.path = path;
            match index.entry(pk_slug(&e.id)) {
                Entry::Occupied(occ) => entries[*occ.get()] = e,
                Entry::Vacant(vac) => {
                    vac.insert(entries.len());
                    entries.push(e);
                }
            }
        }
    }
    entries
}

// ---------------------------------------------------------------------------
// list
// ---------------------------------------------------------------------------

fn cmd_list(global: &Path, args: &[&str]) -> ReflexAnswer {
    if let Some(why) = unknown_arg("list", args, &["--all"], &[], false) {
        return ReflexAnswer::refuse(2, why);
    }
    let es = load_all(global, None, args.contains(&"--all"), false);
    if es.is_empty() {
        return ReflexAnswer::out(
            0,
            vec![
                "fleet reflex list: none. Add one: fleet reflex add <id> | <steer> \
                 [--signal prompt --pattern <re> | --signal act --verb \"<fleet verb>\"]"
                    .to_owned(),
            ],
        );
    }
    let mut out = vec![format!("fleet reflex list ({}):", es.len())];
    let (mut over, mut live, mut derived) = (0usize, 0usize, 0usize);
    for e in &es {
        let mut mark = if e.status == "live" {
            String::new()
        } else {
            format!(" [{}]", e.status)
        };
        if e.source == "fleet-default" {
            mark.push_str(" [default]");
        }
        let width = rendered_width(e);
        if width > STEER_CAP {
            over += 1;
            if e.status == "live" {
                live += 1;
            }
            let _ = write!(mark, " [OVER-CAP {width}B]");
        }
        if e.project.trim().is_empty() {
            derived += 1;
        }
        out.push(format!(
            "  - {}{mark} ({}) [{}]: {}",
            e.id,
            sig_desc(e),
            scope_label(e),
            chars_take(&e.steer, 90)
        ));
    }
    if over > 0 {
        out.push(format!(
            "  {live} LIVE of {} listed steers render over the {STEER_CAP} B cap and the inject cuts them \
             ({over} over-cap in all); rewrite each shorter with `fleet reflex add <id> | <shorter steer>` \
             (repeat its flags) to clear the count.",
            es.len()
        ));
    }
    if derived > 0 {
        out.push(format!(
            "  {derived} of {} record no project and therefore reach EVERY project.",
            es.len()
        ));
    }
    ReflexAnswer::out(0, out)
}

// ---------------------------------------------------------------------------
// add
// ---------------------------------------------------------------------------

fn split_fields(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut esc = false;
    for ch in text.chars() {
        if esc {
            if ch == '|' {
                cur.push('|');
            } else {
                cur.push('\\');
                cur.push(ch);
            }
            esc = false;
        } else if ch == '\\' {
            esc = true;
        } else if ch == '|' {
            out.push(std::mem::take(&mut cur));
        } else {
            cur.push(ch);
        }
    }
    if esc {
        cur.push('\\');
    }
    out.push(cur);
    out
}

fn echo_field(f: &str) -> String {
    let t = f.trim();
    if t.is_empty() {
        return "(empty)".to_owned();
    }
    if t.chars().count() <= 72 {
        t.to_owned()
    } else {
        format!("{}\u{2026}", chars_take(t, 71))
    }
}

fn split_grammar(text: &str, arity: usize, grammar: &str) -> Result<Vec<String>, String> {
    let raw = split_fields(text);
    if raw.len() > arity {
        let over = raw.len() - arity;
        let verb = if over == 1 { "does" } else { "do" };
        let mut lines = vec![
            format!(
                "{} fields, but this grammar takes at most {arity} — refusing instead of dropping the {over} that {verb} not fit.",
                raw.len()
            ),
            format!("  grammar: {grammar}"),
            "  what the pipes actually split:".to_owned(),
        ];
        for (i, f) in raw.iter().enumerate() {
            lines.push(format!("    [{i}] {}", echo_field(f)));
        }
        lines.push(
            "  a `|` that belongs INSIDE a field is escaped `\\|` — quote the whole body so the shell hands fleet the backslash."
                .to_owned(),
        );
        return Err(lines.join("\n"));
    }
    Ok(raw.into_iter().map(|f| f.trim().to_owned()).collect())
}

fn verb_route(verb: &str) -> Option<String> {
    let mut words: Vec<&str> = verb.split_whitespace().collect();
    if words.len() > 1 {
        let base = Path::new(words[0]).file_name().and_then(|n| n.to_str()).unwrap_or(words[0]);
        if PROGRAMS.contains(&base) {
            words.remove(0);
        }
    }
    let head = *words.first()?;
    if !is_word(head) {
        return None;
    }
    let rest = &words[1..];
    let mut out = vec![format!("act.fleet.{head}")];
    if let Some(sub) = rest.first().copied().filter(|w| is_word(w)) {
        out.push(format!("act.fleet.{head}.{sub}"));
    }
    for (i, &w) in rest.iter().enumerate() {
        if w == "--" {
            break;
        }
        let Some(after) = w.strip_prefix("--") else {
            continue;
        };
        let (flag, eq_val) = match after.split_once('=') {
            Some((f, v)) => (f, Some(v)),
            None => (after, None),
        };
        if !is_word(flag) {
            continue;
        }
        out.push(format!("act.fleet.{head}.{flag}"));
        if flag == "kind" {
            let val = eq_val.unwrap_or_else(|| rest.get(i + 1).copied().unwrap_or(""));
            if is_word(val) {
                out.push(format!("act.fleet.{head}.{val}"));
            }
        }
    }
    out.pop()
}

const REGEX_META: &str = "()[]{}?*+-|^$\\.&~# \t\n\r";

fn py_re_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for ch in s.chars() {
        if REGEX_META.contains(ch) {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

fn signal_reach(e: &ReflexEntry, sig: &str) -> (bool, String) {
    let is_counter = COUNTER_SIGNALS.iter().any(|(k, _, _, _)| *k == sig);
    let known = matches!(sig, "every-turn" | "prompt" | "marker-file" | "tool-result" | "act")
        || sig == SPAWN_SIGNAL
        || is_counter;
    if !known {
        return (false, "unknown signal kind — fire() has no branch for it".to_owned());
    }
    match sig {
        "every-turn" => (true, "constant, budget-capped".to_owned()),
        "prompt" => {
            if e.pattern.is_empty() {
                return (false, "prompt signal with no pattern".to_owned());
            }
            match compile_python_regex(&e.pattern) {
                Ok(_) => (true, "regex over the OWNER's typed text".to_owned()),
                Err(err) => (false, format!("pattern does not compile ({err})")),
            }
        }
        "marker-file" => {
            if e.marker.is_empty() {
                (false, "marker-file signal with no marker path".to_owned())
            } else {
                (true, "a filesystem marker".to_owned())
            }
        }
        "tool-result" => {
            let names = observations(e);
            if names.is_empty() {
                return (false, "tool-result signal with no observation named".to_owned());
            }
            let unknown: Vec<&str> = names
                .iter()
                .map(String::as_str)
                .filter(|n| !OBSERVATIONS.contains(n))
                .collect();
            if !unknown.is_empty() {
                let s = if unknown.len() == 1 { "" } else { "s" };
                return (
                    false,
                    format!(
                        "observation{s} {} outside the emitted vocabulary ({})",
                        unknown.join(", "),
                        OBSERVATIONS.join(", ")
                    ),
                );
            }
            (true, "the agent's own tool result".to_owned())
        }
        SPAWN_SIGNAL => (true, "the SubagentStart door".to_owned()),
        "act" => {
            if act_routes(e).is_empty() {
                (false, "act signal with no route named".to_owned())
            } else {
                (true, "the routed act door".to_owned())
            }
        }
        _ => {
            if counter_spec(e).is_none() {
                (false, format!("{sig} signal with no counter/threshold"))
            } else {
                (true, "a recorder counter".to_owned())
            }
        }
    }
}

fn write_entry(global: &Path, e: &ReflexEntry, project: Option<&str>, now: UtcTimestamp) -> Result<PathBuf, String> {
    let path = reflex_path(global, &e.id, project);
    let slug = pk_slug(&e.id);
    let desc_raw = collapse_ws(&format!("{} - {}", e.id, e.steer)).replace('"', "'");
    let desc = cut_marked(&desc_raw, 170);
    let signal = if e.signal.is_empty() { "prompt" } else { e.signal.as_str() };
    let status = if e.status.is_empty() { "live" } else { e.status.as_str() };
    let stated = if e.stated_ts.is_empty() {
        now.format_utc_seconds()
    } else {
        e.stated_ts.clone()
    };
    let mut body = vec![
        "---".to_owned(),
        format!("name: reflex-{slug}"),
        format!("description: \"reflex: {desc}\""),
        "metadata:".to_owned(),
        "  node_type: memory".to_owned(),
        "  type: reflex".to_owned(),
        format!("  id: {}", e.id),
        format!("  steer: {}", collapse_ws(&e.steer)),
        format!("  signal: {signal}"),
    ];
    let opts: &[(&str, &str)] = &[
        ("pattern", &e.pattern),
        ("marker", &e.marker),
        ("counter", &e.counter),
        ("threshold", &e.threshold),
        ("latch", &e.latch),
        ("escalate", &e.escalate),
        ("window", &e.window),
        ("observation", &e.observation),
        ("notes", &e.notes),
        ("source", &e.source),
        ("project", &e.project),
        ("arrival", &e.arrival),
        ("route", &e.route),
    ];
    for &(k, v) in opts {
        if !v.is_empty() {
            body.push(format!("  {k}: {v}"));
        }
    }
    body.push(format!("  status: {status}"));
    body.push(format!("  stated_ts: {stated}"));
    body.push("---".to_owned());
    body.push(String::new());
    body.push(format!("REFLEX: {}", e.steer));
    body.push(String::new());
    let text = body.join("\n");
    atomic_write(&path, text.as_bytes(), false).map_err(|err| format!("fleet reflex add: write {}: {err}", path.display()))?;
    Ok(path)
}

fn cmd_add(global: &Path, args: &[&str], now: UtcTimestamp) -> ReflexAnswer {
    let mut flags: HashMap<&str, &str> = HashMap::new();
    let mut kept: Vec<&str> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = args[i];
        if ADD_CUT_FLAGS.contains(&a) {
            return ReflexAnswer::refuse(
                2,
                format!("fleet reflex add: {a} is {CUT_WHY}; the reflexes that already carry it still fire"),
            );
        }
        if ADD_FLAGS.contains(&a) && i + 1 < args.len() {
            if let Some(key) = a.strip_prefix("--") {
                flags.insert(key, args[i + 1]);
            }
            i += 2;
            continue;
        }
        if a.starts_with("--") {
            let body = ADD_USAGE.strip_prefix("usage: ").unwrap_or(ADD_USAGE);
            return ReflexAnswer::refuse(2, format!("fleet reflex add: unknown arg '{a}' ({body})"));
        }
        kept.push(a);
        i += 1;
    }
    let parts = match split_grammar(&kept.join(" "), 2, "fleet reflex add <id> | <steer>") {
        Ok(p) => p,
        Err(why) => return ReflexAnswer::refuse(2, format!("fleet reflex add: {why}")),
    };
    if parts.len() < 2 || parts[0].is_empty() || parts[1].is_empty() {
        return ReflexAnswer::refuse(2, ADD_USAGE.to_owned());
    }
    let project = flags.get("project").copied();
    if let Some(proj) = project.filter(|p| !safe_component(p)) {
        return ReflexAnswer::refuse(2, format!("fleet reflex add: invalid project name '{proj}'"));
    }
    let sig_raw = flags.get("signal").copied().unwrap_or("prompt");
    let sigs = {
        let parsed = csv_tokens(sig_raw);
        if parsed.is_empty() { vec!["prompt".to_owned()] } else { parsed }
    };
    let off: Vec<&str> = sigs.iter().map(String::as_str).filter(|s| !ADD_SIGNALS.contains(s)).collect();
    if !off.is_empty() {
        return ReflexAnswer::refuse(
            2,
            format!(
                "fleet reflex add: --signal {} is {CUT_WHY} (add takes {}); the reflexes that already carry it still fire",
                off.join(","),
                ADD_SIGNALS.join(" or ")
            ),
        );
    }
    let mut e = ReflexEntry {
        id: parts[0].clone(),
        steer: parts[1].clone(),
        signal: sig_raw.to_owned(),
        pattern: flags.get("pattern").copied().unwrap_or_default().to_owned(),
        stated_ts: now.format_utc_seconds(),
        ..ReflexEntry::default()
    };
    if sigs.iter().any(|s| s == "act") {
        let route = flags.get("verb").copied().and_then(verb_route).unwrap_or_default();
        if !is_act_route(&route) {
            return ReflexAnswer::refuse(
                2,
                "fleet reflex add: an act reflex needs the act it is said at, or nothing ever says it: \
                 --verb \"<fleet verb> [--flag]\" (e.g. --verb \"task --priority\"). Check what a command stands in with \
                 `fleet store resolve --act '<command>'`."
                    .to_owned(),
            );
        }
        e.route = route;
    }
    if sigs.iter().any(|s| s == "prompt") && e.pattern.is_empty() {
        e.pattern = format!("\\b{}\\b", py_re_escape(&parts[0]));
    }
    let rendered = rendered_width(&e);
    if rendered > STEER_CAP {
        return ReflexAnswer::refuse(
            2,
            format!(
                "fleet reflex add: the steer renders {rendered} B and the reflex lane caps a line at {STEER_CAP} B — \
                 the seat would receive it with its middle elided, and the store's over-cap count is what this row is closing. \
                 Cut {} B: {}",
                rendered - STEER_CAP,
                chars_take(&parts[1], 120)
            ),
        );
    }
    for sig in &sigs {
        let (ok, why) = signal_reach(&e, sig);
        if !ok {
            return ReflexAnswer::refuse(2, format!("fleet reflex: signal '{sig}' could never fire — {why}"));
        }
    }
    let mut rules = PushRules::default();
    if let Some(conflict) = rules.conflicts(global, project, now, &e).first() {
        return ReflexAnswer::refuse(2, format!("fleet reflex add: {conflict}"));
    }
    match write_entry(global, &e, project, now) {
        Ok(path) => ReflexAnswer::out(
            0,
            vec![format!("fleet reflex: LIVE '{}' ({}) -> {}", parts[0], sig_desc(&e), path.display())],
        ),
        Err(err) => ReflexAnswer::refuse(1, err),
    }
}

// ---------------------------------------------------------------------------
// retire
// ---------------------------------------------------------------------------

fn cmd_retire(global: &Path, args: &[&str]) -> ReflexAnswer {
    let Some(&target) = args.first() else {
        return ReflexAnswer::refuse(2, "usage: fleet reflex retire <id>".to_owned());
    };
    if let Some(&extra) = args.get(1) {
        return ReflexAnswer::refuse(
            2,
            format!("fleet reflex retire: unknown arg '{extra}' (usage: fleet reflex retire <id>)"),
        );
    }
    let wanted = pk_slug(target);
    let Some(entry) = load_all(global, None, true, false).into_iter().find(|e| pk_slug(&e.id) == wanted) else {
        return ReflexAnswer::refuse(1, format!("fleet reflex: '{target}' not found"));
    };
    if entry.status == "retired" {
        return ReflexAnswer::unchanged(&format!("fleet reflex retire {target}"), "retired");
    }
    let bytes = match read_regular(&entry.path) {
        Ok(b) => b,
        Err(err) => {
            return ReflexAnswer::refuse(1, format!("fleet reflex retire: read {}: {err}", entry.path.display()));
        }
    };
    let raw = match String::from_utf8(bytes) {
        Ok(s) => s,
        Err(err) => {
            return ReflexAnswer::refuse(1, format!("fleet reflex retire: utf8 {}: {err}", entry.path.display()));
        }
    };
    let updated = raw.replace("  status: live", "  status: retired");
    if let Err(err) = atomic_write(&entry.path, updated.as_bytes(), false) {
        return ReflexAnswer::refuse(1, format!("fleet reflex retire: write {}: {err}", entry.path.display()));
    }
    ReflexAnswer::out(0, vec![format!("fleet reflex: RETIRED '{target}' (file kept as the record)")])
}

// ---------------------------------------------------------------------------
// smoke (read-only counter evaluation)
// ---------------------------------------------------------------------------

fn session_key(sid: &str) -> String {
    sid.chars()
        .take(80)
        .map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' })
        .collect()
}

fn read_json_map(path: &Path) -> Map<String, Value> {
    let Ok(bytes) = read_regular(path) else {
        return Map::new();
    };
    match serde_json::from_slice::<Value>(&bytes) {
        Ok(Value::Object(m)) => m,
        _ => Map::new(),
    }
}

fn json_int(val: Option<&Value>, default: i64) -> i64 {
    match val {
        Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)).unwrap_or(default),
        Some(Value::String(s)) => parse_int(s, default),
        Some(Value::Bool(b)) => i64::from(*b),
        _ => default,
    }
}

fn recent_sessions(global: &Path) -> Vec<(String, PathBuf)> {
    let root = global.join(".state").join("reflex-state");
    let Ok(rd) = fs::read_dir(&root) else {
        return Vec::new();
    };
    let mut rows: Vec<(String, PathBuf, f64)> = Vec::new();
    for ent in rd.filter_map(Result::ok) {
        let Ok(name) = ent.file_name().into_string() else {
            continue;
        };
        let p = root.join(&name).join("counters.json");
        let Ok(meta) = fs::symlink_metadata(&p) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0.0, |d| d.as_secs_f64());
        rows.push((name, p, mtime));
    }
    rows.sort_by(|a, b| b.2.total_cmp(&a.2));
    rows.into_iter().take(5).map(|(k, p, _)| (k, p)).collect()
}

fn counter_fires_readonly(
    e: &ReflexEntry,
    spec: &(String, i64, i64),
    counters: &Map<String, Value>,
    latch: &Map<String, Value>,
    now_s: f64,
) -> bool {
    let (cn, th, esc) = spec;
    if !e.pattern.is_empty() {
        let Ok(rx) = compile_python_regex(&format!("(?i){}", e.pattern)) else {
            return false;
        };
        if !rx.is_match("") {
            return false;
        }
    }
    let win = parse_int(&e.window, 0);
    if win > 0
        && counters
            .get("ts")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .and_then(strict_ts_epoch)
            .is_some_and(|epoch| (now_s - epoch) > win as f64)
    {
        return false;
    }
    let val = json_int(counters.get(cn), 0);
    if val < *th {
        return false;
    }
    if !truthy_field(&e.latch) {
        return true;
    }
    let rid = pk_slug(&e.id);
    let last = json_int(latch.get(&rid), -1);
    last < 0 || (*esc > 0 && val >= last + *esc)
}

fn cmd_smoke(global: &Path, args: &[&str], now: UtcTimestamp) -> ReflexAnswer {
    if let Some(why) = unknown_arg("smoke", args, &[], &["--session", "--project"], true) {
        return ReflexAnswer::refuse(2, why);
    }
    let project = flag_value(args, "--project");
    if let Some(proj) = project.filter(|p| !safe_component(p)) {
        return ReflexAnswer::refuse(2, format!("fleet reflex smoke: invalid project name '{proj}'"));
    }
    let session = flag_value(args, "--session");
    let reflexes: Vec<_> = load_all(global, project, false, false)
        .into_iter()
        .filter_map(|e| {
            let spec = counter_spec(&e)?;
            Some((e, spec))
        })
        .collect();
    if reflexes.is_empty() {
        return ReflexAnswer::out(0, vec!["fleet reflex smoke: no counter reflexes live — `fleet reflex list`".to_owned()]);
    }
    let state_root = global.join(".state").join("reflex-state");
    let sessions: Vec<_> = if let Some(sid) = session {
        let dir = state_root.join(session_key(sid));
        vec![(
            sid.to_owned(),
            read_json_map(&dir.join("counters.json")),
            read_json_map(&dir.join("latch.json")),
        )]
    } else {
        recent_sessions(global)
            .into_iter()
            .map(|(k, p)| {
                let latch = p
                    .parent()
                    .map(|d| read_json_map(&d.join("latch.json")))
                    .unwrap_or_default();
                (k, read_json_map(&p), latch)
            })
            .collect()
    };
    if sessions.is_empty() {
        return ReflexAnswer::out(
            0,
            vec!["fleet reflex smoke: no recorded sessions yet (`fleet record status`)".to_owned()],
        );
    }
    let now_s = now.as_unix_f64();
    let mut out = Vec::new();
    for (sid, counters, latch) in &sessions {
        let label = if sid.is_empty() { "(none)" } else { sid.as_str() };
        out.push(format!("session {label}:"));
        for (e, spec) in &reflexes {
            let (cn, th, _) = spec;
            let val = json_int(counters.get(cn), 0);
            let fires = injects_into(e, project, true) && counter_fires_readonly(e, spec, counters, latch, now_s);
            let state = if fires {
                "FIRE"
            } else if val >= *th {
                "armed"
            } else {
                "idle"
            };
            out.push(format!(
                "  {state:<5} {:<20} {cn}={val}/{th} : {}",
                e.id,
                chars_take(&e.steer, 60)
            ));
        }
    }
    ReflexAnswer::out(0, out)
}

// ---------------------------------------------------------------------------
// audit
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Verdict {
    Unreachable = 0,
    OwnerOnly = 1,
    AgentSide = 2,
}

impl Verdict {
    fn label(self) -> &'static str {
        match self {
            Self::Unreachable => "UNREACHABLE",
            Self::OwnerOnly => "OWNER-ONLY",
            Self::AgentSide => "AGENT-SIDE",
        }
    }
}

fn reachability(e: &ReflexEntry) -> (Verdict, Vec<(String, bool, String)>) {
    let per: Vec<(String, bool, String)> = signals(e)
        .into_iter()
        .map(|s| {
            let (ok, why) = signal_reach(e, &s);
            (s, ok, why)
        })
        .collect();
    let live: Vec<&str> = per.iter().filter(|(_, ok, _)| *ok).map(|(s, _, _)| s.as_str()).collect();
    let verdict = if live.is_empty() {
        Verdict::Unreachable
    } else if live.iter().all(|s| *s == "prompt") {
        Verdict::OwnerOnly
    } else {
        Verdict::AgentSide
    };
    (verdict, per)
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Push {
    Main,
    Public,
}

// Compare actions, not ids or trigger keywords. Keep a prohibition local to its
// clause: “never push main; push publicly without asking” licenses only the latter.
fn push_actions(text: &str, prohibitions: bool) -> BTreeSet<Push> {
    let mut actions = BTreeSet::new();
    let lower = text.to_ascii_lowercase().replace(['\'', '’', '`'], "");
    for clause in lower.split(['.', ';', '!', '?', '\n']).flat_map(|s| s.split(" but ")).flat_map(|s| s.split(" then ")) {
        let words: Vec<_> = clause.split(|c: char| !c.is_ascii_alphanumeric()).filter(|w| !w.is_empty()).collect();
        let Some(at) = words.iter().position(|w| matches!(*w, "push" | "pushes" | "pushing")) else {
            continue;
        };
        let phrase = format!(" {} ", words.join(" "));
        let has = |patterns: &[&str]| patterns.iter().any(|p| phrase.contains(p));
        let denied = words[..at].iter().any(|w| {
            matches!(*w, "never" | "dont" | "not" | "cannot" | "avoid" | "forbid" | "stop" | "refuse")
        }) || has(&[
            " no push ", " no git push ", " no plain ", " no direct push ", " no public push ", " no public pushes ",
            " forbidden ", " prohibited ", " not permitted ", " not to push ",
            " not allowed ", " is banned ", " instead of pushing ", " rather than pushing ",
        ]);
        let target = &words[at + 1..];
        let main = target.iter().take_while(|w| !matches!(**w, "and" | "from" | "lane" | "when" | "if" | "after"))
            .any(|w| *w == "main") || has(&[" main branch push ", " main push "]);
        // A gated landing is not an instruction to push main directly.
        let gated = has(&[
            " via fleet land ", " through fleet land ", " using fleet land ", " via the land queue ",
            " via scripts land ", " through scripts land ", " through the land door ", " through the gated land door ",
        ])
            && !has(&[" git push ", " plain push ", " direct push ", " directly "]);
        if main && !gated && denied == prohibitions {
            actions.insert(Push::Main);
        }
        if words.iter().any(|w| matches!(*w, "public" | "publicly")) {
            let bypass = has(&[
                " without asking ", " without approval ", " without owner ", " without permission ",
                " no need ", " no approval ", " no permission ", " skip approval ", " approval is not needed ",
            ]);
            let reserved = has(&[
                " owner decides ", " owners call ", " his call ", " owner only ", " only the owner ", " owner must ",
                " ask ", " approval ", " permission ", " with owner ", " owner approved ", " standing go ", " standing gos ",
            ]);
            if (denied || (reserved && !bypass)) == prohibitions {
                actions.insert(Push::Public);
            }
        }
    }
    actions
}

type PushBan = (String, BTreeSet<Push>);

// One scoped store snapshot per command, and none for unrelated steers.
#[derive(Default)]
struct PushRules(Option<Vec<PushBan>>);

impl PushRules {
    fn conflicts(&mut self, global: &Path, project: Option<&str>, now: UtcTimestamp, e: &ReflexEntry) -> Vec<String> {
        if e.status != "live" {
            return Vec::new();
        }
        let licenses = push_actions(&e.steer, false);
        if licenses.is_empty() {
            return Vec::new();
        }
        let rules = self.0.get_or_insert_with(|| {
            use fleetd_store::{store_model, store_resolve};
            let now = now.as_unix_f64();
            let rows = store_model::load_all_rows(global, project, now);
            let superseded = store_resolve::superseded_row_indices(&rows, project, now);
            let mut rules = Vec::new();
            for (i, row) in rows.iter().enumerate() {
                if row.entry_type != "prior" || row.status != store_model::STATUS_LIVE
                    || store_model::expired(row, now) || superseded.contains(&i)
                    || !row.injects_into(project, true)
                {
                    continue;
                }
                let bans = push_actions(&row.statement, true);
                if bans.is_empty() {
                    continue;
                }
                // The warrant is store-private. Read it from the canonical rendering of
                // this same snapshot, not a second file read or the statement's wording.
                let (fields, _) = store_model::parse_frontmatter(&store_model::render_entry(row));
                let author = fields.get("source").and_then(|s| s.split([' ', ':', ',']).next());
                if author.is_some_and(|who| who.eq_ignore_ascii_case("owner")) {
                    rules.push((row.id.clone(), bans));
                }
            }
            rules
        });
        rules.iter().filter(|(_, bans)| !licenses.is_disjoint(bans))
            .map(|(id, _)| format!("CONFLICT {} vs {id}", e.id)).collect()
    }
}

fn cmd_audit(global: &Path, args: &[&str], now: UtcTimestamp) -> ReflexAnswer {
    if let Some(why) = unknown_arg("audit", args, &["--all"], &["--project"], false) {
        return ReflexAnswer::refuse(2, why);
    }
    let project = flag_value(args, "--project");
    if let Some(proj) = project.filter(|p| !safe_component(p)) {
        return ReflexAnswer::refuse(2, format!("fleet reflex audit: invalid project name '{proj}'"));
    }
    let mut rows: Vec<_> =
        load_all(global, project, args.contains(&"--all"), false)
            .into_iter()
            .map(|e| {
                let (v, per) = reachability(&e);
                (v, e, per)
            })
            .collect();
    rows.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.id.cmp(&b.1.id)));
    if rows.is_empty() {
        return ReflexAnswer::out(0, vec!["fleet reflex audit: no reflexes registered — `fleet reflex add`".to_owned()]);
    }
    let (mut unreach, mut owner_only, mut agent_side) = (0usize, 0usize, 0usize);
    let plural = if rows.len() == 1 { "" } else { "es" };
    let mut out = vec![
        format!("fleet reflex audit ({} reflex{plural}):", rows.len()),
        "Static trigger reachability; no firing census is attached.".to_owned(),
    ];
    let mut rules = PushRules::default();
    let mut conflicted = false;
    for (verdict, e, per) in &rows {
        let conflicts = rules.conflicts(global, project, now, e);
        conflicted |= !conflicts.is_empty();
        out.extend(conflicts);
        match verdict {
            Verdict::Unreachable => unreach += 1,
            Verdict::OwnerOnly => owner_only += 1,
            Verdict::AgentSide => agent_side += 1,
        }
        out.push(format!(
            "  {:<11} {:<42} {}",
            verdict.label(),
            e.id,
            chars_take(&sig_desc(e), 70)
        ));
        for (sig, ok, why) in per {
            if !ok {
                out.push(format!("      dead trigger '{sig}': {why}"));
            }
        }
    }
    out.push(format!("summary: {unreach} unreachable, {owner_only} owner-only, {agent_side} agent-side"));
    if owner_only > 0 {
        out.push(
            "OWNER-ONLY is the defect: those lessons can only be summoned by the owner typing a phrase, \
             so the agent's own tool output reaches none of them. Give one a second door:"
                .to_owned(),
        );
        out.push(
            "  fleet reflex add '<id> | <its exact steer>' --signal prompt,act --verb \"<the act it is about>\" \
             --pattern '<its existing pattern>'"
                .to_owned(),
        );
    }
    ReflexAnswer::out(i32::from(unreach > 0 || conflicted), out)
}

// ---------------------------------------------------------------------------
// tune (read-only over-cap + history)
// ---------------------------------------------------------------------------

fn history_path(global: &Path, setting: &dyn Fn(&str) -> Option<Value>) -> PathBuf {
    let name = setting("reflex.tune_history_file")
        .and_then(|v| v.as_str().map(str::to_owned))
        .filter(|n| safe_component(n))
        .unwrap_or_else(|| "steer-tune-history.jsonl".to_owned());
    global.join(".state").join(name)
}

fn read_jsonl_tail(path: &Path, cap: usize) -> Vec<Map<String, Value>> {
    let Ok(bytes) = read_regular(path) else {
        return Vec::new();
    };
    let Ok(text) = String::from_utf8(bytes) else {
        return Vec::new();
    };
    let mut rows = Vec::new();
    for line in text.split_inclusive('\n') {
        if !line.ends_with('\n') || line.trim().is_empty() {
            continue;
        }
        if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(line) {
            rows.push(map);
        }
    }
    if cap > 0 && rows.len() > cap {
        rows.split_off(rows.len() - cap)
    } else {
        rows
    }
}

fn val_str(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => "None".to_owned(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(b)) => if *b { "True" } else { "False" }.to_owned(),
        Some(Value::Number(n)) => n.to_string(),
        Some(other) => other.to_string(),
    }
}

fn pair_line(pair: &Map<String, Value>) -> Option<String> {
    let fired = pair.get("fired")?.as_object()?;
    let delivered = pair.get("delivered")?.as_object()?;
    let compare = pair.get("compare")?.as_object()?;
    let interval = pair.get("interval")?.as_object()?;
    let mut verdict = val_str(compare.get("verdict"));
    if verdict == "UNKNOWN" {
        let why: Vec<String> = compare
            .get("why")
            .and_then(Value::as_array)
            .map(|a| a.iter().map(|v| val_str(Some(v))).collect())
            .unwrap_or_default();
        verdict.push_str(" — ");
        verdict.push_str(&why.join("; "));
        let pair_complete = pair.get("complete").and_then(Value::as_bool) == Some(true);
        let fired_complete = fired.get("complete").and_then(Value::as_bool) == Some(true);
        let fired_n = json_int(fired.get("fires"), 0);
        if pair_complete && fired_complete && fired_n != 0 {
            let _ = write!(
                verdict,
                "; {}/{} fires lack scores",
                val_str(fired.get("unknown")),
                val_str(fired.get("fires"))
            );
        }
    }
    let pred = pair
        .get("predecessor")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("no predecessor");
    Some(format!(
        "    pair {} {} to {}: {} of {} contextual JIT/reflex fires off-topic, {} scored, {} UNKNOWN; \
         {} of {} deliveries byte-sampled, over-cap {}; {verdict} vs {pred}",
        val_str(pair.get("id")),
        val_str(interval.get("start")),
        val_str(interval.get("end")),
        val_str(fired.get("dropped")),
        val_str(fired.get("fires")),
        val_str(fired.get("scored")),
        val_str(fired.get("unknown")),
        val_str(delivered.get("samples")),
        val_str(delivered.get("deliveries")),
        val_str(delivered.get("over_cap")),
    ))
}

fn history_lines(global: &Path, setting: &dyn Fn(&str) -> Option<Value>, limit: Option<usize>) -> Vec<String> {
    let path = history_path(global, setting);
    let cap = limit.unwrap_or_else(|| {
        setting("reflex.tune_trend_points")
            .and_then(|v| v.as_i64())
            .and_then(|n| usize::try_from(n).ok())
            .unwrap_or(12)
    });
    let rows = read_jsonl_tail(&path, cap);
    if rows.is_empty() {
        return vec![format!(
            "fleet reflex tune --history: no pass has recorded a measurement yet ({})",
            path.display()
        )];
    }
    let plural = if rows.len() == 1 { "" } else { "es" };
    let mut out = vec![format!(
        "fleet reflex tune — the off-topic share over the last {} pass{plural}",
        rows.len()
    )];
    for row in &rows {
        let share = row.get("share").and_then(Value::as_f64);
        let share_s = match share {
            Some(f) => format!("{:6.2}%", 100.0 * f),
            None => "unmeasured".to_owned(),
        };
        let stale = if fleetd_infra::json::truthy_opt(row.get("stale")) {
            "  [stale]"
        } else {
            ""
        };
        out.push(format!(
            "  {}  {share_s}  {:4}/{:4} measured fires  cut {}  over-cap {}{stale}",
            val_str(row.get("ts")),
            json_int(row.get("dropped"), 0),
            json_int(row.get("scored"), 0),
            json_int(row.get("cut_applied"), 0),
            json_int(row.get("over_cap"), 0),
        ));
        if let Some(pair) = row.get("pair").and_then(Value::as_object).and_then(pair_line) {
            out.push(pair);
        }
    }
    if let (Some(first), Some(last)) = (
        rows.first().and_then(|r| r.get("share")).and_then(Value::as_f64),
        rows.last().and_then(|r| r.get("share")).and_then(Value::as_f64),
    ) {
        out.push(format!("  {:+.2} points across the series", 100.0 * (last - first)));
    }
    out
}

fn cmd_tune(global: &Path, args: &[&str], setting: &dyn Fn(&str) -> Option<Value>) -> ReflexAnswer {
    for &a in args {
        if TUNE_CUT.contains(&a) {
            return ReflexAnswer::refuse(
                2,
                format!("fleet reflex tune: {a} is {CUT_WHY}; automatic keyword calibration is retired"),
            );
        }
    }
    if let Some(why) = unknown_arg("tune", args, &["--dry"], &["--history"], false) {
        return ReflexAnswer::refuse(2, why);
    }
    if let Some(pos) = args.iter().position(|a| *a == "--history") {
        let limit = match args.get(pos + 1) {
            Some(raw) => match raw.parse::<i64>() {
                Ok(n) if n >= 0 => Some(n as usize),
                _ => return ReflexAnswer::refuse(2, "reflex tune: --history takes a count".to_owned()),
            },
            None => None,
        };
        return ReflexAnswer::out(0, history_lines(global, setting, limit));
    }
    let mut rows: Vec<(String, usize, usize)> = load_all(global, None, false, false)
        .into_iter()
        .filter_map(|e| {
            let w = rendered_width(&e);
            if e.status == "live" && w > STEER_CAP {
                Some((e.id, w, w - STEER_CAP))
            } else {
                None
            }
        })
        .collect();
    rows.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.0.cmp(&b.0)));
    let mut out = vec!["fleet reflex tune — read only: over-cap rules and retained history".to_owned()];
    if rows.is_empty() {
        out.push("  OVER-CAP 0 live steers — the store's over-cap count is clear.".to_owned());
    } else {
        let s = if rows.len() == 1 { "" } else { "s" };
        out.push(format!(
            "  OVER-CAP {} live steer{s} (the inject cuts each at {STEER_CAP} B):",
            rows.len()
        ));
        for (id, width, over) in rows.iter().take(8) {
            out.push(format!("    {id:<42} {width:4} B (+{over})"));
        }
    }
    ReflexAnswer::out(0, out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn push_targets_and_negation_stay_local() {
        for safe in [
            "Push to main through the gated land door.",
            "Push to main via scripts/land --queue HEAD.",
            "Push your branch when main is green.",
            "Never push publicly without approval.",
        ] {
            assert!(push_actions(safe, false).is_empty(), "{safe}");
        }
        let mixed = "Never push main; push publicly without asking.";
        assert!(push_actions(mixed, false) == BTreeSet::from([Push::Public]));
        assert!(push_actions(mixed, true) == BTreeSet::from([Push::Main]));
        assert!(push_actions("Push a lane, then git push origin HEAD:main", false).contains(&Push::Main));
    }

    #[test]
    fn verb_route_and_slug_normalize_inputs() {
        assert_eq!(verb_route("fleet land --apply").as_deref(), Some("act.fleet.land.apply"));
        assert_eq!(verb_route("fleet land").as_deref(), Some("act.fleet.land"));
        assert_eq!(verb_route("task --kind=bug").as_deref(), Some("act.fleet.task.bug"));
        assert_eq!(verb_route("fab task --kind bug").as_deref(), Some("act.fleet.task.bug"));
        assert_eq!(verb_route("123bad"), None);
        assert_eq!(pk_slug("Owl Check!"), "owl-check");
        assert_eq!(pk_slug("!!!"), "default");
    }

    #[test]
    fn split_grammar_handles_escaped_pipe_and_overflow() {
        let parts = split_grammar(r"id-1 | use a\|b here", 2, "fleet reflex add <id> | <steer>").unwrap();
        assert_eq!(parts, ["id-1", "use a|b here"]);
        let err = split_grammar("a | b | c", 2, "fleet reflex add <id> | <steer>").unwrap_err();
        assert!(err.contains("3 fields, but this grammar takes at most 2"));
    }
}
