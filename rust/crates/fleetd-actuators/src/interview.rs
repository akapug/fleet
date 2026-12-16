//! Duty 14 `fleet interview [--questions] [--redo]` (`task/13229`):
//! gen3 `fleetd/seats/ops.py:956` + `rust/crates/fleetd-bin/src/cli_interview.rs` + `fleetd/interview.py`.
//!
//! `cli.run` answers `--help`/`-h` with `USAGE` (rc 0), refuses unknown flags (rc 2), and for a valid
//! call returns an `exec` spec pointing at `<fleetd> interview --global <global> [args...]` so
//! interactive terminal I/O runs in the caller's terminal via `cliExec` without blocking the resident.
//!
//! [`cli`] is the `fleetd interview` subcommand that executes the know-your-user flow over
//! `<global>/know-your-user/profile.json` and `<global>/know-your-user/notes/`, matching the exact
//! schema `fleet whoami` (`fleetd-tasks/src/owner/posture.rs`) reads.

use crate::{atomic_write, ensure_dir_0700};
use fleetd_infra::argv::asks_help;
use fleetd_infra::duty::{Call, CliAnswer, Duty, Refusal, Writes, WORDS_OP};
use fleetd_infra::fs::read_no_follow;
use fleetd_infra::time::UtcTimestamp;
use serde_json::{json, Map, Value};
use std::fs;
use std::io::{self, BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};

/// Gen3 `fleetd/interview.py` `USAGE`.
pub const USAGE: &str = "usage: fleet interview [--questions] [--redo]";

const VERBS: [&str; 1] = ["interview"];
const FLAGS: [&str; 2] = ["--questions", "--redo"];
const SCHEMA_VERSION: i64 = 2;
const MAX_PROFILE_BYTES: u64 = 4 << 20;

struct Question {
    key: &'static str,
    question: &'static str,
    why: &'static str,
}

const QUESTIONS: [Question; 9] = [
    Question {
        key: "technical_level",
        question: "How technical are you? (non-technical / some-technical / technical / expert)",
        why: "Calibrates explanation depth — every agent pitches to this from session one.",
    },
    Question {
        key: "never_explain",
        question: "What should an agent NEVER stop to explain to you?",
        why: "Skipping what you already know is the fastest respect an agent can show.",
    },
    Question {
        key: "working_style",
        question: "How much autonomy should agents take, and when should they interrupt you?",
        why: "The autonomy/interrupt line is the biggest day-to-day feel difference.",
    },
    Question {
        key: "voice",
        question: "How do you like to be spoken to — brevity vs narrative, formal vs warm?",
        why: "Tone is remembered longer than content; get it right once, get it everywhere.",
    },
    Question {
        key: "corrections",
        question: "What do agents keep getting wrong about working with you?",
        why: "Standing corrections stop the same apology from happening twice.",
    },
    Question {
        key: "goals",
        question: "What are you building toward this quarter?",
        why: "Goals let an agent weigh what is worth your attention.",
    },
    Question {
        key: "warmth",
        question: "What makes an agent feel like a great teammate rather than a tool?",
        why: "The know-your-user leg IS the product — this answer defines it in your words.",
    },
    Question {
        key: "pet_peeves",
        question: "What are your pet peeves in agent behavior or output?",
        why: "Peeves are cheap to avoid and expensive to repeat.",
    },
    Question {
        key: "defaults",
        question: "Preferred defaults — naming, formatting, review style?",
        why: "Defaults answered once beat the same three questions in every session.",
    },
];

/// Duty 14 `fleet interview` handler.
pub struct Interview {
    global: PathBuf,
    #[cfg(test)]
    exe: Option<PathBuf>,
}

impl Interview {
    pub fn new(global: &Path) -> Self {
        Self {
            global: global.to_owned(),
            #[cfg(test)]
            exe: None,
        }
    }

    #[cfg(test)]
    fn with_exe(mut self, exe: PathBuf) -> Self {
        self.exe = Some(exe);
        self
    }

    fn resolve_exe(&self) -> Result<String, String> {
        #[cfg(test)]
        let path = match &self.exe {
            Some(p) => p.clone(),
            None => std::env::current_exe().map_err(|e| format!("current_exe unavailable: {e}"))?,
        };
        #[cfg(not(test))]
        let path = std::env::current_exe().map_err(|e| format!("current_exe unavailable: {e}"))?;
        let resolved = fs::canonicalize(&path).unwrap_or(path);
        resolved
            .into_os_string()
            .into_string()
            .map_err(|_| "fleetd executable path is not valid UTF-8".to_owned())
    }

    pub fn handle(&self, req_map: &Map<String, Value>, args: &[String]) -> Value {
        if asks_help(args) {
            return CliAnswer::out(0, vec![USAGE.to_owned()]).to_value();
        }
        if args.iter().any(|a| !FLAGS.contains(&a.as_str())) {
            return CliAnswer::refuse(2, USAGE.to_owned()).to_value();
        }
        let exe = match self.resolve_exe() {
            Ok(p) => p,
            Err(why) => return CliAnswer::refuse(1, format!("fleet interview: {why}")).to_value(),
        };
        let Some(global_str) = self.global.to_str() else {
            return CliAnswer::refuse(
                1,
                "fleet interview: global dir path is not valid UTF-8".to_owned(),
            )
            .to_value();
        };
        let cwd = req_map
            .get("cwd")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();

        let mut argv = Vec::with_capacity(4 + args.len());
        argv.push(exe);
        argv.push("interview".to_owned());
        argv.push("--global".to_owned());
        argv.push(global_str.to_owned());
        argv.extend(args.iter().cloned());

        json!({
            "lines": [],
            "notes": [],
            "rc": 0,
            "exec": {
                "argv": argv,
                "env": {},
                "cwd": cwd,
                "unset": [],
            }
        })
    }
}

impl Duty for Interview {
    fn number(&self) -> u8 {
        14
    }

    fn ops(&self) -> &[&'static str] {
        &[]
    }

    fn verbs(&self) -> &[&'static str] {
        &VERBS
    }

    fn writes(&self, op: &str) -> Option<Writes> {
        (op == WORDS_OP).then_some(|_| false)
    }

    fn call(&self, call: &Call<'_>) -> Result<Value, Refusal> {
        if call.caller.is_none() {
            return Err(Refusal::new("authentication_required"));
        }
        let words = call.words();
        if call.op != WORDS_OP || words.first().map(String::as_str) != Some("interview") {
            return Err(Refusal::new("unsupported_operation"));
        }
        Ok(self.handle(call.request, &words[1..]))
    }
}

/// Process entry point for `fleetd interview --global <dir> [--questions] [--redo]`.
pub fn cli(args: &[String]) -> i32 {
    if args.first().map(String::as_str) != Some("--global") || args.len() < 2 {
        eprintln!("fleet interview: run it as `fleet interview`; the front names the fleet home");
        return 2;
    }
    let global = Path::new(&args[1]);
    let rest = &args[2..];
    if rest.iter().any(|a| !FLAGS.contains(&a.as_str())) {
        eprintln!("{USAGE}");
        return 2;
    }
    let tty = io::stdin().is_terminal();
    let mut stdin = io::stdin().lock();
    let mut out = |line: &str| {
        let mut stdout = io::stdout().lock();
        let _ = writeln!(stdout, "{line}");
        let _ = stdout.flush();
    };
    let mut ask = |prompt: &str| -> Option<String> {
        {
            let mut stdout = io::stdout().lock();
            let _ = write!(stdout, "{prompt}");
            let _ = stdout.flush();
        }
        let mut buf = String::new();
        match stdin.read_line(&mut buf) {
            Ok(0) | Err(_) => None,
            Ok(_) => Some(buf.trim_end_matches(&['\r', '\n'][..]).to_owned()),
        }
    };
    match run_interview_flow(global, rest, tty, &mut out, &mut ask) {
        Ok(rc) => rc,
        Err(why) => {
            eprintln!("fleet interview: {why}");
            1
        }
    }
}

#[derive(Debug, Clone)]
struct Profile {
    technical_level: String,
    guidance: Vec<String>,
    interview_status: String,
    updated_at: String,
    source: String,
}

struct ProfileStore {
    store_dir: PathBuf,
}

impl ProfileStore {
    fn new(global: &Path) -> Self {
        Self {
            store_dir: global.join("know-your-user"),
        }
    }

    fn profile_path(&self) -> PathBuf {
        self.store_dir.join("profile.json")
    }

    fn notes_dir(&self) -> PathBuf {
        self.store_dir.join("notes")
    }

    fn read_raw(&self) -> Result<Map<String, Value>, String> {
        let path = self.profile_path();
        let bytes = match read_no_follow(&path, MAX_PROFILE_BYTES, false) {
            Ok((b, _)) => b,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Map::new()),
            Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
        };
        match serde_json::from_slice::<Value>(&bytes) {
            Ok(Value::Object(m)) => Ok(m),
            Ok(_) | Err(_) => Ok(Map::new()),
        }
    }

    fn load(&self) -> Result<Profile, String> {
        let doc = self.read_raw()?;
        let text = |k: &str| match doc.get(k) {
            Some(Value::String(s)) => s.trim().to_owned(),
            Some(Value::Number(n)) if n.as_f64() != Some(0.0) => n.to_string(),
            Some(Value::Bool(true)) => "True".to_owned(),
            _ => String::new(),
        };
        let guidance = match doc.get("guidance") {
            Some(Value::Array(items)) => items
                .iter()
                .filter_map(|v| match v {
                    Value::String(s) => Some(s.trim().to_owned()),
                    Value::Null | Value::Bool(false) => None,
                    other => Some(other.to_string()),
                })
                .filter(|s| !s.is_empty())
                .collect(),
            Some(Value::String(s)) if !s.trim().is_empty() => vec![s.trim().to_owned()],
            _ => Vec::new(),
        };
        let src = text("source");
        Ok(Profile {
            technical_level: text("technical_level"),
            guidance,
            interview_status: text("interview_status"),
            updated_at: text("updated_at"),
            source: if src.is_empty() { "fresh".to_owned() } else { src },
        })
    }

    fn save(&self, updates: Map<String, Value>) -> Result<(), String> {
        let mut raw = self.read_raw()?;
        let version = raw
            .get("schema_version")
            .and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(|s| s.parse().ok())))
            .unwrap_or(SCHEMA_VERSION);
        for (k, v) in updates {
            raw.insert(k, v);
        }
        raw.insert("schema_version".into(), json!(version.max(SCHEMA_VERSION)));
        raw.insert("updated_at".into(), Value::String(iso_now()));
        raw.entry("source".to_owned())
            .or_insert_with(|| Value::String("fresh".to_owned()));
        ensure_dir_0700(&self.store_dir)
            .map_err(|e| format!("cannot make {}: {e}", self.store_dir.display()))?;
        let mut bytes = serde_json::to_vec_pretty(&Value::Object(raw))
            .map_err(|e| format!("encode profile.json: {e}"))?;
        bytes.push(b'\n');
        atomic_write(&self.profile_path(), &bytes, true)
            .map_err(|e| format!("cannot write {}: {e}", self.profile_path().display()))
    }

    /// Writes a dated note compatible with `fleet whoami` (`fleetd-tasks/src/owner/posture.rs`),
    /// skipping when an identical active note already exists (gen3 `Unchanged`).
    fn add_note(&self, text: &str, topic: &str) -> Result<(), String> {
        let dir = self.notes_dir();
        if self.has_identical_active_note(text, topic) {
            return Ok(());
        }
        let ts = iso_now();
        let first_line = text.split('\n').next().unwrap_or("");
        let named = if topic.is_empty() {
            first_line.chars().take(40).collect::<String>()
        } else {
            topic.to_owned()
        };
        let stem = format!("note-{}-{}", slug(&ts), slug(&named));
        ensure_dir_0700(&dir).map_err(|e| format!("cannot make {}: {e}", dir.display()))?;
        let (mut path, mut n) = (dir.join(format!("{stem}.md")), 2u32);
        while path.exists() {
            path = dir.join(format!("{stem}-{n}.md"));
            n += 1;
        }
        let name = path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        let description: String = first_line
            .chars()
            .take(120)
            .collect::<String>()
            .replace('"', "'");
        let doc = format!(
            "---\nname: {name}\ndescription: \"{description}\"\nmetadata:\n  type: know-your-user\n  ts: {ts}\n  topic: {topic}\n  supersedes: \n---\n\n{text}\n"
        );
        atomic_write(&path, doc.as_bytes(), true)
            .map_err(|e| format!("cannot write {}: {e}", path.display()))
    }

    fn has_identical_active_note(&self, text: &str, topic: &str) -> bool {
        let dir = self.notes_dir();
        let Ok(entries) = fs::read_dir(&dir) else {
            return false;
        };
        let mut parsed: Vec<(String, String, String, String)> = Vec::new();
        for entry in entries.flatten() {
            let fname = entry.file_name().to_string_lossy().into_owned();
            if !fname.starts_with("note-") || !fname.ends_with(".md") {
                continue;
            }
            let Ok((bytes, _)) = read_no_follow(&dir.join(&fname), MAX_PROFILE_BYTES, false) else {
                continue;
            };
            let content = String::from_utf8_lossy(&bytes);
            let lines: Vec<&str> = content.lines().collect();
            let fences: Vec<usize> = lines
                .iter()
                .enumerate()
                .filter(|(_, l)| l.trim() == "---")
                .map(|(i, _)| i)
                .collect();
            let (head, body) = if fences.len() >= 2 && fences[0] == 0 {
                (&lines[1..fences[1]], lines[fences[1] + 1..].join("\n"))
            } else {
                (&[][..], lines.join("\n"))
            };
            let mut name = fname[..fname.len() - 3].to_owned();
            let mut note_topic = String::new();
            let mut supersedes = String::new();
            for line in head {
                if let Some((k, v)) = line.trim().split_once(':') {
                    let v = v.trim().trim_matches('"');
                    match k {
                        "name" if !v.is_empty() => name = v.to_owned(),
                        "topic" => note_topic = v.to_owned(),
                        "supersedes" => supersedes = v.trim_end_matches(".md").to_owned(),
                        _ => {}
                    }
                }
            }
            parsed.push((name, note_topic, supersedes, body.trim().to_owned()));
        }
        let gone: Vec<&str> = parsed
            .iter()
            .filter(|(_, _, sup, _)| !sup.is_empty())
            .map(|(_, _, sup, _)| sup.as_str())
            .collect();
        parsed.iter().any(|(name, t, sup, body)| {
            !gone.contains(&name.trim_end_matches(".md"))
                && body == text
                && t == topic
                && sup.is_empty()
        })
    }
}

fn iso_now() -> String {
    UtcTimestamp::now()
        .map(UtcTimestamp::format_utc_seconds)
        .unwrap_or_else(|| "1970-01-01T00:00:00Z".to_owned())
}

fn slug(s: &str) -> String {
    let mapped: String = s
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let trimmed: String = mapped
        .trim_matches('-')
        .to_ascii_lowercase()
        .chars()
        .take(60)
        .collect();
    if trimmed.is_empty() {
        "note".to_owned()
    } else {
        trimmed
    }
}

fn drafts(p: &Profile) -> Vec<(&'static str, String)> {
    let mut rows = Vec::new();
    if !p.technical_level.is_empty() {
        rows.push(("technical_level", p.technical_level.clone()));
    }
    for g in &p.guidance {
        rows.push(("guidance", g.clone()));
    }
    rows
}

fn plural(n: usize) -> &'static str {
    if n == 1 { "" } else { "s" }
}

fn print_questions(
    store: &ProfileStore,
    p: &Profile,
    out: &mut impl FnMut(&str),
) -> Result<i32, String> {
    out(&format!(
        "fleet interview — {} questions so your agents can actually know you",
        QUESTIONS.len()
    ));
    out("(answer any subset; every answer makes every future session warmer)\n");
    for (idx, q) in QUESTIONS.iter().enumerate() {
        out(&format!("{:2}. [{}] {}", idx + 1, q.key, q.question));
        out(&format!("      why: {}", q.why));
    }
    out("\nTo answer: run `fleet interview` in a terminal (interactive), or submit any");
    out("single answer as a dated note:  fleet whoami note \"<answer>\" --topic <key>");
    if p.interview_status.is_empty() {
        let mut updates = Map::new();
        updates.insert("interview_status".into(), Value::String("offered".to_owned()));
        store.save(updates)?;
    }
    Ok(0)
}

fn print_drafts(p: &Profile, out: &mut impl FnMut(&str)) -> i32 {
    let rows = drafts(p);
    out(&format!(
        "fleet interview — {} draft answer{} on file, awaiting owner confirmation.",
        rows.len(),
        plural(rows.len())
    ));
    out(&format!("(source: {})\n", p.source));
    for (idx, (key, val)) in rows.iter().enumerate() {
        out(&format!("{:2}. [{key}] {val}", idx + 1));
    }
    out("\nNot a tty — nothing was written; drafts stay drafts. Run `fleet interview`");
    out("in a terminal to keep/correct/drop each line — only the owner confirms.");
    0
}

fn confirm_one(
    i: usize,
    n: usize,
    key: &str,
    val: &str,
    out: &mut impl FnMut(&str),
    ask: &mut impl FnMut(&str) -> Option<String>,
) -> Option<Option<String>> {
    out(&format!("{i}/{n} [{key}] {val}"));
    let raw = ask("  y(keep) / e(dit) / d(rop) / corrected text > ")?;
    let a = raw.trim();
    match a.to_ascii_lowercase().as_str() {
        "" | "y" | "yes" | "k" | "keep" | "ok" => Some(Some(val.to_owned())),
        "d" | "drop" | "n" | "no" => Some(None),
        "e" | "edit" => {
            let rewritten = ask("  rewrite > ")?;
            let r = rewritten.trim();
            Some(Some(if r.is_empty() { val.to_owned() } else { r.to_owned() }))
        }
        _ => Some(Some(a.to_owned())),
    }
}

fn confirm_interview(
    store: &ProfileStore,
    p: &Profile,
    out: &mut impl FnMut(&str),
    ask: &mut impl FnMut(&str) -> Option<String>,
) -> Result<i32, String> {
    let mut rows = drafts(p);
    let mut kept: Vec<Option<String>> = rows.iter().map(|(_, v)| Some(v.clone())).collect();
    out(&format!(
        "fleet interview — {} draft answer{} already on file ({}).",
        rows.len(),
        plural(rows.len()),
        p.source
    ));
    out("Blank/y keeps a line, e rewrites, d drops, or type the correction directly.");
    out("ctrl-d keeps the rest as drafted.\n");
    let mut eof = false;
    for i in 0..rows.len() {
        match confirm_one(i + 1, rows.len(), rows[i].0, &rows[i].1, out, ask) {
            Some(choice) => {
                kept[i] = choice;
                out("");
            }
            None => {
                out("");
                eof = true;
                break;
            }
        }
    }
    if !eof {
        loop {
            match ask("add guidance (blank to finish) > ") {
                Some(line) => {
                    let a = line.trim();
                    if a.is_empty() {
                        break;
                    }
                    rows.push(("guidance", a.to_owned()));
                    kept.push(Some(a.to_owned()));
                }
                None => {
                    out("");
                    break;
                }
            }
        }
    }
    let mut level = String::new();
    let mut guidance = Vec::new();
    for ((key, _), val) in rows.iter().zip(kept.iter()) {
        if let Some(v) = val {
            if *key == "technical_level" {
                level = v.clone();
            } else {
                guidance.push(Value::String(v.clone()));
            }
        }
    }
    let date = iso_now();
    let day = date.get(..10).unwrap_or(&date);
    let mut updates = Map::new();
    updates.insert("technical_level".into(), Value::String(level));
    updates.insert("guidance".into(), Value::Array(guidance));
    updates.insert("interview_status".into(), Value::String("done".to_owned()));
    updates.insert("source".into(), Value::String(format!("owner-confirmed {day}")));
    store.save(updates)?;
    let confirmed = kept.iter().filter(|v| v.is_some()).count();
    out(&format!(
        "Thank you — {confirmed} line{} confirmed, {} dropped. `fleet whoami` shows what your",
        plural(confirmed),
        kept.len() - confirmed
    ));
    out("agents see, and `fleet whoami note` grows it any time.");
    Ok(0)
}

fn run_interactive(
    store: &ProfileStore,
    out: &mut impl FnMut(&str),
    ask: &mut impl FnMut(&str) -> Option<String>,
) -> Result<i32, String> {
    out(&format!(
        "fleet interview — {} quick questions. Blank answer skips; ctrl-d stops early.",
        QUESTIONS.len()
    ));
    out("This is the know-your-user leg: what you say here rides into every future session.\n");
    let mut captured = 0usize;
    let mut updates = Map::new();
    for q in &QUESTIONS {
        out(q.question);
        out(&format!("  ({})", q.why));
        let Some(raw) = ask("> ") else {
            out("");
            break;
        };
        out("");
        let a = raw.trim();
        if a.is_empty() {
            continue;
        }
        captured += 1;
        if q.key == "technical_level" {
            updates.insert("technical_level".into(), Value::String(a.to_owned()));
        } else {
            store.add_note(a, q.key)?;
        }
    }
    updates.insert("interview_status".into(), Value::String("done".to_owned()));
    store.save(updates)?;
    out(&format!(
        "Thank you — {captured} answer{} captured. Your agents know you now: `fleet whoami`",
        plural(captured)
    ));
    out("shows what they see, and `fleet whoami note` grows it any time.");
    Ok(0)
}

/// Core decision tree from gen3 `fleetd/interview.py` `interview()`.
pub fn run_interview_flow(
    global: &Path,
    args: &[String],
    tty: bool,
    out: &mut impl FnMut(&str),
    ask: &mut impl FnMut(&str) -> Option<String>,
) -> Result<i32, String> {
    let store = ProfileStore::new(global);
    let p = store.load()?;
    let has_redo = args.iter().any(|a| a == "--redo");
    let has_questions = args.iter().any(|a| a == "--questions");
    if p.interview_status == "done" && !has_redo && !has_questions {
        let when = if p.updated_at.is_empty() { "?" } else { &p.updated_at };
        out(&format!("fleet interview: already done (updated {when}) — you're known."));
        out("  `fleet whoami` shows the profile; `fleet interview --redo` revisits it.");
        return Ok(0);
    }
    if has_questions {
        return print_questions(&store, &p, out);
    }
    if !drafts(&p).is_empty() {
        return if tty {
            confirm_interview(&store, &p, out, ask)
        } else {
            Ok(print_drafts(&p, out))
        };
    }
    if !tty {
        return print_questions(&store, &p, out);
    }
    run_interactive(&store, out, ask)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn scratch(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "fleet-interview-{label}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn words(s: &str) -> Vec<String> {
        s.split_whitespace().map(String::from).collect()
    }

    #[test]
    fn help_bad_args_and_exec_spec_match_gen3() {
        let duty = Interview::new(Path::new("/tmp/g")).with_exe(PathBuf::from("/usr/local/bin/fleetd"));
        let mut req = Map::new();
        req.insert("cwd".into(), json!("/work"));

        for args in ["--help", "-h", "--questions -h"] {
            let d = duty.handle(&req, &words(args));
            assert_eq!(d["rc"], json!(0));
            assert_eq!(d["lines"], json!([USAGE]));
            assert!(d.get("exec").is_none());
        }
        for args in ["--bogus", "extra"] {
            let d = duty.handle(&req, &words(args));
            assert_eq!(d["rc"], json!(2));
            assert_eq!(d["notes"], json!([USAGE]));
            assert!(d.get("exec").is_none());
        }
        let d = duty.handle(&req, &words("--questions --redo"));
        assert_eq!(d["rc"], json!(0));
        assert_eq!(d["exec"]["cwd"], json!("/work"));
        assert_eq!(d["exec"]["env"], json!({}));
        assert_eq!(d["exec"]["unset"], json!([]));
        assert_eq!(
            d["exec"]["argv"],
            json!(["/usr/local/bin/fleetd", "interview", "--global", "/tmp/g", "--questions", "--redo"])
        );
    }

    #[test]
    fn interactive_interview_writes_profile_and_deduped_notes() {
        let dir = scratch("interactive");
        let mut lines = Vec::new();
        let mut answers: VecDeque<Option<String>> = VecDeque::from([
            Some("expert".into()),
            Some("git basics".into()),
            None, // ctrl-d stops early
        ]);
        let rc = run_interview_flow(
            &dir,
            &[],
            true,
            &mut |l| lines.push(l.to_owned()),
            &mut |_| answers.pop_front().flatten(),
        )
        .unwrap();
        assert_eq!(rc, 0);
        assert!(lines.iter().any(|l| l.contains("2 answers captured")));

        let profile: Value = serde_json::from_str(
            &fs::read_to_string(dir.join("know-your-user/profile.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(profile["technical_level"], json!("expert"));
        assert_eq!(profile["interview_status"], json!("done"));
        assert_eq!(profile["schema_version"], json!(2));

        let notes_dir = dir.join("know-your-user/notes");
        let note_files: Vec<_> = fs::read_dir(&notes_dir).unwrap().flatten().collect();
        assert_eq!(note_files.len(), 1);
        let note_body = fs::read_to_string(note_files[0].path()).unwrap();
        assert!(note_body.contains("topic: never_explain") && note_body.contains("git basics"));

        // Redoing with identical note text does not duplicate the note.
        let store = ProfileStore::new(&dir);
        store.add_note("git basics", "never_explain").unwrap();
        assert_eq!(fs::read_dir(&notes_dir).unwrap().flatten().count(), 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn interactive_confirm_keeps_edits_drops_and_adds_guidance() {
        let dir = scratch("confirm");
        let kyu = dir.join("know-your-user");
        fs::create_dir_all(&kyu).unwrap();
        fs::write(
            kyu.join("profile.json"),
            json!({
                "technical_level": "technical",
                "guidance": ["keep me", "drop me", "edit me"],
                "source": "imported",
                "extra_key": "preserved",
                "schema_version": 3
            })
            .to_string(),
        )
        .unwrap();

        let mut lines = Vec::new();
        let mut answers: VecDeque<Option<String>> = VecDeque::from([
            Some("expert".into()),      // replace technical_level
            Some("".into()),            // keep "keep me"
            Some("d".into()),           // drop "drop me"
            Some("e".into()),           // edit "edit me"
            Some("edited!".into()),     // rewrite
            Some("added line".into()),  // add guidance
            Some("".into()),            // finish
        ]);
        let rc = run_interview_flow(
            &dir,
            &[],
            true,
            &mut |l| lines.push(l.to_owned()),
            &mut |_| answers.pop_front().flatten(),
        )
        .unwrap();
        assert_eq!(rc, 0);
        assert!(lines.iter().any(|l| l.contains("4 lines confirmed, 1 dropped")));

        let saved: Value = serde_json::from_str(&fs::read_to_string(kyu.join("profile.json")).unwrap()).unwrap();
        assert_eq!(saved["technical_level"], json!("expert"));
        assert_eq!(saved["guidance"], json!(["keep me", "edited!", "added line"]));
        assert_eq!(saved["interview_status"], json!("done"));
        assert_eq!(saved["extra_key"], json!("preserved"));
        assert_eq!(saved["schema_version"], json!(3));
        assert!(saved["source"].as_str().unwrap().starts_with("owner-confirmed "));
        let _ = fs::remove_dir_all(&dir);
    }
}
