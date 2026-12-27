
use fleetd_infra::duty::{Call, CliAnswer};
use fleetd_infra::role_traits;
use serde_json::{Map, Value};
use std::path::Path;

pub const MOVED: [(&str, &str); 35] = [
    ("remint", "a seat's start line is rendered from its record at every start, so there is no launch.sh to re-mint: `fleet seat recipe <seat>` prints the line it starts with, `fleet seat model <seat> <model>` records a model, and `fleet seat relaunch <seat>` starts the seat from its current record"),
    ("smoke", "`fleet seat spawn <seat> --print` checks a seat's start without starting it, and `fleet seat recipe <seat>` prints it"),
    ("shout", "`fleet chat post --room seats \"...\"` speaks in #seats, and `fleet notify push --title T --kind K` pages the owner's phone (body on stdin; K: decision, release, login, storm or milestone, which notify.phone_kinds lets through)"),
    ("idle-dispatch", "the idle-seat wake is the seat's beacon: a row addressed to an idle seat wakes it (`fab dispatch send`), and `fleet capacity board` shows each seat's free lanes"),
    ("identity-enroll", "`fleetd tick seat_keys --enrol-missing --apply` enrols catalog seats missing a key (or `fleetc identity-add --name <seat> --public-key <hex> --role <role>` for a specific key), and `fleet identity reconcile` repairs a missing grant"),
    ("identity-revoke", "`fleetc identity-revoke --name <seat> --dry-run` names the key it would revoke and writes nothing; `--confirm` is the act (one way: a revoked key never comes back)"),
    ("identity-enforce", "`fleet settings set fleetd.identity_enforcement off|report|on --because TEXT`"),
    ("families", "`fleet seat catalog` lists the families the register holds, and `fleet accounts` the accounts behind them"),
    ("fleet-home", "`fleet fixedtext` and `fleet settings` read this fleet home; FLEETD_SOCK and FLEET_HOME name it"),
    ("handoff", "`fleet handoff` (write, check, recover)"),
    ("help", "`fleet seat --help`"),
    ("info", "`fleet seat where <seat>` and `fleet seat state <seat>`"),
    ("show", "`fleet seat where <seat>` and `fleet seat state <seat>`"),
    ("pane", "`fleet seat where <seat>` names the seat's pane and handle, and `fleet seat type <seat> --text LINE` types a line into it (a person's text in its box stops it: nothing is typed, and the answer says so)"),
    ("panes", "`fleet seat list` names each seat's pane state, and `fleet seat where <seat>` its handle"),
    ("runtime", "`fleet seat recipe <seat>` prints the harness, cwd and line a seat runs with"),
    ("usage", "`fleet capacity board` reads each seat's lanes and pool, and `fleet burn` the spend"),
    ("wake", "a row addressed to the seat wakes it through its beacon (`fab dispatch send` or `fleet chat post @<seat>`); a dead pane comes back with `fleet seat relaunch <seat>`"),
    ("cred-follow", "a seat starts on the credential home its record names: `fleet seat recipe <seat>` prints it"),
    ("lifecycle", "`fleet seat state <seat>` reads the verdict and its facts, and the event log keeps each start and stop"),
    ("rotate-check", "the harness compacts itself at the window its family's `seat.env` word CLAUDE_CODE_AUTO_COMPACT_WINDOW sets at launch"),
    ("hold", "`fleet seat rest <seat> --because TEXT [--until T]` holds a seat, and `--end` lifts it"),
    ("drydock", "`fleet seat rest <seat> --because TEXT` stands a seat down, and `fleet seat stop <seat>` closes its pane"),
    ("screen", "`fleet seat rest <seat> --end --because TEXT` lifts a rest"),
    ("reassign", "`fab dispatch` moves a row to another seat, and `fab task` its ownership"),
    ("unblock", "a permission prompt is answered in the seat's own pane; `fleet harness detect` names the pane"),
    ("inspect", "`fleet transcript <session>` reads a seat's pending calls, and `fleet harness detect` its pane"),
    ("retire-deny", "a 0.1 seat's start line names no deny list of its own: `fleet seat recipe <seat>` prints what it starts with"),
    ("place", "`fleet seat add <seat> --cwd DIR` records where a seat starts"),
    ("migrate", "`fleet seat add <seat> --cwd DIR` records where a seat starts; `fleet projects move` moves a project folder"),
    ("reseed", "instruction files change only through a reviewed lane; `fleet configs edit` writes one config file"),
    ("retitle", "a seat's pane title comes from its record at start (`fleet seat recipe <seat>` shows it)"),
    ("cubicles", "`fleet seat list` reads every seat's pane and state"),
    ("orca-launch", "the pane host is started by its own app; `fleet seat spawn <seat>` opens a seat's pane on it"),
    ("adopt", "`fleet seat add <seat> --adopt-pid PID` or `--adopt-launch PATH` takes a running seat into its record"),
];

pub fn moved(word: &str) -> Option<CliAnswer> {
    MOVED.iter().find(|(w, _)| *w == word).map(|(w, text)| CliAnswer::refuse(2, format!("fleet seat {w}: not in 0.1 as its own verb; {text}")))
}

pub const PRIOR_VERBS: [&str; 57] = [
    "add", "archive", "autocompact", "availability", "board", "boot-brief", "catalog", "check", "composers", "doctor",
    "down", "face", "faces", "fold", "freeze", "grant", "helper", "identity-status", "key", "launch", "lead-handoff", "learn",
    "list", "model", "molt", "mood", "names", "park", "rebind", "recipe", "recut", "rehome", "relaunch", "rename", "rerender",
    "rest", "restore-launch", "resume", "resume-turn", "role", "scrub-env", "set", "silent-drop", "spawn", "state",
    "status", "stop", "succeed", "supervise", "thaw", "toggle", "type", "unpark", "up", "where", "who", "window",
];

pub fn not_a_verb(word: &str, usage: &str) -> Option<CliAnswer> {
    (!PRIOR_VERBS.contains(&word) && moved(word).is_none())
        .then(|| CliAnswer::refuse(2, format!("fleet seat: {} is not a fleet seat verb\n{usage}", crate::pytext::py_repr(word))))
}

pub const BOOT_BRIEF_USAGE: &str = "usage: fleet seat boot-brief [--rearm]";

pub const CALLER_ENV: [&str; 1] = ["FLEET_CHAT_ROOM"];

pub const SCRUB_ENV: [&str; 1] = ["LD_LIBRARY_PATH"];

/// The caller-environment names a `cli.run` request reads: `fleet seat boot-brief` ([`CALLER_ENV`]) and `fleet seat
/// scrub-env` ([`SCRUB_ENV`]); None for every other request.
pub fn caller_env_names(request: &Map<String, Value>) -> Option<&'static [&'static str]> {
    let words = fleetd_infra::duty::words(request).unwrap_or_default();
    match (words.first().map(String::as_str), words.get(1).map(String::as_str)) {
        (Some("seat"), Some("boot-brief")) => Some(&CALLER_ENV),
        (Some("seat"), Some("scrub-env")) => Some(&SCRUB_ENV),
        _ => None,
    }
}

/// Whether a `cli.run` request is one that reads the caller's environment ([`CALLER_ENV`], [`SCRUB_ENV`]).
pub fn reads_caller_env(request: &Map<String, Value>) -> bool {
    caller_env_names(request).is_some()
}

pub const SCRUB_ENV_USAGE: &str = "usage: fleet seat scrub-env";

pub fn scrub_library_path(environ: &mut Map<String, Value>) -> Option<String> {
    let value = environ.get("LD_LIBRARY_PATH").and_then(Value::as_str).unwrap_or("").to_owned();
    if value.is_empty() {
        return None;
    }
    let home = environ.get("HOME").and_then(Value::as_str).unwrap_or("").to_owned();
    let keep: Vec<&str> = value.split(':').filter(|entry| {
        if entry.is_empty() { return false; }
        if entry.starts_with("/tmp/.mount_orca-") { return false; }
        if !home.is_empty()
            && (entry.starts_with(&format!("{home}/Applications/orca-"))
                || entry.starts_with(&format!("{home}/.local/share/orca-")))
        {
            return false;
        }
        true
    }).collect();
    if keep.is_empty() {
        environ.remove("LD_LIBRARY_PATH");
        None
    } else {
        let left = keep.join(":");
        environ.insert("LD_LIBRARY_PATH".into(), Value::String(left.clone()));
        Some(left)
    }
}

/// - **family** — who trained it. The register's verified record is the only family: a record that names none names
///   no family, and no family is cut out of a seat's name.
/// - **model** — the checkpoint inside the family (`model`, or a claude-proxy seat's `upstream_model`).
/// - **program** — the harness it runs under (Claude Code, pi, own CLI), read through [`crate::recipe::program_row`].
///   A program word is a program, never a family: the `agy` and `devin` rows name programs, not trainers. The
///   record's `harness` word is the transport, and is read as neither.
/// - **seat** — the named worker: the record's own name.
/// - **window** — where its pane lives (orca, tmux, herdr): the record's own `pane_host`, the word the pane paths
///   read.
///
/// `fleet seat list` and the Seats page both answer through [`five_words`], so no page carries a second copy of a
/// seat's words.
pub use fleetd_infra::seatfamily::{family_word, names_a_family, reading_family, registered_family, UNKNOWN_WORD};

/// Whether a seat of state `state` can hold work now: what a standing rest says, else the state itself.
pub struct Availability {
    /// The one word `fleet seat availability` prints first, and every page that asks who is down reads.
    pub word: String,
    pub rest: Option<String>,
    /// The rest is one for pace, which says the seat answers asks.
    pub answers: bool,
    pub rest_unreadable: Option<String>,
}

/// The reading behind `fleet seat availability`, over a state the caller already classified.
pub fn availability(global_dir: &Path, seat: &str, state: &str, now: f64) -> Availability {
    let (rest, answers, rest_unreadable) = match crate::lifecycle::read_rest(global_dir, seat) {
        crate::lifecycle::RestReading::Read(Some(rec)) if !crate::wake::rest::over(&rec, now) => {
            (Some(crate::wake::rest::phrase_named(&rec, &crate::wake::rest::owner_names(global_dir))), crate::wake::rest::answers_words(&rec), None)
        }
        crate::lifecycle::RestReading::Read(_) => (None, None, None),
        crate::lifecycle::RestReading::Unreadable(why) => (None, None, Some(why)),
    };
    let word = answers.clone().unwrap_or_else(|| if rest.is_some() { "RESTING".to_owned() } else { state.to_owned() });
    Availability { word, rest, answers: answers.is_some(), rest_unreadable }
}

/// UNKNOWN is a reading, never a blank: a seat of no family answers [`UNKNOWN_WORD`], and a seat of no recorded model
/// or window answers `unknown` too. The words are the record's own: a record naming no window reads `unknown` rather
/// than the fleet's default, because the register — not the face reading it — is what says where a pane lives.
pub fn five_words(seat: &str, record: &Map<String, Value>) -> Map<String, Value> {
    let word = |key: &str| record.get(key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
    let family = registered_family(seat, record).unwrap_or(UNKNOWN_WORD);
    let model = match record.get("harness").and_then(Value::as_str) {
        Some(crate::recipe::CLAUDE_PROXY) => word("upstream_model").or_else(|| word("model")),
        _ => word("model"),
    };
    let model = model.unwrap_or_else(|| UNKNOWN_WORD.to_owned());
    let program = crate::recipe::program_row(record).map(|row| row.name.to_owned()).unwrap_or_else(|| UNKNOWN_WORD.to_owned());
    let window = word("pane_host").unwrap_or_else(|| UNKNOWN_WORD.to_owned());
    [("seat", seat.to_owned()), ("family", family.to_owned()), ("model", model), ("program", program), ("window", window)]
        .into_iter().map(|(key, value)| (key.to_owned(), Value::String(value))).collect()
}

#[cfg(test)]
mod five_words_tests {
    use super::five_words;
    use serde_json::json;

    /// A record naming every word reads each one; a record naming none names no family and no model.
    #[test]
    fn a_record_of_no_family_names_no_family() {
        let rec = json!({"seat": "seat-x", "family": "family-f", "model": "model-1", "pane_host": "tmux"})
            .as_object().unwrap().clone();
        let said = five_words("seat-x", &rec);
        assert_eq!((said["seat"].as_str(), said["family"].as_str(), said["model"].as_str(), said["window"].as_str()),
            (Some("seat-x"), Some("family-f"), Some("model-1"), Some("tmux")), "{said:?}");

        let rec = json!({"seat": "seat-x", "harness": "vendor-cli", "pane_host": "orca"}).as_object().unwrap().clone();
        let said = five_words("seat-x", &rec);
        assert_eq!(said["family"], json!("unknown"), "{said:?}");
        assert_eq!(said["window"], json!("orca"), "{said:?}");
        assert_eq!(said["model"], json!("unknown"), "{said:?}");
    }

    /// A seat's name is no family and no program: only the record's own words are read.
    #[test]
    fn a_seat_name_is_neither_a_family_nor_a_program() {
        let rec = json!({"seat": "seat-x", "harness": "claude-native"}).as_object().unwrap().clone();
        let said = five_words("seat-x", &rec);
        assert_eq!(said["family"], json!("unknown"), "{said:?}");
        assert_eq!(said["seat"], json!("seat-x"), "{said:?}");
    }

    #[test]
    fn only_a_registered_family_word_names_a_family() {
        for family in [json!("seat-x"), json!("UNKNOWN"), json!("unknown"), json!("not a word"), json!(42)] {
            let record = json!({"family": family, "cli": "agy", "model": "gemini-4"});
            let map = record.as_object().unwrap();
            assert_eq!(super::registered_family("seat-x", map), None, "{record}");
            assert_eq!(five_words("seat-x", map)["family"], "unknown");
        }
    }

    /// A claude-proxy seat's model is the checkpoint behind its alias.
    #[test]
    fn a_proxy_seat_reads_the_checkpoint_behind_its_alias() {
        let rec = json!({"seat": "seat-x", "harness": "claude-proxy", "model": "opus-5-5", "upstream_model": "claude-opus-5-5"})
            .as_object().unwrap().clone();
        assert_eq!(five_words("seat-x", &rec)["model"], json!("claude-opus-5-5"), "{rec:?}");
    }

    /// A record naming no window reads unknown: never the fleet's default, never a word cut from its name.
    #[test]
    fn a_record_of_no_window_reads_unknown_and_no_more() {
        let rec = json!({"seat": "seat-x", "family": "family-f", "pane_host": "  "}).as_object().unwrap().clone();
        assert_eq!(five_words("seat-x", &rec)["window"], json!("unknown"), "{rec:?}");
    }
}

pub(super) fn seat_scrub_env(call: &Call<'_>, rest: &[String]) -> CliAnswer {
    if fleetd_infra::argv::asks_help(rest) {
        return crate::duty::as_help(rest, CliAnswer::refuse(2, SCRUB_ENV_USAGE.to_owned()));
    }
    if !rest.is_empty() {
        return CliAnswer::refuse(2, "scrub-env takes no arguments".to_owned());
    }
    let Some(env) = call.request.get("env").and_then(Value::as_object) else {
        return CliAnswer::refuse(1, "fleet seat scrub-env: the caller's environment could not be read; nothing was scrubbed".to_owned());
    };
    let mut environ = env.clone();
    match scrub_library_path(&mut environ) {
        Some(left) => CliAnswer::out(0, vec![left]),
        None => CliAnswer::out(0, Vec::new()),
    }
}


const PANE_WOKEN_ARM: &str = "arm no `fleet chat wait` (pane-woken: fleet reaches you through your pane)";
const PANE_WOKEN_EXPIRY: &str = "pane-woken: read `fleet chat read --dm` and your room at the start of each turn and before you stop";

pub fn pyfmt(template: &str, fields: &[(&str, &str)]) -> String {
    let (mut out, mut rest) = (String::with_capacity(template.len()), template);
    while let Some(i) = rest.find(['{', '}']) {
        out.push_str(&rest[..i]);
        let tail = &rest[i..];
        // A doubled brace is one literal brace (the first of the pair, as written).
        if tail.len() > 1 && tail.as_bytes()[1] == tail.as_bytes()[0] { out.push_str(&tail[..1]); rest = &tail[2..]; continue; }
        if tail.starts_with('{') {
            if let Some(end) = tail.find('}') {
                let name = &tail[1..end];
                if let Some((_, v)) = fields.iter().find(|(k, _)| *k == name) {
                    out.push_str(v);
                    rest = &tail[end + 1..];
                    continue;
                }
            }
        }
        out.push_str(&tail[..1]);
        rest = &tail[1..];
    }
    out.push_str(rest);
    out
}

fn text_of(v: Option<Value>) -> Option<String> { v.and_then(|v| v.as_str().map(str::to_owned)) }
fn list_of(v: Option<Value>) -> Vec<String> {
    v.and_then(|v| v.as_array().map(|a| a.iter().map(|x| x.as_str().map_or_else(|| x.to_string(), str::to_owned)).collect())).unwrap_or_default()
}

pub fn recut_line(seat: &str) -> String {
    format!("When your context nears its limit, fleet prefers a recut to a compaction: `fleet seat fold {seat} --switch` starts the fold of \
your session (every human message and reply word for word, the newest work whole) in a new pane as this seat, the lead; work \
still running stays with the keeper, the old process (`{seat}.keeper`), which takes no rows and is closed by fleet when its work \
is in. Any seat may have the keeper beside it: rows to a seat reach its lead.")
}

pub fn connector_line(seat: &str, record: &Map<String, Value>, setting: &dyn Fn(&str) -> Option<Value>) -> Option<String> {
    let harness = record.get("harness").and_then(Value::as_str);
    if !matches!(harness, Some(crate::recipe::CLAUDE_NATIVE | crate::recipe::CLAUDE_PROXY)) { return None; }
    let home = record.get("config_home").and_then(Value::as_str).filter(|s| !s.is_empty())?;
    let limit = setting("mcp.document_bytes").and_then(|v| v.as_u64())? as usize;
    let words = setting("mcp.connector_seats").map(|v| list_of(Some(v))).unwrap_or_default();
    let mut wanted = None;
    for word in &words {
        let (owner, account) = word.split_once('=').unwrap_or_default();
        if owner.is_empty() || !crate::record::valid_name(owner) || !account.contains('@') {
            return Some("claude.ai connectors UNKNOWN: MCP connector grant must be seat=<account email> words (mcp.connector_seats)".to_owned());
        }
        if owner == seat { wanted = Some(account.trim().to_lowercase()); }
    }
    let wanted = wanted?;
    let path = std::fs::canonicalize(home).unwrap_or_else(|_| Path::new(home).to_path_buf()).join(".claude.json");
    let actual: Result<Option<String>, String> = match crate::wake::read::read_regular(&path) {
        Ok(None) => Ok(None),
        Err(e) => Err(e),
        Ok(Some(b)) if b.len() > limit => Err(format!("{} is over {limit} bytes", path.display())),
        Ok(Some(b)) => fleetd_infra::json::decode::<Value>(&b).map_err(|e| format!("{}: {e}", path.display())).map(|doc| {
            doc.get("oauthAccount").and_then(|a| a.get("emailAddress")).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_lowercase)
        }),
    };
    Some(match actual {
        Err(why) => format!("claude.ai connectors (Gmail) unavailable: the account its config home is on does not read ({why}), so this start stays strict"),
        Ok(Some(a)) if a == wanted => format!("claude.ai connectors load (Gmail): baseload is {wanted}, as mcp.connector_seats grants this seat"),
        Ok(a) => format!("Gmail unavailable: baseload is not {wanted} (the config home is on {}), so this start stays strict and loads no claude.ai connector", a.as_deref().unwrap_or("no readable account")),
    })
}

pub fn candidates(global: &Path) -> Vec<String> {
    let db = global.join(".state").join("owner-actuators.sqlite");
    match std::fs::symlink_metadata(&db) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(e) => return vec![format!("candidates omitted: the local store did not read ({e})")],
        Ok(m) if !m.file_type().is_file() => return vec!["candidates omitted: the local store did not read (not a regular file)".to_owned()],
        Ok(_) => {}
    }
    let read = || -> Result<Vec<String>, String> {
        let conn = rusqlite::Connection::open_with_flags(&db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX).map_err(|e| e.to_string())?;
        let mut stmt = conn.prepare("SELECT value FROM nouns WHERE key LIKE 'candidate:%' AND value IS NOT NULL ORDER BY key").map_err(|e| e.to_string())?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0)).map_err(|e| e.to_string())?;
        let mut out = Vec::new();
        for row in rows {
            let raw = row.map_err(|e| e.to_string())?;
            let doc: Value = fleetd_infra::json::decode(raw.as_bytes()).map_err(|e| e.to_string())?;
            out.push(doc.get("text").and_then(Value::as_str).unwrap_or("").to_owned());
        }
        Ok(out)
    };
    read().unwrap_or_else(|why| vec![format!("candidates omitted: the local store did not read ({why})")])
}

/// What `boot_brief` reads about its caller and its home: the seam the duty hands it, so the renderer is pure over its inputs.
pub struct BriefInputs<'a> {
    pub seat: &'a str,
    pub record: &'a Map<String, Value>,
    /// The caller's environment as the front read it ([`CALLER_ENV`]); empty when it read none.
    pub env: &'a Map<String, Value>,
    pub key_hex: Option<&'a str>,
    pub global: &'a Path,
    pub setting: &'a dyn Fn(&str) -> Option<Value>,
    pub now: f64,
    /// `--rearm`'s proof that a waiter is live for this seat: the census row's `live` count and `verdict`, when the
    /// caller read it. `None` (a caller that read no census) is UNKNOWN, never "no waiter": the brief then says so
    /// instead of claiming a re-arm it cannot see.
    pub waiter: Option<WaiterProof>,
}

/// A seat's live-waiter proof for `--rearm` ([`crate::wake`], the beacon census): how many waits are live, and the
/// census verdict word (LIVE, DEAF, UNPROVEN, PANE, ...).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WaiterProof {
    pub live: usize,
    pub verdict: String,
}

/// The beacon a seat arms itself, as its harness makes the call; None for a pane-woken seat, which arms none.
fn seat_arm(seat: &str, record: &Map<String, Value>, setting: &dyn Fn(&str) -> Option<Value>) -> Option<crate::wake::waiters::Arm> {
    if crate::recipe::hookless(record.get("harness").and_then(Value::as_str).unwrap_or(""), Some(record)) { return None; }
    let names = crate::recipe::arm_names(record);
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    Some(crate::wake::waiters::beacon_arm(&names, seat, setting))
}

/// The `{beacon}` sentence of a start's first turn: the old process took its waiter with it, and a seat that must first
/// find out how to arm is deaf until it has.
pub(crate) fn beacon_step(seat: &str, record: &Map<String, Value>, setting: &dyn Fn(&str) -> Option<Value>) -> String {
    match seat_arm(&shell_quote(seat), record, setting) {
        Some(arm) if arm.warm => format!("First make this call, it arms your inbox beacon: {}.", arm.call),
        Some(arm) => format!("First arm your inbox beacon: run `{}` with your native background tool, and again each time it ends.", arm.command),
        None => "Arm no inbox beacon: fleet wakes you through your pane.".to_owned(),
    }
}

pub fn boot_brief(inp: &BriefInputs<'_>, rearm: bool) -> CliAnswer {
    let setting = |k: &str| (inp.setting)(k);
    let (seat, record) = (inp.seat, inp.record);
    let env_text = |k: &str| inp.env.get(k).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned);
    let rec_text = |k: &str| record.get(k).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned);
    // What the seat's recorded role does (seats.role_traits, the one resolver): the `brief` trait picks the posture lines.
    // The role the brief NAMES is the recorded one, never another it behaves by, and a record with none says so.
    let traits = role_traits::Traits::new(&list_of(setting(role_traits::KEY)), seat, rec_text("role").as_deref());
    let pm = traits.get(role_traits::BRIEF).value != "worker";
    let room = env_text("FLEET_CHAT_ROOM").or_else(|| rec_text("room"));
    let role = crate::keycheck::role_word(record).unwrap_or_else(|| "none recorded".into());
    let beacon = seat_arm(seat, record, &setting);
    let pane_woken = beacon.is_none();
    let (arm, expiry) = beacon.map_or_else(|| (PANE_WOKEN_ARM.to_owned(), PANE_WOKEN_EXPIRY), |b| (b.call, b.expiry));
    let room_shown = room.clone().unwrap_or_else(|| "derived at join (`fleet chat seats` shows it)".into());
    let room_flag = match room.as_deref() { None | Some("main") => String::new(), Some(r) => format!(" --room {r}") };
    let fields: [(&str, &str); 6] = [("seat", seat), ("role", &role), ("room", &room_shown), ("room_flag", &room_flag), ("arm", &arm), ("expiry", expiry)];
    // The `{lanes}` field is retired with the lane-plan memo: an override that still names it renders the placeholder
    // as written, never a stale file's line.
    let posture = if pm {
        let mut lines = ["seats.brief_pm_line", "seats.brief_team_line"].map(|k| text_of(setting(k)).unwrap_or_default()).to_vec();
        lines.extend(list_of(setting("seats.brief_pm_lines")));
        lines
    } else {
        list_of(setting("seats.brief_worker_lines"))
    };
    let steps = list_of(setting(if rearm { "seats.brief_rearm_steps" } else { "seats.brief_steps" }));
    let mut lines: Vec<String> = steps.iter().map(|l| pyfmt(l, &fields)).collect();
    if rearm {
        lines.push(text_of(setting("seats.brief_rearm_resume")).unwrap_or_default());
        lines.extend(posture);
    } else {
        let at = lines.len().min(1);
        lines.splice(at..at, posture);
    }
    if let Some(mark) = crate::record::test_mark(record) {
        let until = crate::record::epoch_ts(mark.until).unwrap_or_else(|| mark.until.to_string());
        let for_what = mark.for_what.as_deref().unwrap_or("a test");
        lines.push(format!("You are a TEST seat for {for_what}, ending {until}. At {until} run `fleet seat stop {seat}`; a test seat stops itself at its end."));
    }
    let claude = matches!(record.get("harness").and_then(Value::as_str), Some(crate::recipe::CLAUDE_NATIVE | crate::recipe::CLAUDE_PROXY));
    if !crate::record::is_test_seat(record) && traits.on(role_traits::GOAL_LOOP)
        && crate::recipe::program_row(record).is_some_and(|row| row.own_loop)
    {
        let period = traits.get(role_traits::GOAL_PERIOD).value;
        let prompt = text_of(setting("goals.refresh_prompt")).unwrap_or_default().replace("<room>", room.as_deref().unwrap_or("main")).replace("<seat>", seat);
        lines.push(pyfmt(&text_of(setting("seats.brief_goal_refresh_step")).unwrap_or_default(), &[("goal_period", &period), ("goal_prompt", &prompt)]));
    }
    if claude {
        lines.push(recut_line(seat));
        if let Some(said) = connector_line(seat, record, &setting) { lines.push(said); }
    }
    let mut face_ask = None;
    let ask = setting("face.ask_boot").is_none_or(|v| v.as_bool().unwrap_or(true) && !v.is_null());
    if ask {
        let worn = match crate::identity::faces_read(&crate::identity::path_for(&inp.global.join(".state"))) {
            crate::identity::FacesRead::Read(rows) => crate::identity::has(&rows, inp.key_hex, Some(seat)),
            _ => false,
        };
        if !worn {
            let template = text_of(setting("seats.brief_face_line")).unwrap_or_default();
            face_ask = Some(if template.contains("{seat}") { pyfmt(&template, &[("seat", seat)]) } else { template });
        }
    }
    let candidates = candidates(inp.global);
    if let Some(beacon) = seat_arm(&shell_quote(seat), record, &setting) {
        lines.push(if beacon.warm {
            format!("At session start, arm `{}` with your native streaming monitor in this main conversation; each row arrives as its event; {}. Keep peer-wake arrival framing intact.", beacon.command, crate::wake::waiters::REARM_WHEN)
        } else {
            format!("At session start, arm `{}` with your native background tool in this main conversation; re-arm after it exits. Keep peer-wake arrival framing intact.", beacon.command)
        });
    } else {
        lines.push("This seat is pane-woken: arm no `fleet chat wait`; your CLI starts no turn when a background command ends. Fleet reaches you through your pane; read `fleet chat read --dm` and your room at the start of each turn and before you stop. Keep peer-wake arrival framing intact.".to_owned());
    }
    let mut notes = Vec::new();
    if rearm && record.get("harness").and_then(Value::as_str) == Some(crate::recipe::VENDOR_CLI) {
        notes.push("fleet seat boot-brief: its brief rendered, but no matching current first-turn intent was acknowledged; delivery remains UNKNOWN".to_owned());
    }
    let mut out = CliAnswer::out(0, lines.into_iter().chain(candidates).chain(face_ask).collect());
    if rearm && !pane_woken {
        match inp.waiter.as_ref() {
            Some(w) if w.live > 0 => notes.push(format!(
                "re-armed: {} live waiter(s) for {seat} (census verdict {})",
                w.live, w.verdict
            )),
            Some(w) => out.lines.insert(0, format!(
                "Your inbox beacon is NOT armed (census verdict {}), and only this conversation can arm it. Make this call now: {arm}",
                w.verdict
            )),
            None => {
                out.rc = 1;
                out.notes.push(format!(
                    "NOT re-armed, UNKNOWN: no beacon census was read for {seat}, so no waiter is proved; run: {arm}"
                ));
            }
        }
    }
    out.notes.extend(notes);
    out
}

use fleetd_infra::shell::quote as shell_quote;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pyfmt_fills_known_fields_and_keeps_braces() {
        assert_eq!(pyfmt("a {seat} {{x}} {other}", &[("seat", "s")]), "a s {x} {other}");
    }

    #[test]
    fn show_is_moved_with_redirect_text() {
        let a = moved("show").expect("show is MOVED");
        assert_eq!(a.rc, 2);
        assert_eq!(a.notes, vec!["fleet seat show: not in 0.1 as its own verb; `fleet seat where <seat>` and `fleet seat state <seat>`".to_owned()]);
        assert!(moved("list").is_none());
    }

    fn boot_lines_at_with_settings(record: Value, label: &str, seat: &str, rearm: bool, setting: &dyn Fn(&str) -> Option<Value>) -> Vec<String> {
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let global = std::env::temp_dir().join(format!("fleetd-seats-boot-brief-{label}-{}-{stamp}", std::process::id()));
        std::fs::create_dir_all(global.join(".state")).unwrap();
        let record = record.as_object().unwrap().clone();
        let env = Map::new();
        let inputs = BriefInputs { seat, record: &record, env: &env, key_hex: None, global: &global, setting, now: 0.0, waiter: None };
        let answer = boot_brief(&inputs, rearm);
        let _ = std::fs::remove_dir_all(&global);
        answer.lines
    }

    fn boot_lines_with_settings(record: Value, label: &str, rearm: bool, setting: &dyn Fn(&str) -> Option<Value>) -> Vec<String> {
        boot_lines_at_with_settings(record, label, "seat-a", rearm, setting)
    }

    fn boot_lines_at(record: Value, label: &str, seat: &str) -> Vec<String> {
        boot_lines_at_with_settings(record, label, seat, true, &|_| None)
    }

    fn boot_lines(record: Value, label: &str) -> Vec<String> {
        boot_lines_at(record, label, "seat-a")
    }

    #[test]
    fn boot_brief_tells_a_pane_woken_vendor_seat_to_arm_no_waiter() {
        let lines = boot_lines(serde_json::json!({"harness": crate::recipe::VENDOR_CLI, "cli": "devin"}), "pane");
        assert!(lines.iter().any(|line| line.contains("arm no `fleet chat wait`") && line.contains("through your pane")), "pane-woken brief lines: {lines:?}");
        assert!(!lines.iter().any(|line| line.contains("arm `fleet chat wait --seat")), "pane-woken brief must not arm a waiter: {lines:?}");
    }

    #[test]
    fn boot_brief_keeps_the_waiter_arm_for_a_hooked_claude_seat() {
        let lines = boot_lines(serde_json::json!({"harness": crate::recipe::CLAUDE_NATIVE}), "hooked");
        assert!(lines.iter().any(|line| line.contains("arm `fleet chat wait --seat seat-a`") && line.contains("re-arm after it exits")), "hooked brief lines: {lines:?}");
    }

    #[test]
    fn boot_brief_keeps_the_waiter_arm_for_a_self_waking_vendor_family() {
        let lines = boot_lines(serde_json::json!({"harness": crate::recipe::VENDOR_CLI, "cli": "agy"}), "self-waking");
        assert!(lines.iter().any(|line| line.contains("arm `fleet chat wait --seat seat-a`") && line.contains("re-arm after it exits")), "self-waking vendor brief lines: {lines:?}");
    }

    #[test]
    fn boot_brief_tells_a_test_seat_it_is_one_and_when_it_ends() {
        let lines = boot_lines(serde_json::json!({"harness": crate::recipe::VENDOR_CLI, "cli": "devin",
            "test": {"for": "stand-in for task/24738", "until": 1767225600.0}}), "test-mark");
        assert!(lines.iter().any(|line| line.contains("You are a TEST seat for stand-in for task/24738, ending 2026-01-01T00:00:00Z.")
            && line.contains("run `fleet seat stop seat-a`")), "test brief lines: {lines:?}");
        let plain = boot_lines(serde_json::json!({"harness": crate::recipe::VENDOR_CLI, "cli": "devin"}), "no-mark");
        assert!(!plain.iter().any(|line| line.contains("TEST seat")), "an unmarked seat's brief names no test: {plain:?}");
    }

    /// The owner's sentence: what a role does is a setting, not a code change. No source names `front-door`; its row
    /// alone decides its goal loop and its brief's lines, a seat's own row beats its role's, and a role with no row, or
    /// a seat with no role, reads the default.
    #[test]
    fn a_role_a_setting_alone_names_gets_its_brief_and_loop() {
        let setting = |key: &str| -> Option<Value> {
            match key {
                "seats.role_traits" => Some(serde_json::json!(["*=goal_loop:on,goal_period:6h", "front-door=goal_loop:off,brief:worker", "seat:seat-b=goal_loop:on,goal_period:1h", "seat:seat-c=as:front-door"])),
                "seats.brief_steps" => Some(serde_json::json!(["Seat {seat}, role {role}."])),
                "seats.brief_pm_line" => Some(serde_json::json!("Own it.")),
                "seats.brief_worker_lines" => Some(serde_json::json!(["Answer it."])),
                "seats.brief_goal_refresh_step" => Some(serde_json::json!("LOOP {goal_period}")),
                _ => None,
            }
        };
        let brief = |seat: &str, role: Value| boot_lines_at_with_settings(serde_json::json!({"harness": crate::recipe::CLAUDE_NATIVE, "role": role}), "traits", seat, false, &setting);
        let loops = |lines: &[String]| lines.iter().find(|l| l.starts_with("LOOP")).cloned();
        let front = brief("seat-a", "front-door".into());
        assert_eq!(loops(&front), None, "{front:?}");
        assert!(front.contains(&"Answer it.".to_owned()) && !front.contains(&"Own it.".to_owned()), "{front:?}");
        assert_eq!(front[0], "Seat seat-a, role front-door.");
        assert_eq!(loops(&brief("seat-b", "front-door".into())).as_deref(), Some("LOOP 1h"));
        // A seat that only behaves by a role is still told the role its record names.
        let borrowed = brief("seat-c", "lead".into());
        assert_eq!((loops(&borrowed), borrowed[0].as_str()), (None, "Seat seat-c, role lead."), "{borrowed:?}");
        for role in ["lead", "worker", "piper"] {
            let lines = brief("seat-a", role.into());
            assert_eq!(loops(&lines).as_deref(), Some("LOOP 6h"), "{role}: {lines:?}");
            assert!(lines.contains(&"Own it.".to_owned()), "{role}: {lines:?}");
        }
    }

    #[test]
    fn a_program_without_its_own_loop_gets_no_boot_goal_line() {
        let setting = |key: &str| -> Option<Value> {
            match key {
                "seats.role_traits" => Some(serde_json::json!(["*=goal_loop:on,goal_period:6h"])),
                "seats.brief_goal_refresh_step" => Some(serde_json::json!("LOOP {goal_period} {goal_prompt}")),
                "goals.refresh_prompt" => Some(serde_json::json!("prompt for <seat> in <room>")),
                _ => None,
            }
        };
        for (label, record) in [
            ("agy", serde_json::json!({"harness": crate::recipe::VENDOR_CLI, "cli": "agy", "role": "lead"})),
            ("devin", serde_json::json!({"harness": crate::recipe::VENDOR_CLI, "cli": "devin", "role": "lead"})),
            ("vendor", serde_json::json!({"harness": crate::recipe::VENDOR_CLI, "role": "lead"})),
        ] {
            let lines = boot_lines_with_settings(record, label, false, &setting);
            assert!(!lines.iter().any(|l| l.contains("LOOP")), "{label}: a program without its own loop arms nothing at boot: {lines:?}");
        }
        for harness in [crate::recipe::CLAUDE_NATIVE, crate::recipe::CLAUDE_PROXY] {
            let lines = boot_lines_with_settings(serde_json::json!({"harness": harness, "role": "lead"}), "claude", false, &setting);
            assert!(lines.iter().any(|l| l == "LOOP 6h prompt for seat-a in main"), "{harness}: today's line, unchanged: {lines:?}");
        }
    }

    #[test]
    fn a_brief_names_the_recorded_role_and_says_when_none_is() {
        let setting = |key: &str| (key == "seats.brief_steps" || key == "seats.brief_rearm_steps").then(|| serde_json::json!(["Seat {seat}, role {role}."]));
        for (role, named) in [("expert".into(), "expert"), ("worker".into(), "worker"), ("lead".into(), "lead"), (Value::Null, "none recorded"), ("".into(), "none recorded")] {
            for rearm in [false, true] {
                let lines = boot_lines_at_with_settings(serde_json::json!({"harness": crate::recipe::CLAUDE_NATIVE, "role": role}), "named", "seat-a", rearm, &setting);
                assert_eq!(lines[0], format!("Seat seat-a, role {named}."), "rearm {rearm}");
            }
        }
    }

    #[test]
    fn rearm_refuses_unless_a_waiter_is_proved_live() {
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let global = std::env::temp_dir().join(format!("fleetd-seats-rearm-{}", stamp));
        std::fs::create_dir_all(global.join(".state")).unwrap();
        let record: Map<String, Value> = serde_json::json!({"harness": crate::recipe::CLAUDE_NATIVE}).as_object().unwrap().clone();
        let env = Map::new();
        let setting = |key: &str| -> Option<Value> {
            match key {
                "seats.brief_rearm_steps" => Some(serde_json::json!(["Resume {seat}."])),
                "beacons.arm_recipes" => Some(serde_json::json!(["claude-native=fleet chat wait --seat {seat} --replace --follow"])),
                "beacons.lease_s" => Some(serde_json::json!(600)),
                _ => None,
            }
        };
        let run = |waiter: Option<WaiterProof>| {
            let inputs = BriefInputs { seat: "seat-a", record: &record, env: &env, key_hex: None, global: &global, setting: &setting, now: 0.0, waiter };
            boot_brief(&inputs, true)
        };
        let dead = run(Some(WaiterProof { live: 0, verdict: "DEAF".into() }));
        assert!(dead.rc == 0 && dead.lines[0].contains("NOT armed") && dead.lines[0].contains("Monitor(command: \"fleet chat wait --seat seat-a"), "{dead:?}");
        assert!(!dead.notes.iter().any(|n| n.contains("re-armed")), "no waiter, no claim: {:?}", dead.notes);
        let unknown = run(None);
        assert_eq!(unknown.rc, 1, "an unread census is UNKNOWN, refused: {unknown:?}");
        assert!(unknown.notes.iter().any(|n| n.contains("UNKNOWN")), "{:?}", unknown.notes);
        let live = run(Some(WaiterProof { live: 2, verdict: "LIVE".into() }));
        assert_eq!(live.rc, 0, "a proved waiter passes: {live:?}");
        assert!(live.notes.iter().any(|n| n.contains("re-armed") && n.contains("2 live waiter")), "{:?}", live.notes);
        let _ = std::fs::remove_dir_all(&global);
    }

    #[test]
    fn boot_brief_parity_input_hashes_expected_outcome() {
        let devin = boot_lines_at(serde_json::json!({"harness": crate::recipe::VENDOR_CLI, "cli": "devin"}), "parity-devin", "fixture-seat")
            .iter().any(|line| line.contains("arm `fleet chat wait --seat fixture-seat`"));
        let agy = boot_lines_at(serde_json::json!({"harness": crate::recipe::VENDOR_CLI, "cli": "agy"}), "parity-agy", "fixture-seat")
            .iter().any(|line| line.contains("arm `fleet chat wait --seat fixture-seat`"));
        let outcome = serde_json::json!({"devin_waiter_arm": devin, "agy_waiter_arm": agy});
        let normalized = fleetd_infra::pyjson::dumps_value_compact_utf8(&outcome, true);
        let digest = fleetd_infra::crypto::sha256_hex(normalized.as_bytes());
        println!("{normalized}\nsha256:{digest}");
        assert_eq!(normalized, "{\"agy_waiter_arm\":true,\"devin_waiter_arm\":false}");
        assert_eq!(digest, "b2669bf3e9113a59a44a5d2bacf1dbb0011351f6b49c5e5252be7e08a860d491");
    }

    #[test]
    fn boot_brief_custom_brief_steps_never_leaks_waiter_arm_or_expiry_to_pane_woken_seat() {
        let record = serde_json::json!({"harness": crate::recipe::VENDOR_CLI, "cli": "devin"});
        for (mode_label, beacon_mode) in [("default", None), ("burst", Some("burst"))] {
            let setting = |key: &str| -> Option<Value> {
                match key {
                    "seats.brief_steps" => Some(serde_json::json!(["Start {seat}: {arm}", "Expiry: {expiry}"])),
                    "seats.brief_rearm_steps" => Some(serde_json::json!(["Resume {seat}: {arm}", "Expiry: {expiry}"])),
                    "seats_advice.beacon_mode" => beacon_mode.map(|m| Value::String(m.to_owned())),
                    _ => None,
                }
            };
            for rearm in [false, true] {
                let tag = format!("pane-custom-{mode_label}-{}", if rearm { "rearm" } else { "fresh" });
                let lines = boot_lines_with_settings(record.clone(), &tag, rearm, &setting);
                let step = &lines[0];
                let expiry_line = lines.iter().find(|l| l.starts_with("Expiry: ")).expect("custom expiry step missing");
                assert!(
                    step.contains("arm no `fleet chat wait`") && step.contains("pane-woken"),
                    "{tag}: custom {{arm}} must reflect pane-woken semantics: {step:?}"
                );
                assert!(
                    expiry_line.contains("pane-woken") && expiry_line.contains("fleet chat read --dm"),
                    "{tag}: custom {{expiry}} must reflect pane-woken semantics: {expiry_line:?}"
                );
                for forbidden in ["Bash(", "Monitor(", "fleet chat wait --seat", "run_in_background", "--follow", "one-shot:", "WARM:", "re-arm"] {
                    assert!(
                        !lines.iter().any(|l| l.contains(forbidden)),
                        "{tag}: pane-woken brief must not leak {forbidden:?}: {lines:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn boot_brief_custom_brief_steps_keeps_waiter_arm_and_expiry_for_hooked_and_self_waking_seats() {
        let records = [
            ("hooked", serde_json::json!({"harness": crate::recipe::CLAUDE_NATIVE})),
            ("self-waking", serde_json::json!({"harness": crate::recipe::VENDOR_CLI, "cli": "agy"})),
        ];
        for (seat_label, record) in records {
            for (mode_label, beacon_mode) in [("default", None), ("burst", Some("burst"))] {
                let setting = |key: &str| -> Option<Value> {
                    match key {
                        "seats.brief_steps" => Some(serde_json::json!(["Start {seat}: {arm}", "Expiry: {expiry}"])),
                        "seats.brief_rearm_steps" => Some(serde_json::json!(["Resume {seat}: {arm}", "Expiry: {expiry}"])),
                        "seats_advice.beacon_mode" => beacon_mode.map(|m| Value::String(m.to_owned())),
                        _ => None,
                    }
                };
                for rearm in [false, true] {
                    let tag = format!("{seat_label}-custom-{mode_label}-{}", if rearm { "rearm" } else { "fresh" });
                    let lines = boot_lines_with_settings(record.clone(), &tag, rearm, &setting);
                    let step = &lines[0];
                    let expiry_line = lines.iter().find(|l| l.starts_with("Expiry: ")).expect("custom expiry step missing");
                    if beacon_mode == Some("burst") && seat_label == "hooked" {
                        assert!(
                            step.contains("Monitor(command: \"fleet chat wait --seat seat-a --follow\""),
                            "{tag}: burst {{arm}} missing Monitor call: {step:?}"
                        );
                        assert!(
                            expiry_line.contains(crate::wake::waiters::WARM_EXPIRY),
                            "{tag}: burst {{expiry}} missing burst rule: {expiry_line:?}"
                        );
                    } else {
                        assert!(
                            step.contains("Bash(command: \"fleet chat wait --seat seat-a\", run_in_background: true)"),
                            "{tag}: default {{arm}} missing Bash call: {step:?}"
                        );
                        assert!(
                            expiry_line.contains(crate::wake::waiters::ONE_SHOT_EXPIRY),
                            "{tag}: default {{expiry}} missing one-shot rule: {expiry_line:?}"
                        );
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod hardening_w3_tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn candidates_refuses_symlink_and_fifo() {
        let base = std::env::temp_dir().join(format!("fleetd-seats-w3-seatwords-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let global = base.join("global");
        let state = global.join(".state");
        std::fs::create_dir_all(&state).unwrap();
        let outside = base.join("outside.sqlite");
        let conn = rusqlite::Connection::open(&outside).unwrap();
        conn.execute("CREATE TABLE nouns (key TEXT, value TEXT)", []).unwrap();
        let row = serde_json::json!({"text": "leaked-candidate"}).to_string();
        conn.execute("INSERT INTO nouns VALUES ('candidate:1', ?1)", rusqlite::params![row]).unwrap();
        drop(conn);
        let db = state.join("owner-actuators.sqlite");
        std::os::unix::fs::symlink(&outside, &db).unwrap();
        let got = candidates(&global);
        assert_eq!(got.len(), 1);
        assert!(got[0].starts_with("candidates omitted:"), "symlink must not be followed: {got:?}");
        std::fs::remove_file(&db).unwrap();
        assert!(std::process::Command::new("mkfifo").arg(&db).status().unwrap().success());
        let g = global.clone();
        let (tx, rx) = mpsc::channel();
        let handle = std::thread::spawn(move || {
            let _ = tx.send(candidates(&g));
        });
        let got_fifo = match rx.recv_timeout(Duration::from_secs(1)) {
            Ok(v) => {
                let _ = handle.join();
                v
            }
            Err(_) => {
                let _ = std::fs::OpenOptions::new().write(true).open(&db);
                let _ = handle.join();
                panic!("candidates blocked on FIFO");
            }
        };
        assert_eq!(got_fifo.len(), 1);
        assert!(got_fifo[0].starts_with("candidates omitted:"), "FIFO must fail closed: {got_fifo:?}");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// The face ask (owner: each seat invents its own face and claims it once; fleet never picks one): a seat that wears
    /// no face is told to claim one with `fleet seat face`, by the shipped line, and a seat that wears one is not.
    #[test]
    fn boot_brief_asks_a_faceless_seat_to_claim_its_face_and_not_one_that_wears_one() {
        let shipped = crate::duty::settings::shipped_defaults();
        let setting = |key: &str| shipped.get(key).cloned();
        let key = "c3".repeat(32);
        let brief = |faces: Option<Value>, label: &str| -> Vec<String> {
            let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
            let global = std::env::temp_dir().join(format!("fleetd-seats-face-ask-{label}-{}-{stamp}", std::process::id()));
            std::fs::create_dir_all(global.join(".state")).unwrap();
            if let Some(doc) = faces { std::fs::write(global.join(".state/faces.json"), doc.to_string()).unwrap(); }
            let record = serde_json::json!({"harness": crate::recipe::CLAUDE_NATIVE}).as_object().unwrap().clone();
            let env = Map::new();
            let inputs = BriefInputs { seat: "seat-a", record: &record, env: &env, key_hex: Some(&key), global: &global, setting: &setting, now: 0.0, waiter: None };
            let lines = boot_brief(&inputs, true).lines;
            let _ = std::fs::remove_dir_all(&global);
            lines
        };
        let asks = |lines: &[String]| lines.iter().any(|l| l.contains("fleet seat face <glyph>"));
        let faceless = brief(None, "none");
        assert!(asks(&faceless[faceless.len() - 1..]), "a new seat with no face is told to claim one, last: {faceless:?}");
        let worn = brief(Some(serde_json::json!({ key.clone(): {"name": "seat-a", "face": "(o_o)"} })), "worn");
        assert!(!asks(&worn), "a seat that wears a face is not told: {worn:?}");
        let other = brief(Some(serde_json::json!({ "d4".repeat(32): {"name": "seat-b", "face": "(o_o)"} })), "other");
        assert!(asks(&other), "another seat's face is not this seat's: {other:?}");
    }

    #[test]
    fn test_seat_gets_no_goal_loop() {
        let mut shipped = crate::duty::settings::shipped_defaults().clone();
        shipped.insert(fleetd_infra::role_traits::KEY.into(), serde_json::json!(["*=goal_loop:on,goal_period:1h,reviews:on,brief:worker,offers:on,effort:high"]));
        let setting = |key: &str| shipped.get(key).cloned();
        let global = std::env::temp_dir().join(format!("fleetd-seats-test-goal-14838-{}", std::process::id()));
        std::fs::create_dir_all(global.join(".state")).unwrap();
        let env = Map::new();
        for (seat, rec) in [
            ("standin-a", serde_json::json!({"harness": crate::recipe::CLAUDE_NATIVE, "test": {"for": "verify", "until": 1798185707.0}})),
            ("standin-b", serde_json::json!({"harness": crate::recipe::CLAUDE_NATIVE, "title": "standin (TEST seat)"})),
        ] {
            let map = rec.as_object().unwrap();
            let lines = boot_brief(&BriefInputs { seat, record: map, env: &env, key_hex: None, global: &global, setting: &setting, now: 0.0, waiter: None }, false).lines;
            assert!(!lines.iter().any(|l| l.contains("goal") || l.contains("1h")), "TEST seat {seat} must arm no goal loop: {lines:?}");
        }
        let real = serde_json::json!({"harness": crate::recipe::CLAUDE_NATIVE, "title": "worker"}).as_object().unwrap().clone();
        let real_lines = boot_brief(&BriefInputs { seat: "real-seat", record: &real, env: &env, key_hex: None, global: &global, setting: &setting, now: 0.0, waiter: None }, false).lines;
        assert!(real_lines.iter().any(|l| l.contains("1h")), "control: non-TEST seat arms goal loop: {real_lines:?}");
        let _ = std::fs::remove_dir_all(&global);
    }
}
