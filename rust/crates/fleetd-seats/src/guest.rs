//! `fleet seat guest join|leave|list` and the gate behind it: a seat whose agent runs on another person's machine, under
//! their login. Its signing key and its record stay here. The machine gets one line in `~/.ssh/authorized_keys` that can
//! start one program, `fleetd guest gate`, and that program does only the calls of [HELP]: it runs no shell, builds
//! the argv of each call itself, and lets no word of the caller become an option, another room or another project.
//!
//! The caller's words come as SSH_ORIGINAL_COMMAND: base64 of the words, each ended by a NUL ([CALL_SCRIPT] sends them).
//! `<fleet home>/remote-seat/gates/SEAT.json` (0600) names the seat's one project and one room; every call is one line in
//! SEAT.log beside it: time, words and exit code, never the text. duty/guestdoor.rs reads the same file for a wake.
//!
//! A task of another project is refused by the task's own record, a row of another room by where the row lies, never by the
//! caller's word, and a refusal says the same for a row that is elsewhere as for one that is nowhere.

use crate::duty::settings::read_setting;
use fleetd_infra::argv::asks_help;
use fleetd_infra::child::bounded;
use fleetd_infra::crypto::{base64_decode, hex_encode, random_bytes, sha256_hex};
use fleetd_infra::fs::read_regular;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

pub const USAGE: &str = "usage: fleet seat guest join <seat> --project P --room R --key PUBKEYFILE [--from ADDRESS] [--family F] [--cwd DIR]
                             [--machine NAME] [--waits agent|program] [--tests-network none|any] [--own] [--write]
       fleet seat guest leave <seat>
       fleet seat guest list
  A guest is an agent on another computer, yours or somebody else's, that works for this fleet: it reads and writes one
  room and the tasks of one project, over ssh, and nothing else here. --machine is the name your pages show for that
  computer. --waits program: a program beside the agent waits for its messages and hands them on (else the agent does).
  --tests-network any: its test runs on your build machines may fetch packages; as they are they have no network.
  --own: the other computer is yours too, so the fleet's own notes may go there (the right hints). Leave it out for another person's. join makes its record and key and prints the line that lets
  it in; --write also adds that line to ~/.ssh/authorized_keys. Run join in the project's folder, or name it with --cwd.
  <seat> is PROJECT-FAMILY, with -2, -3 and so on for one more (app-devin-2 is of the family devin). Beside the project's first, name an agent after its area, of any family (app-review-claude, app-review-devin): that name takes no number.
  leave takes the line out, revokes the key, moves its key files aside and removes the gate file; run it again if part of it could not be done.";

const HELP: &str = "  help
  inbox               what is addressed to this seat and not yet acked
  chat read [N]       the project room's last N rows (1 to 50, default 20)
  chat post           stdin, posted to the project room as this seat
  chat reply ID       stdin, as the answer to a row; one from outside the project room is answered there, and closed
  chat show ID        one whole row, of the project room or addressed to this seat (8 or more characters of its id)
  chat ack ID...      mark rows sent to this seat as handled
  chat ack ID reply ROW | chat ack ID task TASK
                      close an [ACT] row with its evidence: your own row in the project room, or a task of the project
  task list | task show ID [--comments | --whole] | task claim ID
  task comment ID     stdin
  task add DUE TITLE  what is to be done on stdin: a new task of the project; DUE is a date (2026-01-31) or a time from now (3d, 12h)
  task close ID SHA CRITERION
                      closes your own task row: SHA is the commit on the trunk that proves it, then the words of what done was
                      a criterion met by posts in the room stands as met-by chat:ROW CRITERION, which the project's lead confirms
  task update ID due DUE | task update ID priority P1..P3 | task update ID criterion
                      stdin: why the date moves, or what done is
                      task update ID due DUE --waits-for TEXT: a date past its priority's limit stands only with
                      TEXT naming what it waits for; stdin still says why the clock moves
  news                what came for this seat since the last look; nothing when nothing did
  news EVENT          the same as JSON, for an agent program that asks from a hook (SessionStart, UserPromptSubmit, PostToolUse, Stop)
  wait [SECS]         stays until something comes for this seat, at most SECS (1 to 1500), and prints it
  facts               stdin: one JSON object of what this seat says of itself
  hints [ask]         stdin: the words of a prompt; what the fleet's notes hold on them, or nothing. With ask, this end first
                      says ask when it may be told them, so a program sends no word before that. Each note is given to a seat once in four
                      hours, so an empty answer means nothing new
  lesson              stdin, at most 2000 characters: one thing you learned (what happened, what to do instead, and the words somebody has when it is needed); the keeper of members reads it and keeps it in the fleet's store, and you hear which by news
  mood WORD 1-5       how work is; under 5, what would make it a 5 may go on stdin; bare mood shows yours
  setup               prints a script for your computer: the command fleet, the skills and the work rules, and how to take them off
  version             which setup this fleet hands out now; seat-sync says when yours is older
  culture             the digest of the skills and work rules, and how many skills
  culture tar         the skills and work rules, as a tar
  pull [BRANCH [COMMIT]]
                      a branch of the project, its trunk when you name none, as a git bundle; less what the commit you have holds
  code                the projects whose code you may read, on a computer of this fleet's own; pull takes such a name too, and
                      gives that project's trunk without its history
  push BRANCH         stdin: a git bundle with your branch, for a computer that cannot push to the project's remote
  test BRANCH -- COMMAND...
                      runs the command in your pushed branch, on a build machine; prints the job
  job status JOB | job log JOB [LINES]
                      a job of this project
  job wait JOB [SECS] [--full]
                      stays to its end and says it in one line: the result, the seconds, the first red; --full prints the whole record
  job stop JOB        stops a job this seat started; nobody else's
  wish                stdin, one line of at most 200 characters: it stands on the owner's page as something to look at; three a day
  land BRANCH         has your pushed branch taken in; its last commit ends with the line Ready: yes. It asks the project's lead, or, where
                      the keeper of this seat set it so, puts the branch on the trunk itself and says the commit, or why not and
                      the next step
                      a commit the project does not declare is refused with the two lines to type:
                      git config user.name NAME
                      git config user.email MAIL
  land read SHA [--no] WORDS...
                      says that you read this commit of the project whole, and what you opened (FILE:LINE); --no: that it is not to
                      stand, and why. It counts under your own name and family, and not for a change of your own family
";

/// The caller's half, for the other computer. Its last line is one ssh call.
const CALL_SCRIPT: &str = "#!/bin/sh\n# One call to the fleet: ./fleet-call help. Text goes on stdin: echo hello | ./fleet-call chat post\n[ $# -gt 0 ] || set -- help\n# A standing wait holds the connection; the other calls ride on it and are quick.\nm=no c=$HOME/.ssh/fleet-%C; [ \"$1\" != wait ] || m=yes\n[ ${#HOME} -lt 38 ] || c=none # a socket's path has room for 107 letters\nexec ssh -F none -T -o 'HostKeyAlgorithms=-*cert*' -o ControlMaster=$m -o \"ControlPath=$c\" -o ControlPersist=no -o ConnectTimeout=5 -o ServerAliveInterval=20 -o ServerAliveCountMax=2 -o LogLevel=ERROR -o BatchMode=yes -o IdentitiesOnly=yes -i ~/.ssh/KEY USER@SERVER \"$(printf '%s\\0' \"$@\" | base64 | tr -d '\\n')\"\n";

/// What makes the other computer's side whole: its command, and the skills and rules in step. Sent as text, run by nobody here.
const SETUP: &str = include_str!("guest_setup.sh");
/// Hooks for an agent program that takes them: news at each step, and the facts the pages here show. The setup lays them down,
/// and the person there puts them in.
const HOOK_FILES: [(&str, &str); 2] = [
    ("guest-claude-hook.py", include_str!("../../../../scripts/guest-claude-hook.py")),
    ("guest-hooks-install.sh", include_str!("../../../../scripts/guest-hooks-install.sh")),
];

/// Tells an old copy on a guest's computer from the one this release hands out.
fn setup_version() -> String {
    let mut digest = sha256_hex([SETUP, HOOK_FILES[0].1, HOOK_FILES[1].1].concat().as_bytes());
    digest.truncate(12);
    digest
}

const NO_ACK: &str = "guest: Fleet recorded no ack. The row is not addressed to you, or it is an [ACT] row, which is closed with
chat ack ID reply ROW or chat ack ID task TASK.
";
const MAX_CALL: usize = 8192;
const MAX_TEXT: usize = 16000;
/// The most characters a task's own text holds (fleetd-tasks settings FIELD_MAX), and how a cut one ends.
const ACT_MAX: usize = 600;
const ACT_MORE: &str = " ... (whole text: first comment)";
/// The most characters one lesson handed in by a member may hold.
const LESSON_MAX: usize = 2000;
const LIMIT: Duration = Duration::from_secs(60);
/// What marks a seat record as one join made: its title. Only such a seat may be joined again or left without its gate file.
const TITLE: &str = "a guest: its agent runs on another computer";
/// How each such title begins, those of earlier releases too.
const TITLED: &str = "a guest: ";
/// What this fleet knows of the agent program over there: that it is none it starts itself. Which it is, the seat says with facts.
const HARNESS: &str = "vendor-cli";
const REFUSED: i32 = 2;

/// The front's answer to `fleet seat guest ...`: this process, in the caller's terminal.
pub(crate) fn exec(global: &Path, state: &Path, chat: Option<&Path>, cwd: &str, words: &[String]) -> Value {
    let answer = || -> Result<Value, String> {
        let mut argv = vec![fleetd_infra::proc::own_program()?, "guest".into()];
        for dir in [global, state, chat.unwrap_or(&state.join("chat"))] {
            argv.push(dir.to_str().ok_or("the fleet home's path is not valid UTF-8")?.into());
        }
        argv.extend(words.iter().cloned());
        Ok(json!({"lines": [], "notes": [], "rc": 0, "exec": {"argv": argv, "env": {}, "cwd": cwd, "unset": []}}))
    };
    answer().unwrap_or_else(|why| json!({"lines": [], "notes": [format!("fleet seat guest: {why}; nothing was done")], "rc": 1}))
}

/// `fleetd guest gate GLOBAL SEAT` (sshd starts it) and `fleetd guest GLOBAL STATE CHAT join|leave|list ...` (exec'd by the client).
#[allow(clippy::disallowed_methods, reason = "a process of its own: the caller's HOME, and the words sshd hands it")]
pub fn cli(args: &[String]) -> i32 {
    if let [word, global, seat] = args {
        if word == "gate" {
            let raw = std::env::var("SSH_ORIGINAL_COMMAND").unwrap_or_default();
            let (out, err) = (&mut std::io::stdout(), &mut std::io::stderr());
            return match Gate::open(Path::new(global), seat) {
                Ok(gate) => gate.serve(&raw, &mut std::io::stdin(), out, err),
                Err(why) => {
                    drop(writeln!(err, "guest: REFUSED: {why}")); // fail-open-allow: the caller has gone; the call is refused all the same
                    REFUSED
                }
            };
        }
    }
    let [global, state, chat, words @ ..] = args else {
        eprintln!("{USAGE}");
        return 2;
    };
    if words.is_empty() || asks_help(words) {
        println!("{USAGE}");
        return if words.is_empty() { 2 } else { 0 };
    }
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from).filter(|h| h.is_absolute()) else {
        eprintln!("fleet seat guest: HOME names no folder");
        return 1;
    };
    let desk = Desk { global: global.into(), state: state.into(), chat: chat.into(), home };
    let done = match (words[0].as_str(), &words[1..]) {
        ("join", rest) => desk.join(rest),
        ("leave", [seat]) => desk.leave(seat),
        ("list", []) => desk.list(),
        _ => Err(USAGE.into()),
    };
    match done {
        Ok(()) => 0,
        Err(why) => {
            eprintln!("fleet seat guest: {why}");
            1
        }
    }
}

/// A seat, room or project name as the gate takes it: it goes into argv, a file name and a line sshd reads.
pub(crate) fn plain(word: &str) -> bool {
    (1..=64).contains(&word.len()) && !word.starts_with('-') && word.bytes().all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-'))
}

fn named<'a>(word: &'a str, what: &str) -> Result<&'a str, String> {
    if plain(word) {
        return Ok(word);
    }
    let lower = word.to_ascii_lowercase();
    let mut near = lower.split(|c: char| !c.is_ascii_alphanumeric()).filter(|part| !part.is_empty()).collect::<Vec<_>>().join("-");
    near.truncate(64);
    let near = if near.is_empty() { near } else { format!("; try {near}") };
    Err(format!("{what} {:?} is no name: use lowercase letters, digits and -, at most 64, no - first{near}", clip(word)))
}

fn row_id(word: &str) -> bool {
    fleetd_infra::crypto::is_lower_hex_range(word, 8, 64)
}

fn task_id(word: &str) -> bool {
    word.split_once('/').is_some_and(|(project, n)| {
        plain(project) && project.len() <= 41 && project.as_bytes()[0].is_ascii_lowercase() && (1..=9).contains(&n.len()) && n.bytes().all(|b| b.is_ascii_digit())
    })
}

/// A day or a span of time, never an option.
fn due_word(word: &str) -> Result<&str, String> {
    let fits = (2..=25).contains(&word.len()) && word.as_bytes()[0].is_ascii_digit() && word.bytes().all(|b| b.is_ascii_alphanumeric() || b"-:+.".contains(&b));
    if fits { Ok(word) } else { Err(format!("DUE is a date (2026-01-31) or a time from now (3d, 12h), not {:?}", clip(word))) }
}

fn undashed(text: &str) -> Result<&str, String> {
    if text.starts_with('-') { Err("the text does not start with -".into()) } else { Ok(text) }
}

/// Whether nobody reads this call's answer any more: the ssh connection of a waiting call is gone.
fn caller_gone() -> bool {
    fleetd_infra::fs::reader_gone(&std::io::stdout())
}

fn clip(word: &str) -> String {
    word.chars().take(80).collect()
}

/// A text steers no terminal: its control characters go, but for the tab and the newline.
fn clean(text: &str) -> String {
    text.chars().filter(|c| !c.is_control() || matches!(c, '\t' | '\n')).collect()
}

/// The gate file of `seat`. While it stands, the seat runs on another computer (duty/guestdoor.rs).
pub(crate) fn gate_file(global: &Path, seat: &str) -> PathBuf {
    gates_dir(global).join(format!("{seat}.json"))
}

/// Whether `seat` runs on another computer as a guest. Anything but a plain "no such file" counts as yes.
pub fn is_guest(global: &Path, seat: &str) -> bool {
    !matches!(fs::symlink_metadata(gate_file(global, seat)), Err(e) if e.kind() == ErrorKind::NotFound)
}

/// Whether a turn of guest `seat` runs now, as this box can tell: the lock its starter holds for one (`SEAT.turns`
/// beside the gate file), else its own fresh word of a state other than waiting or asleep.
pub fn turn_runs(global: &Path, seat: &str, now: f64) -> bool {
    let name = seat.to_ascii_lowercase();
    fleetd_infra::fs::chain::flock_held(&gate_file(global, &name).with_extension("turns"))
        // fail-open-allow: a told word that does not read says no turn; the starter then judges by its own lock
        || matches!(crate::told::read(global, &name, now), Ok(Some(t)) if t.fresh && t.word("state").is_some_and(|s| s != "waiting" && s != "asleep"))
}

/// Whether `seat`'s turns run on a key of ours: its gate file's `run.pi`, from which its starter sends our key with each
/// turn. A guest without it runs under the login of the person whose computer it is.
pub fn on_our_key(global: &Path, seat: &str) -> bool {
    // The wake check requires positive evidence before starting a guest on our key.
    matches!(read_on_our_key(global, seat), Ok(true))
}

/// A ready line may be sent plain only on a definite no. A broken gate must leave delivery pending.
pub fn read_on_our_key(global: &Path, seat: &str) -> Result<bool, String> {
    let bytes = match read_regular(&gate_file(global, &seat.to_ascii_lowercase())) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(format!("cannot read guest gate: {e}")),
    };
    let gate: serde_json::Map<String, Value> = serde_json::from_slice(&bytes)
        .map_err(|_| "guest gate is not a JSON object".to_owned())?;
    let Some(run) = gate.get("run") else { return Ok(false) };
    let run = run.as_object().ok_or("guest gate run is not an object")?;
    match run.get("pi") {
        None => Ok(false),
        Some(Value::Object(_)) => Ok(true),
        Some(_) => Err("guest gate run.pi is not an object".to_owned()),
    }
}

/// The computer `seat` runs on: its gate file's `run.node`. None when the gate stands, is unreadable or names none.
pub fn node(global: &Path, seat: &str) -> Option<String> {
    let doc = serde_json::from_slice::<Value>(&read_regular(&gate_file(global, seat)).ok()?).ok()?;
    doc.get("run")?
        .get("node")?
        .as_str()
        .filter(|n| !n.trim().is_empty())
        .map(str::to_owned)
}

fn gates_dir(global: &Path) -> PathBuf {
    let home = if global.file_name().is_some_and(|n| n == "_global") { global.parent() } else { None };
    home.unwrap_or(global).join("remote-seat/gates")
}

fn key_file(global: &Path, seat: &str) -> PathBuf {
    let dir = read_setting(global, "seats.key_dir").and_then(|v| v.as_str().filter(|d| !d.is_empty()).map(str::to_owned));
    global.join(dir.unwrap_or_else(|| "keys".into())).join(format!("{seat}.json"))
}

/// This release's own `fleet` and `fab`.
fn called_now(global: &Path, word: &str) -> String {
    crate::team::registered(global).map_or_else(|_| word.to_owned(), |all| crate::team::led_on(&all, word))
}

fn entry_points() -> Result<PathBuf, String> {
    let exe = PathBuf::from(fleetd_infra::proc::own_program()?);
    let dir = exe.ancestors().nth(2).map(|release| release.join("entry-points")).filter(|d| d.join("fleet").exists());
    dir.ok_or_else(|| format!("{} stands in no release with entry-points/fleet", exe.display()))
}

struct Gate {
    seat: String,
    project: String,
    room: String,
    cwd: String,
    chat: PathBuf,
    base: PathBuf,
    bin: PathBuf,
    env: Vec<(&'static str, String)>,
    global: PathBuf,
    rights: BTreeSet<String>,
    /// The default rights its own list omits without an explicit exclusion.
    behind: Vec<&'static str>,
    /// Who is asked to take a branch in, when not the project's own lead.
    lead: Option<String>,
    /// What `land` does: ask (the default), enter or off (guest_land.rs).
    land_by: String,
    /// Over there a program beside the agent holds `wait`, not the agent itself.
    program_waits: bool,
    /// The other computer belongs to who runs this fleet: what the store holds may go there.
    own: bool,
    /// Its tests have the network of the build machine; else none at all.
    tests_reach_out: bool,
    #[cfg(test)]
    pub(super) pull_cap_mb: Option<u64>,
}

/// One call's answer.
struct Reply {
    code: i32,
    /// Text goes out clean of control characters; a bundle goes as it is.
    out: Vec<u8>,
    err: String,
    /// What this answer shows for the first time: noted once it has left.
    seen: Option<member::Seen>,
    /// Goes out after `out`, piece by piece; the clone it was made in stays held until then, so one lies on the disk at a time.
    bundle: Option<(fs::File, fleetd_infra::fs::LockGuard)>,
}

impl Reply {
    fn said(code: i32, out: String) -> Reply {
        Reply { code, out: clean(&out).into_bytes(), err: String::new(), seen: None, bundle: None }
    }
}

/// One call's program and what it reads.
struct Run {
    argv: Vec<String>,
    stdin: Option<String>,
}

fn run_of(argv: &[&str]) -> Run {
    Run { argv: argv.iter().map(|w| (*w).to_owned()).collect(), stdin: None }
}

fn words(raw: &str) -> Result<Vec<String>, String> {
    if raw.is_empty() {
        return Ok(vec!["help".into()]);
    }
    if raw.len() > MAX_CALL {
        return Err("the call is too long; send text on stdin".into());
    }
    let text = base64_decode(raw).and_then(|bytes| String::from_utf8(bytes).ok());
    let text = text.as_deref().and_then(|t| t.strip_suffix('\0')).ok_or("not a fleet call; this key opens no shell")?;
    Ok(text.split('\0').map(str::to_owned).collect())
}

fn text(stream: &mut dyn Read) -> Result<String, String> {
    let mut body = Vec::new();
    stream.take(MAX_TEXT as u64 + 1).read_to_end(&mut body).map_err(|e| format!("the text did not read ({e})"))?;
    if body.len() > MAX_TEXT {
        return Err(format!("the text is over {MAX_TEXT} bytes"));
    }
    let body = String::from_utf8(body).map_err(|_| "the text is not UTF-8")?;
    match body.trim() {
        "" => Err("no text on stdin".into()),
        body if body.contains('\0') => Err("no text on stdin".into()),
        body => Ok(body.to_owned()),
    }
}

#[path = "guest_member.rs"]
mod member;
pub use member::shown_to;
#[path = "guest_culture.rs"]
mod culture;
#[path = "guest_work.rs"]
mod work;
#[path = "guest_land.rs"]
mod land;
#[path = "guest_push.rs"]
mod push;
#[path = "guest_pull.rs"]
mod pull;
pub use culture::culture_of;
pub use member::RIGHTS_KEY;

impl Gate {
    fn open(global: &Path, seat: &str) -> Result<Gate, String> {
        named(seat, "seat name")?;
        let base = gates_dir(global).join(seat);
        let conf: Value = read_regular(&base.with_extension("json")).ok().and_then(|b| serde_json::from_slice(&b).ok())
            .ok_or("this seat is not let in here")?;
        let word = |key: &str| conf[key].as_str().unwrap_or_default().to_owned();
        let (project, room) = (word("project"), word("room"));
        named(&project, "project")?;
        named(&room, "room")?;
        let project = called_now(global, &project);
        let bin = entry_points()?;
        let home = word("home");
        let fleet_home = gates_dir(global).ancestors().nth(2).unwrap_or(global).to_path_buf();
        // Nothing of the connection's environment passes on (sshd lets LANG and LC_* in).
        let env = vec![
            ("PATH", format!("{}:{home}/.local/bin:/usr/local/bin:/usr/bin:/bin", bin.display())),
            ("HOME", home),
            ("LANG", "C.UTF-8".into()),
            ("FLEET_HOME", fleet_home.display().to_string()),
            ("FLEETD_KEY_FILE", key_file(global, seat).display().to_string()),
            ("FLEET_CHAT_NAME", seat.into()),
            ("FLEET_CHAT_ROOM", room.clone()),
            ("FLEET_CHAT_ROOM_SOURCE", "explicit".into()),
            ("FLEET_AGENT_HARNESS", HARNESS.into()),
            ("GIT_TERMINAL_PROMPT", "0".into()),
        ];
        let lead = conf["lead"].as_str().filter(|l| plain(l)).map(str::to_owned);
        Ok(Gate { seat: seat.into(), project, room, cwd: word("cwd"), chat: word("chat").into(), base, bin, env, global: global.into(),
            rights: member::rights(global, seat), behind: member::behind(global, seat), lead,
            land_by: conf["land"].as_str().unwrap_or("ask").to_owned(), program_waits: conf["waits"] == json!("program"), own: conf["own"] == json!(true), tests_reach_out: conf["tests_network"] == json!("any"),
            #[cfg(test)]
            pull_cap_mb: None })
    }

    fn serve(&self, raw: &str, stdin: &mut dyn Read, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
        let mut call = vec!["?".to_owned()];
        let answer = words(raw).and_then(|said| {
            call = said;
            if call == ["hints", "ask"] {
                // The caller holds the words of a prompt back until this line: without the right, or on another's computer, it never comes.
                self.allowed(&["hints"])?;
                if !self.own {
                    return Ok(Reply::said(0, String::new()));
                }
                out.write_all(b"ask\n").and_then(|()| out.flush()).map_err(|e| e.to_string())?;
            }
            self.answer(&call, stdin)
        });
        let mut reply = answer.unwrap_or_else(|why| member::refused(&why));
        // Written before the answer: a call whose caller is gone is still in the log.
        if let Err(e) = self.log(&call, reply.code) {
            eprintln!("guest: the call log did not take a line ({e})");
        }
        let left = out.write_all(&reply.out).and_then(|()| reply.bundle.take().map_or(Ok(0), |(mut file, _held)| std::io::copy(&mut file, out))).and_then(|_| out.flush());
        drop(err.write_all(clean(&reply.err).as_bytes())); // fail-open-allow: the caller has gone
        if let (Ok(()), Some(seen)) = (left, &reply.seen) {
            if let Err(e) = seen.keep() {
                eprintln!("guest: these rows will be shown again ({e})");
            }
        }
        self.trim_log();
        reply.code
    }

    // writes: fleet's own
    fn log(&self, call: &[String], code: i32) -> std::io::Result<()> {
        let call: Vec<String> = call.iter().take(23).map(|w| clip(w)).collect();
        let line = json!({"at": fleetd_infra::time::now_epoch() as i64, "call": call, "exit": code});
        let mut file = OpenOptions::new().append(true).create(true).mode(0o600).open(self.base.with_extension("log"))?; // fail-open-allow: an append, never a read; serve says a failure
        file.write_all(format!("{line}\n").as_bytes())
    }

    fn answer(&self, call: &[String], stdin: &mut dyn Read) -> Result<Reply, String> {
        let said: Vec<&str> = call.iter().map(String::as_str).collect();
        let told = self.tell_behind();
        self.allowed(&said).map_err(|why| {
            if !member::right(&said).is_some_and(|r| self.behind.contains(&r)) {
                return why;
            }
            let told = if told { "; its keeper has been told" } else { "" };
            format!("{why}. This seat's own list there omits this default right{told}")
        })?;
        match said.as_slice() {
            ["help"] => return Ok(Reply::said(0, self.help())),
            ["setup"] => return Ok(Reply::said(0, self.setup())),
            ["version"] => return Ok(Reply::said(0, format!("{}\n", setup_version()))),
            ["chat", "show", id] => return Ok(Reply::said(0, self.show(id)?)),
            ["news"] => return self.news(""),
            ["news", event] => return self.news(event),
            ["wait"] => return self.wait("1500", &caller_gone),
            ["wait", secs] => return self.wait(secs, &caller_gone),
            ["facts"] => return self.facts(&text(stdin)?, || culture_of(&self.global)),
            ["mood", words @ ..] => return self.mood(words, stdin).inspect(|reply| if reply.code != 0 { self.ask_again() }).inspect_err(|_| self.ask_again()),
            ["hints"] | ["hints", "ask"] => {
                let mut words = Vec::new();
                stdin.take(MAX_TEXT as u64).read_to_end(&mut words).map_err(|e| format!("the text did not read ({e})"))?;
                return self.hints(String::from_utf8_lossy(&words).replace('\0', " ").trim());
            }
            ["culture"] => {
                let (digest, skills) = culture_of(&self.global)?;
                return Ok(Reply::said(0, format!("{digest} {skills}\n")));
            }
            ["culture", "tar"] => return Ok(Reply { out: culture::tar(&self.global)?, ..Reply::said(0, String::new()) }),
            ["test", name, "--", command @ ..] => return self.test(name, command),
            ["push", name] => return self.push(name, stdin),
            ["code"] => return self.code_names(),
            ["pull"] => return self.pull("HEAD", ""),
            ["pull", name] => return self.pull(name, ""),
            ["pull", name, have] => return self.pull(name, have),
            ["job", words @ ..] => return self.job(words),
            ["land", "read", sha, words @ ..] => return self.land_read(sha, words),
            ["land", name] => return self.land(name),
            ["wish"] => return self.wish(stdin),
            // The form Fleet's own hints name.
            ["chat", "post", "--room", room, "--reply-to", id] if *room == self.room => return self.reply(id, stdin),
            ["chat", "post", "--reply-to", id] | ["chat", "reply", id] => return self.reply(id, stdin),
            _ => {}
        }
        let mut run = self.argv(&said, stdin)?;
        // A task's text holds 600 characters. A longer one goes whole into the task's first comment, so nobody has to cut
        // it.
        let whole = match (said.as_slice(), run.argv.iter().position(|w| w == "--act")) {
            (["task", "add", ..], Some(at)) if run.argv[at + 1].chars().count() > ACT_MAX => {
                let cut: String = run.argv[at + 1].chars().take(ACT_MAX - ACT_MORE.chars().count()).collect();
                Some(std::mem::replace(&mut run.argv[at + 1], cut + ACT_MORE))
            }
            _ => None,
        };
        let (mut code, mut out, mut err) = self.run(&run)?;
        if let (0, Some(whole)) = (code, whole) {
            let said = format!("{out}\n{err}");
            let id = said.lines().find_map(|line| line.strip_prefix("filed: ")).and_then(|rest| rest.split_whitespace().next()).filter(|id| task_id(id));
            let Some(id) = id else {
                return Err("the task is filed, but its whole text did not go with it: no number came back; task list shows it, task comment takes the text".into());
            };
            let (commented, more, why) = self.run(&run_of(&["fab", "task", "comment", id, &whole]))?;
            if commented != 0 {
                return Err(format!("{id} is filed, but its whole text did not go with it; do not file it again: task comment {id} takes the text"));
            }
            (code, out, err) = (commented, out + &more, err + &why);
        }
        if code != 0 && said.starts_with(&["chat", "ack"]) {
            // Fleet's words may name another seat or room, or verbs this key has not.
            return Ok(Reply { err: NO_ACK.into(), ..Reply::said(code, String::new()) });
        }
        if code != 0 {
            match said.as_slice() {
                ["task", "show", ..] | ["task", "list"] | ["task", "add", ..] | ["task", "close", ..] | ["task", "comment", ..] | ["task", "update", ..] => {
                    // The task book's own words stand; they speak only of the rows this project has.
                }
                ["task", "claim", task] => {
                    return Ok(Reply { err: format!("guest: {task} was not claimed: somebody holds it or it is closed; task show {task} says which\n").to_string(), ..Reply::said(code, String::new()) });
                }
                ["chat", "post", ..] | ["chat", "read", ..] | ["inbox"] | ["lesson"] => {
                    return Ok(Reply { err: "guest: Fleet did not take this call; try it once more, then say so to the project's lead\n".to_string(), ..Reply::said(code, String::new()) });
                }
                _ => {
                    // Other programs may name another seat; the gate's own words stand.
                    return Ok(Reply { err: "guest: the call failed; ask for help\n".to_string(), ..Reply::said(code, String::new()) });
                }
            }
        }
        let out = if said == ["inbox"] { calls_of_the_door(&out) } else { out };
        Ok(Reply { err: own(err), ..Reply::said(code, own(out)) })
    }

    /// An answer. Fleet puts a reply in its parent's room, so one to a row from outside goes into the project room, to the
    /// asker by name, and closes the asker's row.
    fn reply(&self, id: &str, stdin: &mut dyn Read) -> Result<Reply, String> {
        let (home, row) = self.own_rows(&[id])?.remove(0);
        let body = text(stdin)?;
        let post = |more: &[&str], body: String| {
            let mut run = run_of(&["fleet", "chat", "post", "--room", self.room.as_str()]);
            run.argv.extend(more.iter().copied().chain(["--stdin"]).map(str::to_owned));
            run.stdin = Some(body);
            self.run(&run)
        };
        let (code, out, err) = if home {
            post(&["--reply-to", id_of(&row)], body)?
        } else {
            post(&[], format!("@{} (to your row {}) {body}", row["from"].as_str().unwrap_or("?"), id_of(&row)))?
        };
        let said = Reply { err: own(err), ..Reply::said(code, own(out)) };
        if home || code != 0 {
            return Ok(said);
        }
        let out = String::from_utf8_lossy(&said.out).into_owned();
        let Some(posted) = out.split_whitespace().skip_while(|w| *w != "id").nth(1).filter(|w| row_id(w)) else {
            return Ok(said);
        };
        if self.run(&run_of(&["fleet", "chat", "ack", id_of(&row), "done", "--reply", posted]))?.0 != 0 {
            // Fleet's words here may name another seat or room, so the gate's own stand, as they do for a `chat ack` call.
            return Ok(Reply { err: format!("the answer stands; {id} is not closed yet: chat ack {id} reply {posted}\n"), ..said });
        }
        Ok(said)
    }

    /// The calls that stand open to this seat, and what is not.
    fn help(&self) -> String {
        // A line that only goes on (deep indent) goes with the call above it.
        let mut open = true;
        let shown = |line: &&str| {
            if !line.starts_with("     ") {
                open = self.allowed(&line.split_whitespace().collect::<Vec<_>>()).is_ok();
            }
            open
        };
        HELP.split_inclusive('\n').filter(shown).collect()
    }

    fn near_miss(&self, call: &[&str]) -> String {
        let first: Vec<String> = call.iter().take(2).map(|w| w.to_string()).collect();
        let head = |line: &str| line.split_whitespace().take(2).collect::<Vec<_>>().join(" ");
        let mut shown = String::new();
        let mut open = true;
        for line in HELP.split_inclusive('\n') {
            if !line.starts_with("     ") {
                open = self.allowed(&line.split_whitespace().collect::<Vec<_>>()).is_ok();
            }
            if open && !line.starts_with("     ") && head(line) == first.join(" ") {
                shown.push_str(line);
            }
        }
        if shown.is_empty() {
            return "no such call; ask for help".into();
        }
        // A task close shows its form and names the row's criterion: the words of what done was, copied (brief 2a).
        let tail = if head("task close ID SHA CRITERION") == first.join(" ") {
            "\nthe words are the row's criterion, copied"
        } else {
            ""
        };
        format!("no such call; the form is:\n{shown}{tail}").trim_end().to_owned()
    }

    /// The setup with its blanks filled in: which one it is, who waits, and whose computer it is for.
    fn setup(&self) -> String {
        let waits = if self.program_waits { "waits=program" } else { "waits=agent" };
        let files: String = HOOK_FILES.iter().map(|(name, text)| format!("cat >\"$home/hooks/{name}\" <<'FLEET_SEAT_FILE_END'\n{text}FLEET_SEAT_FILE_END\n")).collect();
        SETUP.replacen("waits=agent", waits, 1).replacen("own=no", if self.own { "own=yes" } else { "own=no" }, 1).replacen("version=none", &format!("version={}", setup_version()), 1).replacen("# hooks-files\n", &files, 1)
    }

    fn run(&self, run: &Run) -> Result<(i32, String, String), String> {
        self.run_for(run, LIMIT)
    }

    fn run_for(&self, run: &Run, limit: Duration) -> Result<(i32, String, String), String> {
        let mut cmd = Command::new(if run.argv[0] == "git" { "git".into() } else { self.bin.join(&run.argv[0]) });
        cmd.args(&run.argv[1..]).env_clear().envs(self.env.iter().map(|(k, v)| (k, v))).current_dir(&self.cwd);
        // A small pack can say it holds an object of many gigabytes.
        if run.argv[0] == "git" {
            cmd.env("GIT_ALLOC_LIMIT", "512m");
        }
        let done = bounded(&mut cmd, Some(run.stdin.as_deref().unwrap_or_default().as_bytes()), limit)
            .map_err(|_| "the fleet's own program did not start here")?;
        let code = done.status.ok_or_else(|| format!("no answer within {} s", limit.as_secs()))?.code().unwrap_or(1);
        Ok((code, done.out_text(), done.err_text()))
    }

    /// The program of one call. The only place a call that runs one is allowed.
    fn argv(&self, call: &[&str], stdin: &mut dyn Read) -> Result<Run, String> {
        let run = |argv: &[&str]| Ok(run_of(argv));
        match call {
            ["inbox"] => run(&["fleet", "chat", "read", "--dm", &self.seat]),
            ["chat", "read"] => run(&["fleet", "chat", "read", "--room", &self.room, "--last", "20"]),
            ["chat", "read", n] => match n.parse::<u8>() {
                Ok(last @ 1..=50) => run(&["fleet", "chat", "read", "--room", &self.room, "--last", &last.to_string()]),
                _ => Err("N is 1 to 50".into()),
            },
            ["chat", "post"] => run(&["fleet", "chat", "post", "--room", &self.room, "--stdin"]).and_then(|run| Ok(Run { stdin: Some(text(stdin)?), ..run })),
            ["chat", "ack", id, "task", task] | ["chat", "ack", id, "done", "--task", task] => {
                let rows = self.own_rows(&[id])?;
                run(&["fleet", "chat", "ack", id_of(&rows[0].1), "done", "--task", self.own_or_owned_task(task)?])
            }
            ["chat", "ack", id, "reply", reply] => {
                let rows = self.own_rows(&[id, reply])?;
                if !rows[1].0 || rows[1].1["from"] != json!(self.seat) {
                    return Err(format!("{reply} is not a row this seat posted in this room"));
                }
                run(&["fleet", "chat", "ack", id_of(&rows[0].1), "done", "--reply", id_of(&rows[1].1)])
            }
            ["chat", "ack", ids @ ..] if (1..=20).contains(&ids.len()) => {
                let rows = self.own_rows(ids)?;
                let argv: Vec<&str> = ["fleet", "chat", "ack"].into_iter().chain(rows.iter().map(|(_, row)| id_of(row))).collect();
                run(&argv)
            }
            ["lesson"] => {
                let keeper = self.keeper().ok_or("no keeper of members is named for this fleet; ask for help")?;
                let body = text(stdin)?;
                let lesson = body.trim();
                if lesson.is_empty() {
                    return Err("a lesson is one piece of text on stdin: what happened, what to do instead, and the words somebody has when it is needed (it was empty)".into());
                }
                if lesson.chars().count() > LESSON_MAX {
                    return Err(format!("a lesson is at most {LESSON_MAX} characters ({} given)", lesson.chars().count()));
                }
                let row = format!(
                    "@{keeper} [ACT] {seat} (a member on another computer) hands in one lesson for the fleet's store, in its own words:\n{lesson}\nTo keep it: `fleet store add heuristic \"ID | LESSON | WORDS,THAT,CALL,IT | DOMAIN\" --source \"...\" --fires \"...\" --quiet \"...\"` (one text with bars; `fleet store add --help`), or add it to the entry it fits. Then answer this row: taken as a new entry, taken as an addition to NAME, or not taken because WHY. The member hears which by `news`.",
                    seat = self.seat
                );
                let argv = ["fleet", "chat", "post", "--dm", keeper.as_str(), "--stdin"];
                run(&argv).map(|run| Run { stdin: Some(row), ..run })
            }
            ["task", "list"] => run(&["fab", "task", "list", "--project", &self.project]),
            ["task", "show", task] => run(&["fab", "task", "show", self.own_or_owned_task(task)?]),
            ["task", "show", task, "--comments"] => run(&["fab", "task", "show", self.own_or_owned_task(task)?, "--comments"]),
            ["task", "show", task, "--whole"] => run(&["fab", "task", "show", self.own_or_owned_task(task)?, "--whole"]),
            ["task", "claim", task] => run(&["fab", "task", "claim", self.own_task(task)?]),
            ["task", "close", task, sha, words @ ..] if !words.is_empty() => {
                let row = self.own_or_owned_task_row(task)?;
                if !row.as_object().is_some_and(|map| crate::record::row_belongs_to(&self.global, map, &self.seat)) {
                    return Err(format!("{task} is not this seat's row to close (its owner is {})", row["owner"].as_str().unwrap_or("none")));
                }
                if words.iter().any(|w| w.starts_with('-')) {
                    return Err("a close reason does not start with -".into());
                }
                let proof: &str = sha;
                let reason = if proof == "met-by" {
                    format!("met-by {}", words.join(" "))
                } else {
                    if !(7..=40).contains(&sha.len()) || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
                        return Err("a close names the commit on the trunk that proves it: its sha, 7 to 40 hex characters; a criterion met by posts in the room stands as met-by chat:ROW".into());
                    }
                    format!("{sha} {}", words.join(" "))
                };
                run(&["fab", "task", "close", task, &reason])
            }
            ["task", "comment", task] => {
                let task = self.own_or_owned_task(task)?;
                let body = text(stdin)?;
                if body.starts_with('-') {
                    return Err("a comment does not start with -".into());
                }
                run(&["fab", "task", "comment", task, &body])
            }
            ["task", "add", due, title @ ..] if !title.is_empty() => {
                let (title, act) = (title.join(" "), text(stdin)?);
                if title.starts_with('-') || title.chars().any(char::is_control) || act.starts_with('-') || title.len() > 300 {
                    return Err("a title is one line of at most 300 bytes, and neither it nor the text starts with -".into());
                }
                run(&["fab", "task", "add", &title, "--act", &act, "--due", due_word(due)?, "--project", &self.project])
            }
            ["task", "update", task, "priority", to @ ("P1" | "P2" | "P3")] => run(&["fab", "task", "update", self.own_task(task)?, "--priority", to]),
            ["task", "update", task, "due", due] => {
                let (task, due) = (self.own_task(task)?, due_word(due)?);
                run(&["fab", "task", "update", task, "--due", due, "--because", undashed(&text(stdin)?)?])
            }
            ["task", "update", task, "due", due, "--waits-for", waits @ ..] if !waits.is_empty() => {
                let (task, due) = (self.own_task(task)?, due_word(due)?);
                let waits = waits.join(" ");
                let waits = undashed(&waits)?;
                run(&["fab", "task", "update", task, "--due", due, "--waits-for", waits, "--because", undashed(&text(stdin)?)?])
            }
            ["task", "update", task, "criterion"] => {
                let task = self.own_or_owned_task(task)?;
                run(&["fab", "task", "update", task, "--criterion", undashed(&text(stdin)?)?, "--because", "the seat that does it says what done is"])
            }
            ["store", verb @ ("miss" | "add" | "resolve"), ..] => Err(format!(
                "the store is the keeper's to write, not a member's call ({verb}): to hand in what you learned use `lesson` (stdin, at most {LESSON_MAX} characters) and the keeper of members reads it; to read what the fleet's notes hold on some words use `hints` (stdin)"
            )),
            ["land", "where", ..] => Err("no such call here: `land where` answers over the landing logs of every project, and a member sees its own project only. The proof that your change went in is `fleet land enter`'s answer, which lands the branch or says why not".into()),
            _ => Err(self.near_miss(call)),
        }
    }

    /// Fleet files a task under its about when it has one, else under its project.
    fn own_task<'a>(&self, task: &'a str) -> Result<&'a str, String> {
        self.own_task_row(task).map(|_| task)
    }

    /// Reads `task`'s live JSON record from the task book and confirms `row["id"] == task`.
    fn fetch_task_row(&self, task: &str) -> Result<Value, String> {
        if !task_id(task) {
            let full = (1..=9).contains(&task.len()) && task.bytes().all(|b| b.is_ascii_digit());
            let whole = if full { format!("task/{task}") } else { "task/NUMBER".into() };
            return Err(format!("task id {:?}: name the full id, {whole}", clip(task)));
        }
        let (code, out, err) = self.run(&Run { argv: ["fab", "task", "show", task, "--json"].map(str::to_owned).to_vec(), stdin: None })?;
        let row: Value = if code == 0 { serde_json::from_str(&out).unwrap_or_default() } else { Value::Null };
        if code != 0 {
            let why = err.trim();
            return Err(if why.is_empty() { format!("{} is not a task of {}", task, self.project) } else { clip(why) });
        }
        if row["id"] != json!(task) {
            return Err(format!("{task} is not a task of {}", self.project));
        }
        Ok(row)
    }

    /// Whether `row` is filed under this guest's own project (`about` when present, else `project`).
    fn is_project_row(&self, row: &Value) -> bool {
        let filed = [&row["about"], &row["project"]].into_iter().filter_map(Value::as_str).find(|p| !p.is_empty());
        filed.map(|word| called_now(&self.global, word)).as_ref() == Some(&self.project)
    }

    /// A row of this project.
    fn own_task_row(&self, task: &str) -> Result<Value, String> {
        let row = self.fetch_task_row(task)?;
        if !self.is_project_row(&row) {
            return Err(format!("{task} is not a task of {}", self.project));
        }
        Ok(row)
    }

    fn own_or_owned_task_row(&self, task: &str) -> Result<Value, String> {
        let row = self.fetch_task_row(task)?;
        let belongs = row.as_object().is_some_and(|map| crate::record::row_belongs_to(&self.global, map, &self.seat));
        if !self.is_project_row(&row) && !belongs {
            return Err(format!("{task} is not a task of {}", self.project));
        }
        Ok(row)
    }

    fn own_or_owned_task<'a>(&self, task: &'a str) -> Result<&'a str, String> {
        self.own_or_owned_task_row(task).map(|_| task)
    }

    fn addressed(&self, row: &Value) -> bool {
        let seats = row["addressees"].as_array().into_iter().flatten().map(|seat| &seat["canonical"]);
        let to = row["to"].as_array().into_iter().flatten();
        std::iter::once(&row["dm"]).chain(to).chain(seats).filter_map(Value::as_str).any(|name| name.eq_ignore_ascii_case(&self.seat))
    }

    fn pair(&self) -> Option<PathBuf> {
        let lead = self.lead.clone().or_else(|| crate::duty::project_lead(&self.global, &self.project).ok().flatten())?;
        if lead.eq_ignore_ascii_case(&self.seat) {
            return None;
        }
        let room = fleetd_infra::pair_room::room_for(&lead, &self.seat);
        let path = self.chat.join(format!("{room}.jsonl"));
        path.is_file().then_some(path)
    }

    /// What this seat may look in: its room, its own messages, the pair room with its lead, and other rooms for a row
    /// addressed to it. Another seat's messages are never opened: a row there that only names this seat is not this
    /// seat's to read.
    fn files(&self) -> Vec<(PathBuf, bool, bool)> {
        let mut rooms: Vec<(PathBuf, bool, bool)> = fleetd_infra::fs::regular_files(&self.chat).unwrap_or_default().into_iter().filter_map(|path| {
            let room = path.file_name()?.to_str()?.strip_suffix(".jsonl").filter(|r| plain(r))?.to_owned();
            Some((path, room == self.room, room == self.room))
        }).collect();
        rooms.sort();
        let own = crate::gather::seat_key(&self.seat);
        let lanes = fleetd_infra::fs::regular_files(&self.chat.join("dm")).unwrap_or_default().into_iter().filter(|path| {
            let Some(lane) = path.file_name().and_then(|n| n.to_str()?.strip_suffix(".jsonl")) else { return false };
            lane == own || fleetd_infra::text::person_lane(&format!("dm-{lane}")).is_some_and(|(agent, _)| agent[3..] == own)
        });
        rooms.extend(lanes.map(|path| (path, false, true)));
        rooms.extend(self.pair().map(|path| (path, false, true)));
        rooms
    }

    /// For each start, the one row this seat may see whose id is, or starts with, it, and whether it lies in the seat's room.
    fn own_rows(&self, starts: &[&str]) -> Result<Vec<(bool, Value)>, String> {
        if let Some(bad) = starts.iter().find(|s| !row_id(s)) {
            return Err(format!("row id {:?}", clip(bad)));
        }
        let mut found: BTreeMap<String, (bool, Value)> = BTreeMap::new();
        for (path, home, whole) in self.files() {
            let Ok(bytes) = read_regular(&path) else { continue }; // fail-open-allow: a room that does not read shows no row, which refuses
            for line in String::from_utf8_lossy(&bytes).lines().filter(|line| starts.iter().any(|s| line.contains(s))) {
                let Ok(row) = serde_json::from_str::<Value>(line) else { continue }; // fail-open-allow: a line that is no row is none
                let id = id_of(&row).to_owned();
                if row_id(&id) && row["text"].is_string() && (whole || self.addressed(&row)) && (home || !found.contains_key(&id)) {
                    found.insert(id, (home, row));
                }
            }
        }
        starts.iter().map(|start| {
            let mut ids = found.keys().filter(|id| id.starts_with(start));
            let one = found.get(*start).or_else(|| ids.next().filter(|_| ids.next().is_none()).and_then(|id| found.get(id)));
            one.cloned().ok_or_else(|| format!("{start} is not one row of this room or addressed to this seat"))
        }).collect()
    }

    fn show(&self, id: &str) -> Result<String, String> {
        let (home, row) = self.own_rows(&[id])?.remove(0);
        let place = if home { self.room.clone() } else { format!("to {}", self.seat) };
        let word = |key: &str| row[key].as_str().unwrap_or("?").to_owned();
        Ok(format!("[{place}] {} {} {}: {}\n", id_of(&row), word("ts"), word("from"), word("text").trim_end_matches('\n')))
    }
}

/// Without the notes Fleet adds for the seat whose computer this is.
fn own(text: String) -> String {
    text.split_inclusive('\n').filter(|line| !line.starts_with("[fleet chat]")).collect()
}

/// Fleet's inbox names calls of its own; here each stands as the one this door knows.
fn calls_of_the_door(inbox: &str) -> String {
    let mut id = "ID";
    inbox.split_inclusive('\n').filter(|line| !line.contains("fleet chat pending")).map(|line| {
        if let Some((before, rest)) = line.split_once("fleet chat read --id ") {
            id = rest.split(' ').next().unwrap_or("ID");
            return format!("{before}fleet chat show {id}{}", rest[id.len()..].replacen(" --full", "", 1));
        }
        match line.split_once("answer it: fleet chat ") {
            Some((before, _)) => format!("{before}answer it: fleet chat reply {id}, with the text on stdin\n"),
            None => line.to_owned(),
        }
    }).collect()
}

fn id_of(row: &Value) -> &str {
    row["id"].as_str().unwrap_or_default()
}

/// Moves the keys kept here for a guest aside, never deletes one: a key file left behind would keep the next join from
/// making a new one. Only this seat's name moves, so another seat's hard link to the same file stays as it is.
// writes: fleet's own
fn keys_aside(global: &Path, seat: &str, left: &mut Vec<String>, owed: &mut Vec<String>) {
    // The agent key join's own seat add minted, under the name agentmint.key_file gives it.
    let leaf = crate::duty::settings::setting_or_shipped(global, "agentmint.key_file")
        .and_then(|v| crate::agentmint::key_path_at(global, seat, v.as_str().unwrap_or_default()));
    let agent = leaf.map_err(|why| owed.push(format!("its agent key was not looked for: {why}"))).ok();
    for key in [Some(key_file(global, seat)), agent].into_iter().flatten() {
        let aside = key.with_extension(format!("revoked-{}", fleetd_infra::time::now_epoch() as i64));
        match fs::rename(&key, &aside) {
            Ok(()) => left.push(format!("moved a key file to {}", aside.display())),
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => owed.push(format!("{} was not moved aside ({e})", key.display())),
        }
    }
}

/// Remove per-seat runtime state (started jobs, clone, wait turn, seen/facts) so a withdrawn or re-joined seat
/// carries no prior project's jobs or git objects, and no count of another's wishes. Lock files stay in place for concurrent
/// callers.
// writes: fleet's own
fn clear_seat_state(base: &Path) -> Vec<String> {
    let mut errs = Vec::new();
    for ext in ["jobs", "wait", "seen.json", "facts.json", "hints.json", "pushed", "bundle", "pull", "dangers"] {
        let path = base.with_extension(ext);
        if let Err(e) = fs::remove_file(&path) {
            if e.kind() != ErrorKind::NotFound {
                errs.push(format!("{} was not removed ({e})", path.display()));
            }
        }
    }
    // A wish reads and writes its count under this lock, and makes the lock before the count: with no lock there is no count.
    let lock = base.with_extension("wishes.lock");
    if lock.exists() {
        let count = base.with_extension("wishes");
        match fleetd_infra::fs::LockGuard::exclusive_until(&lock, std::time::Instant::now() + LIMIT, Duration::from_millis(50)) {
            Ok(_held) => match fs::remove_file(&count) {
                Err(e) if e.kind() != ErrorKind::NotFound => errs.push(format!("{} was not removed ({e})", count.display())),
                _ => {}
            },
            Err(e) => errs.push(format!("{} did not lock ({e})", lock.display())),
        }
    }
    let clone = base.with_extension("clone");
    if let Err(e) = fs::remove_dir_all(&clone) {
        if e.kind() != ErrorKind::NotFound {
            errs.push(format!("{} was not removed ({e})", clone.display()));
        }
    }
    errs
}

/// The person's side: what join, leave and list work on.
struct Desk {
    global: PathBuf,
    state: PathBuf,
    chat: PathBuf,
    home: PathBuf,
}

impl Desk {
    fn keys_file(&self) -> PathBuf {
        self.home.join(".ssh/authorized_keys")
    }

    /// The end of the line's command.
    fn gate_command(&self, seat: &str) -> String {
        format!(" guest gate {} {seat}\" ", self.global.display())
    }

    /// Whether `line` is the one join wrote for `seat`: it starts with the forced command of this seat's gate. The same words
    /// further on, in a comment or in another key's command, make it nobody's but its owner's.
    fn own_line(&self, line: &str, seat: &str) -> bool {
        let Some(rest) = line.strip_prefix("restrict") else { return false };
        let rest = rest.strip_prefix(",from=\"").map_or(Some(rest), |from| from.split_once('"').map(|(_, rest)| rest));
        let program = rest.and_then(|r| r.strip_prefix(",command=\"")).and_then(|r| r.split_once(self.gate_command(seat).as_str())).map(|(p, _)| p);
        program.is_some_and(|p| p.starts_with('/') && !p.contains(|c: char| c == '"' || c.is_whitespace()))
    }

    fn key_lines(&self) -> Result<Vec<String>, String> {
        let path = self.keys_file();
        match read_regular(&path) {
            Ok(bytes) => Ok(String::from_utf8(bytes).map_err(|_| format!("{} is not UTF-8", path.display()))?.lines().map(str::to_owned).collect()),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(Vec::new()),
            Err(e) => Err(format!("{} did not read ({e})", path.display())),
        }
    }

    // writes: this login's authorized_keys; asked fleet seat guest join --write, fleet seat guest leave
    fn write_key_lines(&self, lines: &[String]) -> Result<(), String> {
        let path = self.keys_file();
        let said = |e: std::io::Error| format!("{} was not written ({e})", path.display());
        let dir = self.home.join(".ssh");
        DirBuilder::new().recursive(true).mode(0o700).create(&dir).map_err(said)?;
        let mode = fs::metadata(&path).map_or(0o600, |m| m.permissions().mode() & 0o7777);
        let new = dir.join(format!("authorized_keys.{}", hex_encode(&random_bytes::<6>().map_err(said)?)));
        let mut file = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&new).map_err(said)?; // fail-open-allow: a create-only write, never a read
        let text: String = lines.iter().map(|line| format!("{line}\n")).collect();
        file.write_all(text.as_bytes()).and_then(|()| file.set_permissions(fs::Permissions::from_mode(mode)))
            .and_then(|()| file.sync_all()).and_then(|()| fs::rename(&new, &path)).map_err(said)
    }

    /// Runs a program of this release with the administrator's key, as the seat-key check does. The flag names it: an agent may
    /// run this verb, and in its environment the client reads that key as a line of the shell profile and takes the agent's own
    /// (go/client/internal/ownkey).
    fn run(&self, program: &str, args: &[&str], cwd: Option<&Path>) -> Result<String, String> {
        let bin = entry_points()?;
        let mut cmd = Command::new(bin.join(program));
        cmd.args(args).arg("--key-file").arg(self.state.join("admin-key.json"));
        if let Some(home) = gates_dir(&self.global).ancestors().nth(2) {
            cmd.env("FLEET_HOME", home);
        }
        if let Some(dir) = cwd {
            cmd.current_dir(dir);
        }
        let done = bounded(&mut cmd, Some(b""), LIMIT).map_err(|e| format!("{program} did not start ({e})"))?;
        let said = format!("{}{}", done.out_text(), done.err_text());
        if done.ok() { Ok(said) } else { Err(said.trim().to_owned()) }
    }

    /// Whether the seat's record is one join made; None when it has none.
    fn recorded(&self, seat: &str) -> Result<Option<bool>, String> {
        let record = crate::duty::register_at(&self.global, &self.state).peek_map(seat).map_err(|e| format!("{seat}'s record does not read: {e}"))?;
        Ok(record.map(|r| r.get("title").and_then(Value::as_str) .is_some_and(|t| t.starts_with(TITLED))))
    }

    // writes: fleet's own
    fn join(&self, words: &[String]) -> Result<(), String> {
        let ask = Ask::read(words)?;
        let seat = ask.seat.as_str();
        let program = line_word(&stable_program()?)?;
        line_word(&self.global)?;
        // The name is judged before anything else, so nobody makes a key for a name that is then refused.
        if self.recorded(seat)?.is_none() {
            let mut asked: Map<String, Value> = [("project", &ask.project), ("room", &ask.room), ("family", &ask.family)].map(|(k, v)| (k.to_owned(), json!(v))).into_iter().collect();
            crate::record::admit_new_seat(&self.global, &crate::duty::register_at(&self.global, &self.state), seat, &mut asked, true).map_err(|e| e.to_string())?;
        }
        let (kind, blob) = public_key(&ask.key)?;
        let base = gates_dir(&self.global).join(seat);
        let gate = base.with_extension("json");
        if gate.exists() {
            return Err(format!("{seat} is let in already ({}); fleet seat guest leave {seat} first", gate.display()));
        }
        let mut lines = self.key_lines()?;
        // sshd takes the first line that names a key: one that stands here without our command would open a shell to it.
        if lines.iter().any(|line| line.split_whitespace().any(|w| w == blob)) {
            return Err(format!("{} names this key already; let the other computer make a key for this seat alone", self.keys_file().display()));
        }
        let mut add = vec!["seat", "add", seat, "--harness", HARNESS, "--family", &ask.family, "--agent-cmd", "/bin/true",
            "--project", &ask.project, "--room", &ask.room, "--title", TITLE, "--cwd", ask.cwd.to_str().ok_or("the project folder is not valid UTF-8")?];
        match self.recorded(seat)? {
            None => {}
            Some(true) => {
                add.push("--replace");
                self.run("fleet", &["seat", "archive", seat, "--unarchive"], None)?;
            }
            Some(false) => return Err(format!("{seat} is a seat of this computer; a guest gets a name of its own")),
        }
        let said = self.run("fleet", &add, Some(&ask.cwd))?;
        print!("{said}");
        let key = key_file(&self.global, seat);
        if !key.is_file() {
            return Err(format!("{seat} has no key yet ({}); nobody was let in. Run this again when it has one", key.display()));
        }
        let from = ask.from.as_deref().map(|from| format!(",from=\"{from}\"")).unwrap_or_default();
        let line = format!("restrict{from},command=\"{program}{}{kind} {blob} {seat}", self.gate_command(seat));
        let mut conf = json!({"project": ask.project, "room": ask.room, "cwd": ask.cwd, "chat": self.chat, "home": self.home, "waits": ask.waits, "tests_network": ask.tests_network, "own": ask.own, "by": ask.by});
        // Where the pages of this fleet read the computer's name (duty/guestdoor.rs gate_node); the guest itself never says it.
        if let Some(machine) = &ask.machine {
            conf["run"] = json!({"node": machine});
        }
        let said = |e: std::io::Error| format!("{} was not written ({e}); nobody was let in", gate.display());
        DirBuilder::new().recursive(true).mode(0o700).create(gates_dir(&self.global)).map_err(said)?;
        let stale = clear_seat_state(&base);
        if !stale.is_empty() {
            return Err(format!("prior seat state was not cleared: {}; nobody was let in", stale.join("; ")));
        }
        let mut file = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&gate).map_err(said)?; // fail-open-allow: a create-only write, never a read
        file.write_all(format!("{conf}\n").as_bytes()).map_err(said)?;
        // Until a seat has joined, a message to it does not reach its inbox; it joins as itself, with its own key.
        let own = Gate::open(&self.global, seat)?.run(&Run { argv: ["fleet", "chat", "join", "--seat", seat, "--room", &ask.room].map(str::to_owned).to_vec(), stdin: None })?;
        if own.0 != 0 {
            return Err(format!("{seat} did not join #{} ({}); fleet seat guest leave {seat}, then run this again", ask.room, clean(own.2.trim())));
        }
        if ask.write {
            lines.push(line.clone());
            self.write_key_lines(&lines)?;
            println!("\nAdded to {}:\n\n{line}\n", self.keys_file().display());
        } else {
            println!("\n{seat} is let in when this line stands in {} (--write adds it for you):\n\n{line}\n", self.keys_file().display());
        }
        if ask.from.is_none() {
            println!("The key works from any address; --from ADDRESS holds it to one.\n");
        }
        println!("On the other computer, save this as fleet-call, with its key, your user name and this computer's address filled in:\n\n{CALL_SCRIPT}");
        Ok(())
    }

    /// Every step stands alone, so a half that is gone does not keep the other half here. The gate file goes first: from
    /// then on no call is answered, whatever else stays.
    // writes: fleet's own
    fn leave(&self, seat: &str) -> Result<(), String> {
        named(seat, "seat name")?;
        let base = gates_dir(&self.global).join(seat);
        let gate = base.with_extension("json");
        let (mut left, mut owed) = (Vec::new(), Vec::new());
        let (mine, others): (Vec<String>, Vec<String>) = match self.key_lines() {
            Ok(lines) => lines.into_iter().partition(|line| self.own_line(line, seat)),
            Err(why) => {
                owed.push(why);
                (Vec::new(), Vec::new())
            }
        };
        if !gate.exists() && mine.is_empty() && self.recorded(seat)? != Some(true) {
            return Err(format!("{seat} is no guest here"));
        }
        match fs::remove_file(&gate) {
            Ok(()) => left.push(format!("removed {}", gate.display())),
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => owed.push(format!("{} was not removed ({e})", gate.display())),
        }
        owed.extend(clear_seat_state(&base));
        if !mine.is_empty() {
            match self.write_key_lines(&others) {
                Ok(()) => left.push(format!("took {} line(s) out of {}", mine.len(), self.keys_file().display())),
                Err(why) => owed.push(why),
            }
        }
        let front = self.state.join("run/fleetd.sock").display().to_string();
        match self.run("../bin/fleetc", &["identity-revoke", "--name", seat, "--confirm", "--sock", &front], None) {
            Ok(said) => {
                if !said.contains("unchanged") {
                    left.push("revoked its key".into());
                }
                keys_aside(&self.global, seat, &mut left, &mut owed);
            }
            Err(why) => owed.push(format!("its key was not revoked: {why}")),
        }
        if let Err(why) = self.run("fleet", &["seat", "archive", seat, "--because", "the guest left"], None) {
            owed.push(why);
        }
        println!("{seat}: {}", if left.is_empty() { "nothing was left to take away".into() } else { left.join("; ") });
        if owed.is_empty() { Ok(()) } else { Err(format!("{}\nRun fleet seat guest leave {seat} again", owed.join("\n"))) }
    }

    fn list(&self) -> Result<(), String> {
        let lines = self.key_lines()?;
        let dir = gates_dir(&self.global);
        let mut gates: Vec<PathBuf> = match fleetd_infra::fs::regular_files(&dir) {
            Ok(files) => files.into_iter().filter(|p| p.extension().is_some_and(|e| e == "json") && p.file_stem().and_then(|s| s.to_str()).is_some_and(plain)).collect(),
            Err(e) if e.kind() == ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(format!("{} did not read ({e})", dir.display())),
        };
        gates.sort();
        if gates.is_empty() {
            println!("no guest is let in here");
        }
        for gate in gates {
            let seat = gate.file_stem().and_then(|s| s.to_str()).unwrap_or_default().to_owned();
            let conf: Map<String, Value> = read_regular(&gate).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
            let word = |key: &str| conf.get(key).and_then(Value::as_str).unwrap_or("?").to_owned();
            let line = if lines.iter().any(|l| self.own_line(l, &seat)) { "its line is in authorized_keys" } else { "no line of join is in authorized_keys" };
            let last = read_regular(&gate.with_extension("log")).ok()
                .and_then(|b| serde_json::from_str::<Value>(String::from_utf8_lossy(&b).lines().last()?).ok()).and_then(|row| row["at"].as_f64());
            let last = last.map_or("never called".to_owned(), |at| format!("last call {} ago", fleetd_infra::time::age_m_hm(fleetd_infra::time::now_epoch() - at)));
            println!("{seat}  project {}  room {}  {line}  {last}", word("project"), word("room"));
        }
        Ok(())
    }
}

/// What join was asked.
struct Ask {
    seat: String,
    project: String,
    room: String,
    family: String,
    key: PathBuf,
    cwd: PathBuf,
    from: Option<String>,
    machine: Option<String>,
    waits: String,
    tests_network: String,
    own: bool,
    write: bool,
    /// The agent that ran join, which the front names (duty/mod.rs): who hears when the guest falls silent.
    by: Option<String>,
}

impl Ask {
    fn read(words: &[String]) -> Result<Ask, String> {
        let (mut seat, mut write, mut own, mut flags) = (None, false, false, BTreeMap::new());
        let mut rest = words.iter();
        while let Some(word) = rest.next() {
            match word.as_str() {
                "--write" => write = true,
                "--own" => own = true,
                "--project" | "--room" | "--key" | "--from" | "--family" | "--cwd" | "--machine" | "--waits" | "--tests-network" | "--by" => {
                    let value = rest.next().filter(|v| !v.is_empty() && !v.starts_with('-')).ok_or_else(|| format!("{word} wants a value"))?;
                    if flags.insert(word.as_str(), value.clone()).is_some() {
                        return Err(format!("{word} given twice"));
                    }
                }
                flag if flag.starts_with('-') => return Err(format!("{flag} is not a flag it takes\n{USAGE}")),
                _ if seat.is_none() => seat = Some(word.clone()),
                _ => return Err(format!("name one seat\n{USAGE}")),
            }
        }
        let mut take = |flag: &str| flags.remove(flag);
        let seat = seat.ok_or(USAGE)?;
        named(&seat, "a guest's name")?;
        let project = take("--project").ok_or("--project names the one project it works on")?;
        let room = take("--room").ok_or("--room names the one room it reads and writes")?;
        named(&project, "project")?;
        named(&room, "room")?;
        let from = take("--from");
        if from.as_ref().is_some_and(|f| f.len() > 200 || !f.bytes().all(|b| b.is_ascii_alphanumeric() || b".:*/,-".contains(&b))) {
            return Err("--from is an address or a host name".into());
        }
        let machine = take("--machine");
        if let Some(name) = &machine {
            if !plain(&name.to_ascii_lowercase()) {
                named(name, "--machine")?;
            }
        }
        let waits = take("--waits").unwrap_or_else(|| "agent".into());
        if !matches!(waits.as_str(), "agent" | "program") {
            return Err("--waits is agent or program".into());
        }
        let tests_network = take("--tests-network").unwrap_or_else(|| "none".into());
        if !matches!(tests_network.as_str(), "none" | "any") {
            return Err("--tests-network is none or any".into());
        }
        // pat-devin-2 is of the family devin.
        let family = take("--family").or_else(|| seat.rsplit('-').find(|part| !part.bytes().all(|b| b.is_ascii_digit())).map(str::to_owned));
        let cwd = fs::canonicalize(take("--cwd").unwrap_or_else(|| ".".into())).map_err(|e| format!("--cwd: {e}"))?;
        let key = take("--key").ok_or("--key names the file of the other computer's public key")?.into();
        let by = take("--by");
        Ok(Ask { family: family.unwrap_or_default(), seat, project, room, key, cwd, from, machine, waits, tests_network, own, write, by })
    }
}

/// The kind and the base64 of the one public key `path` holds.
fn public_key(path: &Path) -> Result<(String, String), String> {
    let text = read_regular(path).map_err(|e| format!("{} did not read ({e})", path.display()))?;
    let text = String::from_utf8(text).unwrap_or_default();
    if text.contains("PRIVATE KEY") {
        return Err(format!("{} is a private key; it stays on the other computer. Name the .pub file", path.display()));
    }
    let mut keys = text.lines().filter(|line| !line.trim().is_empty());
    let (line, more) = (keys.next().unwrap_or_default(), keys.next());
    let words: Vec<&str> = line.split_whitespace().take(2).collect();
    // The blob begins with its kind's length and name, so a line of options or of another file is none.
    let whole = |kind: &str, blob: &str| {
        base64_decode(blob).is_some_and(|b| b.len() > 40 && b.starts_with(&(kind.len() as u32).to_be_bytes()) && b[4..].starts_with(kind.as_bytes()))
    };
    match words.as_slice() {
        [kind, blob] if more.is_none() && whole(kind, blob) => Ok(((*kind).to_owned(), (*blob).to_owned())),
        _ => Err(format!("{} holds no single public ssh key", path.display())),
    }
}

/// The program the line names: the live release's when this one stands in an estate, so an upgrade does not cut the line.
fn stable_program() -> Result<PathBuf, String> {
    Ok(stable_of(Path::new(&fleetd_infra::proc::own_program()?)))
}

fn stable_of(exe: &Path) -> PathBuf {
    let live = exe.ancestors().nth(4).map(|estate| estate.join("live/bin/fleetd")).filter(|live| live.is_file());
    live.unwrap_or_else(|| exe.to_owned())
}

/// A path as the line can hold it: sshd ends the command at a quote, and hands it to the login's shell.
fn line_word(path: &Path) -> Result<String, String> {
    path.to_str().filter(|p| p.bytes().all(|b| b.is_ascii_alphanumeric() || b"/._-+@".contains(&b))).map(str::to_owned)
        .ok_or_else(|| format!("{} can't stand in a line of authorized_keys: it holds more than letters, digits and / . _ - + @", path.display()))
}

#[cfg(test)]
#[path = "guest_tests.rs"]
mod tests;
