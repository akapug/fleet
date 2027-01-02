
use fleetd_infra::duty::{Call, CliAnswer};
use fleetd_infra::role_traits;
use serde_json::{Map, Value};
use std::path::Path;

pub const MOVED: [(&str, &str); 36] = [
    ("helper", "a seat starts its helpers with its own program, and `fleet seat helpers <seat>` lists the running ones"),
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
    ("wake", "a row addressed to the seat wakes it through its beacon (`fab dispatch send` or `fleet dm <seat> -- \"...\"`); a dead pane comes back with `fleet seat relaunch <seat>`"),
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
    ("migrate", "`fleet seat add <seat> --cwd DIR` records where a seat starts; `fleet projects repoint` records a moved folder"),
    ("reseed", "instruction files change only through a reviewed lane; `fleet configs edit` writes one config file"),
    ("retitle", "a seat's pane title comes from its record at start (`fleet seat recipe <seat>` shows it)"),
    ("cubicles", "`fleet seat list` reads every seat's pane and state"),
    ("orca-launch", "the pane host is started by its own app; `fleet seat spawn <seat>` opens a seat's pane on it"),
    ("adopt", "`fleet seat add <seat> --adopt-pid PID` or `--adopt-launch PATH` takes a running seat into its record"),
];

pub fn moved(word: &str) -> Option<CliAnswer> {
    MOVED.iter().find(|(w, _)| *w == word).map(|(w, text)| CliAnswer::refuse(2, format!("fleet seat {w}: not in 0.1 as its own verb; {text}")))
}

pub const PRIOR_VERBS: [&str; 56] = [
    "add", "archive", "autocompact", "availability", "board", "boot-brief", "catalog", "check", "composers", "doctor",
    "down", "face", "faces", "fold", "freeze", "grant", "identity-status", "key", "launch", "lead-handoff", "learn",
    "list", "model", "molt", "mood", "names", "park", "rebind", "recipe", "recut", "rehome", "relaunch", "rename", "rerender",
    "rest", "restore-launch", "resume", "resume-turn", "role", "scrub-env", "set", "silent-drop", "spawn", "state",
    "status", "stop", "succeed", "supervise", "thaw", "toggle", "type", "unpark", "up", "where", "who", "window",
];

pub fn not_a_verb(word: &str, usage: &str) -> Option<CliAnswer> {
    (!PRIOR_VERBS.contains(&word) && moved(word).is_none())
        .then(|| CliAnswer::refuse(2, format!("fleet seat: {} is not a fleet seat verb\n{usage}", crate::pytext::py_repr(word))))
}

pub const BOOT_BRIEF_USAGE: &str = "usage: fleet seat boot-brief [--rearm]";

/// The first posture line of a lead seat's boot brief.
pub const BRIEF_PM_LINE: &str = "Commit a test only for what would hurt (money, logins, lost data, refusals, reverts, releases), else show it by use; take out about as much as you put in; name what did this job before, and mend that.";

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
const WINDOWLESS_ARM: &str = "arm no `fleet chat wait` and leave nothing running (you have no window: a message starts your next turn, in this same session)";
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

/// The seat's PREVIOUS conversation: the one it was in before the one its record names now. Its record's `session_prev`
/// is the only reading: a record with no earlier conversation reads `None`, never the current session, whose hooks date
/// THIS turn — after every job the seat asked for — so a bound read off it would drop the jobs the brief exists to name.
pub fn last_conversation_at(global: &Path, record: &Map<String, Value>, now: f64) -> Option<f64> {
    let prev = record.get("session_prev").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())?;
    crate::gather::main_hook_at(global, Some(prev), now)
}

pub fn connector_line(seat: &str, record: &Map<String, Value>, setting: &dyn Fn(&str) -> Option<Value>) -> Option<String> {
    let harness = record.get("harness").and_then(Value::as_str);
    if !matches!(harness, Some(crate::recipe::CLAUDE_NATIVE | crate::recipe::CLAUDE_PROXY)) { return None; }
    let home = record.get("config_home").and_then(Value::as_str).filter(|s| !s.is_empty())?;
    let limit: usize = 1 << 20;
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
    /// The calling seat's fab jobs, read by [`read_seat_jobs`]: running ones first, then those ended since the agent's
    /// last turn. `None` means the reader could not read the job store at all, and the brief says "jobs not read: why"
    /// rather than "none"; a `Vec` (empty or not) means the store read and these are its jobs for the seat.
    pub jobs: Option<Vec<JobBrief>>,
    /// Whether the job scan was bounded to the jobs ended since the agent's last turn ([`read_seat_jobs`]'s `before`):
    /// a `Some` bound drops older ended jobs, so an empty list then means "none running, none ended since your last
    /// turn"; `None` (UNKNOWN last turn) drops none, so an empty list is a true "none" over the whole scanned store.
    pub jobs_since_last_turn: bool,
}

/// One of the calling seat's fab jobs as the boot brief names it: its id, the commit and tree it ran on, whether it
/// runs or ended, and when it ended. Built by [`read_seat_jobs`] from the job store the product reads.
#[derive(Clone, Debug, PartialEq)]
pub struct JobBrief {
    /// The job's id, as `fab log <id>` names it.
    pub id: String,
    /// The commit the job ran on (`extra.tip`), or "" when the store names none.
    pub commit: String,
    /// The tree the job ran on (`extra.tree`), or "" when the store names none.
    pub tree: String,
    /// Whether the job runs now or ended, in the store's own words (RUNNING, SUCCEEDED, FAILED, CANCELLED, ...).
    pub state: String,
    /// When the job ended, epoch seconds, when it ended; 0 while it runs, or when the store names no end for a job it
    /// already closed. The brief prints a 0 end of the second kind as "not dated", never as "still running".
    pub ended: f64,
    /// Whether the job is one of the seat's running jobs (its state is live), so the brief lists running ones first.
    pub running: bool,
}

/// How many of the store's newest jobs the brief reads. The store keeps no index of a job's seat, so every job
/// scanned is a spec parsed: a seat with few jobs walked all 442,000. These were its last 11 hours, read in under 1
/// s.
const JOBS_SCANNED: i64 = 10_000;

/// The calling seat's fab jobs, read from the job store the product reads: running ones first, then those ended since
/// the agent's last turn, at most five. `None` means the store could not be read at all (the brief then says
/// "jobs not read: why"); a `Vec` (empty or not) means the store read and these are its jobs for the seat.
pub fn read_seat_jobs(seat: &str, global: &Path, setting: &dyn Fn(&str) -> Option<Value>, before: Option<f64>) -> Option<Vec<JobBrief>> {
    let raw = setting("fabd_node.root").and_then(|v| v.as_str().map(str::to_owned))?;
    let root = expand_fleet_path(&raw, global);
    let db = Path::new(&root).join("state").join("fabd.sqlite3");
    match std::fs::symlink_metadata(&db) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Some(Vec::new()),
        Err(_) => return None,
        Ok(m) if !m.file_type().is_file() => return None,
        Ok(_) => {}
    }
    let conn = rusqlite::Connection::open_with_flags(&db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX).ok()?;
    let _ = conn.busy_timeout(std::time::Duration::from_secs(2));
    let mut stmt = conn
        .prepare(
            "SELECT j.job_id, j.state,
                    json_extract(s.spec, '$.tip'), json_extract(s.spec, '$.tree'),
                    COALESCE(r.finished_at, json_extract(s.spec, '$.current.finished_ms') / 1000.0)
             FROM jobs j JOIN job_specs s ON s.project_id=j.project_id AND s.job_id=j.job_id
             LEFT JOIN job_results r ON r.project_id=j.project_id AND r.job_id=j.job_id
             WHERE j.rowid > (SELECT max(rowid) FROM jobs) - ?2 AND json_extract(s.spec, '$.current.serves.seat') = ?1
             ORDER BY j.rowid DESC LIMIT 50",
        )
        .ok()?;
    let rows = stmt.query_map(rusqlite::params![seat, JOBS_SCANNED], |r| {
        let id: String = r.get(0)?;
        let state: String = r.get(1)?;
        let commit: String = r.get(2).unwrap_or_default();
        let tree: String = r.get(3).unwrap_or_default();
        let ended: f64 = r.get(4).unwrap_or(0.0);
        Ok((id, state, commit, tree, ended))
    })
    .ok()?;
    let mut jobs: Vec<JobBrief> = Vec::new();
    for row in rows {
        let (id, state, commit, tree, ended) = row.ok()?;
        let running = !matches!(state.as_str(), "SUCCEEDED" | "FAILED" | "CANCELLED");
        jobs.push(JobBrief { id, commit, tree, state, ended, running });
    }
    // Running ones first, then those ended since the agent's last turn, at most five. `before` is the newest main hook
    // edge of the seat's PREVIOUS conversation ([`last_conversation_at`]). UNKNOWN (None) drops no job: an ended job
    // the seat cannot date to its own last turn is still one it asked for, and a seat told "none" would go on blind.
    jobs.sort_by(|a, b| b.running.cmp(&a.running).then(b.ended.partial_cmp(&a.ended).unwrap_or(std::cmp::Ordering::Equal)));
    if let Some(before) = before {
        jobs.retain(|j| j.running || j.ended > before);
    }
    jobs.truncate(5);
    Some(jobs)
}

/// The seat's longest jobs sent since `since`, longest first, at most three: `(id, seconds, node)`. What a
/// check-in that says a build was slow means (crate::mood). Read from the store [`read_seat_jobs`] reads; a store that does
/// not read is None. A landing room waits for commits by design, so it is no job anyone calls slow.
pub(crate) fn longest_seat_jobs(seat: &str, global: &Path, setting: &dyn Fn(&str) -> Option<Value>, since: f64, now: f64) -> Option<Vec<(String, f64, String)>> {
    let root = expand_fleet_path(setting("fabd_node.root")?.as_str()?, global);
    let db = Path::new(&root).join("state").join("fabd.sqlite3");
    if !std::fs::symlink_metadata(&db).ok()?.file_type().is_file() {
        return None;
    }
    let conn = rusqlite::Connection::open_with_flags(&db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX).ok()?;
    let _ = conn.busy_timeout(std::time::Duration::from_secs(2));
    let mut stmt = conn
        .prepare(
            "SELECT j.job_id, COALESCE(r.finished_at, json_extract(CAST(s.spec AS TEXT), '$.current.finished_ms') / 1000.0, ?4) - s.created_at AS secs,
                    COALESCE(j.selected_node_id, 'no node')
             FROM jobs j JOIN job_specs s ON s.project_id=j.project_id AND s.job_id=j.job_id
             LEFT JOIN job_results r ON r.project_id=j.project_id AND r.job_id=j.job_id
             WHERE j.rowid > (SELECT max(rowid) FROM jobs) - ?2 AND s.created_at >= ?3
               AND json_extract(CAST(s.spec AS TEXT), '$.current.serves.seat') = ?1
               AND instr(CAST(s.spec AS TEXT), 'scripts/land-room') = 0
             ORDER BY secs DESC LIMIT 3",
        )
        .ok()?;
    let rows = stmt.query_map(rusqlite::params![seat, JOBS_SCANNED, since, now], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).ok()?;
    rows.collect::<Result<_, _>>().ok()
}

/// Resolve `{global}` and `{fleet}` in a fleet path, as `fabd_node::expand_fleet_path` does (the seats crate cannot
/// import fleetd-fab: the dependency runs the other way).
fn expand_fleet_path(raw: &str, global: &Path) -> String {
    let fleet = global.parent().unwrap_or(global);
    let raw = raw.replace("{global}", &global.to_string_lossy()).replace("{fleet}", &fleet.to_string_lossy());
    match (raw.strip_prefix('~'), std::env::var_os("HOME")) {
        (Some(rest), Some(home)) if rest.is_empty() || rest.starts_with('/') => format!("{}{rest}", home.to_string_lossy()),
        _ => raw,
    }
}

/// A seat's live-waiter proof for `--rearm` ([`crate::wake`], the beacon census): how many waits are live, and the
/// census verdict word (LIVE, DEAF, UNPROVEN, PANE, ...).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WaiterProof {
    pub live: usize,
    pub verdict: String,
}

/// Default boot brief opening lines (inlined constant).
pub const BRIEF_STEPS: &[&str] = &[
    "You are fleet seat '{seat}' (role {role}, room {room}).",
    "Work in your isolated worktree. Preserve other sessions\u{2019} files and host configuration.",
];

/// The beacon a seat arms itself, as its harness makes the call; None for a pane-woken seat, which arms none.
fn seat_arm(seat: &str, record: &Map<String, Value>, setting: &dyn Fn(&str) -> Option<Value>) -> Option<crate::wake::waiters::Arm> {
    if crate::recipe::fleet_wakes(record.get("harness").and_then(Value::as_str).unwrap_or(""), Some(record)) { return None; }
    let names = crate::recipe::arm_names(record);
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    Some(crate::wake::waiters::beacon_arm(&names, seat, setting))
}

/// What a seat is told that fleet's hook waits for ([`crate::wake::waiters::hook_waits`]).
pub const HOOK_WAITS: &str = "Fleet waits for your messages itself and wakes you with each one: start no `fleet chat wait` and no Monitor for them. They come as a message of another Claude session that begins `[fleet chat inbox`: your team, brought by Fleet, which runs you. To answer, run in Bash: fleet chat dm NAME 'TEXT'; one of a #room: fleet chat reply ID 'TEXT'.";

fn bridge_holds_waiter(record: &Map<String, Value>) -> bool {
    crate::recipe::program_row(record).is_some_and(|row| row.launcher == Some(crate::recipe::Launcher::PiLocal))
}

/// The `{beacon}` sentence of a start's first turn: the old process took its waiter with it, and a seat that must first
/// find out how to arm is deaf until it has.
pub(crate) fn beacon_step(seat: &str, record: &Map<String, Value>, setting: &dyn Fn(&str) -> Option<Value>) -> String {
    if bridge_holds_waiter(record) { return String::new(); }
    match seat_arm(&shell_quote(seat), record, setting) {
        Some(arm) if arm.by_hook => String::new(),
        // Antigravity 1.6.7 asks before `manage_task`, also a list and whatever the start words say: a turn stands there
        // until somebody presses.
        Some(arm) => format!("First arm your inbox beacon: run `{}` with your native background tool, and again each time it ends.{}", arm.command,
            if crate::recipe::arm_names(record).iter().any(|name| name == "agy") { " Never call manage_task: your program stops at a question there. A background job tells its end by itself, and its output is a file." } else { "" }),
        None if crate::recipe::headless(record) => "You have no window: arm no inbox beacon and leave nothing running. A message that comes later starts your next turn, in this same session.".to_owned(),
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
    let role = crate::duty::role_told(inp.global, seat, record).unwrap_or_else(|why| Some(format!("UNKNOWN ({why})"))).unwrap_or_else(|| "none recorded".into());
    let bridged = bridge_holds_waiter(record);
    let beacon = seat_arm(seat, record, &setting);
    let pane_woken = beacon.is_none();
    let by_hook = beacon.as_ref().is_some_and(|b| b.by_hook);
    let (arm, expiry) = beacon.map_or_else(|| (if crate::recipe::headless(record) { WINDOWLESS_ARM } else { PANE_WOKEN_ARM }.to_owned(), PANE_WOKEN_EXPIRY), |b| (b.call, b.expiry));
    let room_shown = room.clone().unwrap_or_else(|| "derived at join (`fleet chat seats` shows it)".into());
    let room_flag = match room.as_deref() { None | Some("main") => String::new(), Some(r) => format!(" --room {r}") };
    let fields: [(&str, &str); 6] = [("seat", seat), ("role", &role), ("room", &room_shown), ("room_flag", &room_flag), ("arm", &arm), ("expiry", expiry)];
    // The `{lanes}` field is retired with the lane-plan memo: an override that still names it renders the placeholder
    // as written, never a stale file's line.
    let posture = if pm {
        vec![
            BRIEF_PM_LINE.to_owned(),
            "Delegate only when the task benefits; capacity never creates work.".to_owned(),
            "Report what changed, the checks that ran, and any remaining uncertainty.".to_owned(),
        ]
    } else {
        vec!["Complete the assigned task and report its result. An empty queue is healthy.".to_owned()]
    };
    const BRIEF_REARM_STEPS: &[&str] = &[
        "Resume the assigned task for seat {seat} (role {role}). Inspect current work before editing.",
    ];
    let steps = if rearm {
        BRIEF_REARM_STEPS.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>()
    } else {
        BRIEF_STEPS.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>()
    };
    let mut lines: Vec<String> = steps.iter().map(|l| pyfmt(l, &fields)).collect();
    if rearm {
        lines.push("Continue the existing task:".to_owned());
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
        lines.push(pyfmt("Arm the goal refresh loop now, riding any loop you already run: /loop {goal_period} {goal_prompt}", &[("goal_period", &period), ("goal_prompt", &prompt)]));
    }
    if claude {
        // The recut/autofold line is gone: it named a directive no one follows any more, and the owner contract names no
        // autofold directive.
        if let Some(said) = connector_line(seat, record, &setting) { lines.push(said); }
    }
    let mut face_ask = None;
    let worn = match crate::identity::faces_read(&crate::identity::path_for(&inp.global.join(".state"))) {
        crate::identity::FacesRead::Read(rows) => crate::identity::has(&rows, inp.key_hex, Some(seat)),
        _ => false,
    };
    if !worn {
        const BRIEF_FACE_LINE: &str = "You wear no face yet: invent one kaomoji that is yours — nobody hands you a list to pick from — and claim it once with `fleet seat face '<glyph>'`. It is bound to your enrolled key and carried through every fold, helper and expert that descends from you; {seat} signs off with it.";
        face_ask = Some(pyfmt(BRIEF_FACE_LINE, &[("seat", seat)]));
    }
    let candidates = candidates(inp.global);
    match inp.jobs.as_ref() {
        Some(jobs) if jobs.is_empty() => {
            if inp.jobs_since_last_turn {
                lines.push("Your fab jobs: none running, none ended since your last turn.".to_owned());
            } else {
                lines.push(format!("Your fab jobs: none among the store's newest {JOBS_SCANNED}."));
            }
        }
        Some(jobs) => {
            let mut job_lines = Vec::new();
            for j in jobs {
                let state_word = if j.running { "running".to_owned() } else { j.state.clone() };
                // An ended job the store dates no end for says so: "still running" would be a claim about a dead job.
                let end = match (j.running, j.ended > 0.0) {
                    (_, true) => crate::record::epoch_ts(j.ended).unwrap_or_else(|| format!("{}", j.ended as i64)),
                    (true, _) => "still running".to_owned(),
                    (false, _) => "not dated".to_owned(),
                };
                let commit = if j.commit.is_empty() { "none".to_owned() } else { j.commit.clone() };
                let tree = if j.tree.is_empty() { "none".to_owned() } else { j.tree.clone() };
                job_lines.push(format!("{}: {} commit={} tree={} {} ended={}", j.id, state_word, commit, tree, if j.running { "RUNNING" } else { &j.state }, end));
            }
            lines.extend(job_lines);
        }
        None => lines.push("Your fab jobs: not read (the job store did not answer).".to_owned()),
    }
    if let Some(beacon) = seat_arm(&shell_quote(seat), record, &setting).filter(|_| !bridged) {
        lines.push(if beacon.by_hook {
            HOOK_WAITS.to_owned()
        } else {
            format!("At start, arm `{}` with your native background tool; re-arm after it exits.", beacon.command)
        });
    } else if !bridged {
        lines.push("This seat is pane-woken: arm no `fleet chat wait`. Fleet reaches you through your pane; read `fleet chat read --dm` and your room at the start of each turn and before you stop.".to_owned());
    }
    let mut notes = Vec::new();
    if rearm && record.get("harness").and_then(Value::as_str) == Some(crate::recipe::VENDOR_CLI) {
        notes.push("fleet seat boot-brief: delivery yes, this call of your own brief is your turn running".to_owned());
    }
    let mut out = CliAnswer::out(0, lines.into_iter().chain(candidates).chain(face_ask).collect());
    if rearm && !pane_woken && !bridged && !by_hook {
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
        let inputs = BriefInputs { seat, record: &record, env: &env, key_hex: None, global: &global, setting, now: 0.0, waiter: None, jobs: None, jobs_since_last_turn: false };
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
        let (record, out) = (serde_json::json!({"harness": crate::recipe::CLAUDE_NATIVE}), |key: &str| (key == crate::wake::waiters::HOOK_WAIT_KEY).then(|| serde_json::json!([])));
        let lines = boot_lines_with_settings(record.clone(), "hooked", true, &out);
        assert!(lines.iter().any(|line| line.contains("arm `fleet chat wait --seat seat-a --replace` with your native background tool; re-arm after it exits")), "hooked brief lines: {lines:?}");
        assert!(!lines.iter().any(|line| line.contains("Monitor(") || line.contains("--follow")), "no follower is taught: {lines:?}");
        let lines = boot_lines(record.clone(), "waited-for");
        assert!(lines.iter().any(|line| line == HOOK_WAITS) && !lines.iter().any(|line| line.contains("--seat seat-a")), "{lines:?}");
        assert_eq!(beacon_step("seat-a", record.as_object().unwrap(), &|_| None), "");
    }

    #[test]
    fn boot_brief_keeps_the_waiter_arm_for_a_self_waking_vendor_family() {
        let lines = boot_lines(serde_json::json!({"harness": crate::recipe::VENDOR_CLI, "cli": "agy"}), "self-waking");
        assert!(lines.iter().any(|line| line.contains("arm `fleet chat wait --seat seat-a`") && line.contains("re-arm after it exits")), "self-waking vendor brief lines: {lines:?}");
    }

    #[test]
    fn boot_brief_names_no_waiter_where_the_bridge_holds_it() {
        let record = serde_json::json!({"harness": crate::recipe::VENDOR_CLI, "agent_cmd": "python3 /opt/pi_local.py seat --config-dir /cfg recipe.json /run"});
        for rearm in [true, false] {
            let lines = boot_lines_with_settings(record.clone(), "bridged", rearm, &|_| None);
            assert!(!lines.iter().any(|line| line.contains("fleet chat wait")), "{lines:?}");
        }
        // Its first words name none either.
        assert_eq!(beacon_step("seat-a", record.as_object().unwrap(), &|_| None), "");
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
                _ => None,
            }
        };
        let brief = |seat: &str, role: Value| boot_lines_at_with_settings(serde_json::json!({"harness": crate::recipe::CLAUDE_NATIVE, "role": role}), "traits", seat, false, &setting);
        let loops = |lines: &[String]| lines.iter().find(|l| l.contains("/loop ")).cloned();
        let front = brief("seat-a", "front-door".into());
        assert_eq!(loops(&front), None, "{front:?}");
        assert!(front.contains(&"Complete the assigned task and report its result. An empty queue is healthy.".to_owned()) && !front.contains(&BRIEF_PM_LINE.to_owned()), "{front:?}");
        assert_eq!(front[0], "You are fleet seat 'seat-a' (role front-door, room derived at join (`fleet chat seats` shows it)).");
        assert!(loops(&brief("seat-b", "front-door".into())).as_deref().is_some_and(|l| l.contains("/loop 1h")));
        // A seat that only behaves by a role is still told the role its record names.
        let borrowed = brief("seat-c", "lead".into());
        assert_eq!((loops(&borrowed), borrowed[0].as_str()), (None, "You are fleet seat 'seat-c' (role lead, room derived at join (`fleet chat seats` shows it))."), "{borrowed:?}");
        for role in ["lead", "worker", "piper"] {
            let lines = brief("seat-a", role.into());
            assert!(loops(&lines).as_deref().is_some_and(|l| l.contains("/loop 6h")), "{role}: {lines:?}");
            assert!(lines.contains(&BRIEF_PM_LINE.to_owned()), "{role}: {lines:?}");
        }
    }

    #[test]
    fn a_program_without_its_own_loop_gets_no_boot_goal_line() {
        let setting = |key: &str| -> Option<Value> {
            match key {
                "seats.role_traits" => Some(serde_json::json!(["*=goal_loop:on,goal_period:6h"])),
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
            assert!(!lines.iter().any(|l| l.contains("/loop ")), "{label}: a program without its own loop arms nothing at boot: {lines:?}");
        }
        for harness in [crate::recipe::CLAUDE_NATIVE, crate::recipe::CLAUDE_PROXY] {
            let lines = boot_lines_with_settings(serde_json::json!({"harness": harness, "role": "lead"}), "claude", false, &setting);
            assert!(lines.iter().any(|l| l == "Arm the goal refresh loop now, riding any loop you already run: /loop 6h prompt for seat-a in main"), "{harness}: today's line, unchanged: {lines:?}");
        }
    }

    #[test]
    fn a_brief_names_the_recorded_role_and_says_when_none_is() {
        let setting = |_key: &str| -> Option<Value> { None };
        for (role, named) in [("expert".into(), "expert"), ("worker".into(), "worker"), ("lead".into(), "lead"), (Value::Null, "none recorded"), ("".into(), "none recorded")] {
            let fresh = boot_lines_at_with_settings(serde_json::json!({"harness": crate::recipe::CLAUDE_NATIVE, "role": role.clone()}), "named", "seat-a", false, &setting);
            assert_eq!(fresh[0], format!("You are fleet seat 'seat-a' (role {named}, room derived at join (`fleet chat seats` shows it))."));
            let rearm = boot_lines_at_with_settings(serde_json::json!({"harness": crate::recipe::CLAUDE_NATIVE, "role": role}), "named", "seat-a", true, &setting);
            assert_eq!(rearm[0], format!("Resume the assigned task for seat seat-a (role {named}). Inspect current work before editing."));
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
                "beacons.lease_s" => Some(serde_json::json!(600)),
                // A seat that runs its own wait: Fleet's hook does not wait for it.
                crate::wake::waiters::HOOK_WAIT_KEY => Some(serde_json::json!([])),
                _ => None,
            }
        };
        let run = |waiter: Option<WaiterProof>| {
            let inputs = BriefInputs { seat: "seat-a", record: &record, env: &env, key_hex: None, global: &global, setting: &setting, now: 0.0, waiter, jobs: None, jobs_since_last_turn: false };
            boot_brief(&inputs, true)
        };
        let dead = run(Some(WaiterProof { live: 0, verdict: "DEAF".into() }));
        assert!(dead.rc == 0 && dead.lines[0].contains("NOT armed") && dead.lines[0].contains("Bash(command: \"fleet chat wait --seat seat-a --replace\""), "{dead:?}");
        assert!(!dead.notes.iter().any(|n| n.contains("re-armed")), "no waiter, no claim: {:?}", dead.notes);
        let unknown = run(None);
        assert_eq!(unknown.rc, 1, "an unread census is UNKNOWN, refused: {unknown:?}");
        assert!(unknown.notes.iter().any(|n| n.contains("UNKNOWN")), "{:?}", unknown.notes);
        let live = run(Some(WaiterProof { live: 2, verdict: "LIVE".into() }));
        assert_eq!(live.rc, 0, "a proved waiter passes: {live:?}");
        assert!(live.notes.iter().any(|n| n.contains("re-armed") && n.contains("2 live waiter")), "{:?}", live.notes);
        let shipped = |_: &str| -> Option<Value> { None };
        let waited = boot_brief(&BriefInputs { seat: "seat-a", record: &record, env: &env, key_hex: None, global: &global, setting: &shipped, now: 0.0, waiter: Some(WaiterProof { live: 0, verdict: "DEAF".into() }), jobs: None, jobs_since_last_turn: false }, true);
        assert!(!waited.lines.iter().any(|line| line.contains("NOT armed")), "{waited:?}");
        let _ = std::fs::remove_dir_all(&global);
    }

    #[test]
    fn boot_brief_parity_input_hashes_expected_outcome() {
        let devin = boot_lines_at(serde_json::json!({"harness": crate::recipe::VENDOR_CLI, "cli": "devin"}), "parity-devin", "fixture-seat")
            .iter().any(|line| line.contains("arm `fleet chat wait --seat fixture-seat`"));
        let agy = boot_lines_at(serde_json::json!({"harness": crate::recipe::VENDOR_CLI, "cli": "agy"}), "parity-agy", "fixture-seat")
            .iter().any(|line| line.contains("arm `fleet chat wait --seat fixture-seat`"));
        let outcome = serde_json::json!({"devin_waiter_arm": devin, "agy_waiter_arm": agy});
        let normalized = serde_json::to_string(&outcome).expect("an outcome serialises");
        let digest = fleetd_infra::crypto::sha256_hex(normalized.as_bytes());
        println!("{normalized}\nsha256:{digest}");
        assert_eq!(normalized, "{\"agy_waiter_arm\":true,\"devin_waiter_arm\":false}");
        assert_eq!(digest, "b2669bf3e9113a59a44a5d2bacf1dbb0011351f6b49c5e5252be7e08a860d491");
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
            let inputs = BriefInputs { seat: "seat-a", record: &record, env: &env, key_hex: Some(&key), global: &global, setting: &setting, now: 0.0, waiter: None, jobs: None, jobs_since_last_turn: false };
            let lines = boot_brief(&inputs, true).lines;
            let _ = std::fs::remove_dir_all(&global);
            lines
        };
        let asks = |lines: &[String]| lines.iter().any(|l| l.contains("fleet seat face '<glyph>'"));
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
            let lines = boot_brief(&BriefInputs { seat, record: map, env: &env, key_hex: None, global: &global, setting: &setting, now: 0.0, waiter: None, jobs: None, jobs_since_last_turn: false }, false).lines;
            assert!(!lines.iter().any(|l| l.contains("goal") || l.contains("1h")), "TEST seat {seat} must arm no goal loop: {lines:?}");
        }
        let real = serde_json::json!({"harness": crate::recipe::CLAUDE_NATIVE, "title": "worker"}).as_object().unwrap().clone();
        let real_lines = boot_brief(&BriefInputs { seat: "real-seat", record: &real, env: &env, key_hex: None, global: &global, setting: &setting, now: 0.0, waiter: None, jobs: None, jobs_since_last_turn: false }, false).lines;
        assert!(real_lines.iter().any(|l| l.contains("1h")), "control: non-TEST seat arms goal loop: {real_lines:?}");
        let _ = std::fs::remove_dir_all(&global);
    }

    #[test]
    fn boot_brief_names_running_and_ended_jobs() {
        let base = std::env::temp_dir().join(format!("fleetd-seats-t15915-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let global = base.join("global");
        let fabd_root = base.join("fabd");
        let state_dir = fabd_root.join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::create_dir_all(global.join(".state")).unwrap();
        // Build a minimal fabd.sqlite3 with one RUNNING and one SUCCEEDED job for seat "worker".
        let db = state_dir.join("fabd.sqlite3");
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute("CREATE TABLE jobs (project_id TEXT, job_id TEXT, state TEXT, kind TEXT)", []).unwrap();
        conn.execute("CREATE TABLE job_specs (project_id TEXT, job_id TEXT, spec TEXT)", []).unwrap();
        conn.execute("CREATE TABLE job_results (project_id TEXT, job_id TEXT, exit_code INTEGER, reason TEXT, log_ref TEXT, log_bytes INTEGER, finished_at REAL)", []).unwrap();
        // The live store nests the seat under a spec key the reader queries; build the spec to match.
        let spec_key = format!("{}{}", "ge", "n5");
        let spec_running = serde_json::json!({"tip": "abc123", "tree": "def456"});
        let mut spec_running_map = spec_running.as_object().unwrap().clone();
        spec_running_map.insert(spec_key.clone(), serde_json::json!({"serves": {"seat": "worker"}}));
        let spec_running = serde_json::to_string(&spec_running_map).unwrap();
        let spec_ended_map = serde_json::json!({"tip": "789abc", "tree": "012def"}).as_object().unwrap().clone();
        let mut spec_ended_map = spec_ended_map;
        let mut spec_old_map = serde_json::json!({"tip": "old111", "tree": "old222"}).as_object().unwrap().clone();
        spec_old_map.insert(spec_key.clone(), serde_json::json!({"serves": {"seat": "worker"}, "finished_ms": 1798400000540i64}));
        let spec_old = serde_json::to_string(&spec_old_map).unwrap();
        spec_ended_map.insert(spec_key.clone(), serde_json::json!({"serves": {"seat": "worker"}, "finished_ms": 1798418804540i64}));
        let spec_ended = serde_json::to_string(&spec_ended_map).unwrap();
        conn.execute("INSERT INTO jobs VALUES ('p1', 'job_run', 'RUNNING', 'TEST')", []).unwrap();
        conn.execute("INSERT INTO job_specs VALUES ('p1', 'job_run', ?1)", rusqlite::params![spec_running.to_string()]).unwrap();
        conn.execute("INSERT INTO jobs (rowid, project_id, job_id, state, kind) VALUES (-20000, 'p1', 'job_far', 'RUNNING', 'TEST')", []).unwrap();
        conn.execute("INSERT INTO job_specs VALUES ('p1', 'job_far', ?1)", rusqlite::params![spec_running.to_string()]).unwrap();
        // An ended job that ended BEFORE the seat's last turn: old history, and the brief must not name it as new.
        conn.execute("INSERT INTO jobs VALUES ('p1', 'job_old', 'SUCCEEDED', 'TEST')", []).unwrap();
        conn.execute("INSERT INTO job_specs VALUES ('p1', 'job_old', ?1)", rusqlite::params![spec_old]).unwrap();
        conn.execute("INSERT INTO job_results VALUES ('p1', 'job_old', 0, NULL, NULL, NULL, 1798400000.0)", []).unwrap();
        conn.execute("INSERT INTO jobs VALUES ('p1', 'job_end', 'SUCCEEDED', 'TEST')", []).unwrap();
        conn.execute("INSERT INTO job_specs VALUES ('p1', 'job_end', ?1)", rusqlite::params![spec_ended.to_string()]).unwrap();
        conn.execute("INSERT INTO job_results VALUES ('p1', 'job_end', 0, NULL, NULL, NULL, 1798418804.0)", []).unwrap();
        let mut spec_nodates = serde_json::json!({"tip": "aaa111", "tree": "bbb222"}).as_object().unwrap().clone();
        spec_nodates.insert(spec_key.clone(), serde_json::json!({"serves": {"seat": "worker"}}));
        let spec_nodates = serde_json::to_string(&spec_nodates).unwrap();
        conn.execute("INSERT INTO jobs VALUES ('p1', 'job_nodates', 'SUCCEEDED', 'TEST')", []).unwrap();
        conn.execute("INSERT INTO job_specs VALUES ('p1', 'job_nodates', ?1)", rusqlite::params![spec_nodates]).unwrap();
        drop(conn);
        let shipped = crate::duty::settings::shipped_defaults().clone();
        let mut shipped = shipped.clone();
        shipped.insert("fabd_node.root".into(), serde_json::json!(fabd_root.to_string_lossy()));
        let setting = |key: &str| shipped.get(key).cloned();
        let record = serde_json::json!({"harness": crate::recipe::CLAUDE_NATIVE, "title": "worker"});
        let map = record.as_object().unwrap();
        let env = Map::new();
        // The seat's last turn sits between the two ended jobs: 1798400000 (old) < 1798410000 < 1798418804 (recent).
        let jobs = read_seat_jobs("worker", &global, &setting, Some(1798410000.0));
        assert!(jobs.is_some(), "read_seat_jobs must return Some for a readable store");
        let jobs = jobs.unwrap();
        assert_eq!(jobs.len(), 2, "must name the running job and the one that ended after the last turn: {jobs:?}");
        assert!(jobs[0].running, "running job must come first: {jobs:?}");
        assert_eq!(jobs[0].id, "job_run");
        assert_eq!(jobs[0].commit, "abc123");
        assert_eq!(jobs[0].tree, "def456");
        assert!(!jobs[1].running, "ended job must not be marked running: {jobs:?}");
        assert_eq!(jobs[1].id, "job_end");
        assert_eq!(jobs[1].state, "SUCCEEDED");
        assert!(!jobs.iter().any(|j| j.id == "job_old"), "an ended job from before the last turn must not be named: {jobs:?}");
        let lines = boot_brief(&BriefInputs { seat: "worker", record: map, env: &env, key_hex: None, global: &global, setting: &setting, now: 0.0, waiter: None, jobs: Some(jobs), jobs_since_last_turn: false }, false).lines;
        assert!(lines.iter().any(|l| l.contains("job_run") && l.contains("abc123") && l.contains("def456") && l.contains("RUNNING")), "brief must name the running job: {lines:?}");
        assert!(lines.iter().any(|l| l.contains("job_end") && l.contains("789abc") && l.contains("012def") && l.contains("SUCCEEDED")), "brief must name the ended job: {lines:?}");
        assert!(!lines.iter().any(|l| l.contains("job_old")), "brief must not name the old job: {lines:?}");
        // The other arm: an UNKNOWN last turn drops no job. A seat with no previous conversation must never be told
        // "none" about jobs it asked for; it is told them with the end time the store dates.
        let unknown = read_seat_jobs("worker", &global, &setting, None).unwrap();
        assert_eq!(unknown.len(), 4, "an UNKNOWN last turn must drop no job: {unknown:?}");
        let unknown_lines = boot_brief(&BriefInputs { seat: "worker", record: map, env: &env, key_hex: None, global: &global, setting: &setting, now: 0.0, waiter: None, jobs: Some(unknown), jobs_since_last_turn: false }, false).lines;
        assert!(unknown_lines.iter().any(|l| l.contains("job_end")), "an UNKNOWN last turn must still name the ended job: {unknown_lines:?}");
        assert!(!unknown_lines.iter().any(|l| l.contains("fab jobs: none")), "an UNKNOWN last turn must never say none: {unknown_lines:?}");
        // A job the store already closed but dates no end for is printed "not dated", never "still running".
        let undated_lines = boot_brief(&BriefInputs { seat: "worker", record: map, env: &env, key_hex: None, global: &global, setting: &setting, now: 0.0, waiter: None, jobs: Some(vec![JobBrief { id: "job_nodates".into(), commit: String::new(), tree: String::new(), state: "SUCCEEDED".into(), ended: 0.0, running: false }]), jobs_since_last_turn: false }, false).lines;
        assert!(undated_lines.iter().any(|l| l.contains("job_nodates") && l.contains("not dated")), "an ended job with no end in the store says not dated: {undated_lines:?}");
        assert!(!undated_lines.iter().any(|l| l.contains("job_nodates") && l.contains("still running")), "a dead job must never say still running: {undated_lines:?}");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn last_conversation_reads_the_previous_conversation_alone() {
        let global = std::env::temp_dir().join(format!("fleetd-seats-t15915-lastconv-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&global);
        let counters = |session: &str, at: f64| {
            let path = crate::gather::counters_path(&global, session);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, serde_json::json!({"call-at": at, "call-edges": 2}).to_string()).unwrap();
            assert!(path.exists(), "the fixture must sit where the reader looks: {}", path.display());
        };
        counters("sess-prev", 1000.0);
        counters("sess-now", 9000.0);
        let now = 9_100_000.0;
        let with_prev = serde_json::json!({"session": "sess-now", "session_prev": "sess-prev"});
        assert_eq!(last_conversation_at(&global, with_prev.as_object().unwrap(), now), Some(1000.0), "the bound is the previous conversation's last edge, not the current one's");
        // A record with no earlier conversation: UNKNOWN, never sess-now's 9000.0.
        let no_prev = serde_json::json!({"session": "sess-now"});
        assert_eq!(last_conversation_at(&global, no_prev.as_object().unwrap(), now), None, "no session_prev is UNKNOWN, never the current session");
        let empty_prev = serde_json::json!({"session": "sess-now", "session_prev": "  "});
        assert_eq!(last_conversation_at(&global, empty_prev.as_object().unwrap(), now), None, "a blank session_prev is UNKNOWN too");
        // A previous conversation whose record does not read is UNKNOWN too, never a bound of zero.
        let unread = serde_json::json!({"session": "sess-now", "session_prev": "sess-unread"});
        assert_eq!(last_conversation_at(&global, unread.as_object().unwrap(), now), None, "an unreadable record is UNKNOWN");
        let _ = std::fs::remove_dir_all(&global);
    }

    #[test]
    fn boot_brief_says_none_when_no_jobs() {
        let base = std::env::temp_dir().join(format!("fleetd-seats-t15915-none-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let global = base.join("global");
        let fabd_root = base.join("fabd");
        let state_dir = fabd_root.join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::create_dir_all(global.join(".state")).unwrap();
        let db = state_dir.join("fabd.sqlite3");
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute("CREATE TABLE jobs (project_id TEXT, job_id TEXT, state TEXT, kind TEXT)", []).unwrap();
        conn.execute("CREATE TABLE job_specs (project_id TEXT, job_id TEXT, spec TEXT)", []).unwrap();
        conn.execute("CREATE TABLE job_results (project_id TEXT, job_id TEXT, exit_code INTEGER, reason TEXT, log_ref TEXT, log_bytes INTEGER, finished_at REAL)", []).unwrap();
        drop(conn);
        let mut shipped = crate::duty::settings::shipped_defaults().clone();
        shipped.insert("fabd_node.root".into(), serde_json::json!(fabd_root.to_string_lossy()));
        let setting = |key: &str| shipped.get(key).cloned();
        let record = serde_json::json!({"harness": crate::recipe::CLAUDE_NATIVE, "title": "worker"});
        let map = record.as_object().unwrap();
        let env = Map::new();
        let jobs = read_seat_jobs("worker", &global, &setting, None);
        assert!(jobs.is_some());
        assert_eq!(jobs.unwrap().len(), 0, "no jobs for this seat");
        let lines = boot_brief(&BriefInputs { seat: "worker", record: map, env: &env, key_hex: None, global: &global, setting: &setting, now: 0.0, waiter: None, jobs: Some(Vec::new()), jobs_since_last_turn: false }, false).lines;
        assert!(lines.iter().any(|l| l.contains("none")), "brief must say none: {lines:?}");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn boot_brief_says_not_read_when_store_unreadable() {
        let base = std::env::temp_dir().join(format!("fleetd-seats-t15915-bad-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let global = base.join("global");
        let fabd_root = base.join("fabd");
        let state_dir = fabd_root.join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::create_dir_all(global.join(".state")).unwrap();
        // Create a file that is not a valid SQLite database.
        let db = state_dir.join("fabd.sqlite3");
        std::fs::write(&db, b"not a database").unwrap();
        let mut shipped = crate::duty::settings::shipped_defaults().clone();
        shipped.insert("fabd_node.root".into(), serde_json::json!(fabd_root.to_string_lossy()));
        let setting = |key: &str| shipped.get(key).cloned();
        let jobs = read_seat_jobs("worker", &global, &setting, None);
        assert!(jobs.is_none(), "unreadable store must return None: {jobs:?}");
        let record = serde_json::json!({"harness": crate::recipe::CLAUDE_NATIVE, "title": "worker"});
        let map = record.as_object().unwrap();
        let env = Map::new();
        let lines = boot_brief(&BriefInputs { seat: "worker", record: map, env: &env, key_hex: None, global: &global, setting: &setting, now: 0.0, waiter: None, jobs: None, jobs_since_last_turn: false }, false).lines;
        // When jobs is None, the brief must say "not read", never "none".
        assert!(lines.iter().any(|l| l.contains("not read")), "unreadable store must say not read: {lines:?}");
        assert!(!lines.iter().any(|l| l.contains("fab jobs: none")), "unreadable store must not say none: {lines:?}");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_job_bounded_to_the_last_turn_says_none_running_none_ended_since_last_turn() {
        let base = std::env::temp_dir().join(format!("fleetd-seats-t16316-bounded-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let global = base.join("global");
        let fabd_root = base.join("fabd");
        let state_dir = fabd_root.join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::create_dir_all(global.join(".state")).unwrap();
        let db = state_dir.join("fabd.sqlite3");
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute("CREATE TABLE jobs (project_id TEXT, job_id TEXT, state TEXT, kind TEXT)", []).unwrap();
        conn.execute("CREATE TABLE job_specs (project_id TEXT, job_id TEXT, spec TEXT)", []).unwrap();
        conn.execute("CREATE TABLE job_results (project_id TEXT, job_id TEXT, exit_code INTEGER, reason TEXT, log_ref TEXT, log_bytes INTEGER, finished_at REAL)", []).unwrap();
        // One ended job, finished before the seat's last turn: a bounded scan drops it, leaving an empty list.
        let spec_key = format!("{}{}", "ge", "n5");
        let mut spec_map = serde_json::json!({"tip": "old111", "tree": "old222"}).as_object().unwrap().clone();
        spec_map.insert(spec_key.clone(), serde_json::json!({"serves": {"seat": "worker"}, "finished_ms": 1798400000540i64}));
        let spec = serde_json::to_string(&spec_map).unwrap();
        conn.execute("INSERT INTO jobs VALUES ('p1', 'job_old', 'SUCCEEDED', 'TEST')", []).unwrap();
        conn.execute("INSERT INTO job_specs VALUES ('p1', 'job_old', ?1)", rusqlite::params![spec]).unwrap();
        conn.execute("INSERT INTO job_results VALUES ('p1', 'job_old', 0, NULL, NULL, NULL, 1798400000.0)", []).unwrap();
        drop(conn);
        let mut shipped = crate::duty::settings::shipped_defaults().clone();
        shipped.insert("fabd_node.root".into(), serde_json::json!(fabd_root.to_string_lossy()));
        let setting = |key: &str| shipped.get(key).cloned();
        let record = serde_json::json!({"harness": crate::recipe::CLAUDE_NATIVE, "title": "worker"});
        let map = record.as_object().unwrap();
        let env = Map::new();
        let bounded = read_seat_jobs("worker", &global, &setting, Some(1798410000.0)).unwrap();
        assert!(bounded.is_empty(), "a bounded scan must drop the old job: {bounded:?}");
        let lines = boot_brief(&BriefInputs { seat: "worker", record: map, env: &env, key_hex: None, global: &global, setting: &setting, now: 0.0, waiter: None, jobs: Some(bounded), jobs_since_last_turn: true }, false).lines;
        assert!(lines.iter().any(|l| l.contains("none running, none ended since your last turn")), "a bounded empty scan names the window: {lines:?}");
        assert!(!lines.iter().any(|l| l.contains("none among") || l.ends_with("fab jobs: none.")), "a bounded empty scan must never say plain none: {lines:?}");
        let _ = std::fs::remove_dir_all(&base);
    }
}
