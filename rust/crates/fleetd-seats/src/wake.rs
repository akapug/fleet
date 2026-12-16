//! `wake` — B8+B9 beacons and boot wake (MAP.md section 4, budget 1,600; this lane 1,400).
//!
//! Owns: the beacon verdict ladder; the `reboot-plan.json` contract; the seat waker's boot-pass JUDGEMENT
//! (which seats come back and whether a pane may be woken); the waiter answer to "is this a seat's waiter
//! and does its wake reach anyone"; and the pane-wake LINE and its once-per-row ledger. The live/attendance
//! census bodies and the pane host are neighbours (`census`, `host`); this module owns the DECISIONS those
//! bodies feed.
//!
//! ## The ruling this module is built to (DECISIONS.md line 17; the fleet lead's row `95f63390`, 12-03)
//!
//! A gen5 READER NEVER COLLAPSES. An unreadable fact is [`Reader::Unknown`], an absent one is [`Reader::Absent`],
//! and **the two never compare equal**. No tooth here pins a collapse. Where gen3 collapses an unreadable into a
//! confident action, this module keeps gen3's ACTION in a small NAMED POLICY FUNCTION at the consumer that cites
//! the gen3 `file:line` — never in the reader.
//!
//! ## The collapse that decides this module: the rest file
//!
//! gen3 reads a seat's rest record with `fleetd/seats/rest.py:read` (94-107); an unreadable rest is `(None, why)`,
//! a distinct answer each caller turns into a decision. Tracing every `rest.read` consumer at `f9c8d4cf97`:
//!
//! - the boot pass and supervisor resume a seat through `fleetd/seats/resume.py:plan` (188-192), where
//!   `rest UNKNOWN` REFUSES the resume: the seat stays down (**fails CLOSED** on the wake path);
//! - the pane typer's hold gate `fleetd/seats/holdtell.py:held` (17-32) raises on an unreadable rest and its caller
//!   types nothing (**fails CLOSED**);
//! - the beacon census `fleetd/seats/beacons.py:census` (413-417) sets `UNPROVEN`, a hold on the reachability
//!   ladder, not a wake;
//! - the state rule `fleetd/seats/state.py` (1568-1571) keeps `paused` UNKNOWN, so the classifier answers Unknown;
//! - the ONE consumer that fails OPEN is the rest-until-live writer `fleetd/seats/restlive.py:plan` (102): it hands
//!   `plan` `rest.read(...)[0]`, so an unreadable rest reads as `held=None` and it may WRITE a derived rest over an
//!   owner's record.
//!
//! So the reader here is honest ([`rest::read`] answers `Unknown`, never "not stopped"), and each consumer's gen3
//! action is preserved in [`policy`], with the restlive OPEN case named explicitly rather than hidden. The
//! divergence this could print is owed a `ledger/divergences.jsonl` row; that file does not exist on this branch,
//! so the row is noted in the commit message instead (DECISIONS.md).
//!
//! ## What is ported, with citations (gen3 `f9c8d4cf97`)
//!
//! - **waiters** — `fleetd/waiters.py` `words` (39-49), `wrapper`/`wrapping` (52-70), `parse` (73-102),
//!   `seat` (105-112), `keyless` (115-124), `follower` (127-130), `beacon` (133-135), `argv_of` (138-144),
//!   `env_of` (147-158), `wakes` (171-184), `unread` (192-228), `prints_whole` (231-237), `prove` (240-258). The
//!   `prove`/`wakes` pair is the one the census lane left uncovered and named as belonging here (MAP.md line 16).
//!   The pure words/parse/seat/follower/beacon surface is ported here because the brief assigns it to this module; an
//!   integration lane may dedupe it against `census`.
//! - **rest record** — `fleetd/seats/rest.py`: `invalid` (48-75), `_read`/`read` (78-107), `over` (110-112), `kind_words`
//!   (115-123), `phrase` (126-130), `mark`/`end` (153-191), `down_of`/`describe_down` (335-343), `_time` (36-45), the
//!   KIND_WORDS / VERSION constants (20-23; SUBDIR is the `seats.rest_dir` setting, `lifecycle::rest_path`). [`rest`] is
//!   the ONE model of the file, read and written; `lifecycle` keeps only the start gate's view of it.
//! - **beacon verdict** — `fleetd/seats/beacons.py:verdict` (331-360).
//! - **boot plan** — `fleetd/rebootplan.py`: `validate` (64-85), `PRESETS`/`DEFAULT_PRESET`/`PRESET_OTHERS` (48-61),
//!   `choices` (160-172), `RebootPlan.read` (198-211).
//! - **boot-pass judgement** — `fleetd/bones/seatwake.py:_judge` (863-935): which seats come back, the drain's own rest
//!   as the one hold it lifts (fleet/334), and the quiet-vs-page split. The live-set ticks, the resume door and the
//!   pane host are the caller's acts.
//! - **pane line** — `fleetd/seats/panewake.py`: `wake_line` (313-345), `nag_line` (411-424), `lane_fill_line`
//!   (427-435), the typed-row ledger (59-104, LEDGER_KEEP 500). The TYPING is the `host` lane's.
//!
//! ## What this module does NOT cover (named so a caller is not lied to)
//!
//! The live-set / supervisor Tick, the pane-host readiness wait and the width report are I/O over the `host` lane
//! with no decision this module owns; the reboot plan's WRITE (`for_wake`/`consume`, `make_record`) is the owner
//! door's. [`read`] reads files; the `/proc` walk is `census`.

/// Why a reader could not answer: the reason carried, never folded into a value.
pub type Why = String;

/// The three-way answer every reader gives. `Absent` is a benign default (no file, nobody reading); `Unknown` is a
/// read that failed and must never compare equal to `Absent`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reader<T> {
    /// The instrument answered with a value.
    Read(T),
    /// The thing is absent: no file, nobody reading. An answer, not a failure.
    Absent,
    /// The read failed, for the reason carried. UNKNOWN.
    Unknown(Why),
}

impl<T> Reader<T> {
    /// Did the instrument read a value?
    pub fn is_read(&self) -> bool {
        matches!(self, Reader::Read(_))
    }

    /// The value when read, else `None`.
    pub fn value(&self) -> Option<&T> {
        match self {
            Reader::Read(value) => Some(value),
            _ => None,
        }
    }

    /// The reason a read failed, when it did.
    pub fn unknown(&self) -> Option<&str> {
        match self {
            Reader::Unknown(why) => Some(why),
            _ => None,
        }
    }
}

// =============================================================================================
// Waiters — the ONE answer to "is this a seat's waiter and does its wake reach anyone".
// Ported from fleetd/waiters.py. Pure over argv words, an environment, and an fd table.
// =============================================================================================

/// An fd's kind, as the wake test reads it (waiters.py:171-184). The census lane's `ProcFs::fd_kind` produces this;
/// the wake module consumes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FdKind {
    /// A pipe: a reader is on the other end.
    Fifo,
    /// A socket: a harness Monitor reads it whole.
    Socket,
    /// A regular file: read only when the launching call ends.
    Regular,
    /// A character device: a terminal a person reads, or a device nobody does (`/dev/null`).
    Char,
    /// Neither a pipe, a socket, a terminal nor a file.
    Other,
}

pub mod waiters {
    use super::{FdKind, Why};
    use std::collections::BTreeMap;
    /// The commands a waiter runs under, by basename (waiters.py:26).
    pub const CLI_NAMES: [&str; 2] = ["fleet", "fab"];
    /// The verb a waiter runs (waiters.py:27).
    pub const VERB: [&str; 2] = ["chat", "wait"];
    /// The environment keys a waiter names its seat by, when no flag does (waiters.py:28).
    pub const SEAT_ENV: [&str; 2] = ["FLEET_CHAT_NAME", "MELD_CHAT_NAME"];
    /// Where the compiled client takes its seat key when no `--key-file` names it (waiters.py:30).
    pub const KEY_ENV: &str = "FLEETD_KEY_FILE";
    /// The most of a process's cmdline this reader takes (waiters.py:31).
    pub const ARGV_BYTES: usize = 65_536;
    /// The boolean flags `fleet chat wait` takes (waiters.py:33).
    pub const BOOLEAN: [&str; 7] = ["ambient", "follow", "once", "replace", "down", "any", "on-behalf"];
    /// The valued flags `fleet chat wait` takes (waiters.py:34). Baseline `f9c8d4cf97` carries `waiter`.
    pub const VALUED: [&str; 7] = ["sock", "key-file", "timeout", "hold-ms", "room", "seat", "waiter"];

    /// The index just past a hub-cost wrapper in `command`: `hub-cost/scripts/call_<hex>.sh` (gen3 `_CALL_SH`) or
    /// `hub-cost/scripts/repl_<uuid>.sh`. The command the wrapper runs begins there. Shared with `gather::open_tool`.
    pub fn wrapper_end(command: &str) -> Option<usize> {
        const CALL: &str = "hub-cost/scripts/call_";
        const REPL: &str = "hub-cost/scripts/repl_";
        let mut from = 0;
        while from < command.len() {
            let rest = command.get(from..)?;
            let call = rest.find(CALL);
            let repl = rest.find(REPL);
            let (at, mark) = match (call, repl) {
                (Some(c), Some(r)) if c <= r => (c, CALL),
                (Some(_), Some(r)) => (r, REPL),
                (Some(c), None) => (c, CALL),
                (None, Some(r)) => (r, REPL),
                (None, None) => return None,
            };
            let start = from + at + mark.len();
            let tail = command.get(start..).unwrap_or("");
            let body = if mark == CALL {
                let hex = tail.bytes().take_while(|b| b.is_ascii_hexdigit()).count();
                (hex > 0).then_some(hex)
            } else {
                uuid_len(tail)
            };
            if let Some(body) = body {
                if tail.get(body..).is_some_and(|after| after.starts_with(".sh")) {
                    return Some(start + body + 3);
                }
            }
            from = start;
        }
        None
    }

    /// 8-4-4-4-12 hex, the `repl_<uuid>.sh` body. None when the text is not that spelling.
    fn uuid_len(text: &str) -> Option<usize> {
        let groups = [8usize, 4, 4, 4, 12];
        let bytes = text.as_bytes();
        let mut at = 0;
        for (i, len) in groups.iter().enumerate() {
            if i > 0 {
                if bytes.get(at) != Some(&b'-') {
                    return None;
                }
                at += 1;
            }
            if bytes.get(at..at + len)?.iter().all(|b| b.is_ascii_hexdigit()) {
                at += len;
            } else {
                return None;
            }
        }
        Some(at)
    }

    /// The argv of the command a hub-cost `call_` or `repl_` wrapper is running, else None (the words are already the command).
    fn command_after_wrapper(argv: &[String]) -> Option<Vec<String>> {
        for (i, word) in argv.iter().enumerate() {
            let Some(end) = wrapper_end(word) else { continue };
            let mut rest = Vec::new();
            if let Some(tail) = word.get(end..) {
                let tail = tail.trim();
                if !tail.is_empty() {
                    rest.extend(tail.split_whitespace().map(str::to_owned));
                }
            }
            for later in &argv[i + 1..] {
                rest.extend(later.split_whitespace().map(str::to_owned));
            }
            return Some(rest);
        }
        None
    }

    /// What follows `fleet chat wait` in a process's own argv, else `None` (waiters.py:39-49). A hub-cost wrapper
    /// (`call_<hex>.sh` or `repl_<uuid>.sh`) is not the command: the words after it are.
    pub fn words(argv: &[String]) -> Option<Vec<String>> {
        if let Some(rest) = command_after_wrapper(argv) {
            return words_of(&rest);
        }
        words_of(argv)
    }

    fn words_of(argv: &[String]) -> Option<Vec<String>> {
        for (i, word) in argv.iter().enumerate() {
            let rest_at = if word == "-m" && argv.get(i + 1).is_some_and(|next| CLI_NAMES.contains(&next.as_str())) {
                Some(i + 2)
            } else if word != "-m" && CLI_NAMES.contains(&basename(word)) {
                Some(i + 1)
            } else {
                None
            };
            let Some(at) = rest_at else { continue };
            let rest = &argv[at..];
            return if rest.len() >= 2 && rest[0] == VERB[0] && rest[1] == VERB[1] {
                Some(rest[2..].to_vec())
            } else {
                None
            };
        }
        None
    }

    /// `os.path.basename`.
    fn basename(path: &str) -> &str {
        path.rsplit_once('/').map_or(path, |(_, tail)| tail)
    }

    /// `strconv.ParseBool` spellings (waiters.py:36).
    fn parse_bool(value: &str) -> Option<bool> {
        match value {
            "1" | "t" | "T" | "TRUE" | "true" | "True" => Some(true),
            "0" | "f" | "F" | "FALSE" | "false" | "False" => Some(false),
            _ => None,
        }
    }

    /// One parsed waiter flag: a boolean, or a word.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum Flag {
        Bool(bool),
        Word(String),
    }

    /// `(flags, proved)` (waiters.py:73-102): the words read as Go's flag package reads them for `runChatWait`. `proved`
    /// is false when a word is not a flag this client serves exactly; its mode is then unknown and every reader takes
    /// the reading that claims no wake. Flags after an unknown one still read.
    pub fn parse(words: &[String]) -> (BTreeMap<String, Flag>, bool) {
        let (mut flags, mut proved, mut i) = (BTreeMap::new(), true, 0);
        while i < words.len() {
            let word = &words[i];
            i += 1;
            if word == "--" || word.len() < 2 || !word.starts_with('-') { break; }
            let body = word.strip_prefix("--").unwrap_or(&word[1..]);
            let (name, value) = match body.split_once('=') { Some((n, v)) => (n, Some(v.to_owned())), None => (body, None) };
            if BOOLEAN.contains(&name) {
                match value {
                    None => { flags.insert(name.to_owned(), Flag::Bool(true)); }
                    Some(v) => match parse_bool(&v) { Some(b) => { flags.insert(name.to_owned(), Flag::Bool(b)); } None => proved = false },
                }
            } else if VALUED.contains(&name) {
                match value {
                    Some(v) => { flags.insert(name.to_owned(), Flag::Word(v)); }
                    None if i >= words.len() => { proved = false; break; }
                    None => { flags.insert(name.to_owned(), Flag::Word(words[i].clone())); i += 1; }
                }
            } else { proved = false; }
        }
        (flags, proved)
    }

    /// The seat a waiter's words name, then its environment's (waiters.py:105-112). `env` is read only when no flag
    /// names the seat.
    pub fn seat(words: &[String], env: &BTreeMap<String, String>) -> Option<String> {
        if let Some(Flag::Word(seat)) = parse(words).0.get("seat") {
            if !seat.is_empty() {
                return Some(seat.clone());
            }
        }
        SEAT_ENV
            .iter()
            .find_map(|key| env.get(*key).filter(|value| !value.is_empty()).cloned())
    }

    /// A compiled client's wait that names no seat key reaches no fleetd (waiters.py:115-124). Gen 1's Python client
    /// needs no key and is not asked.
    pub fn keyless(words: &[String], env: &BTreeMap<String, String>) -> bool {
        if matches!(parse(words).0.get("key-file"), Some(Flag::Word(_))) {
            return false;
        }
        !env.get(KEY_ENV).is_some_and(|value| !value.is_empty())
    }

    /// It prints each ring and runs on: its line, not its exit, is the wake (waiters.py:127-130). Words whose mode is
    /// unknown read as a follower.
    pub fn follower(words: &[String]) -> bool {
        let (flags, proved) = parse(words);
        !proved
            || (matches!(flags.get("follow"), Some(Flag::Bool(true)))
                && !matches!(flags.get("once"), Some(Flag::Bool(true))))
    }

    /// A seat's beacon, not a room watch (`--any`) (waiters.py:133-135).
    pub fn beacon(words: &[String]) -> bool {
        !matches!(parse(words).0.get("any"), Some(Flag::Bool(true)))
    }

    /// The `unread` proof (waiters.py:192-228): why nothing reads this process's prints, when that is PROVED, else
    /// `None` (it reaches a reader, or it cannot be told). It is [`wakes`] with a person's terminal counted as a reader;
    /// anything unreadable answers `None` (an unknown refuses nothing). `owned`: the proc entry is this user's. `alive`:
    /// `life` returned a non-zombie process.
    pub fn unread(fd1: FdKind, follower: bool, owned: bool, alive: bool, sid: SidProof) -> Option<&'static str> {
        if !owned || !alive {
            return None;
        }
        match fd1 {
            FdKind::Fifo | FdKind::Socket => None,
            FdKind::Char => None, // a terminal a person reads, or a device: the caller passes Char only for a terminal major
            FdKind::Regular => {
                if follower {
                    Some("a --follow wait writes a file that is read only when it exits, which a follower never does")
                } else if sid.reader_lives() {
                    None
                } else {
                    Some("its stdout is a file whose launching call has ended (a shell `&` job outlives the tool call that started it)")
                }
            }
            FdKind::Other => Some("its stdout is neither a pipe, a socket, a terminal nor a file"),
        }
    }

    /// Whether a character device major is a terminal a person reads: the console and virtual terminals (4, 5) and
    /// pseudo-terminals (136-143) (waiters.py:187-189).
    pub fn terminal_major(major: u32) -> bool {
        matches!(major, 4 | 5 | 136..=143)
    }

    /// Whether a one-shot's stdout file's launching call is still open (waiters.py:181-184): proved when its session id
    /// is its own pid, or the session leader's proc entry still exists.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct SidProof {
        /// The session id, when it read.
        pub sid: Option<i32>,
        /// The pid to compare against the session id.
        pub pid: i32,
        /// Does the session leader's `/proc/<sid>` still exist?
        pub sid_exists: bool,
    }

    impl SidProof {
        /// The launching call is still open: the session is the pid's own, or its leader lives.
        pub fn reader_lives(&self) -> bool {
            match self.sid {
                Some(sid) => sid == self.pid || self.sid_exists,
                None => false,
            }
        }
    }

    /// Why nothing reads what this process prints (waiters.py:171-184 `wakes`), the half the census lane left
    /// uncovered. `true` when its wake reaches someone, by its fd 1: a pipe or a socket always; a ONE-SHOT's regular
    /// file while its launching call is still open; a follower's file never; `/dev/null`, a terminal and anything else
    /// never. gen3's own rule: an fd that will NOT read is NO PROOF, so [`wakes`] answers `false` there (while
    /// [`unread`] answers `None`, an unknown that refuses nothing).
    pub fn wakes(fd1: FdKind, follower: bool, sid: SidProof) -> bool {
        match fd1 {
            FdKind::Fifo | FdKind::Socket => true,
            _ if follower => false,
            FdKind::Regular => sid.reader_lives(),
            _ => false,
        }
    }

    /// The shipped `beacons.arm_recipes` catalog default (`shipped_fleet.json`), read once per process.
    pub fn shipped_arm_recipes() -> Vec<String> {
        crate::duty::shipped_defaults()
            .get("beacons.arm_recipes")
            .and_then(|v| v.as_array())
            .map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_owned)).collect())
            .unwrap_or_default()
    }

    /// The beacon arm recipe from the `beacons.arm_recipes` setting (`<name>=<cmd>`; task/13593) for the first of `names`
    /// an entry lists (a register record's family, then its harness: [`crate::recipe::arm_names`]), else the `*` entry,
    /// else `fleet chat wait --seat {seat}`.
    pub fn arm_recipe_of(names: &[&str], seat: &str, entries: &[String]) -> String {
        let listed: Vec<(&str, &str)> = entries
            .iter()
            .filter_map(|entry| entry.split_once('='))
            .map(|(k, v)| (k.trim(), v.trim()))
            .filter(|(_, v)| !v.is_empty())
            .collect();
        names
            .iter()
            .find_map(|name| listed.iter().find(|(k, _)| name.eq_ignore_ascii_case(k)).map(|(_, v)| *v))
            .or_else(|| listed.iter().find(|(k, _)| *k == "*").map(|(_, v)| *v))
            .unwrap_or("fleet chat wait --seat {seat}")
            .replace("{seat}", seat)
    }

    /// The description a beacon's Monitor carries (gen3 fleet/seats_advice.py `BEACON_DESCRIPTION`).
    pub const BEACON_DESCRIPTION: &str = "inbox beacon";
    /// How a one-shot beacon is re-armed (gen3 sessionstart.py `BEACON_EXPIRY_TERSE`).
    pub const ONE_SHOT_EXPIRY: &str = "one-shot: a wake ends with exactly one live waiter; if the duplicate guard says one is live, that is the re-arm; never on NO RE-ARM DUE; never record its ID";
    /// How a follower is re-armed: its rows reach the seat as Monitor events while it runs, so nothing re-arms per row,
    /// and only the Monitor's own timeout (the harness's lease, `beacons.lease_s`) ends it.
    pub const WARM_EXPIRY: &str = "WARM: each row reaches you as a Monitor event while it runs, so nothing re-arms per row; arm the same Monitor again only when it reports its timeout; never record its ID";

    /// Whether an arm command follows (`--follow` without `--once`): it prints each row and keeps waiting, so only a
    /// streaming reader (Claude Code's Monitor) holds it; a background task read on exit never would (the wait refuses it,
    /// `no_reader`).
    pub fn arm_follows(command: &str) -> bool {
        let words: Vec<&str> = command.split_whitespace().collect();
        words.contains(&"--follow") && !words.contains(&"--once")
    }

    /// A seat's beacon arm, in the one form every text that teaches it uses (the SessionStart banner, the boot brief, the
    /// Stop hold, the DEAF remedy).
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct Arm {
        /// The wait command: [`arm_recipe_of`], given `--follow` when `seats_advice.beacon_mode` is `burst` and the seat's
        /// harness is of the class whose shipped recipe follows ([`burst_follows`]).
        pub command: String,
        /// The tool call that holds it: a follower as a Monitor for the harness's lease, else a background task.
        pub call: String,
        /// Whether it follows ([`arm_follows`]).
        pub warm: bool,
        /// How it is re-armed: [`WARM_EXPIRY`] or [`ONE_SHOT_EXPIRY`].
        pub expiry: &'static str,
    }

    impl Arm {
        /// The arm inside a sentence ("re-arm {said}"), the words every line typed or said to a seat uses.
        pub fn said(&self) -> String {
            arm_said(&self.command)
        }
    }

    /// [`Arm::said`] of a wait command. A recipe that follows is held by a streaming monitor, never a background task (the
    /// wait refuses it, no_reader); any other exits to wake its seat, so a background task holds it.
    pub fn arm_said(command: &str) -> String {
        if arm_follows(command) {
            format!("`{command}` as a Monitor (each row arrives as its event, so it is re-armed only when the Monitor reports its timeout)")
        } else {
            format!("`{command}` in background (it stays up through working turns and exits only to wake the seat idle, so it is armed once per wake)")
        }
    }

    /// A seat's own arm in words, from its register record and the estate's settings under `global`: the `*` one-shot for a
    /// seat with no record or a record that names no harness.
    pub fn seat_arm_said(global: &std::path::Path, record: Option<&serde_json::Map<String, serde_json::Value>>, seat: &str) -> String {
        let names = record.map(crate::recipe::arm_names).unwrap_or_default();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        let settings = crate::duty::read_settings_map(global).unwrap_or_default();
        beacon_arm(&names, seat, &|key| match key {
            "beacons.arm_recipes" => settings.get(key).cloned().or_else(|| Some(serde_json::json!(shipped_arm_recipes()))),
            _ => settings.get(key).cloned(),
        })
        .said()
    }

    /// Whether `seats_advice.beacon_mode` `burst` may make this seat's arm follow: only where the shipped
    /// `beacons.arm_recipes` recipe for its names follows, the class of harness whose Monitor streams a follower (the Claude
    /// Code harnesses). A seat whose shipped recipe is the one-shot (agy, pi, any vendor CLI, the `*` fallback) takes a turn
    /// only when its background task ends, so a follower never wakes it and burst leaves its one-shot (12-15: an agy and a pi
    /// seat armed Claude-shaped `--follow` waits and went deaf for hours). Gen3 `seatwords._beacon` gave every seat the
    /// Monitor under burst (divergence arm-texts-render-the-seats-own-recipe).
    pub fn burst_follows(names: &[&str], seat: &str) -> bool {
        arm_follows(&arm_recipe_of(names, seat, &shipped_arm_recipes()))
    }

    /// The seat's [`Arm`] from its settings: `beacons.arm_recipes` (a recipe with `--follow` is the WARM beacon, the
    /// shipped default for the Claude Code harnesses, whose Monitor streams it), `seats_advice.beacon_mode` (`burst`
    /// makes the arm follow for a seat of the following class, [`burst_follows`]) and `beacons.lease_s` (the Monitor's
    /// `timeout_ms`). An unread setting reads as absent: no recipe (the one-shot), no burst, gen3's 1800 s lease.
    pub fn beacon_arm(names: &[&str], seat: &str, setting: &dyn Fn(&str) -> Option<serde_json::Value>) -> Arm {
        // Read each key through one named accessor, so the ledger's reader scan (fleetd-chat duty9_ledger_routes) sees
        // this file read beacons.arm_recipes, seats_advice.beacon_mode and beacons.lease_s.
        struct Settings<'a>(&'a dyn Fn(&str) -> Option<serde_json::Value>);
        impl Settings<'_> {
            fn get(&self, key: &str) -> Option<serde_json::Value> {
                (self.0)(key)
            }
        }
        let settings = Settings(setting);
        let recipes: Vec<String> = settings.get("beacons.arm_recipes")
            .and_then(|v| v.as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_owned)).collect()))
            .unwrap_or_default();
        let mut command = arm_recipe_of(names, seat, &recipes);
        let burst = settings.get("seats_advice.beacon_mode").is_some_and(|v| v.as_str() == Some("burst"));
        if burst && !arm_follows(&command) && burst_follows(names, seat) {
            command.push_str(" --follow");
        }
        let warm = arm_follows(&command);
        let quoted = |s: &str| serde_json::to_string(s).unwrap_or_else(|_| format!("\"{s}\""));
        let call = if warm {
            let lease_s = settings.get("beacons.lease_s").and_then(|v| v.as_u64()).unwrap_or(1800);
            format!("Monitor(command: {}, description: {}, timeout_ms: {})", quoted(&command), quoted(BEACON_DESCRIPTION), lease_s.saturating_mul(1000))
        } else {
            format!("Bash(command: {}, run_in_background: true)", quoted(&command))
        };
        Arm { command, call, warm, expiry: if warm { WARM_EXPIRY } else { ONE_SHOT_EXPIRY } }
    }

    /// A line this process prints reaches its harness whole, as an event: its fd 1 is a socket (waiters.py:231-237).
    pub fn prints_whole(fd1: FdKind) -> bool {
        matches!(fd1, FdKind::Socket)
    }

    /// A reader that cannot answer is UNKNOWN, not "no waiter".
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum Proven {
        /// A waiter: the seat it waits for, whether it is a follower, and its start time (waiters.py:258).
        Waiter { seat: String, follower: bool, starttime: u64 },
        /// Not a waiter of any seat: a proved absence.
        NotWaiter,
        /// The read failed: UNKNOWN, never "no waiter" (waiters.py:245-248).
        Unknown(Why),
    }

    /// `(seat, follower, starttime)` of a process of this user that is a seat's waiter by its argv, and (when no
    /// `--seat` names one) its environment, read between two reads of its start time that agree (waiters.py:240-258
    /// `prove`). Its sink isn't judged here: [`wakes`] is asked each time.
    ///
    /// The caller has read: whether the proc entry is this user's (`owned`); the before- and after-starttime (equal
    /// means one incarnation); the argv; and (lazily) the environment. An unreadable argv or environment is
    /// [`Proven::Unknown`], never a presence or absence.
    pub fn prove(
        owned: Result<bool, Why>,
        before: Option<u64>,
        after: Option<u64>,
        argv: Result<Option<Vec<String>>, Why>,
        env: impl FnOnce() -> Result<BTreeMap<String, String>, Why>,
    ) -> Proven {
        match owned {
            Ok(false) => return Proven::NotWaiter,
            Err(why) => return Proven::Unknown(why),
            Ok(true) => {}
        }
        let Some(before) = before else {
            return Proven::Unknown("the process's stat did not read".to_owned());
        };
        let argv = match argv {
            Ok(Some(argv)) => argv,
            Ok(None) => return Proven::NotWaiter,
            Err(why) => return Proven::Unknown(why),
        };
        let Some(said) = words(&argv) else {
            return Proven::NotWaiter;
        };
        if !beacon(&said) {
            return Proven::NotWaiter;
        }
        let env = match env() {
            Ok(env) => env,
            Err(why) => return Proven::Unknown(why),
        };
        let Some(named) = seat(&said, &env) else {
            return Proven::NotWaiter;
        };
        let Some(after) = after else {
            return Proven::Unknown("the process's stat did not read on the second look".to_owned());
        };
        if after != before {
            // A pid another process now holds is no waiter (a dead wait never reads as live).
            return Proven::NotWaiter;
        }
        Proven::Waiter {
            seat: named,
            follower: follower(&said),
            starttime: before,
        }
    }

    /// A cmdline's words (`\0`-separated, empty dropped) (waiters.py:138-144).
    pub fn argv_of(raw: &[u8]) -> Option<Vec<String>> {
        let raw = &raw[..raw.len().min(ARGV_BYTES)];
        let words: Vec<String> = raw
            .split(|byte| *byte == 0)
            .filter(|word| !word.is_empty())
            .map(|word| String::from_utf8_lossy(word).into_owned())
            .collect();
        if words.is_empty() {
            None
        } else {
            Some(words)
        }
    }

    /// `\0`-separated `KEY=VALUE` (waiters.py:147-158).
    pub fn env_of(raw: &[u8]) -> BTreeMap<String, String> {
        let mut env = BTreeMap::new();
        for pair in raw.split(|byte| *byte == 0) {
            if let Some(eq) = pair.iter().position(|byte| *byte == b'=') {
                let key = String::from_utf8_lossy(&pair[..eq]).into_owned();
                let value = String::from_utf8_lossy(&pair[eq + 1..]).into_owned();
                env.insert(key, value);
            }
        }
        env
    }

    /// True when this process is one of `wrappers`: its argv[0]'s basename, or its executable's (or that resolved), is one
    /// of them (waiters.py:52-59).
    pub fn wrapper(argv: &[String], exe: Option<&str>, wrappers: &[String]) -> bool {
        let named = |path: &str| wrappers.iter().any(|word| word == basename(path));
        !argv.is_empty() && (named(&argv[0]) || exe.is_some_and(|exe| named(exe) || named(&realpath(exe))))
    }

    /// The pids that only wrap a waiter: a known wrapper whose argv reads as a waiter and one of whose children is a
    /// waiter too (waiters.py:62-70). `rows` is `(pid, ppid, argv, exe_basename)`.
    pub fn wrapping(rows: &[(i32, i32, Vec<String>, Option<String>)], wrappers: &[String]) -> Vec<i32> {
        let waiting: std::collections::BTreeSet<i32> = rows.iter().filter(|(_, _, argv, _)| words(argv).is_some()).map(|(pid, _, _, _)| *pid).collect();
        let parents: std::collections::BTreeSet<i32> = rows.iter().filter(|(pid, _, _, _)| waiting.contains(pid)).map(|(_, ppid, _, _)| *ppid).collect();
        rows.iter().filter(|(pid, _, argv, exe)| waiting.contains(pid) && parents.contains(pid) && wrapper(argv, exe.as_deref(), wrappers)).map(|(pid, _, _, _)| *pid).collect()
    }

    use crate::pytext::normpath as realpath;
}

// =============================================================================================
// The rest record — the reader is honest, the decision is a named policy (DECISIONS.md line 17).
// =============================================================================================

pub mod rest {
    //! THE rest record: the one model of `<global>/<seats.rest_dir>/<seat>.json` (gen3 `fleetd/seats/rest.py`), its shape
    //! law, its reader and its two writers. Every gen5 reader and writer of the file goes through this module: the seat
    //! verbs and the owner door write it ([`mark`]/[`end`]), the wake census and its policies, the seat facts, the
    //! lifecycle start gate (`lifecycle::read_rest`), the hooks' hold, the planner and the chat holds read it
    //! ([`super::read::rest_record`]). gen5 once kept a second model in `lifecycle` whose shape law refused a null
    //! `kind` gen3 accepts, so one record read HELD at the start gate and ENDED in the census; that model is gone.
    use super::{Reader, Why};
    use crate::pytext::{clip, py_repr, py_str, py_truthy};
    use serde_json::{Map, Value};
    use std::collections::BTreeMap;

    /// The record version this reader accepts (rest.py:20).
    pub const VERSION: i64 = 1;
    /// The known `kind` values and their words (rest.py:23 `KIND_WORDS`).
    pub const KIND_WORDS: [(&str, &str); 3] = [("wall", "pool wall"), ("furlough", "furlough"), ("retired", "retirement")];
    /// `phrase`'s cut of the owner's words (rest.py:128 `[:400]`).
    pub const PHRASE_BECAUSE_MAX: usize = 400;
    /// `phrase`'s cut of the recorder (rest.py:129 `[:64]`).
    pub const PHRASE_BY_MAX: usize = 64;
    /// `mark`'s and `end`'s cut of the words they write (rest.py:163, :190 `[:400]`).
    pub const MARK_BECAUSE_MAX: usize = 400;

    /// A seat's rest record, the shape gen3's `mark` writes (rest.py:163) and `end` writes over (rest.py:190
    /// `dict(base, ended=...)`). A record [`invalid`] accepts always decodes; a field this type does not model rides in
    /// `rest` and is written back unchanged (DECISIONS.md "Unknown fields round-trip").
    #[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
    pub struct RestRecord {
        pub v: i64,
        pub seat: String,
        pub by: String,
        #[serde(default)]
        pub role: Option<String>,
        pub because: String,
        pub at: f64,
        /// `null` on disk when open-ended, as gen3 writes it.
        #[serde(default)]
        pub until: Option<f64>,
        /// Absent for the owner's pause; a null `kind` is no kind (rest.py:62).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub kind: Option<String>,
        #[serde(default)]
        pub ended: Option<Ended>,
        /// Fields this struct does not model, carried through unchanged on the next write.
        #[serde(flatten)]
        pub rest: BTreeMap<String, serde_json::Value>,
    }

    /// The ending of a rest, as `end` writes it (rest.py:190 `{"by", "role", "at", "because"}`).
    #[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
    pub struct Ended {
        pub by: String,
        #[serde(default)]
        pub role: Option<String>,
        pub at: f64,
        #[serde(default)]
        pub because: Option<String>,
    }

    /// What kind of rest a record is, in the words every renderer says (rest.py:115-123 `kind_words`): a pool wall, a
    /// furlough, a retirement, a DERIVED rest, else the owner's pause.
    pub fn kind_words(record: &RestRecord) -> String {
        if let Some(word) = record
            .kind
            .as_deref()
            .and_then(|kind| KIND_WORDS.iter().find(|(key, _)| *key == kind).map(|(_, word)| *word))
        {
            return word.to_owned();
        }
        if record.role.as_deref() == Some("derived") {
            return format!("derived rest by {}", record.by);
        }
        "owner pause".to_owned()
    }

    /// Why `rec` is not this seat's rest record, or `None` (rest.py:48-75 `invalid`) — THE one shape law for the record
    /// `mark` writes. An unreadable record is UNKNOWN to every reader and the answer leans towards holding.
    pub fn invalid(rec: &serde_json::Value, seat: &str) -> Option<String> {
        let Some(object) = rec.as_object() else {
            return Some("not a JSON object".to_owned());
        };
        if !(object.get("v").is_some_and(is_int) && object.get("v").and_then(serde_json::Value::as_i64) == Some(VERSION)) {
            return Some(format!("version {}, want {VERSION}", json_short(object.get("v"))));
        }
        let named = object.get("seat").and_then(serde_json::Value::as_str).unwrap_or("");
        if !named.to_lowercase().eq(&seat.to_lowercase()) {
            return Some(format!("names seat {}", json_short(object.get("seat"))));
        }
        for key in ["by", "because"] {
            let ok = object.get(key).and_then(serde_json::Value::as_str).is_some_and(|text| !text.trim().is_empty());
            if !ok {
                return Some(format!("field {} missing or not text", py_repr(key)));
            }
        }
        // rest.py:62 `rec.get("kind") is not None and rec.get("kind") not in KIND_WORDS`: a null kind is no kind.
        if let Some(kind) = object.get("kind").filter(|value| !value.is_null()) {
            if !kind.as_str().is_some_and(|word| KIND_WORDS.iter().any(|(key, _)| *key == word)) {
                return Some(format!("field 'kind' is {}, which is not a kind fleet knows", json_short(Some(kind))));
            }
        }
        if !is_time(object.get("at")) {
            return Some("field 'at' is not a time".to_owned());
        }
        if object.get("until").is_some_and(|value| !value.is_null()) && !is_time(object.get("until")) {
            return Some("field 'until' is not a time".to_owned());
        }
        if let Some(ended) = object.get("ended").filter(|value| !value.is_null()) {
            let ok = ended.as_object().is_some_and(|inner| {
                inner.get("by").and_then(serde_json::Value::as_str).is_some() && is_time(inner.get("at"))
            });
            if !ok {
                return Some("field 'ended' is not an ending".to_owned());
            }
        }
        None
    }

    /// A JSON int, and only an int, as `type(value) is int` (rest.py:59).
    fn is_int(value: &serde_json::Value) -> bool {
        value.is_i64() || value.is_u64()
    }

    /// A time a clock can spell (rest.py:36-45 `_time`): a finite number whose epoch renders. `NaN`/`Infinity` and a
    /// timestamp past an ISO renderer are refused, so an unreadable `until` never reads as ended.
    fn is_time(value: Option<&serde_json::Value>) -> bool {
        match value {
            Some(serde_json::Value::Number(number)) => number.as_f64().and_then(crate::lifecycle::epoch_ts).is_some(),
            _ => false,
        }
    }

    fn json_short(value: Option<&serde_json::Value>) -> String {
        // gen3 spells the value with Python's `%r`: `True`/`False`/`None` for a bool and a null, a single-quoted
        // repr for a string, else the JSON text for a number/array/object.
        match value {
            None | Some(serde_json::Value::Null) => "None".to_owned(),
            Some(serde_json::Value::Bool(true)) => "True".to_owned(),
            Some(serde_json::Value::Bool(false)) => "False".to_owned(),
            Some(serde_json::Value::String(text)) => py_repr(text),
            Some(value) => value.to_string(),
        }
    }

    /// Parse one rest record from its bytes and the seat it must name, answering the THREE-WAY reader: absent is
    /// [`Reader::Absent`]; a file that will not parse or is not a v1 record is [`Reader::Unknown`] (gen3's `_read`+`read`
    /// collapse the parse failure into `(None, why)`; here it stays distinct from absence); a valid record is
    /// [`Reader::Read`]. A member named twice does not parse (rest.py:85 `object_pairs_hook=pk.unique_fields`): two
    /// readers once took different `ended` members of one file, one answering a held seat and the other an awake one.
    pub fn read(bytes: Result<Option<Vec<u8>>, Why>, seat: &str) -> Reader<RestRecord> {
        parse("rest", bytes, seat)
    }

    /// [`read`], each UNKNOWN naming `label` (the file's path, from [`super::read::rest_record`]) as gen3 names it:
    /// `<path> unreadable (...)` for bytes that do not parse, `<path> is not a rest record (<why>)` for a value the
    /// shape law refuses (rest.py:91, :105).
    pub(super) fn parse(label: &str, bytes: Result<Option<Vec<u8>>, Why>, seat: &str) -> Reader<RestRecord> {
        let bytes = match bytes {
            Ok(Some(bytes)) => bytes,
            Ok(None) => return Reader::Absent,
            Err(why) => return Reader::Unknown(why),
        };
        if bytes.iter().all(u8::is_ascii_whitespace) {
            return Reader::Unknown(format!("{label} unreadable (empty, not absent)"));
        }
        let value = match fleetd_infra::json::decode_strict(&bytes) {
            Ok(value) => value,
            // gen3 names the exception class (`JSONDecodeError`); gen5 names the step, as the start gate always has.
            Err(_) => return Reader::Unknown(format!("{label} unreadable (decode)")),
        };
        if value.is_null() {
            return Reader::Unknown(format!("{label} unreadable (not a JSON object)"));
        }
        if let Some(why) = invalid(&value, seat) {
            return Reader::Unknown(format!("{label} is not a rest record ({why})"));
        }
        match serde_json::from_value(value) {
            Ok(record) => Reader::Read(record),
            Err(err) => Reader::Unknown(format!("{label} unreadable ({err})")),
        }
    }

    /// Is the rest over at `now`? (rest.py:110-112 `over`): an ending, or `until` reached.
    pub fn over(record: &RestRecord, now: f64) -> bool {
        record.ended.is_some() || record.until.is_some_and(|until| now >= until)
    }

    /// The rendered rest line (rest.py:126-130 `phrase`): the owner's words between plain double quotes, cut, never
    /// escaped. A derived rest names its writer.
    pub fn phrase(record: &RestRecord) -> String {
        let until = record.until.map(|until| format!("; until {}", epoch_ts(until))).unwrap_or_default();
        format!(
            "RESTING ({} since {}: \"{}\"; recorded by {}{until})",
            kind_words(record),
            epoch_ts(record.at),
            clip(&record.because, PHRASE_BECAUSE_MAX),
            clip(&record.by, PHRASE_BY_MAX),
        )
    }

    /// `pk.epoch_ts`: `%Y-%m-%dT%H:%M:%SZ`, UTC, whole seconds (shared with `lifecycle::epoch_ts`).
    pub fn epoch_ts(seconds: f64) -> String {
        crate::lifecycle::epoch_ts(seconds).unwrap_or_default()
    }

    /// The seat's desired-down mark on its record, or `None` (rest.py:335-338 `down_of`).
    pub fn down_of(record: &Map<String, Value>) -> Option<Value> {
        record.get("desired_down").filter(|down| down.is_object()).cloned()
    }

    /// The desired-down line (rest.py:341-343 `describe_down`), each value as Python's `%s` spells it.
    pub fn describe_down(rec: &Value) -> String {
        let reason = if py_truthy(rec.get("reason")) { format!("reason: {}", py_str(rec.get("reason"))) } else { "no reason given".to_owned() };
        format!("desired-down by {} at {} ({reason})", py_str(rec.get("by")), py_str(rec.get("at")))
    }

    /// The words the owner's hold is recorded with: the console's hold switch writes them, and `fleet seat rest SEAT
    /// --because "<these words>"` writes the same record, so the console and an agent share one hold.
    pub const HOLD_BECAUSE: &str = "held by owner from the console";
    /// The field `fleet seat close` writes on the rest it marks: the pane it closed, its host, and the session
    /// `fleet seat resume` comes back on. An unknown field to every other reader, it round-trips through an end.
    pub const CLOSED: &str = "closed";

    /// Write `record` whole as `seat`'s rest record (rest.py `atomic_json(path(home, seat), ...)`).
    fn write(global_dir: &std::path::Path, seat: &str, record: &RestRecord) -> Result<(), String> {
        let doc = serde_json::to_value(record).map_err(|err| format!("{seat}'s rest record did not encode ({err})"))?;
        super::write_atomic_json(&crate::lifecycle::rest_path(global_dir, seat), &doc)
    }

    /// Write the seat's rest record whole (rest.py:153-166 `mark`). A record already on disk that does not read is
    /// UNKNOWN owner intent and is never replaced unread; a name that is no seat name writes nothing (`mark_ordered`).
    pub fn mark(global_dir: &std::path::Path, seat: &str, because: &str, by: &str, role: &str, until: Option<f64>, now: f64) -> Result<RestRecord, String> {
        mark_with(global_dir, seat, because, by, role, until, now, serde_json::Map::new())
    }

    /// [`mark`] carrying `extra` fields beside the modeled ones (a close's [`CLOSED`]); a modeled key in `extra` is ignored.
    #[allow(clippy::too_many_arguments)]
    pub fn mark_with(global_dir: &std::path::Path, seat: &str, because: &str, by: &str, role: &str, until: Option<f64>, now: f64, extra: serde_json::Map<String, serde_json::Value>) -> Result<RestRecord, String> {
        if !super::safe_segment(seat) {
            return Err(format!("{} is not a seat name; nothing was written", py_repr(seat)));
        }
        if let Reader::Unknown(why) = super::read::rest_record(global_dir, seat) {
            return Err(format!("{seat}'s rest record does not read ({why}); nothing was written. End it first: fleet seat rest {seat} --end"));
        }
        const MODELED: &[&str] = &["v", "seat", "by", "role", "because", "at", "until", "kind", "ended"];
        let rest_extra: BTreeMap<String, Value> = extra
            .into_iter()
            .filter(|(k, _)| !MODELED.contains(&k.as_str()))
            .collect();
        let record = RestRecord {
            v: VERSION,
            seat: seat.to_owned(),
            by: by.to_owned(),
            role: Some(role.to_owned()),
            because: clip(because, MARK_BECAUSE_MAX),
            at: now,
            until,
            rest: rest_extra,
            ..RestRecord::default()
        };
        write(global_dir, seat, &record)?;
        Ok(record)
    }

    /// End the seat's live rest (rest.py:169-191 `end`): the ending is written over the whole record it ends, so its
    /// `kind` and every field this type does not model stay on it. Answers the rest it ended, `None` when none stood.
    pub fn end(global_dir: &std::path::Path, seat: &str, by: &str, role: &str, because: Option<&str>, now: f64) -> Result<Option<RestRecord>, String> {
        if !super::safe_segment(seat) {
            return Err(format!("invalid seat name {seat:?}"));
        }
        let was = match super::read::rest_record(global_dir, seat) {
            Reader::Absent => return Ok(None),
            Reader::Read(r) if over(&r, now) => return Ok(None),
            Reader::Read(r) => r,
            Reader::Unknown(why) if role == "derived" => return Err(format!("{seat}'s rest record does not read ({why}); a derived rest never ends UNKNOWN intent. The owner ends it: fleet seat rest {seat} --end")),
            Reader::Unknown(why) => RestRecord {
                v: VERSION,
                seat: seat.to_owned(),
                by: by.to_owned(),
                role: Some(role.to_owned()),
                because: format!("an unreadable record ({})", clip(&why, 200)),
                at: now,
                ..RestRecord::default()
            },
        };
        let ended = RestRecord {
            ended: Some(Ended {
                by: by.to_owned(),
                role: Some(role.to_owned()),
                at: now,
                because: because.filter(|words| !words.is_empty()).map(|words| clip(words, MARK_BECAUSE_MAX)),
            }),
            ..was.clone()
        };
        write(global_dir, seat, &ended)?;
        Ok(Some(was))
    }

    /// Answer from bringing a seat to rest (gen3 `atrest.py::AtRest`, 694c9d1fc51d; answer-only per 55c8a28f).
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct AtRest { pub sentence: Option<String>, pub notes: Vec<String>, pub outcome: &'static str, pub not_ended: Option<String> }
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum TurnState { Idle(String), MidTurn }
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum FreezeStep { AlreadyHeld(String), Frozen, Refused(String) }

    fn not_ended(why: String, notes: Vec<String>, outcome: &'static str) -> AtRest {
        AtRest { sentence: Some(format!("turn NOT ended: {why}.")), notes, outcome, not_ended: Some(why) }
    }

    /// Bring a seat to zero requests after writing its rest record (gen3 `atrest.py::_quiet_or_raise`, 694c9d1fc51d).
    /// `at_once`: the relaunch that ends its turn ([`crate::relaunchstop::at_once`]).
    #[allow(clippy::too_many_arguments)]
    pub fn quiet(seat: &str, harness: Option<&str>, at_once: &str, label: &str, turn: TurnState, may_interrupt: bool, quiet_s: f64, mut interrupt_pane: impl FnMut() -> Result<bool, String>, mut freeze_seat: impl FnMut() -> FreezeStep) -> AtRest {
        let TurnState::MidTurn = turn else {
            let TurnState::Idle(why) = turn else { unreachable!() };
            return AtRest { sentence: Some(format!("It was already at rest ({why}).")), notes: Vec::new(), outcome: "idle", not_ended: None };
        };
        if !may_interrupt {
            return not_ended(format!("it is mid-turn, and {label} ends no seat's turn: nothing was typed into it and nothing was frozen. The rest holds it only from its turn end; a turn that will not end is ended by `{at_once}`"), Vec::new(), "turn-end");
        }
        let no_pane_why = if matches!(harness, Some("claude-native" | "claude-proxy")) {
            match interrupt_pane() {
                Ok(true) => return AtRest { sentence: Some("It was mid-turn: Escape interrupted the turn and it read at rest.".to_owned()), notes: Vec::new(), outcome: "interrupted", not_ended: None },
                Ok(false) => return not_ended(format!("Escape was typed into it, but its turn had not ended after {quiet_s}s (seats.rest_quiet_s), so it may still be making requests"), vec![format!("{label}: {seat} is still mid-turn after {quiet_s}s")], "unproven"),
                Err(why) => why,
            }
        } else {
            format!("{seat} runs {}, whose pane has no interrupt key fleet knows", harness.filter(|h| !h.is_empty()).unwrap_or("no named harness"))
        };
        match freeze_seat() {
            FreezeStep::AlreadyHeld(held_by) => AtRest { sentence: Some(format!("It is already held: {held_by}, so this rest applied no freeze of its own.")), notes: Vec::new(), outcome: "held", not_ended: None },
            FreezeStep::Frozen => AtRest { sentence: Some("Its turn was live, so it is FROZEN (see the note) rather than interrupted.".to_owned()), notes: vec![format!("{label}: {seat} is FROZEN")], outcome: "frozen", not_ended: None },
            FreezeStep::Refused(freeze_why) => not_ended(format!("nothing could interrupt it ({no_pane_why}; {freeze_why})"), vec![format!("{label}: {seat} is mid-turn and nothing could interrupt it ({no_pane_why}; {freeze_why}); the rest record stands but its turn continues")], "unproven"),
        }
    }

    /// Format `fleet seat rest` output so a still-running turn is always said FIRST (`turn NOT ended: ...`).
    pub fn format_rest_answer(seat: &str, phrase: &str, at_rest: &AtRest) -> (Vec<String>, Vec<String>) {
        let rest_line = format!("fleet seat rest: {seat} is {phrase}. Nothing wakes it and no work is offered to it; `fleet seat rest {seat} --end` ends it.");
        let lines = if at_rest.not_ended.is_some() {
            at_rest.sentence.clone().into_iter().chain(std::iter::once(rest_line)).collect()
        } else {
            vec![match &at_rest.sentence { Some(s) => format!("{rest_line} {s}"), None => rest_line }]
        };
        (lines, at_rest.notes.clone())
    }
}

// =============================================================================================
// The POLICY functions — gen3's actions on an unreadable or absent rest, at the consumer, each citing the gen3 line.
// THE ruling: the reader never collapses; these name gen3's choice explicitly.
// =============================================================================================

pub mod policy {
    use super::rest::{self, RestRecord};
    use super::Reader;

    /// THE REST-FILE COLLAPSE, at the resume door. gen3 `fleetd/seats/resume.py:plan` (188-192):
    ///
    /// ```text
    /// held, why = rest.read(verbs.home, seat)
    /// if why:
    ///     return None, None, "rest UNKNOWN: " + why      # REFUSE the resume
    /// if held and not rest.over(held):
    ///     return None, None, rest.phrase(held)           # refuse while resting
    /// ```
    ///
    /// An unreadable rest REFUSES the resume: the seat stays down. This is gen3's ACTION on the boot pass's and the
    /// supervisor's wake path, and it FAILS CLOSED. Kept here, the reader above keeping the three answers apart.
    pub fn resume_hold(rest: &Reader<RestRecord>, now: f64) -> ResumeHold {
        match rest {
            Reader::Unknown(why) => ResumeHold::Refused { why: format!("rest UNKNOWN: {why}"), unreadable: true },
            Reader::Absent => ResumeHold::Admitted,
            Reader::Read(record) if rest::over(record, now) => ResumeHold::Admitted,
            Reader::Read(record) => ResumeHold::Refused { why: rest::phrase(record), unreadable: false },
        }
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum ResumeHold { Admitted, Refused { why: String, unreadable: bool } }

    /// THE RELAUNCH'S REST GATE. gen3 `fleetd/seats/verbs.py` `_standing_rest` (2324-2342): why a rest that stands holds
    /// `seat` from a relaunch, or `None`. A rest record that will not read holds it (what the rest says is unknown).
    /// `keep_rest` (`fleet seat relaunch --keep-rest`) is upkeep of a resting seat: a DERIVED rest (role "derived", no
    /// kind) does not hold it, and the seat comes back resting with no first turn; an owner's pause, a pool wall, a furlough
    /// or a retirement still holds it, since `fleet seat rest --end` re-arms no replacement.
    pub fn standing_rest(rest: &Reader<RestRecord>, seat: &str, now: f64, keep_rest: bool) -> Option<String> {
        match rest {
            Reader::Unknown(why) => Some(format!("the rest record for {seat} will not read ({why})")),
            Reader::Absent => None,
            Reader::Read(record) if rest::over(record, now) => None,
            Reader::Read(record) if keep_rest && record.role.as_deref() == Some("derived") && record.kind.is_none() => None,
            Reader::Read(record) => Some(format!(
                "{seat} is {}; `fleet seat rest {seat} --end` ends it{}",
                rest::phrase(record),
                if keep_rest { " (--keep-rest passes only a derived rest, whose end relaunches the seat)" } else { "" }
            )),
        }
    }

    /// Whether a readable rest stands on the seat now (gen3 verbs.py `_rests`, 2344).
    pub fn rests(rest: &Reader<RestRecord>, now: f64) -> bool {
        matches!(rest, Reader::Read(record) if !rest::over(record, now))
    }
    impl ResumeHold { pub fn admits(&self) -> bool { matches!(self, ResumeHold::Admitted) } }

    /// THE PANE TYPER'S HOLD, at the hold gate. gen3 `fleetd/seats/holdtell.py:held` (17-32) and its caller's rule
    /// (holtell.py:10-11): "an unreadable rest or freeze record raises, and the caller types nothing". An unreadable
    /// rest is a HOLD, so a rested seat is never typed into: it FAILS CLOSED. `Some(why)` means held; `None` means
    /// typing may proceed.
    pub fn pane_hold(rest: &Reader<RestRecord>, now: f64) -> Option<String> {
        match rest {
            Reader::Unknown(why) => Some(format!("its rest record does not read: {why}")),
            Reader::Absent => None,
            Reader::Read(record) if rest::over(record, now) => None,
            Reader::Read(record) => Some(format!("it is {}", rest::phrase(record))),
        }
    }

    /// THE BEACON CENSUS'S REST WORD. gen3 `fleetd/seats/beacons.py:census` (413-417):
    ///
    /// ```text
    /// held, held_why = rest.read(self.verbs.home, seat)
    /// if held_why:
    ///     word, why = "UNPROVEN", "rest record UNKNOWN"
    /// elif held and not rest.over(held):
    ///     word, why = "RESTING", rest.phrase(held)
    /// ```
    ///
    /// An unreadable rest is UNPROVEN on the reachability ladder (not a wake, not DEAF, not an all-clear); a standing
    /// rest is RESTING. This never decides to WAKE a seat; it decides how the census REPORTS one.
    pub fn census_rest_word(rest: &Reader<RestRecord>, now: f64) -> (&'static str, String) {
        match rest {
            Reader::Unknown(_) => ("UNPROVEN", "rest record UNKNOWN".to_owned()),
            Reader::Absent => ("", String::new()),
            Reader::Read(record) if rest::over(record, now) => ("", String::new()),
            Reader::Read(record) => ("RESTING", rest::phrase(record)),
        }
    }

    /// THE REST-UNTIL-LIVE WRITE GATE, at the derived-rest consumer. gen3 `fleetd/seats/restlive.py:plan` (102,
    /// 116-121): the consumer hands `plan` `rest.read(home, seat)[0]` as `held`, so an unreadable rest reads as
    /// `held=None`. `plan` then, on a not-yet-rested seat, WRITES a derived rest over it, because it does not think the
    /// seat is rested. This is the ONE place gen3's rest collapse fails toward ACTION, not toward holding. The named
    /// policy keeps gen3's action but names the case: a caller that must not clobber owner intent branches on
    /// [`DerivedRest::unreadable`].
    pub fn derived_rest_gate(rest: &Reader<RestRecord>, now: f64) -> DerivedRest {
        match rest {
            Reader::Unknown(why) => DerivedRest { action: DerivedRestAction::Hold, unreadable: Some(why.clone()) },
            Reader::Absent => DerivedRest { action: DerivedRestAction::Write, unreadable: None },
            Reader::Read(record) if rest::over(record, now) => DerivedRest { action: DerivedRestAction::Write, unreadable: None },
            Reader::Read(_) => DerivedRest { action: DerivedRestAction::LeaveAlone, unreadable: None },
        }
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct DerivedRest { pub action: DerivedRestAction, pub unreadable: Option<String> }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum DerivedRestAction { Write, LeaveAlone, Hold }

    pub fn reserve_park_step(rest: &Reader<RestRecord>, state: &str, tracked: bool, is_ours: bool, now: f64) -> (&'static str, String) {
        let live = match rest {
            Reader::Unknown(why) => return ("hold", format!("its rest record does not read ({why}): nothing is parked over it, ended or forgotten")),
            Reader::Read(r) if !rest::over(r, now) => Some(r),
            _ => None,
        };
        match (state, live, tracked, is_ours) {
            ("RESERVED", None, _, _) => ("rest", "reserved".to_owned()),
            ("RESERVED", Some(_), false, true) => ("adopt", "adopted".to_owned()),
            ("ROOM", Some(_), true, true) => ("end", "room".to_owned()),
            ("ROOM", _, true, _) => ("forget", "room".to_owned()),
            _ => ("leave", String::new()),
        }
    }

    /// THE STATE RULE'S REST FACTS. gen3 `fleetd/seats/state.py` (1568-1571):
    ///
    /// ```text
    /// rested, rest_error = rest.read(self.home, seat)
    /// live_rest = rested if rested is not None and not rest.over(rested, now) else None
    /// facts["paused"], det["paused"] = (UNKNOWN, rest_error) if rest_error else (bool(live_rest), ...)
    /// ```
    ///
    /// An unreadable rest keeps `paused` UNKNOWN (the classifier then answers Unknown for `paused`); an absent or over
    /// rest is `paused=False`. `false` and `unknown` never collapse into one [`crate::Fact`].
    pub fn rest_facts(rest: &Reader<RestRecord>, now: f64) -> (crate::Fact, Option<String>) {
        match rest {
            Reader::Unknown(why) => (crate::Fact::Unknown, Some(why.clone())),
            Reader::Absent => (crate::Fact::Bool(false), None),
            Reader::Read(record) if rest::over(record, now) => (crate::Fact::Bool(false), None),
            Reader::Read(record) => (crate::Fact::Bool(true), Some(rest::phrase(record))),
        }
    }
}

// =============================================================================================
// The beacon verdict ladder — fleetd/seats/beacons.py:verdict (331-360).
// =============================================================================================

pub mod beacon {
    pub const COVERED: &str = "covered";
    pub const WAKING: &str = "WAKING";
    pub const BUSY: &str = "BUSY";
    pub const DEAF: &str = "DEAF";
    pub const DEAF_IN_EFFECT: &str = "DEAF-IN-EFFECT";
    pub const VACANT: &str = "VACANT";
    pub const UNPROVEN: &str = "UNPROVEN";
    pub const MISROUTED: &str = "MISROUTED";

    /// Is a verdict one an operator is paged for (attendance.py:20-24 `unreachable`)? VACANT has a live wake path, and
    /// an UNPROVEN with a live path is not an alarm.
    pub fn unreachable(verdict: &str, live: bool) -> bool {
        matches!(verdict, DEAF | DEAF_IN_EFFECT | MISROUTED) || (verdict == UNPROVEN && !live)
    }

    /// The verdict's inputs (beacons.py:331-334), each a measured fact the census lane supplies.
    #[derive(Debug, Clone, Default)]
    pub struct Inputs {
        pub live: bool,
        pub unknown: usize,
        pub blind: bool,
        pub agent: Option<bool>,
        pub agent_why: String,
        pub expired: bool,
        pub sidechain: bool,
        pub busy: Option<String>,
        pub waited: Option<i64>,
        pub grace: Option<i64>,
        /// The row `waited` was measured on, as [`named_row`] renders it (`None` -> "a row addressed to it").
        pub oldest: Option<String>,
        pub nonwaking: bool,
        /// `registry.terminal_reason(expired)`: the observed end of the beacons inside the re-arm grace (beacons.py:353),
        /// empty when none was named ("one-shot or lease ended").
        pub expired_why: String,
        /// `registry.terminal_reason(terminal)`: every observed end of the seat's beacons (beacons.py:359), empty for none.
        pub terminal_why: String,
    }

    /// The row an undrained age is measured on, as a reader finds it (beacons.py:295-300 `named_row`).
    pub fn named_row(oldest: Option<&str>) -> &str {
        oldest.filter(|row| !row.is_empty()).unwrap_or("a row addressed to it")
    }

    /// The verdict and its reason (beacons.py:331-360). `fresh` is the caller's `fresh_evidence` answer for
    /// DEAF-IN-EFFECT; an UNPROVEN blind census is never DEAF.
    pub fn verdict(inputs: &Inputs, fresh: bool) -> (String, String) {
        if inputs.blind { return (UNPROVEN.to_owned(), "the process table could not be listed".to_owned()); }
        if inputs.live {
            if inputs.sidechain {
                return (MISROUTED.to_owned(), "every live beacon for this seat was armed from a SIDECHAIN, so its wakes land in the subagent conversation that armed it and never reach this seat".to_owned());
            }
            let word = match inputs.agent { Some(true) => COVERED, Some(false) => VACANT, None => UNPROVEN };
            if word == COVERED && inputs.waited.zip(inputs.grace).is_some_and(|(w, g)| w >= g && fresh) {
                return (DEAF_IN_EFFECT.to_owned(), format!("{}, and yet {} has waited {}s without being consumed: the wake path is live and nothing woke the seat", inputs.agent_why, named_row(inputs.oldest.as_deref()), inputs.waited.unwrap()));
            }
            return (word.to_owned(), inputs.agent_why.clone());
        }
        if inputs.unknown > 0 { return (UNPROVEN.to_owned(), format!("no beacon could be PROVEN live ({} unknown)", inputs.unknown)); }
        if inputs.expired && inputs.agent == Some(true) {
            let why = if inputs.expired_why.is_empty() { "one-shot or lease ended" } else { inputs.expired_why.as_str() };
            return (WAKING.to_owned(), format!("{why} inside the re-arm grace; re-arm expected"));
        }
        if let (Some(busy), Some(true)) = (&inputs.busy, inputs.agent) { return (BUSY.to_owned(), format!("{busy}; no live beacon, so it will need re-arming after this turn")); }
        if inputs.nonwaking { return (DEAF.to_owned(), "live beacons cannot wake it: their wake-lines reach no reader".to_owned()); }
        let named = if inputs.terminal_why.is_empty() { String::new() } else { format!("{}; ", inputs.terminal_why) };
        (DEAF.to_owned(), format!("no live beacon: {named}fleet cannot wake it"))
    }
}

// =============================================================================================
// The reboot-plan.json contract — fleetd/rebootplan.py. READ ONLY here; the writer is the owner door.
// =============================================================================================

pub mod rebootplan {
    use super::Reader;
    use std::collections::{BTreeMap, BTreeSet};

    pub const PLAN_NAME: &str = "reboot-plan.json";
    pub const PLAN_V: i64 = 1;
    pub const RESUME: &str = "resume";
    pub const IDLE: &str = "idle";
    pub const DOWN: &str = "down";
    pub const CHOICES: [&str; 3] = [RESUME, IDLE, DOWN];

    /// The schema-v1 presets (rebootplan.py:54-61): `(id, label, doc, others)`.
    pub const PRESETS: [(&str, &str, &str, &str); 4] = [
        ("as-is", "All active, as is", "every seat up now comes back as it is; seats down now stay down", RESUME),
        ("standing", "Standing roster", "the standing roster's seats come back as they are; the rest stay down", DOWN),
        ("leads", "Leads only", "each project's lead comes back as it is; the rest stay down", DOWN),
        ("down", "Everything down", "every seat stays down", DOWN),
    ];
    pub const DEFAULT_PRESET: &str = "as-is";

    /// The unlisted seat's action for a preset (rebootplan.py:61 `PRESET_OTHERS`).
    pub fn preset_others(preset: &str) -> Option<&'static str> {
        PRESETS.iter().find(|(id, _, _, _)| *id == preset).map(|(_, _, _, others)| *others)
    }

    #[derive(Debug, Clone, PartialEq)]
    pub struct Plan { pub preset: Option<String>, pub seats: BTreeMap<String, String>, pub others: String, pub saved_at: Option<f64>, pub used_at: Option<f64>, pub used_epoch: Option<String>, pub used_boot: Option<String> }

    pub fn validate(plan: &serde_json::Value) -> Result<Plan, String> {
        let object = plan.as_object().ok_or("the reboot plan is not a JSON object")?;
        if !(object.get("v").is_some_and(|v| v.is_i64() || v.is_u64()) && object.get("v").and_then(serde_json::Value::as_i64) == Some(PLAN_V)) {
            return Err(format!("the reboot plan is not a v{PLAN_V} plan"));
        }
        let others = object.get("others").and_then(serde_json::Value::as_str).filter(|o| CHOICES.contains(o)).ok_or("reboot plan seat choices are UNKNOWN")?.to_owned();
        let seats_object = object.get("seats").and_then(serde_json::Value::as_object).ok_or("reboot plan seat choices are UNKNOWN")?;
        let (mut seats, mut seen) = (BTreeMap::new(), BTreeSet::new());
        for (seat, choice) in seats_object {
            let choice = choice.as_str().unwrap_or("");
            if seat.is_empty() || seat != seat.trim() || !CHOICES.contains(&choice) { return Err("reboot plan seat choices are UNKNOWN".to_owned()); }
            if !seen.insert(seat.to_lowercase()) { return Err("reboot plan repeats a seat identity".to_owned()); }
            seats.insert(seat.clone(), choice.to_owned());
        }
        let used_at = match object.get("used_at").filter(|v| !v.is_null()) {
            Some(value) => {
                let u = value.as_f64().ok_or("reboot plan consumption custody is UNKNOWN")?;
                let has = |k: &str| object.get(k).and_then(serde_json::Value::as_str).is_some_and(|t| !t.trim().is_empty());
                if !(u.is_finite() && u > 0.0 && has("used_epoch") && has("used_boot")) { return Err("reboot plan consumption custody is UNKNOWN".to_owned()); }
                Some(u)
            }
            None => {
                if ["used_epoch", "used_boot"].iter().any(|k| object.get(*k).is_some_and(|v| !v.is_null())) { return Err("reboot plan consumption stamp is incomplete".to_owned()); }
                None
            }
        };
        let get_str = |k: &str| object.get(k).and_then(serde_json::Value::as_str).map(str::to_owned);
        Ok(Plan { preset: get_str("preset"), seats, others, saved_at: object.get("saved_at").and_then(serde_json::Value::as_f64).filter(|v| v.is_finite()), used_at, used_epoch: get_str("used_epoch"), used_boot: get_str("used_boot") })
    }

    /// Read and validate a plan's bytes, answering the three-way reader: absent is [`Reader::Absent`] (no saved plan —
    /// the `as-is` default), a file that will not read or validate is [`Reader::Unknown`] (the pass refuses to widen), a
    /// valid plan is [`Reader::Read`] (rebootplan.py `read`, 198-211).
    pub fn read(bytes: Result<Option<Vec<u8>>, String>) -> Reader<Plan> {
        let bytes = match bytes {
            Ok(Some(bytes)) => bytes,
            Ok(None) => return Reader::Absent,
            Err(why) => return Reader::Unknown(why),
        };
        let value: serde_json::Value = match serde_json::from_slice(&bytes) {
            Ok(value) => value,
            Err(_) => return Reader::Unknown("the reboot plan is unreadable or has duplicate fields".to_owned()),
        };
        if value.is_null() {
            return Reader::Unknown("the reboot plan is null, not absent".to_owned());
        }
        match validate(&value) {
            Ok(plan) => Reader::Read(plan),
            Err(why) => Reader::Unknown(why),
        }
    }

    /// `{seat: choice}` for the named seats, from the plan alone (rebootplan.py:160-172 `choices`).
    pub fn choices(plan: &Plan, seats: &[&str]) -> Result<BTreeMap<String, String>, String> {
        let mut folded = BTreeSet::new();
        for seat in seats {
            if seat.is_empty() || *seat != seat.trim() {
                return Err("reboot plan seat membership is UNKNOWN".to_owned());
            }
            if !folded.insert(seat.to_lowercase()) {
                return Err("reboot plan seat membership repeats a seat identity".to_owned());
            }
        }
        let named: BTreeMap<String, String> = plan
            .seats
            .iter()
            .map(|(seat, choice)| (seat.to_lowercase(), choice.clone()))
            .collect();
        Ok(seats
            .iter()
            .map(|seat| {
                let choice = named.get(&seat.to_lowercase()).cloned().unwrap_or_else(|| plan.others.clone());
                ((*seat).to_owned(), choice)
            })
            .collect())
    }
}

// =============================================================================================
// The boot pass JUDGEMENT — fleetd/bones/seatwake.py `_judge` (863-935). The act is the caller's.
// =============================================================================================

pub mod boot {
    use super::rebootplan::{Plan, DOWN, IDLE, RESUME};
    use super::rest::{self, RestRecord};
    use super::Reader;

    #[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
    #[serde(rename_all = "lowercase")]
    pub enum Action { Resume, ResumeAfterDraining, Skip, Unknown, Resumed, Unproven, Capped, Outside, Held, Planned, Failed, Refused }

    impl Action {
        /// The word a person reads for this row (`HANDS`' own names, plus a finished or planned row).
        pub fn hand(&self) -> &'static str {
            match self {
                Action::Resume => "resume",
                Action::ResumeAfterDraining => "resume (after the drain rest)",
                Action::Skip => "skip",
                Action::Unknown => "unknown",
                Action::Resumed => "resumed",
                Action::Unproven => "unproven",
                Action::Capped => "capped",
                Action::Outside => "outside",
                Action::Held => "held",
                Action::Planned => "planned",
                Action::Failed => "failed",
                Action::Refused => "refused",
            }
        }
    }

    /// The inputs to one seat's judgement, already read by the caller.
    #[derive(Debug, Clone)]
    pub struct JudgeInputs<'a> {
        pub has_record: bool,
        pub record_error: Option<String>,
        pub pick: Option<&'a str>,
        /// The state range word: `Crashed`, `Asleep`, `Unknown`, `Gone`, …
        pub state: &'a str,
        pub state_reason: &'a str,
        /// The resume door's own plan result: `None` admits, `Some(why)` refuses.
        pub resume_refusal: Option<&'a str>,
        /// The drain's own rest stamp for this seat, when the manifest member carries one the pass may end.
        pub drain_rest: Option<f64>,
        /// Whether the pass may act (`true`) or is only planning.
        pub act: bool,
    }

    pub fn is_rest_refusal(why: &str) -> bool { why.starts_with("RESTING (") }

    pub fn is_quiet(why: &str) -> bool {
        !why.contains("UNKNOWN") && (is_rest_refusal(why) || ["rest", "desired-down", "stood down", "retired", "paused or frozen"].iter().any(|w| why.contains(w)))
    }

    pub fn refusal_disposition(why: &str) -> Action {
        if why.contains("UNKNOWN") { Action::Unknown } else if is_quiet(why) { Action::Skip } else { Action::Refused }
    }

    pub fn judge(inputs: &JudgeInputs<'_>) -> (Action, String) {
        if !inputs.has_record { return (Action::Skip, "no seat record names it".to_owned()); }
        if let Some(error) = &inputs.record_error { return (Action::Unknown, format!("its record does not read: {error}")); }
        if inputs.pick == Some(DOWN) { return (Action::Skip, "the owner's reboot plan keeps it down".to_owned()); }
        if inputs.state != crate::state::CRASHED {
            if inputs.drain_rest.is_some() && inputs.state == crate::state::ASLEEP && inputs.resume_refusal.is_some_and(is_rest_refusal) && inputs.act {
                return (Action::ResumeAfterDraining, "Asleep, held only by the reboot's drain rest, which this pass ends".to_owned());
            }
            if inputs.state_reason.starts_with(OUTSIDE_PREFIX) { return (Action::Outside, inputs.state_reason.to_owned()); }
            let action = if inputs.state == crate::state::UNKNOWN { Action::Unknown } else { Action::Skip };
            return (action, format!("{}: {}", inputs.state, inputs.state_reason));
        }
        if let Some(why) = inputs.resume_refusal {
            if inputs.drain_rest.is_some() && is_rest_refusal(why) {
                return (Action::ResumeAfterDraining, "CRASHED, held only by the reboot's drain rest, which this pass ends".to_owned());
            }
            return (refusal_disposition(why), why.to_owned());
        }
        (Action::Resume, "CRASHED and the resume door admits it".to_owned())
    }

    /// Whether a failed start may pass on a later look. Only a refusal that says the seat cannot start as it is
    /// (no login, no record, an unknown seat) is final; everything else is retried until its tries are used up.
    pub fn start_failure_can_pass(why: &str) -> bool {
        const FINAL: [&str; 5] = ["no login", "not logged in", "no record", "unknown seat", "no such seat"];
        let w = why.to_lowercase();
        !FINAL.iter().any(|f| w.contains(f))
    }

    pub fn pick_for<'a>(plan: Option<&'a Plan>, seat: &str) -> Option<&'a str> {
        let plan = plan?;
        let folded = seat.to_lowercase();
        let choice = plan.seats.iter().find(|(n, _)| n.to_lowercase() == folded).map(|(_, c)| c.as_str()).unwrap_or(plan.others.as_str());
        Some(match choice { RESUME => RESUME, IDLE => IDLE, _ => DOWN })
    }

    /// Whether a seat is one a plan would END THE DRAIN REST for: a `resume`/`idle` pick whose ONLY hold is the drain's
    /// own rest (seatwake.py:873-884). A `down` pick's rest stands.
    pub fn ends_drain_rest(pick: Option<&str>, refusal: Option<&str>, drain_rest: Option<f64>) -> bool {
        drain_rest.is_some() && matches!(pick, Some(RESUME) | Some(IDLE)) && refusal.is_some_and(is_rest_refusal)
    }

    /// The rest reader's answer for a seat, as the boot pass's rest gate needs it (`None` may proceed, else the refusal
    /// line), built by [`super::policy::resume_hold`].
    pub fn rest_gate(rest: &Reader<RestRecord>, now: f64) -> Option<String> {
        match super::policy::resume_hold(rest, now) {
            super::policy::ResumeHold::Admitted => None,
            super::policy::ResumeHold::Refused { why, .. } => Some(why),
        }
    }

    /// The default preset, re-exported for the boot pass's caller.
    pub use super::rebootplan::DEFAULT_PRESET;

    pub const TRIES_KEY: &str = "fleet_wake.resume_tries_per_boot";
    pub const PROOF_KEY: &str = "fleet_wake.live_proof_s";
    pub const UNDRAINED_PREFIX: &str = "undrained:";
    pub const OUTSIDE_PREFIX: &str = "it runs outside its fleet start";
    pub const HANDS: [&str; 6] = ["refused", "unknown", "failed", "capped", "unproven", "outside"];

    #[derive(Debug, Clone)]
    pub struct PassConfig { pub btime: Option<f64>, pub now: f64, pub resume_tries_per_boot: usize, pub reattach_orphans: bool, pub held: bool, pub has_drain_manifest: bool }
    #[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
    pub struct PassRow { pub seat: String, pub action: Action, pub why: String }
    #[derive(Debug, Clone)]
    pub struct SeatEval { pub has_record: bool, pub record_error: Option<String>, pub state: String, pub state_reason: String, pub resume_refusal: Option<String>, pub drain_rest: Option<f64> }
    pub trait PassHooks {
        fn rebind(&mut self, by: &str);
        fn eval_seat(&mut self, seat: &str) -> SeatEval;
        fn start_seat(&mut self, seat: &str) -> Result<String, String>;
        fn prove_live(&mut self, seat: &str) -> Result<(), String>;
    }

    /// The session a vendor process was started on by its own resume flag, read from its argv (`--conversation`,
    /// `--resume`, `-r` or `--session`, restore-launch's one reader, gen3 harnesses.argv_session): agy's
    /// `--conversation ID`, grok's and devin's `--resume ID` (12-13: Orca restored fleet-rebuild-grok as a bare
    /// `grok --resume afa89431-…`, and an agy-only reader named nothing). Its launch's word only: the fds a process holds
    /// ([`live_sessions`]) outrank it. None for a print run or when the argv does not read.
    pub fn argv_session(proc_root: &std::path::Path, pid: i32) -> Option<String> {
        let argv = super::waiters::argv_of(&super::read::read_regular(&proc_root.join(pid.to_string()).join("cmdline")).ok()??)?;
        crate::duty::restorelaunch::vendor_session_of(argv.get(1..).unwrap_or_default()).session
    }

    /// The sessions a live vendor process holds open, read from its own fds: an older agy holds
    /// `presence/<id>.lock`, a current one holds its conversation store `conversations/<id>.db` (12-07: neon's agy held
    /// `conversations/bf0d40da-….db`, its record's session, and no presence lock, while its argv still named the launch's
    /// `--conversation db58f815-…`); every other family by its recipe's `session_path` (grok holds
    /// `.grok/agent-host/session-leases/<id>.lock`, cursor its `chats/…/<id>/store.db`). 12-13: an Orca host loss restored
    /// fleet-rebuild-grok as a bare `grok --resume afa89431-…` holding only its lease, and an agy-only read left it
    /// unattributed ("a process no seat names may be this seat") and unbindable. Each id once, in fd order. Empty when no fd
    /// names one; None when the fd table would not list (nothing read).
    pub fn live_sessions(proc_root: &std::path::Path, pid: i32) -> Option<Vec<String>> {
        static SHAPES: std::sync::OnceLock<Vec<fleetd_infra::regex::Regex>> = std::sync::OnceLock::new();
        let shapes = SHAPES.get_or_init(|| crate::recipe::FAMILIES.iter()
            .filter_map(|f| f.port.and_then(|p| p.session_path))
            .filter_map(|p| fleetd_infra::regex::python(p).ok()).collect());
        let fds = std::fs::read_dir(proc_root.join(pid.to_string()).join("fd")).ok()?;
        let mut out: Vec<String> = Vec::new();
        for target in fds.flatten().filter_map(|e| std::fs::read_link(e.path()).ok()) {
            let Some(target) = target.to_str() else { continue };
            let agy = if let Some((_, tail)) = target.rsplit_once("/presence/") { tail.strip_suffix(".lock") }
                else { target.rsplit_once("/conversations/").and_then(|(_, tail)| tail.strip_suffix(".db")) };
            let id = agy.map(str::to_owned).or_else(|| shapes.iter().find_map(|rx| rx.captures(target).and_then(|c| c.get(1)).map(|m| m.as_str().to_owned())));
            if let Some(id) = id.filter(|s| !s.is_empty() && !s.contains('/')) {
                if !out.contains(&id) { out.push(id); }
            }
        }
        Some(out)
    }

    /// The sessions the live process `pid` of `record`'s seat provably holds, by its family's own proof (gen3
    /// harnesses.live_session): its open files ([`live_sessions`]), or, for a Devin seat none of them names, the CLI's
    /// session lock, whose content is its holder's pid ([`crate::devinstore::locked_session`]). No other family reads a lock.
    pub fn held_sessions(record: &serde_json::Map<String, serde_json::Value>, proc_root: &std::path::Path, pid: i32) -> Option<Vec<String>> {
        let open = live_sessions(proc_root, pid);
        if open.as_ref().is_some_and(|held| !held.is_empty()) || crate::recipe::family_of(record).is_none_or(|f| f.name != "devin") { return open; }
        crate::devinstore::locked_session(record, proc_root, pid).map(|held| vec![held]).or(open)
    }

    pub fn vendor_program(seat: &str, record: &serde_json::Map<String, serde_json::Value>, census: &crate::census::Census, proc_root: &std::path::Path) -> (crate::Fact, Option<String>) {
        if !matches!(record.get("harness").and_then(serde_json::Value::as_str), Some("vendor-cli" | "agy")) {
            return (crate::Fact::word(crate::state::NOT_RUNNING), None);
        }
        let own = record.get("session").and_then(serde_json::Value::as_str);
        let names = crate::census::vendor_names(record);
        let mut unattributed = false;
        for row in census.rows.iter().filter(|r| r.cli == "vendor" && r.seat.is_none() && !r.child && !r.headless && (names.is_empty() || names.contains(&r.comm))) {
            // A row whose program is a shell is a vendor entry shim (fleet-rebuild fleetd/seats/vendor_shim.sh, its comm
            // its file name when run as a script): it wraps the CLI, holds no conversation, and its argv carries the
            // `--conversation ID` it is asking restore-launch about, so reading that argv would refuse the very start it asks for.
            if std::fs::read_link(proc_root.join(row.pid.to_string()).join("exe")).ok()
                .and_then(|exe| exe.file_name().and_then(|n| n.to_str()).map(|n| n.trim_end_matches(" (deleted)").to_owned()))
                .is_some_and(|program| crate::census::SHELL_COMMS.contains(&program.as_str())) { continue; }
            // The sessions its own fds hold decide; with none held, the launch argv's `--conversation` (gen3 0a8c5a36). An fd
            // table that would not list read nothing, so the process may be this seat.
            let Some(live) = held_sessions(record, proc_root, row.pid) else { unattributed = true; continue };
            let held = if live.is_empty() { argv_session(proc_root, row.pid).into_iter().collect() } else { live };
            match own {
                Some(want) if held.iter().any(|s| s == want) => return (crate::Fact::word(crate::state::RUNNING), Some(format!("{OUTSIDE_PREFIX} (session matches): process {} holds session {want} with no seat name; stop it, then `fleet seat relaunch {seat}`", row.pid))),
                Some(_) if !held.is_empty() => {}
                _ => unattributed = true,
            }
        }
        if unattributed { (crate::Fact::Unknown, Some("a process no seat names may be this seat".to_owned())) } else { (crate::Fact::word(crate::state::NOT_RUNNING), None) }
    }

    enum Reserve { Reserved, Capped(String), Unwritten(String) }

    fn attempt_seats<'a>(record: &'a serde_json::Map<String, serde_json::Value>, boot: &str) -> Option<&'a serde_json::Map<String, serde_json::Value>> {
        let tries = record.get("tries")?.as_object()?;
        if tries.get("boot")?.as_str()? != boot { return None; }
        tries.get("seats")?.as_object()
    }

    /// A countable change here precedes the call that can start the seat. A malformed ledger proves nothing.
    pub(crate) fn attempt_count(record: &serde_json::Map<String, serde_json::Value>, boot: &str, seat: &str) -> Option<usize> {
        let Some(tries) = record.get("tries") else { return Some(0) };
        if tries.get("boot")?.as_str()? != boot { return Some(0); }
        match attempt_seats(record, boot)?.get(seat) {
            Some(entries) => entries.as_array().map(Vec::len),
            None => Some(0),
        }
    }

    fn reserve_try(global_dir: &std::path::Path, boot: &str, seat: &str, by: &str, cap: usize, now: f64) -> Reserve {
        let state_dir = global_dir.join(".state");
        let _guard = match crate::home::create_private_dir(&state_dir).map_err(|e| e.to_string()).and_then(|()| super::lock_file(&state_dir.join(format!("{}.lock", super::live_set::RECORD)))) {
            Ok(g) => g,
            Err(e) => return Reserve::Unwritten(format!("this start could not be counted ({e})")),
        };
        let path = state_dir.join(super::live_set::RECORD);
        let mut record = match super::read::read_regular(&path).and_then(|o| o.map(|b| fleetd_infra::json::decode::<serde_json::Value>(&b).map_err(|e| e.to_string())).transpose()) {
            Ok(None) => serde_json::Map::new(),
            Ok(Some(serde_json::Value::Object(map))) => map,
            Ok(Some(_)) => return Reserve::Unwritten("this start could not be counted (seat-wake record is not an object)".to_owned()),
            Err(e) => return Reserve::Unwritten(format!("this start could not be counted ({e})")),
        };
        let mut seats = attempt_seats(&record, boot).cloned().unwrap_or_default();
        let mut list = seats.get(seat).and_then(serde_json::Value::as_array).cloned().unwrap_or_default();
        if by != "hand" && list.len() >= cap {
            return Reserve::Capped(format!("started {} time(s) this boot ({TRIES_KEY} {cap}): not started again until the next boot or a hand", list.len()));
        }
        list.push(serde_json::json!({"at": rest::epoch_ts(now), "by": by}));
        seats.insert(seat.to_owned(), serde_json::Value::Array(list));
        record.insert("v".into(), serde_json::json!(1));
        record.insert("tries".into(), serde_json::json!({"boot": boot, "seats": seats}));
        match super::write_atomic_json(&path, &serde_json::Value::Object(record)) {
            Ok(()) => Reserve::Reserved,
            Err(e) => Reserve::Unwritten(format!("this start could not be counted ({e})")),
        }
    }

    pub fn resolve_undrained_plan(global_dir: &std::path::Path, boot: &str, btime: Option<f64>, now: f64) -> Result<Option<Plan>, String> {
        let path = global_dir.join(super::rebootplan::PLAN_NAME);
        let Some(bytes) = super::read::read_regular(&path).map_err(|w| format!("the owner's reboot plan does not read: {w}"))? else { return Ok(None); };
        let mut raw: serde_json::Value = fleetd_infra::json::decode(&bytes).map_err(|e| format!("the owner's reboot plan does not read: {e}"))?;
        let mut plan = super::rebootplan::validate(&raw).map_err(|w| format!("the owner's reboot plan does not read: {w}"))?;
        let epoch = format!("{UNDRAINED_PREFIX}{boot}");
        if plan.used_at.is_some() {
            return Ok((plan.used_boot.as_deref() == Some(boot) && plan.used_epoch.as_deref() == Some(epoch.as_str())).then_some(plan));
        }
        let (Some(saved), Some(btime)) = (plan.saved_at, btime) else {
            return Err(format!("the owner's reboot plan is saved and unused, but {} does not read, so whether it is this boot's is UNKNOWN", if plan.saved_at.is_none() { "its save time" } else { "this boot's start" }));
        };
        if saved >= btime { return Ok(None); }
        let _guard = super::lock_file(&global_dir.join(format!("{}.lock", super::rebootplan::PLAN_NAME))).map_err(|e| format!("the owner's reboot plan lock failed: {e}"))?;
        if let Some(obj) = raw.as_object_mut() {
            obj.insert("used_at".into(), serde_json::json!(now));
            obj.insert("used_epoch".into(), serde_json::json!(epoch));
            obj.insert("used_boot".into(), serde_json::json!(boot));
        }
        super::write_atomic_json(&path, &raw)?;
        (plan.used_at, plan.used_epoch, plan.used_boot) = (Some(now), Some(epoch), Some(boot.to_owned()));
        Ok(Some(plan))
    }

    pub fn run_pass(global_dir: &std::path::Path, boot: &str, by: &str, cfg: &PassConfig, members: &[String], hooks: &mut impl PassHooks) -> Vec<PassRow> {
        run_pass_with_mode(global_dir, boot, by, cfg, true, members, hooks)
    }

    pub fn run_pass_with_mode(global_dir: &std::path::Path, boot: &str, by: &str, cfg: &PassConfig, apply: bool, members: &[String], hooks: &mut impl PassHooks) -> Vec<PassRow> {
        if !cfg.held { hooks.rebind(by); }
        let plan = if cfg.has_drain_manifest { None } else {
            match resolve_undrained_plan(global_dir, boot, cfg.btime, cfg.now) {
                Ok(p) => p,
                Err(why) => return members.iter().map(|s| PassRow { seat: s.clone(), action: Action::Unknown, why: why.clone() }).collect(),
            }
        };
        let mut rows = Vec::with_capacity(members.len());
        for seat in members {
            let mut ev = hooks.eval_seat(seat);
            // THE REST GATE, read by the pass itself (gen3 resume.py:188-192, the resume door every gen3 wake went through):
            // a standing rest refuses the start in the rest's own words (a quiet skip), and a rest record that will not read
            // refuses it as UNKNOWN. A hook's own refusal (a desired-down record) is kept; the rest is read only when none came.
            if ev.resume_refusal.is_none() {
                ev.resume_refusal = rest_gate(&super::read::rest_record(global_dir, seat), cfg.now);
            }
            let (action, why) = judge(&JudgeInputs { has_record: ev.has_record, record_error: ev.record_error, pick: pick_for(plan.as_ref(), seat), state: &ev.state, state_reason: &ev.state_reason, resume_refusal: ev.resume_refusal.as_deref(), drain_rest: ev.drain_rest, act: apply && !cfg.held });
            let (action, why) = if !matches!(action, Action::Resume | Action::ResumeAfterDraining) { (action, why) }
                else if cfg.held { (Action::Held, format!("a fleet hold was written this boot (.state/{}): nothing is resumed", super::live_set::HOLD_MARKER)) }
                else if !apply { (Action::Planned, format!("planned: {why}")) }
                else {
                    match reserve_try(global_dir, boot, seat, by, cfg.resume_tries_per_boot, cfg.now) {
                        Reserve::Capped(w) => (Action::Capped, w),
                        Reserve::Unwritten(w) if by != "hand" => (Action::Failed, format!("{w}; an unattended start is never made uncounted, so it was not started")),
                        Reserve::Reserved | Reserve::Unwritten(_) => match hooks.start_seat(seat) {
                            Ok(said) => match hooks.prove_live(seat) { Ok(()) => (Action::Resumed, said), Err(w) => (Action::Unproven, format!("{said}; {w}")) },
                            Err(w) => (Action::Failed, w),
                        },
                    }
                };
            rows.push(PassRow { seat: seat.clone(), action, why });
        }
        if apply && !cfg.held && cfg.reattach_orphans && rows.iter().any(|r| matches!(r.action, Action::Resumed | Action::Unproven)) {
            hooks.rebind(&format!("{by} (after its resumes)"));
        }
        rows
    }
}

pub mod rebind {
    use super::boot;
    use crate::census::{Census, Row};
    use crate::record::Register;
    use serde_json::{Map, Value};
    use std::path::Path;

    #[derive(Debug, Clone)]
    pub struct PaneInfo { pub handle: String, pub alive: bool, pub leader: Option<i32>, pub title: Option<String> }
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum RebindOutcome { Current(String), Rebound(String), Adopted(String), Withheld(String), Refused(String) }

    pub fn proc_birth_identity(proc_root: &Path, pid: i32) -> Option<String> {
        let bytes = super::read::read_regular(&proc_root.join(pid.to_string()).join("stat")).ok()??;
        let mut parts = std::str::from_utf8(&bytes).ok()?.rsplit_once(')')?.1.split_whitespace();
        (parts.next()? != "Z").then_some(format!("proc:{}", parts.nth(18)?.parse::<u64>().ok()?))
    }

    /// A record's recorded pid proven gone: no such process, a zombie, or one born at another time than the record says.
    pub(crate) fn pid_gone(proc_root: &Path, rec: &Map<String, Value>) -> Option<String> {
        let pid = rec.get("session_pid").and_then(Value::as_i64).filter(|p| *p > 0)?;
        // Gone is proven only by /proc itself: no entry for the pid, a zombie, or a live pid born at another time than the
        // record's identity. A stat that will not read or parse proves nothing (fleet-codex 26af461e), so the beat stands.
        let gone = match super::read::read_regular(&proc_root.join(pid.to_string()).join("stat")) {
            Ok(None) => true,
            Err(_) => return None,
            Ok(Some(bytes)) => {
                let text = String::from_utf8(bytes).ok()?;
                let mut fields = text.rsplit_once(')')?.1.split_whitespace();
                let state = fields.next()?;
                if state == "Z" { true } else {
                    let born = format!("proc:{}", fields.nth(18)?.parse::<u64>().ok()?);
                    rec.get("session_pid_identity").and_then(Value::as_str).is_some_and(|want| want != born)
                }
            }
        };
        gone.then(|| format!("its recorded process {pid} is gone"))
    }

    pub fn moved_launch(record: &Map<String, Value>, handle: &str) -> Option<Value> {
        let witness = record.get("antigravity_launch")?.as_object()?;
        if handle.is_empty() || witness.get("handle") != record.get("handle") { return None; }
        let mut next = witness.clone();
        next.insert("handle".into(), Value::String(handle.to_owned()));
        Some(Value::Object(next))
    }

    fn apply_put(register: &Register, seat: &str, fields: &Map<String, Value>, expect: Option<&str>, apply: bool, before_write: impl FnOnce()) -> Result<(), RebindOutcome> {
        if !apply { return Ok(()); }
        before_write();
        let Some(mut cur) = register.get_map(seat).map_err(|e| RebindOutcome::Refused(format!("{seat}: refused - {e}")))? else {
            return Err(RebindOutcome::Refused(format!("{seat}: refused - its record stopped reading")));
        };
        if let Some(want) = expect {
            if cur.get("session").and_then(Value::as_str) != Some(want) {
                return Err(RebindOutcome::Refused(format!("{seat}: refused - its record moved off session {want} since the look")));
            }
        }
        for (k, v) in fields { cur.insert(k.clone(), v.clone()); }
        crate::record::put_map(register, seat, &mut cur).map_err(|e| RebindOutcome::Refused(format!("{seat}: refused - {e}")))
    }

    fn pane_of<'a>(row: &Row, panes: &'a [PaneInfo]) -> Option<&'a PaneInfo> {
        panes.iter().find(|p| p.alive && (row.pane.as_deref() == Some(p.handle.as_str()) || (row.leader.is_some() && row.leader == p.leader)))
    }

    /// The host returns a handle, not a harness pid. Never substitute a pane leader or a child.
    fn window<'a>(census: &'a Census, seat: &str, session: Option<&str>, in_pane: impl Fn(&Row) -> bool) -> Option<&'a Row> {
        let mut matches = census.rows.iter().filter(|r| r.seat.as_deref() == Some(seat) && !r.child && !r.headless
            && session.is_none_or(|s| r.session.is_none() || r.session.as_deref() == Some(s)) && in_pane(r));
        let row = matches.next()?;
        matches.next().is_none().then_some(row)
    }

    pub fn rebind_seat(register: &Register, seat: &str, census: &Census, panes: &[PaneInfo], proc_root: &Path, apply: bool, before_write: impl FnOnce()) -> RebindOutcome {
        let record = match register.get_map(seat) {
            Ok(Some(r)) => r,
            Ok(None) => return RebindOutcome::Refused(format!("{seat}: unknown seat")),
            Err(e) => return RebindOutcome::Refused(format!("{seat}: {e}")),
        };
        let own = record.get("session").and_then(Value::as_str);
        if let Some(own) = own {
            let mine = record.get("config_home").and_then(Value::as_str);
            let vendor = matches!(record.get("harness").and_then(Value::as_str), Some("vendor-cli" | "agy"));
            let same_home = |a: &str, b: &str| std::fs::canonicalize(a).unwrap_or_else(|_| a.into()) == std::fs::canonicalize(b).unwrap_or_else(|_| b.into());
            let (mut live, mut withheld) = (Vec::new(), Vec::new());
            for row in census.rows.iter().filter(|r| r.seat.is_none() && !r.child && !r.headless) {
                if row.session.as_deref() == Some(own) { live.push(row); }
                else if vendor && row.cli == "vendor" && boot::held_sessions(&record, proc_root, row.pid).unwrap_or_default().iter().any(|s| s == own) {
                    if row.home.as_deref().zip(mine).is_some_and(|(h, m)| !same_home(h, m)) { withheld.push(row); } else { live.push(row); }
                } else if vendor && row.cli == "vendor" && boot::argv_session(proc_root, row.pid).as_deref() == Some(own) {
                    withheld.push(row);
                }
            }
            if live.len() + withheld.len() > 1 { return RebindOutcome::Refused(format!("{seat}: refused - multiple seatless processes match {own}")); }
            if let Some(w) = withheld.first() { return RebindOutcome::Withheld(format!("{seat}: withheld - process {} names {own} by argv or another home", w.pid)); }
            if let Some(row) = live.first() {
                let want_id = format!("proc:{}", row.starttime);
                if proc_birth_identity(proc_root, row.pid).as_deref() != Some(want_id.as_str()) { return RebindOutcome::Refused(format!("{seat}: refused - birth unproved")); }
                let mut fields = Map::from_iter([("session_pid".into(), Value::from(row.pid)), ("session_pid_identity".into(), Value::String(want_id))]);
                if let Some(h) = pane_of(row, panes).map(|p| p.handle.clone()).or_else(|| record.get("handle").and_then(Value::as_str).map(str::to_owned)) {
                    fields.insert("handle".into(), Value::String(h));
                }
                return match apply_put(register, seat, &fields, Some(own), apply, before_write) {
                    Ok(()) => RebindOutcome::Adopted(format!("{seat}: adopted process {} (session {own})", row.pid)),
                    Err(out) => out,
                };
            }
        }
        if let Some(handle) = record.get("handle").and_then(Value::as_str).filter(|h| panes.iter().any(|p| p.alive && p.handle == *h)) {
            let pid = record.get("session_pid").and_then(Value::as_i64).and_then(|p| i32::try_from(p).ok());
            let ident = record.get("session_pid_identity").and_then(Value::as_str);
            // An explicit null pair from a start is pending, not proof that the binding is current.
            let pending = record.get("session_pid").is_some_and(Value::is_null) && record.get("session_pid_identity").is_some_and(Value::is_null);
            if (pid.is_none() && ident.is_none() && !pending) || pid.zip(ident).is_some_and(|(p, id)| proc_birth_identity(proc_root, p).as_deref() == Some(id)) {
                return RebindOutcome::Current(format!("{seat}: current ({handle})"));
            }
            let Some(row) = window(census, seat, own, |r| pane_of(r, panes).is_some_and(|p| p.handle == handle)) else {
                return RebindOutcome::Current(format!("{seat}: current ({handle}); no unique live window"));
            };
            let fresh = format!("proc:{}", row.starttime);
            if proc_birth_identity(proc_root, row.pid).as_deref() != Some(fresh.as_str()) { return RebindOutcome::Refused(format!("{seat}: refused - birth unproved")); }
            let fields = Map::from_iter([("session_pid".into(), Value::from(row.pid)), ("session_pid_identity".into(), Value::String(fresh))]);
            return match apply_put(register, seat, &fields, own, apply, before_write) {
                Ok(()) => RebindOutcome::Rebound(format!("{seat}: rebound -> {} in {handle}", row.pid)),
                Err(out) => out,
            };
        }
        let held: Vec<&str> = census.rows.iter().filter(|r| r.seat.as_deref() == Some(seat) && !r.child && !r.headless).filter_map(|r| pane_of(r, panes).map(|p| p.handle.as_str())).collect();
        let Some(&new_handle) = (held.len() == 1).then(|| &held[0]) else { return RebindOutcome::Refused(format!("{seat}: no unique live pane")); };
        match apply_put(register, seat, &handle_fields(&record, new_handle), None, apply, before_write) {
            Ok(()) => RebindOutcome::Rebound(format!("{seat}: rebound -> {new_handle}")),
            Err(out) => out,
        }
    }

    /// What a rebind writes for a seat found in pane `handle`: the handle, and an antigravity launch witness moved with it.
    fn handle_fields(record: &Map<String, Value>, handle: &str) -> Map<String, Value> {
        let mut fields = Map::from_iter([("handle".into(), Value::String(handle.to_owned()))]);
        if let Some(w) = moved_launch(record, handle) { fields.insert("antigravity_launch".into(), w); }
        fields
    }

    /// The record field that keeps a cleared pid's end, `{pid, identity, seen}`: the look that clears a dead pid would else
    /// erase the only proof that the seat's process ended, and what it left behind would read as life again.
    pub const ENDED: &str = "process_ended";

    /// What one refresh of a seat's process fields did.
    #[derive(Debug, Clone, PartialEq)]
    pub enum Refreshed { Unchanged, Bound(i32), Cleared(i32), Ambiguous(usize) }

    /// THE RECORD FOLLOWS THE PROCESS, not only the start that made it (12-11, meta 8f6bc073: `fleet seat where
    /// seat-a` named dead pid 142563, written at its start and never again). On every live-set pass each seat's
    /// `session_pid` pair and `session` are read again from the census: its one main harness process (the one whose own
    /// environ names the seat, else the one on the seat's config home in its worktree), its birth proven from /proc, is
    /// written when the record names another or a dead one; a recorded process that is gone, on a complete census that
    /// finds none, is cleared. The session stays when no process names one: a resume still needs it.
    pub fn refresh_process(register: &Register, seat: &str, census: &Census, proc_root: &Path) -> Result<Refreshed, String> {
        let Some(record) = register.get_map(seat).map_err(|e| e.to_string())? else { return Ok(Refreshed::Unchanged) };
        let text = |k: &str| record.get(k).and_then(Value::as_str).filter(|s| !s.is_empty());
        let real = |p: &str| std::fs::canonicalize(p).unwrap_or_else(|_| p.into());
        let mains = |pick: &dyn Fn(&Row) -> bool| census.rows.iter().filter(|r| !r.child && !r.headless && pick(r)).collect::<Vec<_>>();
        let mut found = mains(&|r| r.seat.as_deref() == Some(seat));
        if found.is_empty() {
            if let (Some(home), Some(cwd)) = (text("config_home"), text("worktree").or_else(|| text("repo"))) {
                let (home, cwd) = (real(home), real(cwd));
                found = mains(&|r| r.seat.is_none() && r.home.as_deref().is_some_and(|h| real(h) == home) && r.cwd.as_deref().is_some_and(|c| real(c) == cwd));
            }
        }
        let pid = record.get("session_pid").and_then(Value::as_i64).and_then(|p| i32::try_from(p).ok());
        let ident = text("session_pid_identity");
        let alive = pid.zip(ident).is_some_and(|(p, id)| proc_birth_identity(proc_root, p).as_deref() == Some(id));
        let mut fields = Map::new();
        let outcome = match found.as_slice() {
            [row] => {
                let identity = format!("proc:{}", row.starttime);
                if proc_birth_identity(proc_root, row.pid).as_deref() != Some(identity.as_str()) { return Ok(Refreshed::Unchanged); }
                // A vendor CLI files no hook session: the one session its family's own proof names is its session (12-13: fleet-rebuild-neon's
                // agy held conversation cf063370 and fleet-rebuild-grok's grok its lease afa89431 while both records said null, so
                // restore-launch mapped neither when Orca restored them after a host loss, and rebind had nothing to match).
                let session = row.session.clone().or_else(|| (record.get("harness").and_then(Value::as_str) == Some(crate::recipe::VENDOR_CLI))
                    .then(|| boot::held_sessions(&record, proc_root, row.pid)).flatten().filter(|held| held.len() == 1).and_then(|mut held| held.pop()));
                let same_session = session.is_none() || session.as_deref() == text("session");
                if alive && pid == Some(row.pid) && same_session { return Ok(Refreshed::Unchanged); }
                fields.insert("session_pid".into(), Value::from(row.pid));
                fields.insert("session_pid_identity".into(), Value::String(identity));
                if let Some(s) = &session { fields.insert("session".into(), Value::String(s.clone())); }
                Refreshed::Bound(row.pid)
            }
            [] if pid.is_some() && !alive && census.complete() => {
                fields.insert("session_pid".into(), Value::Null);
                fields.insert("session_pid_identity".into(), Value::Null);
                if pid_gone(proc_root, &record).is_some() {
                    fields.insert(ENDED.into(), serde_json::json!({"pid": pid, "identity": ident, "seen": crate::record::now_epoch()}));
                }
                Refreshed::Cleared(pid.unwrap_or_default())
            }
            [] => return Ok(Refreshed::Unchanged),
            many => return Ok(Refreshed::Ambiguous(many.len())),
        };
        // Fenced on the pair this pass read: a start that published its own process meanwhile is never overwritten.
        let (was_pid, was_ident) = (record.get("session_pid").cloned(), record.get("session_pid_identity").cloned());
        let written = register.update_map(seat, |current| {
            if current.get("session_pid").cloned() != was_pid || current.get("session_pid_identity").cloned() != was_ident { return false; }
            current.extend(fields.clone());
            true
        }).map_err(|e| e.to_string())?;
        Ok(if written { outcome } else { Refreshed::Unchanged })
    }

    /// THE RECORD FOLLOWS THE PANE'S PLACE: a tab its owner moved or split names another pane key, and the seat's next start
    /// goes where its pane is now. `keys` are the live panes' of one host list, by handle. A pane that is dead, unlisted or
    /// names no key changes nothing. Whether it wrote.
    pub fn note_pane_key(register: &Register, seat: &str, record: &Map<String, Value>, keys: &std::collections::BTreeMap<String, String>) -> Result<bool, String> {
        let Some(handle) = record.get("handle").and_then(Value::as_str) else { return Ok(false) };
        let Some(key) = keys.get(handle).filter(|k| record.get(crate::record::PANE_KEY).and_then(Value::as_str) != Some(k.as_str())) else { return Ok(false) };
        register.update_map(seat, |current| {
            // A start that published another pane since the list names its own key.
            if current.get("handle").and_then(Value::as_str) != Some(handle) { return false; }
            current.insert(crate::record::PANE_KEY.into(), Value::from(key.as_str()));
            true
        }).map_err(|e| e.to_string())
    }

    /// The harness process a start just made, as the census and /proc prove it (gen3 verbs.py `_confirm_started`): this
    /// seat's one main process in the pane the host just named, on the start's session when it named one, born as /proc
    /// says now (a pid reused between the walk and the write proves nothing). Its session is the census's reading
    /// (the harness's own `sessions/<pid>.json`), which is how a fresh start learns the session it opened.
    pub(crate) fn harness_in_pane(census: &Census, proc_root: &Path, seat: &str, session: Option<&str>, handle: &str) -> Option<Proven> {
        let row = window(census, seat, session, |r| r.pane.as_deref() == Some(handle))?;
        let identity = proc_birth_identity(proc_root, row.pid)?;
        (identity == format!("proc:{}", row.starttime)).then(|| Proven { pid: row.pid, identity, session: row.session.clone() })
    }

    /// A start's process, proven ([`harness_in_pane`]).
    #[derive(Debug, Clone, PartialEq)]
    pub(crate) struct Proven { pub pid: i32, pub identity: String, pub session: Option<String> }

    /// What a start publishes besides its proven process: the pane the host named, the verb that started it (gen3
    /// `started_by`), and the session it was started on (a resume's or a relaunch's; none for a fresh start).
    /// `pane_key` is the pane's lasting name when the host told one; without it the record keeps the one it has.
    pub(crate) struct Launch<'a> { pub handle: &'a str, pub pane_key: Option<&'a str>, pub by: &'a str, pub session: Option<&'a str>, pub role: Option<&'a str> }

    /// Bind the launch in one fenced write, for every start verb and the relaunch (gen3 verbs.py `_launch`'s one
    /// publication: `session`, `handle`, `started_at`, `started_by`, `release_commit` when known, and the confirmed
    /// `session_pid` pair). The harness may not yet be visible: the old pid pair is then cleared and the rebind finishes
    /// it, rather than a shell pid or a stale pid standing for the harness. The session is the proven process's, else
    /// the start's own; a fresh start that proved none names none (12-11: qwen-2 relaunched and kept no session, so its
    /// queued relaunch could not read what ran in the background).
    #[cfg(test)]
    pub(crate) fn record_start(register: &Register, seat: &str, prior: &Map<String, Value>, launch: &Launch<'_>, process: Option<Proven>) -> Result<(), String> {
        record_start_with_release(register, seat, prior, launch, process, None)
    }

    /// Same fenced launch publication as [`record_start`], additionally stamping `release_commit` when a valid live
    /// release SHA was resolved at launch time or clearing any stale `release_commit` when genuinely unread.
    pub(crate) fn record_start_with_release(
        register: &Register,
        seat: &str,
        prior: &Map<String, Value>,
        launch: &Launch<'_>,
        process: Option<Proven>,
        release_commit: Option<&str>,
    ) -> Result<(), String> {
        let handle = launch.handle;
        if handle.is_empty() { return Err(format!("{seat}: the host returned no handle")); }
        let session = process.as_ref().and_then(|p| p.session.clone()).or_else(|| launch.session.map(str::to_owned));
        let release_commit = release_commit.map(str::trim).filter(|s| crate::record::is_release_commit(s));
        let written = register.update_map(seat, |current| {
            // Don't roll back a competing start or another process; the harness this start proved binding itself (a
            // rebind tick that adopted it while the start waited) is this start, not a competitor.
            let ours = process.as_ref().is_some_and(|p| current.get("session_pid").and_then(Value::as_i64) == Some(i64::from(p.pid)));
            let moved = |k: &str| current.get(k) != prior.get(k);
            // A live-set rebind that already moved the record onto THIS start's pane is this start, not a competitor.
            let rebound_here = current.get("handle").and_then(Value::as_str) == Some(handle);
            if (moved("handle") && !rebound_here) || moved("started_at") || (!ours && (moved("session_pid") || moved("session_pid_identity"))) { return false; }
            current.extend(handle_fields(current, handle));
            if let Some(key) = launch.pane_key.filter(|k| !k.is_empty()) { current.insert(crate::record::PANE_KEY.into(), Value::from(key)); }
            current.insert("started_at".into(), Value::from(crate::record::now_epoch()));
            current.insert("started_by".into(), Value::from(launch.by));
            current.insert("session".into(), Value::from(session.clone()));
            // The seat's role, when its record names none and its project's authored team does (a seat added with no
            // `--role` read null in `fleet seat where`, 12-11 local-ai 57180bf7); a recorded role is never replaced.
            if let Some(role) = launch.role.filter(|r| !r.is_empty()) {
                if current.get("role").and_then(Value::as_str).is_none_or(|r| r.trim().is_empty()) { current.insert("role".into(), Value::from(role)); }
            }
            current.insert("session_pid".into(), Value::from(process.as_ref().map(|p| p.pid)));
            current.insert("session_pid_identity".into(), Value::from(process.as_ref().map(|p| p.identity.clone())));
            match release_commit {
                Some(sha) => { current.insert(crate::record::RELEASE_COMMIT_FIELD.into(), Value::from(sha)); }
                None => { current.remove(crate::record::RELEASE_COMMIT_FIELD); }
            }
            // A start runs on `config_home` (CLAUDE_CONFIG_DIR), so it ends the move `launched_home` described: the home the
            // process it replaced was seen on (autoswitch's move). Left, it outlives every later start and names a home no
            // process runs on (12-12 one worker seat kept a gen3 move's fleet home while it ran on its profile home).
            current.remove("launched_home");
            true
        }).map_err(|e| format!("{seat}: {e}"))?;
        if written { Ok(()) } else { Err(format!("{seat}: launch record changed or disappeared during start")) }
    }
}

// =============================================================================================
// The pane-wake line and its once-per-row ledger — fleetd/seats/panewake.py. The TYPING is the host lane's.
// =============================================================================================

pub mod panewake {
    use crate::host::keys::key_bytes;
    use std::collections::BTreeMap;

    /// How many typed row ids one seat's ledger keeps (panewake.py:57).
    pub const LEDGER_KEEP: usize = 500;

    /// gen3 `panewake._ledger_path`: `<chat_dir>/state/panewake/<pk.slug(seat)>.json`, one typed-row ledger per seat.
    pub fn ledger_path(chat_dir: &std::path::Path, seat: &str) -> std::path::PathBuf {
        let slug: String = seat.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '-' }).collect();
        let slug: String = slug.trim_matches('-').to_lowercase().chars().take(60).collect();
        chat_dir.join("state").join("panewake").join(format!("{}.json", if slug.is_empty() { "default" } else { &slug }))
    }

    /// A chat row, only as much of it as a wake line needs.
    #[derive(Debug, Clone, Default)]
    pub struct Row { pub dm: bool, pub text: String }

    /// `rearm` is the seat's own arm in words (`waiters::Arm::said`), None for a seat only its pane wakes.
    pub fn wake_line(seat: &str, row: Option<&Row>, room: Option<&str>, rearm: Option<&str>, inbox: bool) -> Option<String> {
        let mut line = match row {
            None => format!("read your DMs: fleet chat read --dm --seat {seat}"),
            Some(row) if row.dm => format!("read your DMs: fleet chat read --dm --seat {seat}"),
            Some(_) if room.is_none() => return None,
            Some(row) if row.text.contains("[MELD ") => format!("read your meld: fleet chat meld recv {}", room.unwrap_or("")),
            Some(_) => format!("read room {}: fleet chat read --room {}", room.unwrap_or(""), room.unwrap_or("")),
        };
        let Some(arm) = rearm else { return Some(line) };
        if inbox {
            line = if row.map(|r| r.dm).unwrap_or(true) {
                format!("read your DMs and pending room rows: fleet chat read --dm --seat {seat}")
            } else {
                format!("{line}; also check your inbox for pending rows: fleet chat read --dm --seat {seat}")
            };
        }
        Some(format!("{line}; then re-arm your waiter: {arm}"))
    }

    /// `arm` is the seat's own arm in words (`waiters::Arm::said`).
    pub fn nag_line(seat: &str, owed: bool, registered: bool, arm: &str) -> String {
        if registered { return format!("[fleet] a waiter of {seat} is registered and running and is not reaching it: run `fleet chat wait --down --seat {seat}` first, then arm {arm}"); }
        let state = if owed { "a row to you waits unread and no live beacon reaches you" } else { "no live beacon reaches you" };
        format!("[fleet] {state}: arm {arm} now; if that is refused duplicate_beacon, a waiter of this seat is registered and is not reaching you: run `fleet chat wait --down --seat {seat}` first, then arm again")
    }

    pub fn lane_fill_line(rows: &[String], cap: Option<&str>) -> String {
        let cap = cap.map(|c| format!(" ({c})")).unwrap_or_default();
        format!("[fleet] you are running under your lane budget{cap} and {} owned row(s) are queued. Start them as PARALLEL subagents now, one lane each, instead of one at a time: {}.", rows.len(), rows.join(", "))
    }

    #[derive(Debug, Clone, Default, PartialEq)]
    pub struct Ledger { pub rows: BTreeMap<String, serde_json::Value> }

    impl Ledger {
        pub fn checked(bytes: Result<Option<Vec<u8>>, String>) -> (Option<Ledger>, Option<String>) {
            match bytes {
                Ok(None) => (Some(Ledger::default()), None),
                Err(why) => (None, Some(why)),
                Ok(Some(bytes)) => match serde_json::from_slice::<serde_json::Value>(&bytes) {
                    Ok(v) => match v.as_object().and_then(|o| o.get("rows")).and_then(serde_json::Value::as_object) {
                        Some(rows) => (Some(Ledger { rows: rows.clone().into_iter().collect() }), None),
                        None => (None, Some("its pane-wake ledger holds no rows map".to_owned())),
                    },
                    Err(err) => (None, Some(format!("its pane-wake ledger did not read ({err})"))),
                },
            }
        }
        pub fn lenient(bytes: Result<Option<Vec<u8>>, String>) -> Ledger { Self::checked(bytes).0.unwrap_or_default() }
        pub fn record(&mut self, row_id: &str, at: serde_json::Value) {
            self.rows.insert(row_id.to_owned(), at);
            if self.rows.len() > LEDGER_KEEP {
                let mut ordered: Vec<(String, serde_json::Value)> = self.rows.clone().into_iter().collect();
                ordered.sort_by(|a, b| stamp_key(&a.1).partial_cmp(&stamp_key(&b.1)).unwrap_or(std::cmp::Ordering::Equal));
                self.rows = ordered.split_off(ordered.len().saturating_sub(LEDGER_KEEP)).into_iter().collect();
            }
        }
        pub fn typed(&self, row_id: &str) -> bool { self.rows.contains_key(row_id) }
        pub fn to_bytes(&self) -> Result<Vec<u8>, String> {
            let mut object = serde_json::Map::new();
            object.insert("rows".to_owned(), serde_json::Value::Object(self.rows.clone().into_iter().collect()));
            fleetd_infra::json::encode(&serde_json::Value::Object(object)).map_err(|err| err.to_string())
        }
    }

    fn stamp_key(value: &serde_json::Value) -> f64 { match value { serde_json::Value::Number(n) => n.as_f64().unwrap_or(0.0), _ => 0.0 } }

    /// The notice a JAMMED turn's pane shows before fleet's one Escape, and how long its end is re-read after it ([`unjam`]).
    pub const UNJAM_NOTICE_KEY: &str = "seats.wall_unjam_notice_s";
    pub const UNJAM_SETTLE_KEY: &str = "seats.wall_unjam_settle_s";
    /// The ledger row an unjam keeps per wall key (`unjam/<key>`: noticed_at, escaped_at), so a restart neither notices nor
    /// presses twice; [`crate::wallturn::typed_near`] reads only `wall-turn/` rows.
    pub const UNJAM_LEAD: &str = "unjam/";

    fn seconds(settings: &dyn crate::recipe::Settings, key: &str, absent: f64) -> f64 {
        match settings.setting(key) {
            crate::recipe::Lookup::Value(v) => v.as_f64().unwrap_or(absent).max(0.0),
            crate::recipe::Lookup::Absent => absent,
            crate::recipe::Lookup::Unreadable(_) => 0.0,
        }
    }

    /// A JAMMED TURN NEVER ENDS BY ITSELF (gen3 lane/wallend-unjam-1205; 12-05 the OpenCode seat ds41free's wall ended
    /// 4:41 PM PT while its pane had shown only its redraw for 5h behind the free-limit dialog: five looks read `busy`
    /// and its lead was paged with nothing cleared). None once the turn has ended, so [`continue_pane`] types the wall's
    /// line; else the answer, and nothing more is typed. Once per wall `key`, in order:
    /// 1. READ THE PANE FIRST: a screen that does not read is `blind` (nothing typed; the wall's arm pages once,
    ///    [`crate::wallturn::FINAL`]); the box goes through [`crate::host::gate_send`]: text holds, and an unread box
    ///    is `blind` unless the family's limit dialog is drawn over it (the dialog owns the keyboard, no draft is reached).
    /// 2. THE NOTICE on the pane's title for `seats.wall_unjam_notice_s` (a title is the one notice a TUI holding a
    ///    dialog or a spinner cannot swallow as input); the look answers `noticed`, a miss, so the arm's own retry brings
    ///    the next look after it has run.
    /// 3. ONE ESCAPE, only for a CLI whose `seats.vendor_cli_dismiss_key` word is `esc` (OpenCode's dialog and turn both
    ///    answer it); another family's pane gets no key and answers `held`.
    /// 4. CONFIRM for `seats.wall_unjam_settle_s`: ended, None; still jammed, `stuck`, never pressed again.
    ///
    /// `seats.wall_unjam_notice_s` 0 is the rollback: a jammed turn is `busy` as before.
    #[allow(clippy::too_many_arguments, clippy::type_complexity)]
    fn unjam(
        seat: &str, record: &serde_json::Map<String, serde_json::Value>, handle: &str, jam_why: &str,
        turn_state: &dyn Fn(&serde_json::Map<String, serde_json::Value>) -> Result<(String, String), String>,
        host: &dyn crate::host::PaneHost, settings: &dyn crate::recipe::Settings, ledger: &mut Ledger, key: &str,
        now: &mut dyn FnMut() -> f64, sleep: &mut dyn FnMut(f64),
    ) -> Option<ContinueOutcome> {
        let out = |status: &'static str, why: String| Some(ContinueOutcome { status, why });
        let jam = if jam_why.is_empty() { "its turn is jammed".to_owned() } else { jam_why.to_owned() };
        let notice_s = seconds(settings, UNJAM_NOTICE_KEY, 60.0);
        if notice_s <= 0.0 { return out("busy", jam); }
        let word = match crate::recipe::dismiss_key(record, settings) {
            Ok(w) => w,
            Err(err) => return out("held", format!("its turn is jammed ({jam}) and its dismiss key did not read ({err})")),
        };
        if word.as_deref().and_then(key_bytes) != Some(b"\x1b".as_slice()) {
            return out("held", format!("its turn is jammed ({jam}), and seats.vendor_cli_dismiss_key names no Escape fleet has measured for its CLI, so no key is pressed"));
        }
        let step_key = format!("{UNJAM_LEAD}{key}");
        let step = ledger.rows.get(&step_key).and_then(serde_json::Value::as_object).cloned();
        if step.as_ref().is_some_and(|s| s.contains_key("escaped_at")) {
            return out("stuck", format!("its turn stayed jammed after the one Escape fleet pressed ({jam})"));
        }
        let Some(screen) = host.tail(handle, 200).ok().filter(|t| !t.trim().is_empty()) else {
            return out("blind", format!("its turn is jammed ({jam}) and its pane screen does not read, so nothing was typed"));
        };
        let dialog = crate::recipe::family_of(record).and_then(|f| f.wall_dialog)
            .and_then(|d| fleetd_infra::regex::python(d).ok()).is_some_and(|re| re.is_match(&screen));
        let draft = host.draft(handle).unwrap_or_else(|| Err(crate::host::HostError::unreadable("the host reads no input box")));
        match crate::host::gate_send(&draft, None, None) {
            crate::host::Gate::Pass => {}
            crate::host::Gate::Refuse { why } if why.contains("holds text") => return out("held", format!("its turn is jammed and no key is pressed: {why}")),
            crate::host::Gate::Refuse { .. } if dialog => {}
            crate::host::Gate::Refuse { why } | crate::host::Gate::Box { why, .. } => {
                return out("blind", format!("its turn is jammed ({jam}) and nothing was typed: {why}"));
            }
        }
        let t = now();
        let Some(step) = step else {
            let notice = format!("{} fleet presses Escape in {}s: {seat}'s turn is jammed after its wall {}", crate::host::BOX_OPEN, notice_s as i64, crate::host::BOX_CLOSE);
            let posted = match host.title(handle, &notice) { Ok(()) => "posted on its pane title".to_owned(), Err(err) => format!("not posted ({err}), and its grace runs all the same") };
            ledger.rows.insert(step_key, serde_json::json!({"noticed_at": t}));
            return out("noticed", format!("its turn is jammed ({jam}): a {}s notice is {posted}; one Escape follows it", notice_s as i64));
        };
        let noticed = step.get("noticed_at").and_then(serde_json::Value::as_f64).unwrap_or(t);
        if t - noticed < notice_s {
            return out("noticed", format!("its turn is jammed; its pane notice has {}s left before the Escape", (notice_s - (t - noticed)).ceil() as i64));
        }
        ledger.rows.insert(step_key.clone(), serde_json::json!({"noticed_at": noticed, "escaped_at": t}));
        let pressed = host.send(handle, crate::atrest::ESCAPE, false);
        let _ = host.title(handle, &crate::identity::pane_name(&serde_json::Value::Object(record.clone()), None));
        if let Err(err) = &pressed {
            if err.code() == Some(crate::cliprompt::ASKING) {
                // Nothing was pressed into the CLI's own question, so the one Escape is still to come.
                ledger.rows.insert(step_key, serde_json::json!({"noticed_at": noticed}));
                return out("held", format!("its turn is jammed and no key is pressed: {err}"));
            }
        }
        if let Err(err) = pressed { return out("stuck", format!("the Escape into its jammed turn was refused ({err})")); }
        let deadline = now() + seconds(settings, UNJAM_SETTLE_KEY, 30.0);
        loop {
            if matches!(turn_state(record), Ok((t, _)) if crate::state::ENDED_TURNS.contains(&t.as_str())) { return None; }
            if now() >= deadline { return out("stuck", format!("its turn did not end within the settle after the one Escape fleet pressed ({jam})")); }
            sleep(0.2);
        }
    }

    /// Answer of [`continue_pane`]: `"sent"`, `"already"`, `"held"`, `"held-seat"`, `"running"` (its hooks read a turn
    /// running: a wall's end reads it as the turn it owed, gen3 b775eb6686ae), `"busy"` (an unknown or unread turn), or
    /// [`unjam`]'s `"noticed"`, `"blind"` or `"stuck"` for a jammed one.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct ContinueOutcome { pub status: &'static str, pub why: String }

    /// Type one seat-health continue into a pane, with modal-dialog guard and one-key dismiss (gen3 fc7197f5e012 + 1b0223027626 + 71e92e5be2e2).
    #[allow(clippy::too_many_arguments, clippy::type_complexity)]
    pub fn continue_pane(
        seat: &str, record: &serde_json::Map<String, serde_json::Value>,
        fresh_record: &dyn Fn() -> Option<serde_json::Map<String, serde_json::Value>>,
        pane_host: &str, handle: &str,
        live_pane: &dyn Fn(&serde_json::Map<String, serde_json::Value>) -> Option<(String, String)>,
        turn_state: &dyn Fn(&serde_json::Map<String, serde_json::Value>) -> Result<(String, String), String>,
        holds: Option<&dyn crate::host::Holds>, host: &dyn crate::host::PaneHost,
        settings: &dyn crate::recipe::Settings, ledger: &mut Ledger, line: &str, key: &str,
        now: &mut dyn FnMut() -> f64, sleep: &mut dyn FnMut(f64),
    ) -> ContinueOutcome {
        let out = |status: &'static str, why: String| ContinueOutcome { status, why };
        let ended = |r: &serde_json::Map<String, serde_json::Value>| {
            matches!(turn_state(r), Ok((t, _)) if crate::state::ENDED_TURNS.contains(&t.as_str()))
        };
        if ledger.typed(key) { return out("already", "already typed".into()); }
        if let crate::host::Hold::Held { why, .. } = crate::host::hold_gate(holds, seat) { return out("held-seat", why); }
        match turn_state(record) {
            Ok((t, why)) if t == crate::state::TURN_MID => return out("running", if why.is_empty() { "its turn is running".into() } else { why }),
            Ok((t, why)) if t == crate::state::TURN_JAMMED => {
                if let Some(refused) = unjam(seat, record, handle, &why, turn_state, host, settings, ledger, key, now, sleep) { return refused; }
            }
            Ok((t, why)) if !crate::state::ENDED_TURNS.contains(&t.as_str()) => return out("busy", if why.is_empty() { "its turn is unknown".into() } else { why }),
            Err(err) => return out("busy", format!("its turn did not read ({err})")),
            Ok(_) => {}
        }
        let harness = record.get("harness").and_then(serde_json::Value::as_str);
        // Orca omits `terminal.draft` for an empty Claude composer (`DraftState::Missing`), AND also when
        // `!source_is_screen` (detached/unrendered) or a dialog hides the composer (`host.rs:3533-3559`). On a
        // `draft_counts` (non-Claude) pane, `Missing` is always unproved (`gate_send` refuses it). On a Claude pane
        // with `reads_composer()`, defer `Missing` to the one-key `box_probe` right after `prove_pane`/`ended`/`hold_gate`,
        // matching `foldresume.rs:1020,1071` (`continue_delivery` never trusts `Missing` without probing).
        let probe_allowed = host.reads_composer() && !crate::host::draft_counts(harness);
        let draft_refusal = || match host.draft(handle) {
            Some(Ok((t, crate::host::DraftState::String))) if !t.trim().is_empty() => (Some(out("held", "its input box holds a draft; nothing was typed".into())), false),
            Some(Ok((_, crate::host::DraftState::Missing))) if probe_allowed => (None, true),
            Some(Ok((_, state))) if !state.is_string() => (Some(out("held", format!("its input box is not proved empty ({state:?}); nothing was typed"))), false),
            Some(Err(err)) => (Some(out("held", format!("its input box did not read ({err})"))), false),
            _ => (None, false),
        };
        let prove_pane = || {
            let fresh = fresh_record().filter(|f| f == record).ok_or_else(|| out("held", "its pane identity changed or its seat record is no longer current".into()))?;
            if live_pane(&fresh).as_ref().map(|(h, p)| (h.as_str(), p.as_str())) != Some((pane_host, handle)) {
                return Err(out("held", "its pane is unknown".into()));
            }
            if let crate::host::Hold::Held { why, .. } = crate::host::hold_gate(holds, seat) {
                return Err(out("held-seat", why));
            }
            Ok(fresh)
        };
        if let (Some(refusal), _) = draft_refusal() { return refusal; }
        if let Some((fam, dialog_re)) = crate::recipe::family_of(record).and_then(|f| f.wall_dialog.map(|d| (f, d))) {
            let name = fam.cli.unwrap_or("vendor CLI");
            let Ok(title) = fleetd_infra::regex::python(dialog_re) else { return out("held", format!("its {name} dialog pattern is invalid")); };
            let fresh = match prove_pane() { Ok(fresh) => fresh, Err(refusal) => return refusal };
            let Ok(text) = host.tail(handle, 200) else { return out("held", format!("its {name} pane screen is unknown")); };
            if text.trim().is_empty() { return out("held", format!("its {name} quota dialog state is unknown")); }
            if title.is_match(&text) {
                let word = match crate::recipe::dismiss_key(&fresh, settings) {
                    Ok(w) => w, Err(err) => return out("held", format!("its {name} dismiss key did not read ({err})")),
                };
                let Some(bytes) = word.as_deref().and_then(key_bytes) else {
                    let detail = word.map_or_else(|| "no key for it".into(), |w| format!("{w:?}, which is no key fleet types"));
                    return out("held", format!("its {name} quota dialog is still visible and seats.vendor_cli_dismiss_key names {detail}; input readiness is unknown"));
                };
                let word = word.unwrap();
                if !ended(&fresh) { return out("held", format!("its {name} turn is no longer ended")); }
                let key_str: String = bytes.iter().map(|&b| b as char).collect();
                if let (Some(refusal), _) = draft_refusal() { return refusal; }
                if let Err(refusal) = prove_pane() { return refusal; }
                if let Err(err) = host.send(handle, &key_str, false) {
                    return out("held", format!("the pane host refused its {word} ({err}); input readiness is unknown"));
                }
                let settle_s = match settings.setting("seats.vendor_cli_dismiss_settle_s") {
                    crate::recipe::Lookup::Value(v) => v.as_f64().unwrap_or(crate::duty::VENDOR_CLI_DISMISS_SETTLE_S_DEFAULT).max(0.0),
                    crate::recipe::Lookup::Absent => crate::duty::VENDOR_CLI_DISMISS_SETTLE_S_DEFAULT,
                    crate::recipe::Lookup::Unreadable(_) => 0.0,
                };
                let deadline = now() + settle_s;
                loop {
                    let Ok(screen) = host.tail(handle, 200) else { return out("held", format!("its {name} pane screen is unknown")); };
                    if !screen.trim().is_empty() && !title.is_match(&screen) { break; }
                    if now() >= deadline {
                        return out("held", format!("its {name} quota dialog is still visible after one {word}; input readiness is unknown"));
                    }
                    sleep(0.2);
                }
            }
        }
        let (refusal, needs_probe) = draft_refusal();
        if let Some(refusal) = refusal { return refusal; }
        // Re-read the pane and turn even on a no-dialog harness. Since reading the turn can
        // touch the transcript, re-check the hold once more immediately before sending.
        let fresh = match prove_pane() { Ok(fresh) => fresh, Err(refusal) => return refusal };
        if !ended(&fresh) { return out("held", "its turn is no longer ended".into()); }
        if let crate::host::Hold::Held { why, .. } = crate::host::hold_gate(holds, seat) { return out("held-seat", why); }
        if needs_probe {
            let mut clock = crate::host::BoxClock { sleep: &mut *sleep, now: &mut *now };
            match crate::host::box_probe(host, handle, &mut clock) {
                Ok(Some(text)) if text.trim().is_empty() => {}
                Ok(Some(_)) => return out("held", "its input box holds a draft; nothing was typed".into()),
                Ok(None) => return out("held", "its input box is not proved empty (Missing); nothing was typed".into()),
                Err(err) => return out("held", format!("its input box probe failed ({err}); nothing was typed")),
            }
            if let crate::host::Hold::Held { why, .. } = crate::host::hold_gate(holds, seat) { return out("held-seat", why); }
        }
        if let Err(err) = host.send(handle, line, true) {
            return out("held", format!("the pane host refused the continue ({err})"));
        }
        ledger.record(key, serde_json::json!(now()));
        out("sent", String::new())
    }
}

pub mod live_set {
    pub const LIVE_DIR: &str = "resume-live-set";
    pub const RECORD: &str = "seat-wake.json";
    pub const HOLD_MARKER: &str = "fleet-hold";
    /// How long a member no read finds live is carried, counted from its `last_live` (gen 1's CARRY_BOUND_S, gen3
    /// seatwake.py:554). The writer (waketick `write_live_set`) drops a member past it, and every reader of a set already
    /// written treats a CARRIED member past it as gone ([`carried_past`]): a set written days ago still names it, and the
    /// boot pass and the CRASHED reading must not wake a seat last live a week before (meta 1dbe3688, 12-13: 11 of 33
    /// members carried from 12-07, among them a cancelled family's seats and an expert folded into another).
    pub const CARRY_KEY: &str = "seats.live_set_carry_s";
    /// [`CARRY_KEY`]'s shipped default (settings/shipped_fleet.json): one day.
    pub const CARRY_DEFAULT_S: f64 = 86_400.0;
    /// The words [`carried_past`]'s reason starts with, which the boot pass's judgement keys on.
    pub const CARRIED_PAST: &str = "carried forward, last live";

    /// A member's `last_live` stamp as epoch seconds; None when it has none or it does not read.
    pub fn last_live(entry: &serde_json::Value) -> Option<f64> {
        entry.get("last_live").and_then(serde_json::Value::as_str).and_then(fleetd_infra::time::parse_ts_epoch)
    }

    /// Why a live-set member no longer counts, or None: it was CARRIED (no read found it live in the boot that wrote the
    /// set) and its `last_live` is more than `bound` seconds before `now`. A member read live (a power cut's members,
    /// whatever the outage's length) or one with no readable `last_live` always counts.
    pub fn carried_past(entry: &serde_json::Value, now: f64, bound: f64) -> Option<String> {
        if entry.get("via").and_then(serde_json::Value::as_str) != Some("carried") {
            return None;
        }
        let at = last_live(entry)?;
        let stamp = entry.get("last_live").and_then(serde_json::Value::as_str).unwrap_or_default();
        (now - at > bound).then(|| format!("{CARRIED_PAST} {stamp}, past {CARRY_KEY} ({} s), so it is not called awake", bound as i64))
    }

    /// [`CARRY_KEY`] from a settings map: a finite, non-negative number, else the shipped default.
    pub fn carry_bound(value: Option<&serde_json::Value>) -> f64 {
        value.and_then(serde_json::Value::as_f64).filter(|v| v.is_finite() && *v >= 0.0).unwrap_or(CARRY_DEFAULT_S)
    }

    #[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
    pub struct LiveSet {
        #[serde(default, skip_serializing_if = "Option::is_none")] pub boot_id: Option<String>,
        #[serde(default)] pub seats: std::collections::BTreeMap<String, serde_json::Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")] pub recipes: Option<serde_json::Value>,
    }
    pub fn parse(bytes: Result<Option<Vec<u8>>, String>) -> Result<Option<LiveSet>, String> {
        match bytes {
            Ok(None) => Ok(None), Err(why) => Err(why),
            Ok(Some(bytes)) => serde_json::from_slice(&bytes).map(Some).map_err(|err| format!("live set would not parse: {err}")),
        }
    }
}

// =============================================================================================
// The reader seams: reading files through the base crate's fs (the /proc walk is census's).
// =============================================================================================

fn safe_segment(name: &str) -> bool {
    crate::record::valid_name(name) && !matches!(name, "." | "..")
}

pub mod read {
    use super::{rebootplan, rest, safe_segment, Reader};
    use std::path::Path;

    /// The seat's rest record from its one path (rest.py:94-107 `read`). A name that is no seat name has no record
    /// (rest.py:96 `if not valid_name(seat): return None, None`).
    pub fn rest_record(global_dir: &Path, seat: &str) -> Reader<rest::RestRecord> {
        if !safe_segment(seat) {
            return Reader::Absent;
        }
        rest_record_in(&crate::lifecycle::rest_dir(global_dir), seat)
    }

    /// [`rest_record`] under a rest directory the caller resolved from its own cached settings
    /// (`lifecycle::rest_dir_at`), so a hot reader (chat's wait pass) pays no read of `settings.json` per call. The
    /// same name check, path, parse and shape law as every other reader.
    pub fn rest_record_in(dir: &Path, seat: &str) -> Reader<rest::RestRecord> {
        if !safe_segment(seat) {
            return Reader::Absent;
        }
        let path = crate::lifecycle::rest_path_in(dir, seat);
        rest::parse(&path.display().to_string(), read_regular(&path), seat)
    }

    pub fn reboot_plan(global_dir: &Path) -> Reader<rebootplan::Plan> {
        rebootplan::read(read_regular(&global_dir.join(rebootplan::PLAN_NAME)))
    }

    pub fn live_set(global_dir: &Path, boot: &str) -> Result<Option<super::live_set::LiveSet>, String> {
        if !safe_segment(boot) {
            return Err(format!("invalid boot id {boot:?}"));
        }
        super::live_set::parse(read_regular(&global_dir.join(".state").join(super::live_set::LIVE_DIR).join(format!("{boot}.json"))))
    }

    pub fn read_regular(path: &Path) -> Result<Option<Vec<u8>>, String> {
        match fleetd_infra::fs::read_regular(path) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(format!("{} unreadable ({err})", path.display())),
        }
    }
}

pub(crate) fn lock_file(path: &std::path::Path) -> Result<fleetd_infra::fs::LockGuard, String> {
    fleetd_infra::fs::LockGuard::exclusive_until(path, std::time::Instant::now() + std::time::Duration::from_secs(10), std::time::Duration::from_millis(5)).map_err(|e| e.to_string())
}

pub(crate) fn write_atomic_json(path: &std::path::Path, value: &serde_json::Value) -> Result<(), String> {
    if let Some(parent) = path.parent() { crate::home::create_private_dir(parent).map_err(|e| e.to_string())?; }
    let bytes = fleetd_infra::json::encode(value).map_err(|e| e.to_string())?;
    fleetd_infra::fs::replace_atomic(path, &bytes, fleetd_infra::fs::ReplaceOptions { mode: 0o600 }).map_err(|e| e.to_string())
}

// =============================================================================================
// Relaunch intent survival + vendor-cli prove-first fold (gen3 55c55019, 499481f3, 565047bc, 14e124b2)
// =============================================================================================

pub mod relaunch {
    use super::{boot, rebind};
    use crate::census::Census;
    use crate::record::Register;
    use serde_json::{json, Map, Value};
    use std::collections::{BTreeMap, BTreeSet};
    use std::io::Write;
    use std::path::{Path, PathBuf};

    pub const PENDING: &str = ".relaunch.pending";
    // `--node-session`, `--node-cwd` and `--node-local` are the node relaunch wire (gen3 noderelaunch.py `WIRE`): the hub
    // asks a node's own relaunch owner with them, and the node refuses them unless all are there (duty/noderelaunch.rs).
    const VALUED: [&str; 8] = ["--session", "--cwd", "--why", "--first-turn", "--expect-pid", "--node", "--node-session", "--node-cwd"];
    const FLAGS: [&str; 9] = ["--now", "--no-drain", "--force", "--keep-rest", "--no-first-turn", "--dry-run", "--json", "--wait", "--node-local"];

    /// `fleet seat relaunch`'s words as (positionals, valued flags, bare flags).
    pub type Args<'a> = (Vec<&'a str>, BTreeMap<&'a str, &'a str>, BTreeSet<&'a str>);

    /// The one grammar the verb and the intent check both read (gen3 `parse` over `RELAUNCH_VALUED`/`RELAUNCH_FLAGS`,
    /// verbs.py:129-155). `Err(Some(flag))`: a `--flag` the verb does not take; `Err(None)`: a usage error — a help word,
    /// or a valued flag without its one value or given twice.
    pub fn parse_args(args: &[String]) -> Result<Args<'_>, Option<String>> {
        let (mut out, mut i): (Args<'_>, usize) = Default::default();
        while i < args.len() {
            let w = args[i].as_str();
            if w == "--help" || w == "-h" { return Err(None); }
            if VALUED.contains(&w) { if args.get(i + 1).is_none_or(|v| out.1.insert(w, v).is_some()) { return Err(None); } i += 2; }
            else if FLAGS.contains(&w) { out.2.insert(w); i += 1; } else if w.starts_with("--") { return Err(Some(w.to_owned())); } else { out.0.push(w); i += 1; }
        }
        Ok(out)
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct ResidentMark { pub pid: i32, pub born: Option<u64> }
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum WriterState { Alive, Gone, Unreadable }
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum ProcessGone { Gone, Live, Unknown }

    fn now_ts() -> String {
        fleetd_infra::time::UtcTimestamp::now().and_then(|t| crate::record::epoch_ts(t.as_unix_f64())).unwrap_or_default()
    }

    /// A process's state letter and its start time in clock ticks since boot (`/proc/<pid>/stat` fields 3 and 22).
    pub(crate) fn stat_info(proc_root: &Path, pid: i32) -> Result<(String, u64), std::io::ErrorKind> {
        let raw = fleetd_infra::fs::read_regular(&proc_root.join(pid.to_string()).join("stat")).map_err(|e| e.kind())?;
        let tail = std::str::from_utf8(&raw).ok().and_then(|s| s.rsplit_once(')')).ok_or(std::io::ErrorKind::InvalidData)?.1;
        let mut parts = tail.split_whitespace();
        let state = parts.next().ok_or(std::io::ErrorKind::InvalidData)?.to_owned();
        let start = parts.nth(18).and_then(|s| s.parse::<u64>().ok()).ok_or(std::io::ErrorKind::InvalidData)?;
        Ok((state, start))
    }

    /// What the terminal of the session `leader` leads has in front (`tpgid`, field 8 of its stat): the program's process
    /// name, and whether that is the leader itself. `Ok(None)` when the leader ended, `Err` when /proc does not say.
    pub(crate) fn in_front(proc_root: &Path, leader: i64) -> Result<Option<(String, bool)>, ()> {
        let read = |pid: i64| match fleetd_infra::fs::read_regular(&proc_root.join(pid.to_string()).join("stat")) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(_) => Err(()),
            Ok(raw) => crate::census::read_stat(&raw).map(|stat| stat.map(|s| (s.comm, raw))).ok_or(()),
        };
        let Some((comm, raw)) = read(leader)? else { return Ok(None) };
        let front = String::from_utf8_lossy(&raw).rsplit_once(')').and_then(|(_, tail)| tail.split_whitespace().nth(5)?.parse::<i64>().ok()).ok_or(())?;
        if front <= 0 || front == leader { return Ok(Some((comm, true))); }
        read(front)?.map(|(comm, _)| Some((comm, false))).ok_or(())
    }

    pub fn current_resident(proc_root: &Path) -> ResidentMark {
        let pid = std::process::id() as i32;
        ResidentMark { pid, born: stat_info(proc_root, pid).ok().map(|(_, b)| b) }
    }

    pub fn check_writer(proc_root: &Path, mark: &ResidentMark) -> WriterState {
        match stat_info(proc_root, mark.pid) {
            Err(std::io::ErrorKind::NotFound) => WriterState::Gone,
            Err(_) => WriterState::Unreadable,
            Ok((s, _)) if s == "Z" => WriterState::Gone,
            Ok((_, actual)) if mark.born.is_some_and(|b| b != actual) => WriterState::Gone,
            Ok(_) => WriterState::Alive,
        }
    }

    pub fn write_intent(records_dir: &Path, seat: &str, args: &[String], by: &str, now_mode: bool, resident: &ResidentMark) -> Result<PathBuf, String> {
        if !super::safe_segment(seat) {
            return Err(format!("invalid seat name {seat:?}"));
        }
        let hex = fleetd_infra::crypto::hex_encode(&fleetd_infra::crypto::random_bytes::<6>().unwrap_or([0; 6]));
        let path = records_dir.join(format!("{seat}.{hex}{PENDING}"));
        let doc = json!({"seat": seat, "args": args, "by": by, "at": now_ts(), "how": if now_mode { "now" } else { "drain" }, "resident": {"pid": resident.pid, "born": resident.born}});
        // A write that fails is said in the seat's log and the relaunch still runs: the intent only matters if this
        // resident dies under it (gen3 `_relaunch_intent`).
        super::write_atomic_json(&path, &doc).inspect_err(|why| append_log(records_dir, seat, &format!("relaunch intent not written ({why}); if this resident stops before it ends, nothing finishes it")))?;
        Ok(path)
    }

    pub fn append_log(records_dir: &Path, seat: &str, text: &str) {
        if !super::safe_segment(seat) {
            return;
        }
        let _ = crate::home::create_private_dir(records_dir);
        let log_path = records_dir.join(format!("{seat}.relaunch.log"));
        use std::os::unix::fs::OpenOptionsExt;
        let mut opts = std::fs::OpenOptions::new();
        opts.create(true).append(true).mode(0o600);
        if let Ok(mut f) = fleetd_infra::fs::open_no_follow(&log_path, &mut opts, false) { // fail-open-allow: append-only diagnostic relaunch log
            let _ = writeln!(f, "{} {text}", now_ts());
        }
    }

    /// A census about one seat cannot authorize replay of an ask for another (gen3 565047bc): the words parse, name
    /// `seat` first, and carry at most `--now`'s reason beside it.
    pub fn valid_relaunch_args(seat: &str, args: &[String]) -> bool {
        parse_args(args).is_ok_and(|(words, _, flags)| words.first() == Some(&seat) && words.len() <= if flags.contains("--now") { 2 } else { 1 })
    }

    pub fn process_gone(seat: &str, record: &Map<String, Value>, census: &Census, proc_root: &Path) -> ProcessGone {
        if !census.complete() { return ProcessGone::Unknown; }
        if census.rows.iter().any(|r| !r.child && !r.headless && r.seat.as_deref() == Some(seat)) || census.by_seat.get(seat).is_some_and(|p| !p.is_empty()) {
            return ProcessGone::Live;
        }
        match boot::vendor_program(seat, record, census, proc_root).0 {
            crate::Fact::Word(w) if w == crate::state::RUNNING => return ProcessGone::Live,
            crate::Fact::Unknown => return ProcessGone::Unknown,
            _ => {}
        }
        match session_holders(record, proc_root) {
            None => ProcessGone::Unknown,
            Some(held) if held.iter().any(|&pid| current_session_holder(pid, record, census, proc_root)) => ProcessGone::Live,
            Some(_) => ProcessGone::Gone,
        }
    }

    /// A transcript reader at the record's recycled PID does not prove the old seat is running. Keep independent
    /// evidence: another holder, or a current harness main at that PID holding the session despite the stale record.
    fn current_session_holder(pid: i32, record: &Map<String, Value>, census: &Census, proc_root: &Path) -> bool {
        use crate::lifecycle::{proc_identity, RealStat, StatRead, StatSource};
        if record.get("session_pid").and_then(Value::as_i64) != Some(i64::from(pid)) { return true; }
        let birth = match RealStat::at(proc_root).stat(i64::from(pid)) {
            StatRead::Gone => return false,
            // An unreadable stat does not prove reuse; keep the existing session-holder guard.
            StatRead::Unread => return true,
            StatRead::Read(birth) => birth,
        };
        let prior_boot = record.get("started_at").and_then(Value::as_f64).is_some_and(|started| {
            crate::gather::Boot::read(proc_root).epoch.is_ok_and(|boot| started < boot)
        });
        let recorded = record.get("session_pid_identity").and_then(Value::as_str).filter(|s| !s.is_empty());
        if !prior_boot && recorded.is_none_or(|want| want == proc_identity(birth.starttime)) { return true; }
        census.rows.iter().any(|r| r.pid == pid && r.starttime == birth.starttime && !r.child && !r.headless)
    }

    /// Why [`process_gone`] read UNKNOWN, in its own order: the census, then a seatless vendor process no proof attributes,
    /// then /proc. A refusal names the cause it hit, never "the census" for all three (12-13: `fleet seat relaunch
    /// fleet-rebuild-grok --now` said its census did not read complete while a bare grok held the seat's session).
    pub fn unknown_why(seat: &str, record: &Map<String, Value>, census: &Census, proc_root: &Path) -> String {
        if !census.complete() { return "its process census did not read complete".to_owned(); }
        if let (crate::Fact::Unknown, why) = boot::vendor_program(seat, record, census, proc_root) {
            return why.unwrap_or_else(|| "a process no seat names may be this seat".to_owned());
        }
        "/proc did not list the holders of its session".to_owned()
    }

    /// The pids holding the record's session open (its transcript `<session>.jsonl`, or a vendor CLI's
    /// `presence/<session>.lock`): empty when the record names no session, `None` when /proc did not list.
    pub fn session_holders(record: &Map<String, Value>, proc_root: &Path) -> Option<BTreeSet<i32>> {
        let mut held = BTreeSet::new();
        let Some(sess) = record.get("session").and_then(Value::as_str).filter(|s| !s.is_empty()) else { return Some(held); };
        let entries = std::fs::read_dir(proc_root).ok()?;
        let (j, l) = (format!("{sess}.jsonl"), format!("/presence/{sess}.lock"));
        for e in entries.flatten() {
            let Some(pid) = e.file_name().to_str().filter(|n| n.bytes().all(|b| b.is_ascii_digit())).and_then(|n| n.parse::<i32>().ok()) else { continue };
            if let Ok(fds) = std::fs::read_dir(e.path().join("fd")) {
                for fd in fds.flatten() {
                    let Ok(t) = std::fs::read_link(fd.path()) else { continue };
                    let s = t.to_string_lossy();
                    // task/13889: a transcript READER (cv, a log follower, a helper) is a bystander, not the seat: at the
                    // 12-15 hub restart the lead was refused "already live" with no process of its own. A vendor presence
                    // lock is a hold whatever the fd's mode; a transcript counts only when it is not opened read-only.
                    let holds = s.ends_with(&l) || (s.ends_with(&j) && !opened_read_only(&e.path().join("fdinfo").join(fd.file_name())));
                    if holds { held.insert(pid); break; }
                }
            }
        }
        Some(held)
    }

    /// Whether `/proc/<pid>/fdinfo/<n>` says this fd was opened read-only (O_ACCMODE 0). An fdinfo that does not read
    /// proves no read: the holder is counted, since a doubled seat is worse than a late one.
    fn opened_read_only(fdinfo: &Path) -> bool {
        let Ok(raw) = fleetd_infra::fs::read_regular(fdinfo) else { return false };
        let text = String::from_utf8_lossy(&raw);
        let flags = text.lines().find_map(|l| l.strip_prefix("flags:").map(|v| v.trim()));
        flags.and_then(|v| u32::from_str_radix(v, 8).ok()).is_some_and(|f| f & 0o3 == 0)
    }

    pub fn replay_lost<C, F>(records_dir: &Path, register: &Register, proc_root: &Path, mut read_census: C, mut relaunch: F) -> Vec<String>
    where C: FnMut() -> Census, F: FnMut(&str, &[String]) -> Result<String, String> {
        let Ok(it) = std::fs::read_dir(records_dir) else { return Vec::new(); };
        let mut names: Vec<String> = it.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n.ends_with(PENDING)).collect();
        names.sort();
        let mut said = Vec::new();
        for name in names {
            let path = records_dir.join(&name);
            let doc: Map<String, Value> = match fleetd_infra::fs::read_regular(&path) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Ok(b) => serde_json::from_slice::<Value>(&b).ok().and_then(|v| v.as_object().cloned()).unwrap_or_default(),
                Err(_) => Map::new(),
            };
            let parsed_writer = doc.get("resident").and_then(Value::as_object).and_then(|m| {
                let pid = m.get("pid").and_then(Value::as_i64).filter(|&p| p > 0 && p <= i32::MAX as i64)? as i32;
                let bv = m.get("born")?;
                Some(ResidentMark { pid, born: if bv.is_null() { None } else { Some(bv.as_u64()?) } })
            });
            if parsed_writer.as_ref().is_some_and(|m| check_writer(proc_root, m) != WriterState::Gone) { continue; }
            let seat = doc.get("seat").and_then(Value::as_str);
            let args: Option<Vec<String>> = doc.get("args").and_then(Value::as_array).and_then(|a| a.iter().map(|v| v.as_str().map(str::to_owned)).collect());
            let valid = parsed_writer.is_some() && seat.is_some_and(crate::record::valid_name) && seat.zip(args.as_ref()).is_some_and(|(s, a)| valid_relaunch_args(s, a));
            // A register that will not read proves nothing about the seat: the intent stays for another pass, never
            // read as "no record" and consumed.
            let record = match seat.filter(|_| valid).map(|s| register.get_map(s)) { Some(Err(_)) => continue, Some(Ok(rec)) => rec, None => None };
            let gone = match (seat, &record) {
                (Some(s), Some(rec)) if valid => {
                    let g = process_gone(s, rec, &read_census(), proc_root);
                    if g == ProcessGone::Unknown { continue; }
                    Some(g)
                }
                _ => None,
            };
            if matches!(std::fs::remove_file(&path), Err(e) if e.kind() == std::io::ErrorKind::NotFound) { continue; }
            if !valid { said.push(format!("{name}: an unreadable relaunch intent was removed")); continue; }
            let (seat, args) = (seat.unwrap(), args.unwrap());
            let how = if doc.get("how").and_then(Value::as_str) == Some("now") { "--now" } else { "at its turn end" };
            let lost = format!("the resident that queued this relaunch ({how}, asked by {} at {}) stopped before it finished", doc.get("by").and_then(Value::as_str).unwrap_or("unknown"), doc.get("at").and_then(Value::as_str).unwrap_or("unknown"));
            if gone != Some(ProcessGone::Gone) {
                let why = if record.is_none() { format!("{seat} has no record") } else { format!("{seat} still runs") };
                let line = format!("{lost}; {why}, so nothing more was done. Ask again if it is still wanted");
                append_log(records_dir, seat, &line);
                said.push(format!("{seat}: {line}"));
                continue;
            }
            append_log(records_dir, seat, &format!("{lost}, and {seat}'s process is gone: it is relaunched now"));
            // A replay that panics is a logged rc-1 answer, never a dead tick (gen3's `except Exception`).
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| relaunch(seat, &args))).unwrap_or_else(|p| Err(p.downcast_ref::<&str>().map(|s| (*s).to_owned()).or_else(|| p.downcast_ref::<String>().cloned()).unwrap_or_else(|| "the relaunch panicked".to_owned()))) {
                Ok(_) => said.push(format!("{seat}: {lost}; relaunched again (rc 0)")),
                Err(why) => { append_log(records_dir, seat, &format!("the relaunch after the lost one was refused: {why}")); said.push(format!("{seat}: {lost}; relaunched again (rc 1)")); }
            }
        }
        said
    }

    pub fn agy_all_held_sessions(proc_root: &Path, pid: i32) -> BTreeSet<String> {
        std::fs::read_dir(proc_root.join(pid.to_string()).join("fd")).ok().into_iter().flatten().flatten()
            .filter_map(|e| std::fs::read_link(e.path()).ok())
            .filter_map(|t| t.to_str()?.rsplit_once("/presence/")?.1.strip_suffix(".lock").filter(|s| !s.is_empty() && !s.contains('/')).map(str::to_owned))
            .collect()
    }

    /// A start's proof, read again until it holds or its window ends (gen3 verbs.py `_confirm_started`: the census re-read
    /// every `seats.start_confirm_poll_s` inside `seats.start_confirm_s`, its pane-only vendor proof included). 12-13: the
    /// relaunch read the census once, right after the host's create, while Orca held agy's command behind its shell-ready
    /// barrier, so every `fleet seat relaunch <vendor seat> --session X` refused and closed the pane 0.9 s after making it
    /// (since 24c4c25091, 12-05). `probe` is one read; its last refusal is the answer at the deadline, with the window named.
    pub fn prove_within<T>(window_s: f64, poll_s: f64, clock: &mut crate::host::BoxClock<'_>, mut probe: impl FnMut() -> Result<T, String>) -> Result<T, String> {
        let poll = if poll_s.is_finite() && poll_s > 0.0 { poll_s } else { 0.5 };
        let window = if window_s.is_finite() && window_s > 0.0 { window_s } else { 0.0 };
        let began = (clock.now)();
        loop {
            match probe() {
                Ok(proven) => return Ok(proven),
                Err(why) if (clock.now)() - began + poll > window => return Err(format!("{why} within {window}s (seats.start_confirm_s)")),
                Err(_) => (clock.sleep)(poll),
            }
        }
    }

    pub fn prove_vendor_fold(seat: &str, record: &Map<String, Value>, start: &crate::recipe::Start, new_handle: &str, census: &Census, panes: &[rebind::PaneInfo], proc_root: &Path) -> Result<(i32, String), String> {
        let pane_leader = panes.iter().find(|p| p.alive && p.handle == new_handle).and_then(|p| p.leader);
        let old_pid = record.get("session_pid").and_then(Value::as_i64).and_then(|p| i32::try_from(p).ok());
        let old_id = record.get("session_pid_identity").and_then(Value::as_str);
        let seat_home = record.get("config_home").and_then(Value::as_str);
        let agy_session = (crate::recipe::family_of(record).map(|f| f.name) == Some("agy")).then_some(start.session.as_deref()).flatten();
        for row in census.rows.iter().filter(|r| !r.child && !r.headless) {
            let in_pane = row.pane.as_deref() == Some(new_handle) || (pane_leader.is_some() && row.leader == pane_leader);
            let ours = row.seat.as_deref() == Some(seat) || (seat_home.is_some() && row.home.as_deref() == seat_home);
            if !in_pane || !ours { continue; }
            let Some(identity) = rebind::proc_birth_identity(proc_root, row.pid) else { continue; };
            if old_pid == Some(row.pid) && old_id == Some(identity.as_str()) { continue; }
            if let Some(want) = agy_session {
                let held = agy_all_held_sessions(proc_root, row.pid);
                if held.len() == 1 && held.contains(want) { return Ok((row.pid, identity)); }
            } else { return Ok((row.pid, identity)); }
        }
        Err(match agy_session {
            Some(want) => format!("no new process of this seat on its config home in pane {new_handle} proved it held the requested agy conversation {want}"),
            None => format!("no new process of this seat on its config home showed up in pane {new_handle}"),
        })
    }
}
