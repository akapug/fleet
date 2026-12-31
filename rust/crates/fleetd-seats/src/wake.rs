//! Owns: the beacon verdict ladder; the `reboot-plan.json` contract; the seat waker's boot-pass JUDGEMENT
//! (which seats come back and whether a pane may be woken); the waiter answer to "is this a seat's waiter
//! and does its wake reach anyone"; and the pane-wake LINE and its once-per-row ledger. The live/attendance
//! census bodies and the pane host are neighbours (`census`, `host`); this module owns the DECISIONS those
//! bodies feed.
//!
//! ## The collapse that decides this module: the rest file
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
    pub const CLI_NAMES: [&str; 2] = ["fleet", "fab"];
    pub const VERB: [&str; 2] = ["chat", "wait"];
    pub const SEAT_ENV: [&str; 2] = ["FLEET_CHAT_NAME", "MELD_CHAT_NAME"];
    pub const ARGV_BYTES: usize = 65_536;
    pub const BOOLEAN: [&str; 7] = ["ambient", "follow", "once", "replace", "down", "any", "on-behalf"];
    pub const VALUED: [&str; 8] = ["sock", "key-file", "timeout", "hold-ms", "bundle", "room", "seat", "waiter"];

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

    pub fn follower(words: &[String]) -> bool {
        let (flags, proved) = parse(words);
        !proved
            || (matches!(flags.get("follow"), Some(Flag::Bool(true)))
                && !matches!(flags.get("once"), Some(Flag::Bool(true))))
    }

    pub fn beacon(words: &[String]) -> bool {
        !matches!(parse(words).0.get("any"), Some(Flag::Bool(true)))
    }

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

    pub fn wakes(fd1: FdKind, follower: bool, sid: SidProof) -> bool {
        match fd1 {
            FdKind::Fifo | FdKind::Socket => true,
            _ if follower => false,
            FdKind::Regular => sid.reader_lives(),
            _ => false,
        }
    }

    /// Per-harness beacon arm command templates (`<harness>=<cmd>`, fallback `*=<cmd>`, substituting `{seat}`; prior default `beacons.arm_recipes`).
    pub const ARM_RECIPES: &[&str] = &[
        "*=fleet chat wait --seat {seat}",
        "agy=fleet chat wait --seat {seat}",
        "claude-native=fleet chat wait --seat {seat} --replace --follow",
        "claude-proxy=fleet chat wait --seat {seat} --replace --follow",
        "claude-native/lead=fleet chat wait --seat {seat} --replace --follow --bundle 600",
        "claude-native/expert=fleet chat wait --seat {seat} --replace --follow --bundle 600",
        "claude-proxy/lead=fleet chat wait --seat {seat} --replace --follow --bundle 600",
        "claude-proxy/expert=fleet chat wait --seat {seat} --replace --follow --bundle 600",
    ];
    /// Streaming Monitor lease duration in seconds (Claude Code's 30-minute cap; prior default `beacons.lease_s`).
    pub const LEASE_S: u64 = 1800;
    /// Maximum rows a Monitor window may bring and still count as quiet for one-shot fallback (prior default `beacons.quiet_rows`).
    pub const QUIET_ROWS: i64 = 1;
    /// Seconds a delivered re-arm or boot turn gets to produce a live beacon before retry (prior default `beacons.rearm_verify_s`).
    pub const REARM_VERIFY_S: f64 = 1800.0;

    /// The shipped beacon arm recipes ([`ARM_RECIPES`]).
    pub fn shipped_arm_recipes() -> Vec<String> {
        ARM_RECIPES.iter().map(|s| (*s).to_owned()).collect()
    }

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

    pub const BEACON_DESCRIPTION: &str = "inbox beacon";
    pub const ONE_SHOT_EXPIRY: &str = "one-shot: a wake ends with exactly one live waiter; if the duplicate guard says one is live, that is the re-arm; never on NO RE-ARM DUE; never record its ID";
    macro_rules! rearm_when {
        () => {
            "while you still expect rows, arm the same Monitor again when it reports its timeout, or when a line beside one of your calls asks you to renew it (it replaces the old watch and saves the empty turn a timeout costs)"
        };
    }
    /// When a follower is armed again, in the words every text that teaches it uses.
    pub const REARM_WHEN: &str = rearm_when!();
    /// How a follower's seat re-arms: a Monitor's rows are events while it runs and only its lease (`beacons.lease_s`) ends
    /// it; the background wait [`Arm::first`] teaches first ends at its row.
    pub const WARM_EXPIRY: &str = concat!("WARM: each row reaches you as a Monitor event while it runs, so nothing re-arms per row; ", rearm_when!(), "; after a background wait's row, answer it and run that wait again; never record its ID");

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
        /// The wait command from [`arm_recipe_of`].
        pub command: String,
        /// The tool call that holds it: a follower as a Monitor for the harness's lease, else a background task.
        pub call: String,
        /// Whether it follows ([`arm_follows`]).
        pub warm: bool,
        /// How it is re-armed: [`WARM_EXPIRY`] or [`ONE_SHOT_EXPIRY`].
        pub expiry: &'static str,
        /// The most rows a Monitor window may bring and still be called quiet (`beacons.quiet_rows`; [`Arm::quiet`]).
        pub quiet_rows: i64,
    }

    impl Arm {
        pub fn said(&self) -> String {
            if self.warm { self.first() } else { arm_said(&self.command) }
        }

        /// The wait command without `--follow`: the background wait, which ends only when a row comes.
        fn background(&self) -> String {
            self.command.split_whitespace().filter(|w| *w != "--follow").collect::<Vec<_>>().join(" ")
        }

        pub fn first(&self) -> String {
            if !self.warm {
                return self.call.clone();
            }
            format!(
                "Bash(command: {}, run_in_background: true; in a REPL, `.timeout(3000)`), which ends only when a row comes; only while you expect rows within the half hour (an open ask, a meld, a burndown), instead {}",
                serde_json::to_string(&self.background()).unwrap_or_default(),
                self.call
            )
        }

        /// The one-shot background command (`--follow` removed) when this warm seat's Monitor just timed out after a quiet
        /// window (`rows <= self.quiet_rows`); None for a busy window or a seat that arms no follower. Shared by the
        /// `UserPromptSubmit` quiet note ([`Arm::quiet`]) and the `Stop` beacon hold so both hooks agree on the same turn.
        pub fn quiet_command(&self, rows: usize) -> Option<String> {
            if !self.warm || i64::try_from(rows).map_or(true, |rows| rows > self.quiet_rows) {
                return None;
            }
            Some(self.background())
        }

        /// What a seat whose Monitor just timed out after `rows` rows is told: a quiet one waits in the background until its next row, because each Monitor timeout costs it a turn and the background wait has none.
        pub fn quiet(&self, rows: usize) -> Option<String> {
            let command = self.quiet_command(rows)?;
            let s = if rows == 1 { "" } else { "s" };
            Some(format!(
                "[fleet beacon] Quiet: that Monitor brought {rows} row{s}. Do not arm it again now; run `{command}` in the background instead: Bash with run_in_background: true, or, only in a REPL, which refuses that, await $`{command}`.timeout(3000), which moves it there and leaves it running. It ends when a row comes, or when a newer wait of this seat takes over, so a \"still running\" notice about it needs nothing. When that background wait ends with a row, answer it and run the same background wait again; the Monitor only if you expect more within the half hour. When it ends without one, a newer wait of this seat already has the rows: do nothing."
            ))
        }
    }

    /// [`Arm::said`] of a wait command.
    pub fn arm_said(command: &str) -> String {
        if arm_follows(command) {
            format!("`{command}` as a Monitor (each row arrives as its event; {REARM_WHEN})")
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
        beacon_arm(&names, seat, &|key| settings.get(key).cloned()).said()
    }

    /// The seat's [`Arm`] from [`ARM_RECIPES`], [`LEASE_S`], and [`QUIET_ROWS`] (shipped oneshot beacon mode).
    pub fn beacon_arm(names: &[&str], seat: &str, _setting: &dyn Fn(&str) -> Option<serde_json::Value>) -> Arm {
        let recipes = shipped_arm_recipes();
        let command = arm_recipe_of(names, seat, &recipes);
        let warm = arm_follows(&command);
        let quoted = |s: &str| serde_json::to_string(s).unwrap_or_else(|_| format!("\"{s}\""));
        let call = if warm {
            format!("Monitor(command: {}, description: {}, timeout_ms: {})", quoted(&command), quoted(BEACON_DESCRIPTION), LEASE_S.saturating_mul(1000))
        } else {
            format!("Bash(command: {}, run_in_background: true)", quoted(&command))
        };
        Arm { command, call, warm, expiry: if warm { WARM_EXPIRY } else { ONE_SHOT_EXPIRY }, quiet_rows: QUIET_ROWS }
    }

    pub fn renew_in_turn(arm: &Arm) -> String {
        format!("renew your inbox watch beside your next tool call: {} (only while you expect rows within the half hour, else let it end; this saves an empty turn)", arm.call)
    }

    /// A reader that cannot answer is UNKNOWN, not "no waiter".
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum Proven {
        Waiter { seat: String, follower: bool, starttime: u64 },
        /// Not a waiter of any seat: a proved absence.
        NotWaiter,
        Unknown(Why),
    }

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

    pub fn wrapper(argv: &[String], exe: Option<&str>, wrappers: &[String]) -> bool {
        let named = |path: &str| wrappers.iter().any(|word| word == basename(path));
        !argv.is_empty() && (named(&argv[0]) || exe.is_some_and(|exe| named(exe) || named(&realpath(exe))))
    }

    pub fn wrapping(rows: &[(i32, i32, Vec<String>, Option<String>)], wrappers: &[String]) -> Vec<i32> {
        let waiting: std::collections::BTreeSet<i32> = rows.iter().filter(|(_, _, argv, _)| words(argv).is_some()).map(|(pid, _, _, _)| *pid).collect();
        let parents: std::collections::BTreeSet<i32> = rows.iter().filter(|(pid, _, _, _)| waiting.contains(pid)).map(|(_, ppid, _, _)| *ppid).collect();
        rows.iter().filter(|(pid, _, argv, exe)| waiting.contains(pid) && parents.contains(pid) && wrapper(argv, exe.as_deref(), wrappers)).map(|(pid, _, _, _)| *pid).collect()
    }

    use crate::pytext::normpath as realpath;
}


pub mod rest {
    use super::{Reader, Why};
    use crate::pytext::{clip, py_repr, py_str, py_truthy};
    use serde_json::{Map, Value};
    use std::collections::BTreeMap;

    pub const VERSION: i64 = 1;
    pub const KIND_WORDS: [(&str, &str); 3] = [("wall", "pool wall"), ("furlough", "furlough"), ("retired", "retirement")];
    pub const PHRASE_BECAUSE_MAX: usize = 400;
    pub const PHRASE_BY_MAX: usize = 64;
    pub const MARK_BECAUSE_MAX: usize = 400;

    #[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
    pub struct RestRecord {
        pub v: i64,
        pub seat: String,
        pub by: String,
        #[serde(default)]
        pub role: Option<String>,
        pub because: String,
        pub at: f64,
        #[serde(default)]
        pub until: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub kind: Option<String>,
        #[serde(default)]
        pub ended: Option<Ended>,
        /// Fields this struct does not model, carried through unchanged on the next write.
        #[serde(flatten)]
        pub rest: BTreeMap<String, serde_json::Value>,
    }

    #[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
    pub struct Ended {
        pub by: String,
        #[serde(default)]
        pub role: Option<String>,
        pub at: f64,
        #[serde(default)]
        pub because: Option<String>,
    }

    pub fn owner_names(global_dir: &std::path::Path) -> Vec<String> {
        use crate::host::Settings;
        // The one reader every seats duty resolves a setting by, never a second walk of the file.
        let words = crate::duty::DutyHostSettings { global: global_dir, state_root: global_dir }.words("chat.owner_names").unwrap_or_default();
        let configured: Vec<String> = words.iter().map(|name| name.trim().to_lowercase()).filter(|name| !name.is_empty()).collect();
        if !configured.is_empty() {
            return configured;
        }
        for var in ["LOGNAME", "USER", "LNAME", "USERNAME"] {
            if let Ok(name) = std::env::var(var) {
                let name = name.trim().to_lowercase();
                if !name.is_empty() {
                    return vec![name];
                }
            }
        }
        vec!["owner".to_owned()]
    }

    /// Is `by` one of the owner's own names? The word `owner` always counts (the CLI's and tests' default
    /// recorder), beside whatever [`owner_names`] resolved for the home.
    pub fn is_owner_name(by: &str, owners: &[String]) -> bool {
        let by = by.trim();
        by.eq_ignore_ascii_case("owner") || owners.iter().any(|name| name.eq_ignore_ascii_case(by))
    }

    /// `owners` are the home's owner names ([`owner_names`]); an empty slice asks whether `by` is an owner without
    /// them, so the word falls back to "rest set by <by>" for anyone but `owner` itself.
    pub fn kind_words_named(record: &RestRecord, owners: &[String]) -> String {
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
        if is_owner_name(&record.by, owners) {
            "owner pause".to_owned()
        } else {
            format!("rest set by {}", record.by)
        }
    }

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

    fn is_int(value: &serde_json::Value) -> bool {
        value.is_i64() || value.is_u64()
    }

    fn is_time(value: Option<&serde_json::Value>) -> bool {
        match value {
            Some(serde_json::Value::Number(number)) => number.as_f64().and_then(crate::lifecycle::epoch_ts).is_some(),
            _ => false,
        }
    }

    fn json_short(value: Option<&serde_json::Value>) -> String {
        match value {
            None | Some(serde_json::Value::Null) => "None".to_owned(),
            Some(serde_json::Value::Bool(true)) => "True".to_owned(),
            Some(serde_json::Value::Bool(false)) => "False".to_owned(),
            Some(serde_json::Value::String(text)) => py_repr(text),
            Some(value) => value.to_string(),
        }
    }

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

    /// Is the rest over at `now`?
    pub fn over(record: &RestRecord, now: f64) -> bool {
        record.ended.is_some() || record.until.is_some_and(|until| now >= until)
    }

    /// Is this a rest a PERSON ordered that still stands at `now`? The owner's or a lead's `fleet seat rest`, `fleet
    /// seat close`, the console's hold switch: not [`over`], and none the system set for itself — a derived rest (role
    /// `derived`: the wall worker's park, a pool's hard reserve, the live-rest census), a pool wall (`kind` `wall`), or a
    /// node drain's maintenance hold (it carries `crate::nodedrain::MAINTENANCE` and ends with the drain). The task sweep
    /// hands an ordered-rest seat's open rows to its lead on this answer; a derived rest never moves them.
    pub fn ordered(record: &RestRecord, now: f64) -> bool {
        !over(record, now)
            && record.role.as_deref() != Some("derived")
            && record.kind.as_deref() != Some("wall")
            && !record.rest.contains_key(crate::nodedrain::MAINTENANCE)
    }

    /// The field a rest for pace carries while its seat still answers the asks put to it (fleetd-planner autoswitch/pace.rs): it
    /// has no work, but its watch stays armed and nothing written to it goes to another seat. A pace rest over a pool that is
    /// walled, empty or at its hard reserve carries none: a whole rest.
    pub const ANSWERS_ONLY: &str = "answers_only";

    /// The field beside it on the rest of a seat with nothing left to do (crate::nothingleft): any message rings it, not asks alone.
    pub const ANY_WORD: &str = "any_word";

    /// Whether any message rings the seat at this rest ([`ANY_WORD`]): to all who write to it, it is there.
    pub fn any_word(record: &RestRecord) -> bool {
        answers_only(record) && record.rest.get(ANY_WORD).and_then(Value::as_bool) == Some(true)
    }

    /// Whether `record` is a rest whose seat answers asks only ([`ANSWERS_ONLY`]).
    pub fn answers_only(record: &RestRecord) -> bool {
        record.rest.get(ANSWERS_ONLY).and_then(Value::as_bool) == Some(true)
    }

    /// How the words for such a rest begin, and with nothing else: the one mark by which a reader of a rest's words tells it.
    const ANSWERS_HEAD: &str = "Answers only";

    /// What every page and command calls a rest whose seat answers asks only ("Answers only until T (past its pace)"), or None for
    /// a rest that holds the seat whole. The one place that names it.
    pub fn answers_words(record: &RestRecord) -> Option<String> {
        let until = record.until.map(|until| format!(" until {}", epoch_ts(until))).unwrap_or_default();
        let why = if any_word(record) { "nothing is left to do, and any message wakes it" } else { "past its pace" };
        answers_only(record).then(|| format!("{ANSWERS_HEAD}{until} ({why})"))
    }

    /// Whether `why`, a rest's words as [`phrase_named`] or a holder's "it is ..." says them, tells of a seat that answers asks.
    pub fn says_answers(why: &str) -> bool { why.strip_prefix("it is ").unwrap_or(why).starts_with(ANSWERS_HEAD) }

    /// Whether `why` is a standing rest's words ([`phrase_named`]).
    pub fn is_phrase(why: &str) -> bool { why.starts_with("RESTING (") || says_answers(why) }

    pub fn phrase(record: &RestRecord) -> String {
        phrase_named(record, &[])
    }

    /// [`phrase`] with the home's owner names ([`owner_names`]): "owner pause" is said only when the recorder is
    /// one of them; any other hand's rest names its setter instead.
    pub fn phrase_named(record: &RestRecord, owners: &[String]) -> String {
        if let Some(words) = answers_words(record) {
            return format!("{words}: \"{}\"; recorded by {}", clip(&record.because, PHRASE_BECAUSE_MAX), clip(&record.by, PHRASE_BY_MAX));
        }
        let until = record.until.map(|until| format!("; until {}", epoch_ts(until))).unwrap_or_default();
        format!(
            "RESTING ({} since {}: \"{}\"; recorded by {}{until})",
            kind_words_named(record, owners),
            epoch_ts(record.at),
            clip(&record.because, PHRASE_BECAUSE_MAX),
            clip(&record.by, PHRASE_BY_MAX),
        )
    }

    /// `pk.epoch_ts`: `%Y-%m-%dT%H:%M:%SZ`, UTC, whole seconds (shared with `lifecycle::epoch_ts`).
    pub fn epoch_ts(seconds: f64) -> String {
        crate::lifecycle::epoch_ts(seconds).unwrap_or_default()
    }

    pub fn down_of(record: &Map<String, Value>) -> Option<Value> {
        record.get("desired_down").filter(|down| down.is_object()).cloned()
    }

    pub fn describe_down(rec: &Value) -> String {
        let reason = if py_truthy(rec.get("reason")) { format!("reason: {}", py_str(rec.get("reason"))) } else { "no reason given".to_owned() };
        format!("desired-down by {} at {} ({reason})", py_str(rec.get("by")), py_str(rec.get("at")))
    }

    /// The record field `fleet seat stop` leaves: somebody meant this seat to be down. It goes when a process of the seat is
    /// recorded again ([`crate::wake::rebind`]), so a later death reads as one.
    pub const STOPPED: &str = "stopped";

    /// That stop as a state line says it, or None where nobody stopped the seat. A bare `true` names nobody.
    pub fn stop_words(record: &Map<String, Value>) -> Option<String> {
        match record.get(STOPPED)? {
            Value::Bool(true) => Some("stopped on purpose".to_owned()),
            mark @ Value::Object(_) => {
                let reason = if py_truthy(mark.get("reason")) { format!(" ({})", py_str(mark.get("reason"))) } else { String::new() };
                Some(format!("stopped on purpose by {} at {}{reason}", py_str(mark.get("by")), py_str(mark.get("at"))))
            }
            _ => None,
        }
    }

    /// The record's mark of a seat that is an expert woken for a goal: `{topic, sid, until}`.
    pub const EXPERT_MARK: &str = "expert";

    /// The end of `record`'s expert window ([`EXPERT_MARK`]) when it has passed: its words, else `None` while the
    /// window still stands.
    pub fn expert_ended(record: &Map<String, Value>, now: f64) -> Option<String> {
        let until = record.get(EXPERT_MARK)?.get("until")?.as_f64()?;
        (until <= now).then(|| crate::record::epoch_ts(until).unwrap_or_else(|| until.to_string()))
    }

    /// A SLEEPING EXPERT: its goal has ended ([`expert_ended`]) and its seat was stopped on purpose ([`stop_words`]).
    /// Such a seat takes no wake — no beacon is owed and no reach alarm is owed for it — and the one command that opens
    /// it again is `fleet expert ask <topic>`. `Some((topic, the end's words))`. A window still standing, a seat nobody
    /// stopped, or no expert mark at all reads `None`, so a seat that should be awake alarms exactly as it did.
    pub fn sleeping_expert(record: &Map<String, Value>, now: f64) -> Option<(String, String)> {
        let ended = expert_ended(record, now)?;
        stop_words(record)?;
        let topic = record.get(EXPERT_MARK)?.get("topic").and_then(Value::as_str).unwrap_or("").trim();
        Some((if topic.is_empty() { "UNKNOWN".to_owned() } else { topic.to_owned() }, ended))
    }

    /// The words the owner's hold is recorded with: the console's hold switch writes them, and `fleet seat rest SEAT
    /// --because "<these words>"` writes the same record, so the console and an agent share one hold.
    pub const HOLD_BECAUSE: &str = "held by owner from the console";
    /// The field `fleet seat close` writes on the rest it marks: the pane it closed, its host, and the session
    /// `fleet seat resume` comes back on. An unknown field to every other reader, it round-trips through an end.
    pub const CLOSED: &str = "closed";

    /// The field a close writes when it replaces a standing rest: that rest's whole record.
    pub const BEFORE: &str = "rest_before";

    /// The field a rest or a close written over NO recorded wall carries (item 209's read-after): its end was decided
    /// when it was written, so the standing-wall pass never dates it from its reason's words. An old record without
    /// the field keeps the words reading.
    pub const ENDED_AT_WRITE: &str = "ended_at_write";

    /// The owner's name on a rest he set, or on the one a close took over from him ([`BEFORE`]); None where no rest of his is under it.
    pub fn owner_of(record: &RestRecord, owners: &[String]) -> Option<String> {
        hands(record).into_iter().find(|name| is_owner_name(name, owners)).map(str::to_owned)
    }

    /// Who set the rest, then who set each one a close took over ([`BEFORE`]).
    pub fn hands(record: &RestRecord) -> Vec<&str> {
        let mut names = vec![record.by.as_str()];
        let mut before = record.rest.get(BEFORE);
        while let Some(name) = before.and_then(|b| b.get("by")).and_then(Value::as_str) {
            names.push(name);
            before = before.and_then(|b| b.get(BEFORE));
        }
        names
    }

    /// The owner's own pause that stands at `now` on `record`, or under it where a close took it over ([`BEFORE`]): the rest
    /// he set himself, from his console or his window. A wall rest ends with its wall and a drain's with the drain, whoever
    /// asked for it, so neither is one.
    pub fn owners_pause(record: &RestRecord, owners: &[String], now: f64) -> Option<RestRecord> {
        let mut link = record.clone();
        while !over(&link, now) {
            if is_owner_name(&link.by, owners) {
                let drains = [crate::nodedrain::MAINTENANCE, crate::fleetdrain::DRAIN_REST_FIELD].iter().any(|field| link.rest.contains_key(*field));
                return (!drains && !crate::duty::wall_rest(&link)).then_some(link);
            }
            let under = link.rest.get(BEFORE)?;
            // A link that holds less than a whole record still says whose it is.
            link = serde_json::from_value(under.clone()).unwrap_or_else(|_| RestRecord {
                by: under["by"].as_str().unwrap_or_default().to_owned(), at: under["at"].as_f64().unwrap_or_default(), ..RestRecord::default()
            });
        }
        None
    }

    pub fn undo_refusal(global_dir: &std::path::Path, seat: &str, standing: &RestRecord, by: &str, because: Option<&str>, now: f64) -> Option<String> {
        use crate::host::Settings;
        use fleetd_infra::ownerwords;
        let owners = owner_names(global_dir);
        let his = owners_pause(standing, &owners, now).filter(|_| !is_owner_name(by, &owners))?;
        let file = crate::duty::DutyHostSettings { global: global_dir, state_root: global_dir }.text(ownerwords::RECORD_KEY).ok();
        let record = ownerwords::record_path(global_dir, file.as_deref(), None);
        let why = ownerwords::later_word(&record, because.unwrap_or_default(), &owners, his.at, (by == seat).then_some(seat)).err()?;
        Some(format!("{seat} rests by {}'s own hand since {}, so {by} does not end or replace that rest and nothing was written: {why}. \
{} ends it in the console or in a window of their own. On their later word, the lead of its project, a holder of seats.manage, or {seat} itself when it was told, relays it: \
`fleet seat rest {seat} --end --because \"WORDS (record ID)\"`, ID being the id of their message in {}", his.by, epoch_ts(his.at), his.by, record.display()))
    }

    /// The reason a `fleet seat rest` records when its caller said none.
    pub const UNSAID: &str = "resting";

    /// Write `record` whole as `seat`'s rest record (rest.py `atomic_json(path(home, seat), ...)`).
    // writes: fleet's own
    fn write(global_dir: &std::path::Path, seat: &str, record: &RestRecord) -> Result<(), String> {
        let doc = serde_json::to_value(record).map_err(|err| format!("{seat}'s rest record did not encode ({err})"))?;
        super::write_atomic_json(&crate::lifecycle::rest_path(global_dir, seat), &doc)
    }

    pub fn mark(global_dir: &std::path::Path, seat: &str, because: &str, by: &str, role: &str, until: Option<f64>, now: f64) -> Result<RestRecord, String> {
        mark_with(global_dir, seat, because, by, role, until, now, serde_json::Map::new())
    }

    /// [`mark`] carrying `extra` fields beside the modeled ones (a close's [`CLOSED`]); a modeled key in `extra` is ignored.
    #[allow(clippy::too_many_arguments)]
    pub fn mark_with(global_dir: &std::path::Path, seat: &str, because: &str, by: &str, role: &str, until: Option<f64>, now: f64, extra: serde_json::Map<String, serde_json::Value>) -> Result<RestRecord, String> {
        if !super::safe_segment(seat) {
            return Err(format!("{} is not a seat name; nothing was written", py_repr(seat)));
        }
        match super::read::rest_record(global_dir, seat) {
            Reader::Unknown(why) => return Err(format!("{seat}'s rest record does not read ({why}); nothing was written. End it first: fleet seat rest {seat} --end")),
            // A write that carries the standing rest on whole (a close's [`BEFORE`]) undoes nothing of it.
            Reader::Read(standing) if extra.get(BEFORE) != serde_json::to_value(&standing).ok().as_ref() => {
                if let Some(why) = undo_refusal(global_dir, seat, &standing, by, Some(because), now) {
                    return Err(why);
                }
            }
            _ => {}
        }
        marked(global_dir, seat, because, by, role, until, now, extra)
    }

    /// The write of [`mark_with`], its caller having asked whose rest it writes over.
    #[allow(clippy::too_many_arguments)]
    fn marked(global_dir: &std::path::Path, seat: &str, because: &str, by: &str, role: &str, until: Option<f64>, now: f64, extra: serde_json::Map<String, serde_json::Value>) -> Result<RestRecord, String> {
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

    pub fn end(global_dir: &std::path::Path, seat: &str, by: &str, role: &str, because: Option<&str>, now: f64) -> Result<Option<RestRecord>, String> {
        if !super::safe_segment(seat) {
            return Err(format!("invalid seat name {seat:?}"));
        }
        let was = match super::read::rest_record(global_dir, seat) {
            Reader::Absent => return Ok(None),
            Reader::Read(r) if r.ended.is_some() => return Ok(None),
            Reader::Read(r) => match undo_refusal(global_dir, seat, &r, by, because, now) {
                Some(why) => return Err(why),
                None => r,
            },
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
        end_of(global_dir, seat, &was, by, role, because, now)?;
        Ok((!over(&was, now)).then_some(was))
    }

    /// The write of [`end`] over `was`, its caller having asked whose rest it ends.
    fn end_of(global_dir: &std::path::Path, seat: &str, was: &RestRecord, by: &str, role: &str, because: Option<&str>, now: f64) -> Result<(), String> {
        let ended = RestRecord {
            ended: Some(Ended {
                by: by.to_owned(),
                role: Some(role.to_owned()),
                at: now,
                because: because.filter(|words| !words.is_empty()).map(|words| clip(words, MARK_BECAUSE_MAX)),
            }),
            ..was.clone()
        };
        write(global_dir, seat, &ended)
    }

    /// Why a guarded write ([`mark_over`], [`end_over`]) wrote nothing: the record is no longer the one its caller read (a
    /// hand replaced or ended it meanwhile), or the read or write failed.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum Unwritten { Replaced(String), Failed(String) }

    /// `expected` still stands as its caller read it: the same writer, start and end, not ended.
    fn still(global_dir: &std::path::Path, seat: &str, expected: &RestRecord) -> Result<(), Unwritten> {
        match super::read::rest_record(global_dir, seat) {
            Reader::Read(r) if r.at == expected.at && r.by == expected.by && r.until == expected.until && r.ended.is_none() => Ok(()),
            Reader::Unknown(why) => Err(Unwritten::Failed(format!("{seat}'s rest record does not read ({why})"))),
            _ => Err(Unwritten::Replaced("a hand replaced or ended the rest".to_owned())),
        }
    }

    /// [`mark`] over the rest `expected` only, read again just before the write: a writer that looked elsewhere between its
    /// read and its write (the wall door reading a pool's meter) never writes over a rest a hand set meanwhile. Rest writers
    /// share no lock, so this narrows the window to the read and the rename. The wall door alone calls this and [`end_over`], on
    /// a rest it holds an entry for: a wall's rest, so [`undo_refusal`] is not asked.
    #[allow(clippy::too_many_arguments)]
    pub fn mark_over(global_dir: &std::path::Path, seat: &str, expected: &RestRecord, because: &str, by: &str, role: &str, until: Option<f64>, now: f64) -> Result<RestRecord, Unwritten> {
        still(global_dir, seat, expected)?;
        marked(global_dir, seat, because, by, role, until, now, serde_json::Map::new()).map_err(Unwritten::Failed)
    }

    /// The rest `expected` given an end, a date (`until`), words (`fields`) or both: its writer, its reason, its start and every
    /// other field stay, read again just before the write (as [`mark_over`]). No `until` keeps the date it has, if any.
    pub fn date_over(global_dir: &std::path::Path, seat: &str, expected: &RestRecord, until: Option<f64>, fields: BTreeMap<String, Value>) -> Result<RestRecord, Unwritten> {
        still(global_dir, seat, expected)?;
        let mut dated = RestRecord { until: until.or(expected.until), ..expected.clone() };
        dated.rest.extend(fields);
        write(global_dir, seat, &dated).map_err(Unwritten::Failed)?;
        Ok(dated)
    }

    /// [`end`] of the rest `expected` only, read again just before the write (as [`mark_over`]).
    pub fn end_over(global_dir: &std::path::Path, seat: &str, expected: &RestRecord, by: &str, role: &str, because: Option<&str>, now: f64) -> Result<(), Unwritten> {
        still(global_dir, seat, expected)?;
        end_of(global_dir, seat, expected, by, role, because, now).map_err(Unwritten::Failed)
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct AtRest { pub sentence: Option<String>, pub notes: Vec<String>, pub outcome: &'static str, pub not_ended: Option<String> }
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum TurnState { Idle(String), MidTurn }
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum FreezeStep { AlreadyHeld(String), Frozen, Refused(String) }

    fn not_ended(why: String, notes: Vec<String>, outcome: &'static str) -> AtRest {
        AtRest { sentence: Some(format!("turn NOT ended: {why}.")), notes, outcome, not_ended: Some(why) }
    }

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
                Ok(false) => return not_ended(format!("Escape was typed into it, but its turn had not ended after {quiet_s}s, so it may still be making requests"), vec![format!("{label}: {seat} is still mid-turn after {quiet_s}s")], "unproven"),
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


pub mod policy {
    use super::rest::{self, RestRecord};
    use super::Reader;

    /// THE REST-FILE COLLAPSE, at the resume door.
    ///
    /// ```text
    /// held, why = rest.read(verbs.home, seat)
    /// if why:
    ///     return None, None, "rest UNKNOWN: " + why      # REFUSE the resume
    /// if held and not rest.over(held):
    ///     return None, None, rest.phrase(held)           # refuse while resting
    /// ```
    pub fn resume_hold(rest: &Reader<RestRecord>, now: f64, owners: &[String]) -> ResumeHold {
        match rest {
            Reader::Unknown(why) => ResumeHold::Refused { why: format!("rest UNKNOWN: {why}"), unreadable: true },
            Reader::Absent => ResumeHold::Admitted,
            Reader::Read(record) if rest::over(record, now) || rest::any_word(record) => ResumeHold::Admitted,
            Reader::Read(record) => ResumeHold::Refused { why: rest::phrase_named(record, owners), unreadable: false },
        }
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum ResumeHold { Admitted, Refused { why: String, unreadable: bool } }

    /// THE RELAUNCH'S REST GATE.
    pub fn standing_rest(rest: &Reader<RestRecord>, seat: &str, now: f64, keep_rest: bool, owners: &[String]) -> Option<String> {
        match rest {
            Reader::Unknown(why) => Some(format!("the rest record for {seat} will not read ({why})")),
            Reader::Absent => None,
            Reader::Read(record) if rest::over(record, now) || rest::any_word(record) => None,
            Reader::Read(record) if keep_rest && record.role.as_deref() == Some("derived") && record.kind.is_none() => None,
            Reader::Read(record) => Some(format!(
                "{seat} is {}; `fleet seat rest {seat} --end` ends it{}",
                rest::phrase_named(record, owners),
                if keep_rest { " (--keep-rest passes only a derived rest, whose end relaunches the seat)" } else { "" }
            )),
        }
    }

    /// Why the seat's desired-down mark (`fleet seat down`) holds it from a start, or `None`.
    pub fn marked_down(record: &serde_json::Map<String, serde_json::Value>, seat: &str) -> Option<String> {
        rest::down_of(record).map(|down| format!("{seat} is {}; `fleet seat up {seat}` clears it", rest::describe_down(&down)))
    }

    pub fn at_rest(rest: &Reader<RestRecord>, now: f64) -> bool {
        matches!(rest, Reader::Read(record) if !rest::over(record, now))
    }

    /// Whether a rest keeps the seat from who writes to it: any that stands, but for one that any message ends.
    pub fn rests(rest: &Reader<RestRecord>, now: f64) -> bool {
        at_rest(rest, now) && !matches!(rest, Reader::Read(record) if rest::any_word(record))
    }
    impl ResumeHold { pub fn admits(&self) -> bool { matches!(self, ResumeHold::Admitted) } }

    /// THE BEACON CENSUS'S REST WORD.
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
    pub fn census_rest_word(rest: &Reader<RestRecord>, now: f64, owners: &[String]) -> (&'static str, String) {
        match rest {
            Reader::Unknown(_) => ("UNPROVEN", "rest record UNKNOWN".to_owned()),
            Reader::Absent => ("", String::new()),
            // Whoever writes to it must reach it, so its watch is judged as any seat's.
            Reader::Read(record) if rest::over(record, now) || rest::any_word(record) => ("", String::new()),
            Reader::Read(record) => ("RESTING", rest::phrase_named(record, owners)),
        }
    }

    /// THE REST-UNTIL-LIVE WRITE GATE, at the derived-rest consumer.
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

    /// THE STATE RULE'S REST FACTS.
    ///
    /// ```text
    /// rested, rest_error = rest.read(self.home, seat)
    /// live_rest = rested if rested is not None and not rest.over(rested, now) else None
    /// facts["paused"], det["paused"] = (UNKNOWN, rest_error) if rest_error else (bool(live_rest), ...)
    /// ```
    ///
    /// An unreadable rest keeps `paused` UNKNOWN (the classifier then answers Unknown for `paused`); an absent or over
    /// rest is `paused=False`. `false` and `unknown` never collapse into one [`crate::Fact`].
    pub fn rest_facts(rest: &Reader<RestRecord>, now: f64, owners: &[String]) -> (crate::Fact, Option<String>) {
        match rest {
            Reader::Unknown(why) => (crate::Fact::Unknown, Some(why.clone())),
            Reader::Absent => (crate::Fact::Bool(false), None),
            Reader::Read(record) if rest::over(record, now) => (crate::Fact::Bool(false), None),
            Reader::Read(record) => (crate::Fact::Bool(true), Some(rest::phrase_named(record, owners))),
        }
    }
}


pub mod beacon {
    pub const COVERED: &str = "covered";
    pub const WAKING: &str = "WAKING";
    pub const BUSY: &str = "BUSY";
    pub const DEAF: &str = "DEAF";
    pub const DEAF_IN_EFFECT: &str = "DEAF-IN-EFFECT";
    pub const VACANT: &str = "VACANT";
    pub const UNPROVEN: &str = "UNPROVEN";
    pub const MISROUTED: &str = "MISROUTED";

    pub fn unreachable(verdict: &str, live: bool) -> bool {
        matches!(verdict, DEAF | DEAF_IN_EFFECT | MISROUTED) || (verdict == UNPROVEN && !live)
    }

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
        pub expired_why: String,
        pub terminal_why: String,
    }

    pub fn named_row(oldest: Option<&str>) -> &str {
        oldest.filter(|row| !row.is_empty()).unwrap_or("a row addressed to it")
    }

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


pub mod rebootplan {
    use std::collections::{BTreeMap, BTreeSet};

    pub const PLAN_NAME: &str = "reboot-plan.json";
    pub const PLAN_V: i64 = 1;
    pub const RESUME: &str = "resume";
    pub const IDLE: &str = "idle";
    pub const DOWN: &str = "down";
    pub const CHOICES: [&str; 3] = [RESUME, IDLE, DOWN];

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

    pub fn is_rest_refusal(why: &str) -> bool { crate::wake::rest::is_phrase(why) }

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

    /// The rest reader's answer for a seat, as the boot pass's rest gate needs it (`None` may proceed, else the refusal
    /// line), built by [`super::policy::resume_hold`]. `owners` is [`super::rest::owner_names`] of the home the pass
    /// reads, so "owner pause" is said only of the owner's own hand.
    pub fn rest_gate(rest: &Reader<RestRecord>, now: f64, owners: &[String]) -> Option<String> {
        match super::policy::resume_hold(rest, now, owners) {
            super::policy::ResumeHold::Admitted => None,
            super::policy::ResumeHold::Refused { why, .. } => Some(why),
        }
    }

    pub const RESUME_TRIES_PER_BOOT: usize = 2;
    pub const UNDRAINED_PREFIX: &str = "undrained:";
    pub const OUTSIDE_PREFIX: &str = "it runs outside its fleet start";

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
        /// Whether `seat` has somewhere to start now; one that has not stays in line.
        fn has_place(&self, _seat: &str) -> bool { true }
    }

    pub fn argv_session(proc_root: &std::path::Path, pid: i32) -> Option<String> {
        #[cfg(target_os = "macos")]
        let raw = if proc_root == std::path::Path::new("/proc") {
            let pid_u32 = u32::try_from(pid).ok()?;
            fleetd_infra::proc::macos_procargs2(pid_u32).ok()?.cmdline_bytes()
        } else {
            super::read::read_regular(&proc_root.join(pid.to_string()).join("cmdline")).ok()??
        };
        #[cfg(not(target_os = "macos"))]
        let raw = super::read::read_regular(&proc_root.join(pid.to_string()).join("cmdline")).ok()??;
        let argv = super::waiters::argv_of(&raw)?;
        crate::duty::restorelaunch::vendor_session_of(argv.get(1..).unwrap_or_default()).session
    }

    /// The sessions a live vendor process holds open, read from its own fds: an older agy holds `presence/<id>.lock`, a current one holds its conversation store `conversations/<id>.db`; every other family by its recipe's `session_path` (grok holds `.grok/agent-host/session-leases/<id>.lock`, cursor its `chats/…/<id>/store.db`).
    pub fn live_sessions(proc_root: &std::path::Path, pid: i32) -> Option<Vec<String>> {
        static SHAPES: std::sync::OnceLock<Vec<fleetd_infra::regex::Regex>> = std::sync::OnceLock::new();
        let shapes = SHAPES.get_or_init(|| crate::recipe::FAMILIES.iter()
            .filter_map(|f| f.port.and_then(|p| p.session_path))
            .filter_map(|p| fleetd_infra::regex::python(p).ok()).collect());
        #[cfg(target_os = "macos")]
        let targets: Vec<String> = if proc_root == std::path::Path::new("/proc") {
            let pid_u32 = u32::try_from(pid).ok()?;
            fleetd_infra::proc::macos_vnode_fds(pid_u32)
                .ok()?
                .into_iter()
                .filter_map(|fd| fleetd_infra::proc::macos_fd_vnode_path(pid_u32, fd).ok())
                .collect()
        } else {
            let fds = std::fs::read_dir(proc_root.join(pid.to_string()).join("fd")).ok()?;
            fds.flatten()
                .filter_map(|e| std::fs::read_link(e.path()).ok())
                .filter_map(|p| p.to_str().map(str::to_owned))
                .collect()
        };
        #[cfg(not(target_os = "macos"))]
        let targets: Vec<String> = {
            let fds = std::fs::read_dir(proc_root.join(pid.to_string()).join("fd")).ok()?;
            fds.flatten()
                .filter_map(|e| std::fs::read_link(e.path()).ok())
                .filter_map(|p| p.to_str().map(str::to_owned))
                .collect()
        };
        let mut out: Vec<String> = Vec::new();
        for target in &targets {
            let agy = if let Some((_, tail)) = target.rsplit_once("/presence/") { tail.strip_suffix(".lock") }
                else { target.rsplit_once("/conversations/").and_then(|(_, tail)| tail.strip_suffix(".db")) };
            let id = agy.map(str::to_owned).or_else(|| shapes.iter().find_map(|rx| rx.captures(target).and_then(|c| c.get(1)).map(|m| m.as_str().to_owned())));
            if let Some(id) = id.filter(|s| !s.is_empty() && !s.contains('/')) {
                if !out.contains(&id) { out.push(id); }
            }
        }
        Some(out)
    }

    pub fn held_sessions(record: &serde_json::Map<String, serde_json::Value>, proc_root: &std::path::Path, pid: i32) -> Option<Vec<String>> {
        let open = live_sessions(proc_root, pid);
        if open.as_ref().is_some_and(|held| !held.is_empty()) || crate::recipe::program_row(record).is_none_or(|f| f.name != "devin") { return open; }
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
            if crate::census::ProcFs::link(&crate::census::RealProc { root: proc_root.to_path_buf() }, row.pid, "exe").ok()
                .and_then(|exe| std::path::Path::new(&exe).file_name().and_then(|n| n.to_str()).map(|n| n.trim_end_matches(crate::harnessver::DELETED).to_owned()))
                .is_some_and(|program| crate::census::SHELL_COMMS.contains(&program.as_str())) { continue; }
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

    /// At the first save of a manager's pass, under the same record lock as reserve_try. Keep the machine
    /// boot id for older readers. Old ledgers dated each try to the second; retain an ambiguous same-second try.
    pub(crate) fn begin_manager(record: &mut serde_json::Map<String, serde_json::Value>, boot: &str, ticks: u64, epoch: f64) {
        use serde_json::{json, Value};
        let tries = record.entry("tries").or_insert_with(|| json!({"boot":boot, "seats":{}}));
        if tries.get("boot").and_then(Value::as_str).is_some_and(|old| old != boot) {
            *tries = json!({"boot":boot, "seats":{}});
        }
        let prior = tries.get("manager_ticks").and_then(Value::as_u64);
        if prior.is_some_and(|old| old >= ticks) { return; }
        let Some(seats) = tries.get_mut("seats").and_then(Value::as_object_mut) else { return };
        if prior.is_some() { seats.clear(); } else {
            for entries in seats.values_mut().filter_map(Value::as_array_mut) {
                entries.retain(|e| e.get("at").and_then(Value::as_str).and_then(fleetd_infra::time::parse_ts_epoch)
                    .is_none_or(|at| at >= epoch.floor()));
            }
        }
        tries["manager_ticks"] = json!(ticks);
    }

    // writes: fleet's own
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
            return Reserve::Capped(format!("started {} time(s) this session (cap {cap} per boot): not started again until the service manager or computer restarts, or a hand", list.len()));
        }
        list.push(serde_json::json!({"at": rest::epoch_ts(now), "by": by}));
        seats.insert(seat.to_owned(), serde_json::Value::Array(list));
        record.insert("v".into(), serde_json::json!(1));
        if attempt_seats(&record, boot).is_some() {
            record["tries"]["seats"] = serde_json::Value::Object(seats);
        } else {
            record.insert("tries".into(), serde_json::json!({"boot": boot, "seats": seats}));
        }
        match super::write_atomic_json(&path, &serde_json::Value::Object(record)) {
            Ok(()) => Reserve::Reserved,
            Err(e) => Reserve::Unwritten(format!("this start could not be counted ({e})")),
        }
    }

    pub fn resolve_undrained_plan(global_dir: &std::path::Path, boot: &str, btime: Option<f64>, now: f64) -> Result<Option<Plan>, String> {
        resolve_undrained_plan_with_stamp(global_dir, boot, btime, now, true)
    }

    // writes: fleet's own
    fn resolve_undrained_plan_with_stamp(global_dir: &std::path::Path, boot: &str, btime: Option<f64>, now: f64, stamp: bool) -> Result<Option<Plan>, String> {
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
        if !stamp { return Ok(Some(plan)); }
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
        // Only an active, unheld boot pass stamps `reboot-plan.json` on disk; dry runs (`!apply`), held passes, and
        // non-boot hand/own-seat passes (`by == "hand"`) read without consuming the estate's reboot plan.
        let stamp = apply && !cfg.held && by != "hand";
        let plan = if cfg.has_drain_manifest { None } else {
            match resolve_undrained_plan_with_stamp(global_dir, boot, cfg.btime, cfg.now, stamp) {
                Ok(p) => p,
                Err(why) => return members.iter().map(|s| PassRow { seat: s.clone(), action: Action::Unknown, why: why.clone() }).collect(),
            }
        };
        let mut rows = Vec::with_capacity(members.len());
        for seat in members {
            let mut ev = hooks.eval_seat(seat);
            if ev.resume_refusal.is_none() {
                ev.resume_refusal = rest_gate(&super::read::rest_record(global_dir, seat), cfg.now, &rest::owner_names(global_dir));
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
        let (state, start) = super::relaunch::stat_info(proc_root, pid).ok()?;
        (!matches!(state.as_str(), "Z" | "X" | "x")).then_some(format!("proc:{start}"))
    }

    /// A record's recorded pid proven gone: no such process, a zombie, or one born at another time than the record says.
    pub fn pid_gone(proc_root: &Path, rec: &Map<String, Value>) -> Option<String> {
        let pid = rec.get("session_pid").and_then(Value::as_i64).filter(|p| *p > 0)?;
        let pid_i32 = i32::try_from(pid).ok()?;
        let gone = match super::relaunch::stat_info(proc_root, pid_i32) {
            Err(std::io::ErrorKind::NotFound) => true,
            Err(_) => return None,
            Ok((state, _)) if matches!(state.as_str(), "Z" | "X" | "x") => true,
            Ok((_, start)) => {
                let born = format!("proc:{start}");
                rec.get("session_pid_identity").and_then(Value::as_str).is_some_and(|want| want != born)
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
        let mut off = None;
        let written = register.update_map(seat, |cur| {
            off = expect.filter(|want| cur.get("session").and_then(Value::as_str) != Some(*want));
            if off.is_none() { cur.extend(fields.clone()); }
            off.is_none()
        }).map_err(|e| RebindOutcome::Refused(format!("{seat}: refused - {e}")))?;
        match off {
            Some(want) => Err(RebindOutcome::Refused(format!("{seat}: refused - its record moved off session {want} since the look"))),
            None if !written => Err(RebindOutcome::Refused(format!("{seat}: refused - its record stopped reading"))),
            None => Ok(()),
        }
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
        let Some(&new_handle) = (held.len() == 1).then(|| &held[0]) else { return RebindOutcome::Refused(format!("{seat}: no unique live pane{}", census.unproven(seat).map(|why| format!(" ({why})")).unwrap_or_default())); };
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

    /// THE RECORD FOLLOWS THE PROCESS, not only the start that made it.
    pub fn refresh_process(register: &Register, seat: &str, census: &Census, proc_root: &Path) -> Result<Refreshed, String> {
        let Some(record) = register.get_map(seat).map_err(|e| e.to_string())? else { return Ok(Refreshed::Unchanged) };
        refresh_process_with_record(register, seat, &record, census, proc_root)
    }

    /// [`refresh_process`] over an already-read seat record (e.g. from `SeatsDuty::records_and_names_shared`),
    /// avoiding redundant per-seat disk reads on steady-state `live_set` passes.
    pub(crate) fn refresh_process_with_record(
        register: &Register,
        seat: &str,
        record: &Map<String, Value>,
        census: &Census,
        proc_root: &Path,
    ) -> Result<Refreshed, String> {
        note_where_it_runs(register, seat, record, census, proc_root)?;
        let (fields, outcome) = match process_fields(record, seat, census, proc_root) {
            Ok(moved) => moved,
            Err(stands) => return Ok(stands),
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

    /// Stamp where `seat` really runs ([`crate::rehome::note_ran`]) from its one main process that names it, proven by its birth: a
    /// start fleet handed to a shell or a restored pane is proven here, never at its answer.
    fn note_where_it_runs(register: &Register, seat: &str, record: &Map<String, Value>, census: &Census, proc_root: &Path) -> Result<(), String> {
        let mut mains = census.rows.iter().filter(|r| !r.child && !r.headless && r.seat.as_deref() == Some(seat));
        let (Some(row), None) = (mains.next(), mains.next()) else { return Ok(()) };
        let (Some(home), identity) = (row.home.as_deref(), format!("proc:{}", row.starttime)) else { return Ok(()) };
        let at = crate::record::now_epoch();
        if !crate::rehome::note_ran(&mut record.clone(), home, row.pid, &identity, at) || proc_birth_identity(proc_root, row.pid).as_deref() != Some(identity.as_str()) { return Ok(()); }
        register.update_map(seat, |current| crate::rehome::note_ran(current, home, row.pid, &identity, at)).map(|_| ()).map_err(|e| e.to_string())
    }

    /// The session `seat`'s one live main process is in NOW, where it is not the one `record` names: the session
    /// [`refresh_process`] would write. A /clear or a fold's /resume switches a Claude Code process's session in place,
    /// its hook files the new one at once (`<state>/harness-sessions/<pid>.json`, the census's `session`), and the
    /// record followed only at the next live-set pass, so a relaunch asked between them resumed the conversation the
    /// seat had left. None when the record already names it, or no one live process proves one.
    pub fn moved_session(record: &Map<String, Value>, seat: &str, census: &Census, proc_root: &Path) -> Option<String> {
        match process_fields(record, seat, census, proc_root) {
            Ok((fields, Refreshed::Bound(_))) => fields.get("session").and_then(Value::as_str)
                .filter(|s| record.get("session").and_then(Value::as_str) != Some(*s)).map(str::to_owned),
            _ => None,
        }
    }

    /// What one [`refresh_process`] of `record` writes, and what it did; Err with the outcome when it writes nothing.
    fn process_fields(record: &Map<String, Value>, seat: &str, census: &Census, proc_root: &Path) -> Result<(Map<String, Value>, Refreshed), Refreshed> {
        let text = |k: &str| record.get(k).and_then(Value::as_str).filter(|s| !s.is_empty());
        let real = |p: &str| std::fs::canonicalize(p).unwrap_or_else(|_| p.into());
        let mains = |pick: &dyn Fn(&Row) -> bool| census.rows.iter().filter(|r| !r.child && !r.headless && pick(r)).collect::<Vec<_>>();
        let mut found = mains(&|r| r.seat.as_deref() == Some(seat));
        if found.is_empty() && census.rows.iter().any(|r| !r.child && !r.headless && r.seat.is_none()) {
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
                if proc_birth_identity(proc_root, row.pid).as_deref() != Some(identity.as_str()) { return Err(Refreshed::Unchanged); }
                let session = row.session.clone().or_else(|| (record.get("harness").and_then(Value::as_str) == Some(crate::recipe::VENDOR_CLI))
                    .then(|| boot::held_sessions(record, proc_root, row.pid)).flatten().filter(|held| held.len() == 1).and_then(|mut held| held.pop()));
                let same_session = session.is_none() || session.as_deref() == text("session");
                if alive && pid == Some(row.pid) && same_session { return Err(Refreshed::Unchanged); }
                fields.insert("session_pid".into(), Value::from(row.pid));
                fields.insert("session_pid_identity".into(), Value::String(identity));
                if let Some(s) = &session { fields.insert("session".into(), Value::String(s.clone())); }
                if record.contains_key(super::rest::STOPPED) { fields.insert(super::rest::STOPPED.into(), Value::Null); }
                Refreshed::Bound(row.pid)
            }
            [] if pid.is_some() && !alive && census.absence(seat).is_ok() => {
                fields.insert("session_pid".into(), Value::Null);
                fields.insert("session_pid_identity".into(), Value::Null);
                if pid_gone(proc_root, record).is_some() {
                    fields.insert(ENDED.into(), serde_json::json!({"pid": pid, "identity": ident, "seen": crate::record::now_epoch()}));
                }
                Refreshed::Cleared(pid.unwrap_or_default())
            }
            [] => return Err(Refreshed::Unchanged),
            many => return Err(Refreshed::Ambiguous(many.len())),
        };
        Ok((fields, outcome))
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

    pub(crate) fn harness_in_pane(census: &Census, proc_root: &Path, seat: &str, session: Option<&str>, handle: &str) -> Option<Proven> {
        let row = window(census, seat, session, |r| r.pane.as_deref() == Some(handle))?;
        let identity = proc_birth_identity(proc_root, row.pid)?;
        (identity == format!("proc:{}", row.starttime)).then(|| Proven { pid: row.pid, identity, session: row.session.clone() })
    }

    /// The window a lost relaunch had asked for ([`super::relaunch::Opening`]), once its process stands: its pane, and the process
    /// proven as every start proves its own.
    pub(crate) fn opened_window(census: &Census, proc_root: &Path, seat: &str, opening: &super::relaunch::Opening) -> Option<(String, Proven)> {
        let session = opening.session.as_deref();
        let handle = window(census, seat, session, |r| r.pane.is_some() && !opening.before.contains(&(r.pid, r.starttime)))?.pane.clone()?;
        harness_in_pane(census, proc_root, seat, session, &handle).map(|proven| (handle, proven))
    }

    /// A start's process, proven ([`harness_in_pane`]).
    #[derive(Debug, Clone, PartialEq)]
    pub(crate) struct Proven { pub pid: i32, pub identity: String, pub session: Option<String> }

    pub(crate) struct Launch<'a> { pub handle: &'a str, pub pane_key: Option<&'a str>, pub by: &'a str, pub asked_by: Option<&'a str>, pub session: Option<&'a str>, pub role: Option<&'a str>, pub started: Option<&'a crate::rehome::Started> }

    #[cfg(test)]
    pub(crate) fn record_start(register: &Register, seat: &str, prior: &Map<String, Value>, launch: &Launch<'_>, process: Option<Proven>) -> Result<Option<Proven>, String> {
        record_start_with_release(register, seat, prior, launch, process, None)
    }

    /// Same fenced launch publication as [`record_start`], additionally stamping `release_commit` when a valid live
    /// release SHA was resolved at launch time or clearing any stale `release_commit` when genuinely unread. It answers the
    /// process the record names now.
    pub(crate) fn record_start_with_release(
        register: &Register,
        seat: &str,
        prior: &Map<String, Value>,
        launch: &Launch<'_>,
        process: Option<Proven>,
        release_commit: Option<&str>,
    ) -> Result<Option<Proven>, String> {
        let handle = launch.handle;
        if handle.is_empty() { return Err(format!("{seat}: the host returned no handle")); }
        let release_commit = release_commit.map(str::trim).filter(|s| crate::record::is_release_commit(s));
        let (mut stands, mut competitor) = (process, None);
        let written = register.update_map(seat, |current| {
            // Two starts of one seat never run at once (`hold_start`), and each moves `started_at`; a launch by hand names its own
            // talk. A process moved alone is a look at the live set, whatever pane that look could prove, and it is this start's own.
            let moved = |k: &str| current.get(k) != prior.get(k);
            // A live-set rebind that already moved the record onto THIS start's pane is this start, not a competitor.
            let rebound_here = current.get("handle").and_then(Value::as_str) == Some(handle);
            let talk = current.get("session").and_then(Value::as_str).filter(|_| moved("session"));
            let looked = (stands.is_none() && (moved("session_pid") || moved("session_pid_identity"))).then(|| Some(Proven {
                pid: current.get("session_pid").and_then(Value::as_i64).and_then(|p| i32::try_from(p).ok())?,
                identity: current.get("session_pid_identity").and_then(Value::as_str)?.to_owned(),
                session: talk.map(str::to_owned),
            })).flatten();
            let another_talk = looked.is_some() && talk.is_some_and(|t| launch.session.is_some_and(|ours| ours != t));
            if (moved("handle") && !rebound_here) || moved("started_at") || another_talk {
                competitor = Some(["handle", "started_at", "session_pid", "session"].into_iter().filter(|k| moved(k)).map(|k| format!("{k} is {}", current.get(k).unwrap_or(&Value::Null))).collect::<Vec<_>>().join(", "));
                return false;
            }
            stands = stands.take().or(looked);
            let session = stands.as_ref().and_then(|p| p.session.clone()).or_else(|| launch.session.map(str::to_owned));
            current.extend(handle_fields(current, handle));
            if let Some(key) = launch.pane_key.filter(|k| !k.is_empty()) { current.insert(crate::record::PANE_KEY.into(), Value::from(key)); }
            let started = crate::record::now_epoch();
            current.insert("started_at".into(), Value::from(started));
            if let Some(stamp) = crate::record::epoch_ts(started) { current.insert("ts".into(), Value::from(stamp)); }
            current.insert("started_by".into(), Value::from(launch.by));
            if let Some(asked) = launch.asked_by.map(str::trim).filter(|n| !n.is_empty() && crate::record::valid_name(n) && !n.eq_ignore_ascii_case(seat)) {
                current.insert(crate::record::OPENED_BY.into(), Value::from(asked.to_owned()));
            }
            current.remove(super::rest::STOPPED);
            current.insert("session".into(), Value::from(session.clone()));
            if let Some(role) = launch.role.filter(|r| !r.is_empty()) {
                if current.get("role").and_then(Value::as_str).is_none_or(|r| r.trim().is_empty()) { current.insert("role".into(), Value::from(role)); }
            }
            current.insert("session_pid".into(), Value::from(stands.as_ref().map(|p| p.pid)));
            current.insert("session_pid_identity".into(), Value::from(stands.as_ref().map(|p| p.identity.clone())));
            match release_commit {
                Some(sha) => { current.insert(crate::record::RELEASE_COMMIT_FIELD.into(), Value::from(sha)); }
                None => { current.remove(crate::record::RELEASE_COMMIT_FIELD); }
            }
            current.remove("launched_home");
            if let (Some(p), Some(on)) = (&stands, launch.started) { on.note(current, p.pid, &p.identity, started); }
            true
        }).map_err(|e| format!("{seat}: {e}"))?;
        if written { Ok(stands) } else { Err(format!("{seat}: launch record changed or disappeared during start{}", competitor.map(|what| format!(" ({what})")).unwrap_or_default())) }
    }
}


pub mod panewake {
    use crate::host::keys::key_bytes;
    use std::collections::BTreeMap;

    pub const LEDGER_KEEP: usize = 500;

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

    /// How long a JAMMED turn's pane shows fleet's notice before one Escape ([`unjam`]).
    pub const UNJAM_NOTICE_S: f64 = 60.0;
    /// How long a jammed turn's end is re-read after fleet's one Escape.
    pub const UNJAM_SETTLE_S: f64 = 30.0;
    /// The ledger row an unjam keeps per wall key (`unjam/<key>`: noticed_at, escaped_at), so a restart neither notices nor
    /// presses twice; [`crate::wallturn::typed_near`] reads only `wall-turn/` rows.
    pub const UNJAM_LEAD: &str = "unjam/";

    /// [`crate::identity::Settings`] over this continue's [`crate::recipe::Settings`], the way [`crate::gather`]'s
    /// `IdentityLookup` reads its walk's settings: a key this recipe reader cannot answer reads absent.
    struct RecipeIdentity<'a>(&'a dyn crate::recipe::Settings);

    impl crate::identity::Settings for RecipeIdentity<'_> {
        fn read(&self, key: &str) -> crate::identity::SettingRead {
            match self.0.setting(key) {
                crate::recipe::Lookup::Value(value) => crate::identity::SettingRead::Value(value),
                _ => crate::identity::SettingRead::Absent,
            }
        }
    }

    /// `seats.wall_unjam_notice_s` 0 is the rollback: a jammed turn is `busy` as before.
    #[allow(clippy::too_many_arguments, clippy::type_complexity)]
    fn unjam(
        seat: &str, record: &serde_json::Map<String, serde_json::Value>, handle: &str, jam_why: &str,
        turn_state: &dyn Fn(&serde_json::Map<String, serde_json::Value>) -> Result<(String, String), String>,
        host: &dyn crate::host::PaneHost, settings: &dyn crate::recipe::Settings, global: Option<&std::path::Path>,
        ledger: &mut Ledger, key: &str,
        now: &mut dyn FnMut() -> f64, sleep: &mut dyn FnMut(f64),
    ) -> Option<ContinueOutcome> {
        let out = |status: &'static str, why: String| Some(ContinueOutcome { status, why });
        let jam = if jam_why.is_empty() { "its turn is jammed".to_owned() } else { jam_why.to_owned() };
        let notice_s = UNJAM_NOTICE_S;
        let word = match crate::recipe::dismiss_key(record, settings) {
            Ok(w) => w,
            Err(err) => return out("held", format!("its turn is jammed ({jam}) and its dismiss key did not read ({err})")),
        };
        if word.as_deref().and_then(key_bytes) != Some(b"\x1b".as_slice()) {
            return out("held", format!("its turn is jammed ({jam}), and no Escape dismiss key is measured for its CLI, so no key is pressed"));
        }
        let step_key = format!("{UNJAM_LEAD}{key}");
        let step = ledger.rows.get(&step_key).and_then(serde_json::Value::as_object).cloned();
        if step.as_ref().is_some_and(|s| s.contains_key("escaped_at")) {
            return out("stuck", format!("its turn stayed jammed after the one Escape fleet pressed ({jam})"));
        }
        let Some(screen) = host.tail(handle, 200).ok().filter(|t| !t.trim().is_empty()) else {
            return out("blind", format!("its turn is jammed ({jam}) and its pane screen does not read, so nothing was typed"));
        };
        let dialog = crate::recipe::program_row(record).and_then(|f| f.wall_dialog)
            .and_then(|d| fleetd_infra::regex::python(d).ok()).is_some_and(|re| re.is_match(&screen));
        let draft = host.draft(handle).unwrap_or_else(|| Err(crate::host::HostError::unreadable("the host reads no input box")));
        match crate::host::gate_send(&draft, None, None) {
            crate::host::Gate::Pass => {}
            crate::host::Gate::Refuse { why } if why.contains("holds text") => return out("held", format!("its turn is jammed and no key is pressed: {why}")),
            crate::host::Gate::Refuse { .. } if dialog => {}
            crate::host::Gate::Refuse { why } | crate::host::Gate::Person { why } => {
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
        let _ = host.title(handle, &crate::identity::pane_name(global, &serde_json::Value::Object(record.clone()), Some(&RecipeIdentity(settings))));
        if let Err(err) = &pressed {
            if err.code() == Some(crate::cliprompt::ASKING) {
                // Nothing was pressed into the CLI's own question, so the one Escape is still to come.
                ledger.rows.insert(step_key, serde_json::json!({"noticed_at": noticed}));
                return out("held", format!("its turn is jammed and no key is pressed: {err}"));
            }
        }
        if let Err(err) = pressed { return out("stuck", format!("the Escape into its jammed turn was refused ({err})")); }
        let deadline = now() + UNJAM_SETTLE_S;
        loop {
            if matches!(turn_state(record), Ok((t, _)) if crate::state::ENDED_TURNS.contains(&t.as_str())) { return None; }
            if now() >= deadline { return out("stuck", format!("its turn did not end within the settle after the one Escape fleet pressed ({jam})")); }
            sleep(0.2);
        }
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct ContinueOutcome { pub status: &'static str, pub why: String }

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
        global: Option<&std::path::Path>,
    ) -> ContinueOutcome {
        continue_pane_over(seat, record, fresh_record, pane_host, handle, live_pane, turn_state, holds, host, settings, ledger, line, key, now, sleep, None, global)
    }

    /// [`continue_pane`] for a CLI that puts a refused prompt back in its input box. `refused` is that prompt, read
    /// from the CLI's own store: it was sent once already, so when the box holds exactly it, whitespace aside, the
    /// continue is its Enter and `line` is not typed over it. Any other words in the box are a person's and hold.
    #[allow(clippy::too_many_arguments, clippy::type_complexity)]
    pub fn continue_pane_over(
        seat: &str, record: &serde_json::Map<String, serde_json::Value>,
        fresh_record: &dyn Fn() -> Option<serde_json::Map<String, serde_json::Value>>,
        pane_host: &str, handle: &str,
        live_pane: &dyn Fn(&serde_json::Map<String, serde_json::Value>) -> Option<(String, String)>,
        turn_state: &dyn Fn(&serde_json::Map<String, serde_json::Value>) -> Result<(String, String), String>,
        holds: Option<&dyn crate::host::Holds>, host: &dyn crate::host::PaneHost,
        settings: &dyn crate::recipe::Settings, ledger: &mut Ledger, line: &str, key: &str,
        now: &mut dyn FnMut() -> f64, sleep: &mut dyn FnMut(f64), refused: Option<&str>,
        global: Option<&std::path::Path>,
    ) -> ContinueOutcome {
        let out = |status: &'static str, why: String| ContinueOutcome { status, why };
        let bare = |text: &str| text.split_whitespace().collect::<String>();
        let refused = refused.map(bare).filter(|text| !text.is_empty());
        let resend = std::cell::Cell::new(false);
        let ended = |r: &serde_json::Map<String, serde_json::Value>| {
            matches!(turn_state(r), Ok((t, _)) if crate::state::ENDED_TURNS.contains(&t.as_str()))
        };
        if ledger.typed(key) { return out("already", "already typed".into()); }
        if let crate::host::Hold::Held { why, .. } = crate::host::hold_gate(holds, seat) { return out("held-seat", why); }
        match turn_state(record) {
            Ok((t, why)) if t == crate::state::TURN_MID => return out("running", if why.is_empty() { "its turn is running".into() } else { why }),
            Ok((t, why)) if t == crate::state::TURN_JAMMED => {
                if let Some(refused) = unjam(seat, record, handle, &why, turn_state, host, settings, global, ledger, key, now, sleep) { return refused; }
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
        // A host that reads the screen and not the composer (tmux, herdr) may be shown no box at all: that is not known, and
        // not known holds no ordinary line, or nobody wakes the seat. Text it does read still does.
        let must_prove = host.reads_composer();
        let draft_refusal = || match host.draft(handle) {
            Some(Ok((t, crate::host::DraftState::String))) if refused.as_ref().is_some_and(|r| *r == bare(&t)) => {
                resend.set(true);
                (None, false)
            }
            // The words of before are gone from the box: whoever took them out may be typing.
            _ if resend.get() => (Some(out("held", "its input box changed while it was read; nothing was typed".into())), false),
            Some(Ok((t, crate::host::DraftState::String))) if !t.trim().is_empty() => (Some(out("held", "its input box holds a draft; nothing was typed".into())), false),
            Some(Ok((_, crate::host::DraftState::Missing))) if probe_allowed => (None, true),
            Some(Ok((_, state))) if must_prove && !state.is_string() => (Some(out("held", format!("its input box is not proved empty ({state:?}); nothing was typed"))), false),
            Some(Err(err)) if must_prove => (Some(out("held", format!("its input box did not read ({err})"))), false),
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
        if let Some((fam, dialog_re)) = crate::recipe::program_row(record).and_then(|f| f.wall_dialog.map(|d| (f, d))) {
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
                    return out("held", format!("its {name} quota dialog is still visible and dismiss key names {detail}; input readiness is unknown"));
                };
                let word = word.unwrap();
                if !ended(&fresh) { return out("held", format!("its {name} turn is no longer ended")); }
                let key_str: String = bytes.iter().map(|&b| b as char).collect();
                if let (Some(refusal), _) = draft_refusal() { return refusal; }
                if let Err(refusal) = prove_pane() { return refusal; }
                if let Err(err) = host.send(handle, &key_str, false) {
                    return out("held", format!("the pane host refused its {word} ({err}); input readiness is unknown"));
                }
                const VENDOR_CLI_DISMISS_SETTLE_S: f64 = 3.0;
                let deadline = now() + VENDOR_CLI_DISMISS_SETTLE_S;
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
        if let Err(err) = host.send(handle, if resend.get() { "" } else { line }, true) {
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
    /// How long a member no read finds live is carried, counted from its `last_live` (one day).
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
        (now - at > bound).then(|| format!("{CARRIED_PAST} {stamp}, more than {} s ago, so it is not called awake", bound as i64))
    }

    #[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
    pub struct LiveSet {
        #[serde(default, skip_serializing_if = "Option::is_none")] pub boot_id: Option<String>,
        #[serde(default)] pub seats: std::collections::BTreeMap<String, serde_json::Value>,
        /// The members a look found dead and dropped, not live since; whether somebody stopped them their own records say.
        #[serde(default)] pub ended: std::collections::BTreeMap<String, serde_json::Value>,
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
    use super::{rest, safe_segment, Reader};
    use std::path::Path;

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
        rest::parse(&path.display().to_string(), read_regular_cached(&path, REST_RECORD_MAX), seat)
    }

    /// Size bound of a rest record read through the stat cache: past it the record is unreadable (fail-closed).
    const REST_RECORD_MAX: u64 = 4 << 20;

    /// [`read_regular`] through `fleetd_infra::filecache::read_bounded` (stat-keyed, racy-clean, symlink-refusing): the
    /// same answers (absent None, an unreadable or symlinked record Err), zero read bytes while the settled stamp holds.
    fn read_regular_cached(path: &Path, max: u64) -> Result<Option<Vec<u8>>, String> {
        match fleetd_infra::filecache::read_bounded(path, max) {
            Ok(bytes) => Ok(Some(bytes.to_vec())),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(format!("{} unreadable ({err})", path.display())),
        }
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

// writes: fleet's own
pub(crate) fn write_atomic_json(path: &std::path::Path, value: &serde_json::Value) -> Result<(), String> {
    if let Some(parent) = path.parent() { crate::home::create_private_dir(parent).map_err(|e| e.to_string())?; }
    let bytes = fleetd_infra::json::encode(value).map_err(|e| e.to_string())?;
    fleetd_infra::fs::replace_atomic(path, &bytes, fleetd_infra::fs::ReplaceOptions { mode: 0o600 }).map_err(|e| e.to_string())
}


pub mod relaunch {
    use super::{boot, rebind};
    use crate::census::Census;
    use crate::record::Register;
    use serde_json::{json, Map, Value};
    use std::collections::{BTreeMap, BTreeSet};
    use std::io::Write;
    use std::path::{Path, PathBuf};

    pub const PENDING: &str = ".relaunch.pending";
    const VALUED: [&str; 9] = ["--session", "--cwd", "--why", "--first-turn", "--expect-pid", "--node", "--node-session", "--node-cwd", "--small-copy-over"];
    const FLAGS: [&str; 10] = ["--now", "--no-drain", "--force", "--keep-rest", "--no-first-turn", "--dry-run", "--json", "--wait", "--node-local", "--fresh"];

    /// `fleet seat relaunch`'s words as (positionals, valued flags, bare flags).
    pub type Args<'a> = (Vec<&'a str>, BTreeMap<&'a str, &'a str>, BTreeSet<&'a str>);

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

    /// A process's state letter and its start time (`/proc/<pid>/stat` fields 3 and 22 on Linux;
    /// `PROC_PIDTBSDINFO` via `fleetd_infra::proc::process_state_and_starttime` on macOS when `proc_root == "/proc"`).
    pub(crate) fn stat_info(proc_root: &Path, pid: i32) -> Result<(String, u64), std::io::ErrorKind> {
        if proc_root == Path::new("/proc") {
            let pid_u32 = u32::try_from(pid).map_err(|_| std::io::ErrorKind::NotFound)?;
            return fleetd_infra::proc::process_state_and_starttime(pid_u32);
        }
        let raw = fleetd_infra::fs::read_regular(&proc_root.join(pid.to_string()).join("stat")).map_err(|e| e.kind())?;
        let tail = std::str::from_utf8(&raw).ok().and_then(|s| s.rsplit_once(')')).ok_or(std::io::ErrorKind::InvalidData)?.1;
        let mut parts = tail.split_whitespace();
        let state = parts.next().ok_or(std::io::ErrorKind::InvalidData)?.to_owned();
        let start = parts.nth(18).and_then(|s| s.parse::<u64>().ok()).ok_or(std::io::ErrorKind::InvalidData)?;
        Ok((state, start))
    }

    /// What the terminal of the session `leader` leads has in front (`tpgid`, field 8 of its stat; `e_tpgid` on macOS):
    /// the program's process name, and whether that is the leader itself. `Ok(None)` when the leader ended, `Err` when /proc does not say.
    pub(crate) fn in_front(proc_root: &Path, leader: i64) -> Result<Option<(String, bool)>, ()> {
        #[cfg(target_os = "macos")]
        if proc_root == Path::new("/proc") {
            let read = |pid: i64| -> Result<Option<fleetd_infra::proc::MacOsProcInfo>, ()> {
                let Ok(pid_u32) = u32::try_from(pid) else { return Ok(None); };
                fleetd_infra::proc::macos_bsdinfo(pid_u32).map_err(|_| ())
            };
            let Some(info) = read(leader)? else { return Ok(None) };
            let front = i64::from(info.tpgid);
            if front <= 0 || front == leader { return Ok(Some((info.comm, true))); }
            return read(front)?.map(|f| Some((f.comm, false))).ok_or(());
        }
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
            Ok((s, _)) if matches!(s.as_str(), "Z" | "X" | "x") => WriterState::Gone,
            Ok((_, actual)) if mark.born.is_some_and(|b| b != actual) => WriterState::Gone,
            Ok(_) => WriterState::Alive,
        }
    }

    // writes: fleet's own
    pub fn write_intent(records_dir: &Path, seat: &str, args: &[String], by: &str, now_mode: bool, resident: &ResidentMark) -> Result<PathBuf, String> {
        if !super::safe_segment(seat) {
            return Err(format!("invalid seat name {seat:?}"));
        }
        let hex = fleetd_infra::crypto::hex_encode(&fleetd_infra::crypto::random_bytes::<6>().unwrap_or([0; 6]));
        let path = records_dir.join(format!("{seat}.{hex}{PENDING}"));
        // One restart has one beginning and one asker: a start the waker fires for a typed queue carries the queue's, not its own.
        let typed = crate::relaunchqueue::read(records_dir, seat).and_then(|q| Some((crate::record::epoch_ts(q.get(crate::relaunchqueue::TYPED_AT)?.as_f64()?)?, q.get("by")?.as_str()?.to_owned())));
        let (at, by) = typed.unwrap_or_else(|| (now_ts(), by.to_owned()));
        let doc = json!({"seat": seat, "args": args, "by": by, "at": at, "how": if now_mode { "now" } else { "drain" }, "resident": {"pid": resident.pid, "born": resident.born}});
        super::write_atomic_json(&path, &doc).inspect_err(|why| append_log(records_dir, seat, &format!("relaunch intent not written ({why}); if this resident stops before it ends, nothing finishes it")))?;
        Ok(path)
    }

    /// HOW FAR A RELAUNCH IS, on its intent just before the pane host is asked for the new window. It carries what the
    /// end of the start still owes.
    #[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
    pub struct Opening {
        /// When the new window was asked for (epoch seconds).
        pub at: f64,
        /// The session the start names.
        pub session: Option<String>,
        /// The seat's processes before it, each with its birth: none of them is the new one.
        pub before: Vec<(i32, u64)>,
        /// The start was fed a transcript carried from the home the seat left (record `rehomed_from`).
        pub carried: bool,
        /// The first turn that is typed once the process stands.
        pub typed_turn: Option<String>,
        pub release_commit: Option<String>,
    }

    const OPENING: &str = "opening";
    /// How long the window of a lost [`Opening`] is looked for before the seat is started again: two looks of the seat waker.
    pub(crate) const OPENING_WAIT_S: f64 = 60.0;

    impl Opening {
        fn of(doc: &Map<String, Value>) -> Option<Self> { doc.get(OPENING).and_then(|v| serde_json::from_value(v.clone()).ok()) }
        /// Whether its window may still come up. A time ahead of the clock is no reason to wait.
        fn awaited(&self) -> bool { (0.0..OPENING_WAIT_S).contains(&(crate::record::now_epoch() - self.at)) }
    }

    // writes: fleet's own
    pub(crate) fn stamp_opening(intent: &Path, opening: &Opening) -> Result<(), String> {
        let mut doc = read_intent(intent).ok_or("the intent is gone")?;
        doc.insert(OPENING.into(), serde_json::to_value(opening).map_err(|e| e.to_string())?);
        super::write_atomic_json(intent, &Value::Object(doc))
    }

    /// The intents under `records_dir`, by name.
    pub(crate) fn intents(records_dir: &Path) -> Vec<String> {
        let Ok(it) = std::fs::read_dir(records_dir) else { return Vec::new() };
        let mut names: Vec<String> = it.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n.ends_with(PENDING)).collect();
        names.sort();
        names
    }

    /// One intent; None when it is gone, empty when it does not read as one.
    fn read_intent(path: &Path) -> Option<Map<String, Value>> {
        match fleetd_infra::fs::read_regular(path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Ok(b) => Some(serde_json::from_slice::<Value>(&b).ok().and_then(|v| v.as_object().cloned()).unwrap_or_default()),
            Err(_) => Some(Map::new()),
        }
    }

    fn intent_writer(doc: &Map<String, Value>) -> Option<ResidentMark> {
        let m = doc.get("resident").and_then(Value::as_object)?;
        let pid = m.get("pid").and_then(Value::as_i64).filter(|&p| p > 0 && p <= i32::MAX as i64)? as i32;
        let bv = m.get("born")?;
        Some(ResidentMark { pid, born: if bv.is_null() { None } else { Some(bv.as_u64()?) } })
    }

    /// Who asked the relaunch of `seat` that ANOTHER fleetd has under way, by its intent: that fleetd still runs (it drains
    /// beside this one), or it is gone and the window it asked for may still come up. `SeatsDuty::hold_relaunch` says it of
    /// this fleetd's own alone, so every start asks both.
    pub(crate) fn begun_elsewhere(records_dir: &Path, seat: &str, proc_root: &Path) -> Option<String> {
        let (lead, me) = (format!("{seat}."), current_resident(proc_root));
        intents(records_dir).into_iter().filter(|n| n.starts_with(&lead)).find_map(|name| {
            let doc = read_intent(&records_dir.join(name))?;
            let writer = intent_writer(&doc).filter(|w| *w != me && doc.get("seat").and_then(Value::as_str) == Some(seat))?;
            let text = |k: &str| doc.get(k).and_then(Value::as_str).unwrap_or("unknown").to_owned();
            let by = format!("{} at {}", text("by"), text("at"));
            if check_writer(proc_root, &writer) != WriterState::Gone { return Some(by); }
            Opening::of(&doc).filter(Opening::awaited).map(|_| format!("{by} (fleetd was replaced while its new window opened, which is looked for up to {OPENING_WAIT_S} s)"))
        })
    }

    /// When the relaunch of `seat` that `intents` names was asked for, and by whom: the start under way that queued no record.
    pub(crate) fn intent_of(records_dir: &Path, intents: &[String], seat: &str) -> Option<(f64, String)> {
        let lead = format!("{seat}.");
        intents.iter().filter(|n| n.starts_with(&lead)).find_map(|name| {
            let doc = read_intent(&records_dir.join(name)).filter(|d| d.get("seat").and_then(Value::as_str) == Some(seat))?;
            let at = fleetd_infra::time::parse_ts_epoch(doc.get("at").and_then(Value::as_str)?)?;
            Some((at, doc.get("by").and_then(Value::as_str).unwrap_or("unknown").to_owned()))
        })
    }

    /// The record field that keeps a restart past its start, until the new process answers (crate::duty `restart_fact`).
    pub(crate) const RESTARTED: &str = "restarted";

    /// The restart `intent` names, put on the record its start was just published to.
    pub(crate) fn note_restarted(register: &Register, records_dir: &Path, seat: &str, intent: &Path) {
        let Some(name) = intent.file_name().map(|n| n.to_string_lossy().into_owned()) else { return };
        let Some((since, by)) = intent_of(records_dir, &[name], seat) else { return };
        if let Err(why) = register.update_map(seat, |rec| {
            let started = rec.get("started_at").cloned().unwrap_or(Value::Null);
            rec.insert(RESTARTED.into(), json!({"since": since, "by": by, "started": started}));
            true
        }) {
            append_log(records_dir, seat, &format!("its record does not say that this start ends a restart ({why}); until its program is read it may read Unknown"));
        }
    }

    /// The restart whose start is the one `record` names -> when it was asked for, by whom, and when the start was.
    pub(crate) fn restarted_of(record: &Map<String, Value>) -> Option<(f64, String, f64)> {
        let m = record.get(RESTARTED)?;
        let started = m.get("started")?.as_f64().filter(|at| record.get("started_at").and_then(Value::as_f64) == Some(*at))?;
        Some((m.get("since")?.as_f64()?, m.get("by")?.as_str()?.to_owned(), started))
    }

    // writes: fleet's own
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
            let line = format!("{} {text}\n", now_ts());
            let _ = f.write_all(line.as_bytes());
        }
    }

    pub fn valid_relaunch_args(seat: &str, args: &[String]) -> bool {
        parse_args(args).is_ok_and(|(words, _, flags)| words.first() == Some(&seat) && words.len() <= if flags.contains("--now") { 2 } else { 1 })
    }

    /// [`process_gone`] as far as the census alone settles it. None: it names no process of the seat, and only
    /// [`session_holders`] can tell. That walk reads the open files of every process on the box, once for each seat
    /// asked, so a caller that goes over all seats asks here: 100 seats that do not run cost 15 s a look.
    pub fn process_named(seat: &str, record: &Map<String, Value>, census: &Census, proc_root: &Path) -> Option<ProcessGone> {
        if !census.complete() { return Some(ProcessGone::Unknown); }
        if census.rows.iter().any(|r| !r.child && !r.headless && r.seat.as_deref() == Some(seat)) || census.by_seat.get(seat).is_some_and(|p| !p.is_empty()) {
            return Some(ProcessGone::Live);
        }
        if census.unproven(seat).is_some() { return Some(ProcessGone::Unknown); }
        match boot::vendor_program(seat, record, census, proc_root).0 {
            crate::Fact::Word(w) if w == crate::state::RUNNING => Some(ProcessGone::Live),
            crate::Fact::Unknown => Some(ProcessGone::Unknown),
            _ => None,
        }
    }

    /// One snapshot of every open session transcript (non-read-only `.jsonl`) and vendor presence lock
    /// (`/presence/*.lock`) across the OS process table, collected in a single walk so multi-seat callers
    /// (such as `fleet fleet drain --dry-run`) never scan `/proc/*/fd/*` once per dead seat.
    #[derive(Debug, Default, Clone)]
    pub struct SessionHolders {
        open_locks: Vec<(i32, String)>,
        open_jsonl: Vec<(i32, String)>,
    }

    impl SessionHolders {
        /// Walk `proc_root` once; `None` when the OS process table could not be listed.
        pub fn walk(proc_root: &Path) -> Option<Self> {
            let mut out = Self::default();
            #[cfg(target_os = "macos")]
            if proc_root == Path::new("/proc") {
                let pids = fleetd_infra::proc::macos_list_pids_for_uid(fleetd_infra::peer::effective_uid()).ok()?;
                for pid in pids {
                    let Ok(pid_i32) = i32::try_from(pid) else { continue };
                    let Ok(fds) = fleetd_infra::proc::macos_vnode_fds(pid) else { continue };
                    for fd in fds {
                        let Ok((path, flags)) = fleetd_infra::proc::macos_fd_vnode_path_and_flags(pid, fd) else { continue };
                        if path.contains("/presence/") && path.ends_with(".lock") {
                            out.open_locks.push((pid_i32, path));
                        } else if path.ends_with(".jsonl") && (flags & 0x3) != 0 {
                            out.open_jsonl.push((pid_i32, path));
                        }
                    }
                }
                return Some(out);
            }
            let entries = std::fs::read_dir(proc_root).ok()?;
            for e in entries.flatten() {
                let Some(pid) = e.file_name().to_str().filter(|n| n.bytes().all(|b| b.is_ascii_digit())).and_then(|n| n.parse::<i32>().ok()) else { continue };
                let Ok(fds) = std::fs::read_dir(e.path().join("fd")) else { continue };
                for fd in fds.flatten() {
                    let Ok(t) = std::fs::read_link(fd.path()) else { continue };
                    let s = t.to_string_lossy();
                    if s.contains("/presence/") && s.ends_with(".lock") {
                        out.open_locks.push((pid, s.into_owned()));
                    } else if s.ends_with(".jsonl") && !opened_read_only(&e.path().join("fdinfo").join(fd.file_name())) {
                        out.open_jsonl.push((pid, s.into_owned()));
                    }
                }
            }
            Some(out)
        }

        /// The pids holding `record`'s session open, matching [`session_holders`] bit-for-bit without re-walking `/proc`.
        pub fn holders_of(&self, record: &Map<String, Value>) -> BTreeSet<i32> {
            let mut held = BTreeSet::new();
            let Some(sess) = record.get("session").and_then(Value::as_str).filter(|s| !s.is_empty()) else { return held };
            let (j, l) = (format!("{sess}.jsonl"), format!("/presence/{sess}.lock"));
            for (pid, path) in &self.open_locks {
                if path.ends_with(&l) { held.insert(*pid); }
            }
            for (pid, path) in &self.open_jsonl {
                if path.ends_with(&j) { held.insert(*pid); }
            }
            held
        }
    }

    pub fn process_gone(seat: &str, record: &Map<String, Value>, census: &Census, proc_root: &Path) -> ProcessGone {
        process_gone_with_holders(seat, record, census, proc_root, None)
    }

    /// [`process_gone`], reusing a pre-walked [`SessionHolders`] snapshot when provided so a whole-fleet pass
    /// never repeats `/proc/*/fd` scans per dead seat.
    pub fn process_gone_with_holders(
        seat: &str,
        record: &Map<String, Value>,
        census: &Census,
        proc_root: &Path,
        holders: Option<&Option<SessionHolders>>,
    ) -> ProcessGone {
        if let Some(named) = process_named(seat, record, census, proc_root) { return named; }
        let held = match holders {
            Some(pre) => pre.as_ref().map(|h| h.holders_of(record)),
            None => session_holders(record, proc_root),
        };
        match held {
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

    /// Why [`process_gone`] read UNKNOWN, in its own order: the census, then a seatless vendor process no proof attributes, then /proc.
    pub fn unknown_why(seat: &str, record: &Map<String, Value>, census: &Census, proc_root: &Path) -> String {
        if !census.complete() { return "its process census did not read complete".to_owned(); }
        if let Some(why) = census.unproven(seat) { return why; }
        if let (crate::Fact::Unknown, why) = boot::vendor_program(seat, record, census, proc_root) {
            return why.unwrap_or_else(|| "a process no seat names may be this seat".to_owned());
        }
        "/proc did not list the holders of its session".to_owned()
    }

    /// The pids holding the record's session open (its transcript `<session>.jsonl`, or a vendor CLI's
    /// `presence/<session>.lock`): empty when the record names no session, `None` when the OS process table did not list.
    pub fn session_holders(record: &Map<String, Value>, proc_root: &Path) -> Option<BTreeSet<i32>> {
        let mut held = BTreeSet::new();
        let Some(sess) = record.get("session").and_then(Value::as_str).filter(|s| !s.is_empty()) else { return Some(held); };
        let (j, l) = (format!("{sess}.jsonl"), format!("/presence/{sess}.lock"));
        #[cfg(target_os = "macos")]
        if proc_root == Path::new("/proc") {
            let pids = fleetd_infra::proc::macos_list_pids_for_uid(fleetd_infra::peer::effective_uid()).ok()?;
            for pid in pids {
                let Ok(fds) = fleetd_infra::proc::macos_vnode_fds(pid) else { continue };
                for fd in fds {
                    let Ok((path, flags)) = fleetd_infra::proc::macos_fd_vnode_path_and_flags(pid, fd) else { continue };
                    // XNU `fi_openflags`: O_ACCMODE == 0x3, O_RDONLY == 0 (skip read-only transcript readers, matching Linux).
                    let read_only = (flags & 0x3) == 0;
                    let holds = path.ends_with(&l) || (path.ends_with(&j) && !read_only);
                    if holds {
                        if let Ok(pid_i32) = i32::try_from(pid) { held.insert(pid_i32); }
                        break;
                    }
                }
            }
            return Some(held);
        }
        let entries = std::fs::read_dir(proc_root).ok()?;
        for e in entries.flatten() {
            let Some(pid) = e.file_name().to_str().filter(|n| n.bytes().all(|b| b.is_ascii_digit())).and_then(|n| n.parse::<i32>().ok()) else { continue };
            if let Ok(fds) = std::fs::read_dir(e.path().join("fd")) {
                for fd in fds.flatten() {
                    let Ok(t) = std::fs::read_link(fd.path()) else { continue };
                    let s = t.to_string_lossy();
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

    /// Finish or name each relaunch whose fleetd stopped before its end. One that had asked for the new window ([`Opening`])
    /// is not started again while that window may still come up: `adopt` finds it and puts it on the record (its line), and
    /// only one that did not show in time is relaunched.
    // writes: fleet's own
    pub fn replay_lost<C, A, F>(records_dir: &Path, register: &Register, proc_root: &Path, mut read_census: C, mut adopt: A, mut relaunch: F) -> Vec<String>
    where C: FnMut() -> Census, A: FnMut(&str, &Map<String, Value>, &Opening, &Census) -> Option<String>, F: FnMut(&str, &[String]) -> Result<String, String> {
        let mut said = Vec::new();
        for name in intents(records_dir) {
            let path = records_dir.join(&name);
            let Some(doc) = read_intent(&path) else { continue };
            let parsed_writer = intent_writer(&doc);
            if parsed_writer.as_ref().is_some_and(|m| check_writer(proc_root, m) != WriterState::Gone) { continue; }
            let seat = doc.get("seat").and_then(Value::as_str);
            let args: Option<Vec<String>> = doc.get("args").and_then(Value::as_array).and_then(|a| a.iter().map(|v| v.as_str().map(str::to_owned)).collect());
            let valid = parsed_writer.is_some() && seat.is_some_and(crate::record::valid_name) && seat.zip(args.as_ref()).is_some_and(|(s, a)| valid_relaunch_args(s, a));
            // A register that will not read proves nothing about the seat: the intent stays for another pass, never
            // read as "no record" and consumed.
            let record = match seat.filter(|_| valid).map(|s| register.get_map(s)) { Some(Err(_)) => continue, Some(Ok(rec)) => rec, None => None };
            let how = if doc.get("how").and_then(Value::as_str) == Some("now") { "--now" } else { "at its turn end" };
            let mut lost = format!("the resident that queued this relaunch ({how}, asked by {} at {}) stopped before it finished", doc.get("by").and_then(Value::as_str).unwrap_or("unknown"), doc.get("at").and_then(Value::as_str).unwrap_or("unknown"));
            let gone = match (seat, &record) {
                (Some(s), Some(rec)) if valid => {
                    let census = read_census();
                    if let Some(opening) = Opening::of(&doc) {
                        if let Some(line) = adopt(s, rec, &opening, &census) {
                            let _ = std::fs::remove_file(&path);
                            let line = format!("{lost}; {line}");
                            append_log(records_dir, s, &line);
                            said.push(format!("{s}: {line}"));
                            continue;
                        }
                        if opening.awaited() { continue; }
                        lost = format!("{lost}, and the new window it had asked for did not show within {OPENING_WAIT_S} s");
                    }
                    let g = process_gone(s, rec, &census, proc_root);
                    if g == ProcessGone::Unknown { continue; }
                    Some(g)
                }
                _ => None,
            };
            if matches!(std::fs::remove_file(&path), Err(e) if e.kind() == std::io::ErrorKind::NotFound) { continue; }
            if !valid { said.push(format!("{name}: an unreadable relaunch intent was removed")); continue; }
            let (seat, args) = (seat.unwrap(), args.unwrap());
            if gone != Some(ProcessGone::Gone) {
                let why = if record.is_none() { format!("{seat} has no record") } else { format!("{seat} still runs") };
                let line = format!("{lost}; {why}, so nothing more was done. Ask again if it is still wanted");
                append_log(records_dir, seat, &line);
                said.push(format!("{seat}: {line}"));
                continue;
            }
            append_log(records_dir, seat, &format!("{lost}, and {seat}'s process is gone: it is relaunched now"));
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| relaunch(seat, &args))).unwrap_or_else(|p| Err(p.downcast_ref::<&str>().map(|s| (*s).to_owned()).or_else(|| p.downcast_ref::<String>().cloned()).unwrap_or_else(|| "the relaunch panicked".to_owned()))) {
                Ok(_) => said.push(format!("{seat}: {lost}; relaunched again (rc 0)")),
                Err(why) => { append_log(records_dir, seat, &format!("the relaunch after the lost one was refused: {why}")); said.push(format!("{seat}: {lost}; relaunched again (rc 1)")); }
            }
        }
        said
    }

    /// The agy conversations process `pid` holds open ([`agy_presence`]); none where its open files do not read, for a caller
    /// that wants the proof of one. A door that ends the process asks [`agy_presence`] itself.
    pub fn agy_all_held_sessions(proc_root: &Path, pid: i32) -> BTreeSet<String> {
        agy_presence(proc_root, pid).unwrap_or_default().into_keys().collect()
    }

    /// {conversation: the agy homes} of the presence locks (`<home>/presence/<id>.lock`) process `pid` holds open. Err when its
    /// open files do not list or one of them does not read, which is never "it holds none"; a process or a file gone
    /// meanwhile holds nothing.
    pub fn agy_presence(proc_root: &Path, pid: i32) -> Result<BTreeMap<String, BTreeSet<PathBuf>>, String> {
        let mut held: BTreeMap<String, BTreeSet<PathBuf>> = BTreeMap::new();
        let unread = |e: std::io::Error| if crate::gather::gone(&e) { None } else { Some(format!("the open files of process {pid} did not read ({e})")) };
        let entries = match std::fs::read_dir(proc_root.join(pid.to_string()).join("fd")) {
            Ok(entries) => entries,
            Err(e) => return unread(e).map_or(Ok(held), Err),
        };
        for entry in entries {
            let target = match entry.and_then(|e| std::fs::read_link(e.path())) {
                Ok(target) => target,
                Err(e) => match unread(e) { Some(why) => return Err(why), None => continue },
            };
            let lock = target.to_str().and_then(|t| t.rsplit_once("/presence/")).and_then(|(home, name)| Some((home, name.strip_suffix(".lock")?)));
            if let Some((home, id)) = lock.filter(|(_, id)| !id.is_empty() && !id.contains('/')) {
                held.entry(id.to_owned()).or_default().insert(PathBuf::from(home));
            }
        }
        Ok(held)
    }

    pub fn prove_within<T>(window_s: f64, poll_s: f64, clock: &mut crate::host::BoxClock<'_>, mut probe: impl FnMut() -> Result<T, String>) -> Result<T, String> {
        let poll = if poll_s.is_finite() && poll_s > 0.0 { poll_s } else { 0.5 };
        let window = if window_s.is_finite() && window_s > 0.0 { window_s } else { 0.0 };
        let began = (clock.now)();
        loop {
            match probe() {
                Ok(proven) => return Ok(proven),
                Err(why) if (clock.now)() - began + poll > window => return Err(format!("{why} within {window}s (start confirm)")),
                Err(_) => (clock.sleep)(poll),
            }
        }
    }

    pub fn prove_vendor_fold(seat: &str, record: &Map<String, Value>, start: &crate::recipe::Start, new_handle: &str, census: &Census, panes: &[rebind::PaneInfo], proc_root: &Path) -> Result<(i32, String), String> {
        let pane_leader = panes.iter().find(|p| p.alive && p.handle == new_handle).and_then(|p| p.leader);
        let old_pid = record.get("session_pid").and_then(Value::as_i64).and_then(|p| i32::try_from(p).ok());
        let old_id = record.get("session_pid_identity").and_then(Value::as_str);
        let seat_home = record.get("config_home").and_then(Value::as_str);
        let agy_session = (crate::recipe::program_row(record).map(|f| f.name) == Some("agy")).then_some(start.session.as_deref()).flatten();
        for row in census.rows.iter().filter(|r| !r.child && !r.headless) {
            let in_pane = row.pane.as_deref() == Some(new_handle) || (pane_leader.is_some() && row.leader == pane_leader);
            let ours = row.seat.as_deref() == Some(seat) || (seat_home.is_some() && row.home.as_deref() == seat_home && !census.stranger(row.pid));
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
