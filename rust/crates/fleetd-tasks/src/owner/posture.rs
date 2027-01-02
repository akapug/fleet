
use super::{repr, Halt};
use crate::clock;
use crate::record::{self, Record, Row};
use crate::settings::Settings;
use crate::text::strerror;
use crate::verbs::{said, Say};
use fleetd_chat::owneraway;
use fleetd_infra::plural::plural;
use crate::Tasks;
use serde_json::{Map, Value};
use std::fs;
use std::io::{self, Read};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};

pub(crate) const AWAY_USAGE: &str = concat!(
    "usage: fleet away [off|status]   (or: fleet back)\n",
    "Notes that the owner is gone, for the rows that wait for his return. off ends it, status only reads it.\n",
    "example: fleet away",
);
pub(crate) const BACK_USAGE: &str = concat!(
    "usage: fleet back\n",
    "Ends away and prints the report of that time: what landed and what is open.\n",
    "example: fleet back",
);
pub(crate) const WHOAMI_USAGE: &str =
    "usage: fleet whoami\n       fleet whoami note <text...> [--topic T] [--supersedes <note-name>]";
const NOTE_USAGE: &str =
    "usage: fleet whoami note <text...> [--topic T] [--supersedes <note-name>]";
/// One posture verb: `verb` is `fleet away`, `fleet back` or `fleet whoami`, already past its help and flag gates.
pub(crate) fn command(t: &Tasks, verb: &str, args: &[String], seat: Option<&str>) -> Say {
    let st = match Settings::load(t.root()) {
        Ok(st) => st,
        Err(why) => {
            return Say::default().fail(1, &format!("cannot read the posture settings: {why}"))
        }
    };
    let p = Posture {
        root: t.root(),
        chat: t.chat_dir(),
        st: &st,
    };
    let mut say = Say::default();
    match verb {
        "fleet away" => say.code = p.away(&mut say, args, seat, t),
        "fleet back" => {
            if args.is_empty() {
                say.code = p.away(&mut say, &["off".to_owned()], seat, t);
            } else {
                say = say.fail(2, BACK_USAGE);
            }
        }
        _ => match p.whoami(&mut say, args) {
            Ok(code) => say.code = code,
            Err(Halt::Same(line)) => {
                say = Say::default();
                say.out(&line);
            }
            Err(Halt::No(why)) => say = say.fail(1, &why),
        },
    }
    say
}

struct Posture<'a> {
    root: &'a Path,
    /// The one chat store the console and every prompt read the flag from; `<root>/chat` is another folder on a live hub.
    chat: PathBuf,
    st: &'a Settings,
}

impl Posture<'_> {
    fn marker(&self) -> PathBuf {
        owneraway::path(&self.chat)
    }

    fn away(&self, say: &mut Say, args: &[String], seat: Option<&str>, t: &Tasks) -> i32 {
        if args.len() > 1
            || args
                .first()
                .is_some_and(|a| !["off", "back", "--off", "status"].contains(&a.as_str()))
        {
            say.err(AWAY_USAGE);
            return 2;
        }
        if args.first().is_some_and(|a| a == "status") {
            say.out(&self.status_line());
            return 0;
        }
        if !args.is_empty() {
            let since = fs::metadata(self.marker()).ok().map(|m| mtime(&m));
            let lifted = match owneraway::lift(&self.chat) {
                Ok(lifted) => lifted,
                Err(why) => {
                    say.err(&why);
                    return 1;
                }
            };
            if lifted {
                say.out("welcome back — away flag cleared");
                if let Some(since) = since {
                    for line in self.morning(t, since) {
                        say.out(&line);
                    }
                }
            } else {
                say.out(&said("fleet back", "back (no away flag was set)"));
            }
            return 0;
        }
        match self.declare(seat) {
            Err(why) => {
                say.err(&why);
                1
            }
            Ok(Some(standing)) => {
                say.out(&said(
                    "fleet away",
                    &format!("away ({})", standing.unwrap_or_else(|| "declared".into())),
                ));
                0
            }
            Ok(None) => {
                say.out("noted: gone. Rows that wait for your return wake when you write again.");
                say.out("say `fleet back` when you return");
                0
            }
        }
    }

    fn declare(&self, seat: Option<&str>) -> Result<Option<Option<String>>, String> {
        let (who, prov) = match seat {
            Some(name) => (name, "key"),
            None => ("an unnamed process", "underived"),
        };
        Ok(match owneraway::declare(&self.chat, who, prov)? {
            owneraway::Declared::Published => None,
            owneraway::Declared::Standing(standing) => Some(standing),
        })
    }

    fn owner_rail(&self, door: &str) -> bool {
        owneraway::is_owner_rail(door, &self.st.prompt_door_prefix)
    }

    fn prompt_seat<'d>(&self, door: &'d str) -> Option<&'d str> {
        let prefix = self.st.prompt_door_prefix.as_str();
        door.strip_prefix(prefix)
            .filter(|s| !prefix.is_empty() && !s.is_empty())
    }

    fn status_line(&self) -> String {
        match owneraway::read(&self.chat) {
            owneraway::Flag::Away { by, via, since } => {
                let ts = since.map(clock::iso);
                let where_ = match via.as_deref() {
                    Some(via) if self.owner_rail(via) => match self.prompt_seat(via) {
                        Some(seat) => format!("owner prompt in {seat}"),
                        None => format!("from the {via} console"),
                    },
                    via => format!("at the command line ({})", via.unwrap_or("no provenance")),
                };
                format!(
                    "away:   AWAY since {}, set by {} {where_}",
                    ts.as_deref().unwrap_or("an unknown time"),
                    by.as_deref().unwrap_or("an unnamed process")
                )
            }
            owneraway::Flag::Present => {
                let store = fleetd_chat::store::resolve_chat_store(self.root, Some((&self.chat, self.root)));
                let read = fleetd_chat::whereheis::read(&store, fleetd_infra::time::UtcTimestamp::now().map_or(0.0, |t| t.as_unix_f64()) as i64);
                format!("away:   not marked away; where: {} ({})", read.place.word(), read.why)
            }
            owneraway::Flag::Unknown(why) => {
                format!("away:   UNKNOWN ({why}); this is not the same as present")
            }
        }
    }

    fn morning(&self, t: &Tasks, since: f64) -> Vec<String> {
        report_lines(t, self.st, since)
            .unwrap_or_else(|why| vec![format!("goals and tasks: UNKNOWN — {why}")])
    }

    fn whoami(&self, say: &mut Say, args: &[String]) -> Result<i32, Halt> {
        if args.first().is_some_and(|a| a == "note") {
            let mut rest = args[1..].to_vec();
            let topic = take_flag(&mut rest, "--topic");
            let supersedes = take_flag(&mut rest, "--supersedes");
            let text = rest.join(" ").trim().to_owned();
            if text.is_empty() {
                say.err(NOTE_USAGE);
                return Ok(2);
            }
            let name = self.add_note(&text, &topic, &supersedes)?;
            let tail = if supersedes.is_empty() {
                String::new()
            } else {
                format!(" — supersedes {}", bare(&supersedes))
            };
            say.out(&format!("fleet whoami: noted ({name}){tail}"));
            return Ok(0);
        }
        if let Some(sub) = args.first() {
            say.err(&format!(
                "fleet whoami: unknown subverb '{sub}' (whoami [note <text...>])"
            ));
            return Ok(2);
        }
        let p = self.profile();
        let notes = self.notes();
        if p.technical_level.is_empty() && p.guidance.is_empty() && notes.is_empty() {
            say.out(
                "fleet whoami: the know-your-user leg is empty — your agents don't know you yet.",
            );
            say.out(
                "  Run `fleet whoami note <text...>` and every future session starts warmer.",
            );
            return Ok(0);
        }
        say.out("fleet whoami — what your agents know about you\n");
        if !p.technical_level.is_empty() {
            say.out(&format!("  technical level: {}", p.technical_level));
        }
        say.out(&format!(
            "  interview: {}   source: {}   updated: {}",
            or_dash(&p.interview_status, "not offered"),
            p.source,
            or_dash(&p.updated_at, "-")
        ));
        for (items, head) in [
            (&p.guidance, "standing guidance"),
            (&p.longtail_guidance, "for seats you rarely talk to"),
        ] {
            if !items.is_empty() {
                say.out(&format!("\n  {head}:"));
                for g in items {
                    say.out(&format!("    - {g}"));
                }
            }
        }
        if !notes.is_empty() {
            say.out("\n  active notes (newest first):");
            for e in &notes {
                let ts = if e.ts.is_empty() { "?" } else { e.ts.as_str() };
                let first = if e.body.is_empty() {
                    e.description.clone()
                } else {
                    e.body.split('\n').next().unwrap_or("").to_owned()
                };
                say.out(&format!(
                    "    [{}] {} — {first}",
                    ts.chars().take(10).collect::<String>(),
                    or_dash(&e.topic, "general")
                ));
            }
        }
        Ok(0)
    }

    fn store(&self) -> PathBuf {
        self.root.join(&self.st.whoami_dir)
    }

    fn notes_dir(&self) -> PathBuf {
        self.store().join("notes")
    }

    fn profile(&self) -> Profile {
        let doc: Map<String, Value> = fleetd_infra::fs::read_no_follow(&self.store().join("profile.json"), 4 << 20, false)
            .ok()
            .and_then(|(b, _)| fleetd_infra::json::decode::<Value>(&b).ok())
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();
        let text = |k: &str| match doc.get(k) {
            Some(v) if super::truthy(Some(v)) => super::py(Some(v)).trim().to_owned(),
            _ => String::new(),
        };
        let norm = |k: &str| -> Vec<String> {
            match doc.get(k) {
                Some(Value::Array(items)) => items
                    .iter()
                    .map(|x| super::py(Some(x)).trim().to_owned())
                    .filter(|x| !x.is_empty())
                    .collect(),
                Some(v) if super::truthy(Some(v)) && !super::py(Some(v)).trim().is_empty() => {
                    vec![super::py(Some(v)).trim().to_owned()]
                }
                _ => Vec::new(),
            }
        };
        let source = text("source");
        Profile {
            technical_level: text("technical_level"),
            guidance: norm("guidance"),
            longtail_guidance: norm("longtail_guidance"),
            interview_status: text("interview_status"),
            updated_at: text("updated_at"),
            source: if source.is_empty() {
                "fresh".into()
            } else {
                source
            },
        }
    }

    fn add_note(&self, text: &str, topic: &str, supersedes: &str) -> Result<String, Halt> {
        if let Some(same) = self
            .notes()
            .into_iter()
            .find(|e| e.body == text && e.topic == topic && e.supersedes == bare(supersedes))
        {
            return Err(super::same(
                "fleet whoami note",
                &format!("noted as {}, word for word", same.name),
            ));
        }
        let ts = clock::iso(clock::now());
        let first_line = text.split('\n').next().unwrap_or("");
        let named = if topic.is_empty() {
            first_line.chars().take(40).collect::<String>()
        } else {
            topic.to_owned()
        };
        let stem = format!("note-{}-{}", slug(&ts), slug(&named));
        let dir = self.notes_dir();
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .map_err(|e| format!("cannot make {}: {}", dir.display(), oserror(&e, &dir)))?;
        let (mut path, mut n) = (dir.join(format!("{stem}.md")), 2);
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
            "---\nname: {name}\ndescription: \"{description}\"\nmetadata:\n  type: know-your-user\n  ts: {ts}\n  topic: {topic}\n  supersedes: {}\n---\n\n{text}\n",
            bare(supersedes)
        );
        fleetd_infra::fs::replace_atomic(
            &path,
            doc.as_bytes(),
            fleetd_infra::fs::ReplaceOptions { mode: 0o600 },
        )
        .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
        Ok(name)
    }

    fn notes(&self) -> Vec<Note> {
        let Ok(listing) = fs::read_dir(self.notes_dir()) else {
            return Vec::new();
        };
        let mut files: Vec<String> = listing
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|f| f.starts_with("note-") && f.ends_with(".md"))
            .collect();
        files.sort();
        let mut out = Vec::new();
        const MAX_NOTE_BYTES: u64 = 4 << 20;
        for f in files {
            let path = self.notes_dir().join(&f);
            let Ok(file) = open_unfollowed(&path) else {
                continue;
            };
            let Ok(meta) = file.metadata() else {
                continue;
            };
            if meta.len() > MAX_NOTE_BYTES {
                continue;
            }
            let mut bytes = Vec::new();
            if file.take(MAX_NOTE_BYTES + 1).read_to_end(&mut bytes).is_err() || bytes.len() as u64 > MAX_NOTE_BYTES {
                continue;
            }
            let text = String::from_utf8_lossy(&bytes);
            let lines: Vec<&str> = text.lines().collect();
            let fences: Vec<usize> = lines
                .iter()
                .enumerate()
                .filter(|(_, l)| l.trim() == "---")
                .map(|(i, _)| i)
                .collect();
            let framed = fences.len() >= 2 && fences[0] == 0;
            let head = if framed {
                &lines[1..fences[1]]
            } else {
                &[][..]
            };
            let body = if framed {
                lines[fences[1] + 1..].join("\n")
            } else {
                lines.join("\n")
            };
            let mut e = Note {
                name: f[..f.len() - 3].to_owned(),
                description: String::new(),
                ts: String::new(),
                topic: String::new(),
                supersedes: String::new(),
                body: body.trim().to_owned(),
                mtime_ns: meta.mtime() as i128 * 1_000_000_000 + meta.mtime_nsec() as i128,
            };
            for line in head {
                let Some((key, value)) = line.trim().split_once(':') else {
                    continue;
                };
                let value = value.trim().trim_matches('"');
                if value.is_empty() {
                    continue;
                }
                match key {
                    "name" => e.name = value.to_owned(),
                    "description" => e.description = value.to_owned(),
                    "ts" => e.ts = value.to_owned(),
                    "topic" => e.topic = value.to_owned(),
                    "supersedes" => e.supersedes = value.to_owned(),
                    _ => {}
                }
            }
            out.push(e);
        }
        out.sort_by(|a, b| (&b.ts, b.mtime_ns).cmp(&(&a.ts, a.mtime_ns)));
        let gone: Vec<String> = out
            .iter()
            .filter(|e| !e.supersedes.is_empty())
            .map(|e| bare(&e.supersedes))
            .collect();
        out.into_iter()
            .filter(|e| !gone.contains(&bare(&e.name)))
            .collect()
    }
}

struct Profile {
    technical_level: String,
    guidance: Vec<String>,
    longtail_guidance: Vec<String>,
    interview_status: String,
    updated_at: String,
    source: String,
}

struct Note {
    name: String,
    description: String,
    ts: String,
    topic: String,
    supersedes: String,
    body: String,
    mtime_ns: i128,
}

pub(crate) fn report_lines(t: &Tasks, st: &Settings, since: f64) -> Result<Vec<String>, String> {
    let until = clock::now();
    t.with_record(|r| {
        r.refresh()?;
        report(r, st, since, until)
    })
}

fn report(r: &Record, st: &Settings, since: f64, until: f64) -> Result<Vec<String>, String> {
    let mut counts: std::collections::BTreeMap<String, usize> = Default::default();
    let mut lines = Vec::new();
    for rec in r.items(true) {
        let id = record::s(rec, "id");
        let seen = r.history_between(id, since, until)?;
        let state = record::s(rec, "state");
        if seen.is_empty() && record::closed(rec) {
            continue;
        }
        *counts.entry(state.to_owned()).or_default() += 1;
        if seen.is_empty() && !["late", "orphaned"].contains(&state) {
            continue;
        }
        let full_row;
        let rec = if record::closed(rec) && r.is_cold(id) {
            full_row = r.full(id)?;
            full_row.as_ref().unwrap_or(rec)
        } else {
            rec
        };
        let mut bits = vec![state.to_owned()];
        let rounds: Vec<&Value> = seen
            .iter()
            .filter_map(|h| h.get("round"))
            .filter(|v| super::truthy(Some(v)))
            .collect();
        if let Some(last) = rounds.last() {
            let passed = rounds
                .iter()
                .filter(|r| super::truthy(r.get("pass")))
                .count();
            let said = match last.get("metric") {
                None | Some(Value::Null) => "no number".to_owned(),
                Some(m) => format!(
                    "{} vs {}",
                    pct_g(m.as_f64().unwrap_or(0.0)),
                    super::py(last.get("bar"))
                ),
            };
            bits.push(format!(
                "{} round{}, {passed} pass, last {said}",
                rounds.len(),
                plural(rounds.len())
            ));
        }
        let hhmm = |h: &Row| {
            let stamp = clock::iso(record::f(h, "at").unwrap_or(0.0));
            format!("{}Z", stamp.get(11..16).unwrap_or(&stamp))
        };
        if let Some(page) = seen
            .iter()
            .find(|h| ["late", "orphaned"].contains(&record::s(h, "ev")))
        {
            bits.push(format!("late {}", hhmm(page)));
        }
        if let Some(push) = seen.iter().find(|h| record::s(h, "ev") == "paged") {
            bits.push(format!("paged {}", hhmm(push)));
        }
        if super::truthy(rec.get("slowed")) && seen.iter().any(|h| record::s(h, "ev") == "slowed") {
            bits.push(format!(
                "slowed: {}",
                super::py(rec.get("slowed"))
                    .chars()
                    .take(120)
                    .collect::<String>()
            ));
        }
        if record::closed(rec) && super::truthy(rec.get("closed")) {
            let why = rec.get("closed").and_then(|c| c.get("why"));
            bits.push(super::py(why).chars().take(120).collect());
        }
        lines.push(format!(
            "  {id} {} — {}",
            crate::verbs::label(rec)
                .chars()
                .take(80)
                .collect::<String>(),
            bits.join("; ")
        ));
    }
    let said: Vec<String> = counts.iter().map(|(s, n)| format!("{n} {s}")).collect();
    let since_stamp = clock::iso(since);
    let head = format!(
        "goals and tasks since {}Z: {}",
        since_stamp.get(11..16).unwrap_or(&since_stamp),
        if said.is_empty() {
            "nothing open or moved".to_owned()
        } else {
            said.join(", ")
        }
    );
    let more = lines.len().saturating_sub(st.report_items);
    lines.truncate(st.report_items);
    let mut out = vec![head];
    out.extend(lines);
    if more > 0 {
        out.push(format!("  … and {more} more: `fab goal list --all`"));
    }
    Ok(out)
}

/// Python's `%g`: six significant digits, trailing zeros dropped, exponent form outside 1e-4 to 1e6.
pub(crate) fn pct_g(x: f64) -> String {
    if x == 0.0 || !x.is_finite() {
        return if x.is_nan() {
            "nan".into()
        } else if x.is_infinite() {
            if x > 0.0 {
                "inf".into()
            } else {
                "-inf".into()
            }
        } else {
            "0".into()
        };
    }
    let sci = format!("{:.5e}", x);
    let (mant, exp) = sci.split_once('e').unwrap_or((&sci, "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    let trim = |s: String| {
        if s.contains('.') {
            s.trim_end_matches('0').trim_end_matches('.').to_owned()
        } else {
            s
        }
    };
    if (-4..6).contains(&exp) {
        trim(format!("{:.*}", (5 - exp).max(0) as usize, x))
    } else {
        format!(
            "{}e{}{:02}",
            trim(mant.to_owned()),
            if exp < 0 { '-' } else { '+' },
            exp.abs()
        )
    }
}

fn open_unfollowed(path: &Path) -> io::Result<fs::File> {
    let file = fleetd_infra::fs::open_no_follow(path, fs::OpenOptions::new().read(true), true)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a regular file"));
    }
    Ok(file)
}

fn take_flag(args: &mut Vec<String>, flag: &str) -> String {
    let Some(i) = args.iter().position(|a| a == flag) else {
        return String::new();
    };
    let value = args.get(i + 1).cloned().unwrap_or_default();
    args.drain(i..(i + 2).min(args.len()));
    value
}

fn bare(name: &str) -> String {
    let n = name.trim();
    let n = n.rsplit('/').next().unwrap_or(n);
    n.strip_suffix(".md").unwrap_or(n).to_owned()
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
    let out: String = mapped
        .trim_matches('-')
        .to_lowercase()
        .chars()
        .take(60)
        .collect();
    if out.is_empty() {
        "default".into()
    } else {
        out
    }
}

fn or_dash<'a>(s: &'a str, dash: &'a str) -> &'a str {
    if s.is_empty() {
        dash
    } else {
        s
    }
}

fn mtime(meta: &fs::Metadata) -> f64 {
    meta.mtime() as f64 + meta.mtime_nsec() as f64 / 1e9
}

/// An OS error as Python's OSError prints it: `[Errno N] reason: 'path'`.
fn oserror(e: &io::Error, path: &Path) -> String {
    match e.raw_os_error() {
        Some(n) => format!(
            "[Errno {n}] {}: {}",
            strerror(e),
            repr(&path.display().to_string())
        ),
        None => e.to_string(),
    }
}

#[cfg(test)]
mod panic_audit_tests {
    use super::*;

    #[test]
    fn report_out_of_range_epochs_do_not_panic() {
        let dir = std::env::temp_dir().join(format!("g5-posture-iso-oob-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let row = serde_json::json!({
            "id": "goal/1",
            "kind": "goal",
            "state": "late",
            "ev": "late",
            "at": 1e15,
            "by": "seat-a",
            "title": "t",
        });
        std::fs::write(dir.join("follow.jsonl"), format!("{row}\n")).unwrap();
        let st = Settings::from_values(&Map::new()).unwrap();
        let rec = Record::open(&dir, st.clone()).unwrap();
        let lines = report(&rec, &st, 1e15 - 60.0, 1e15 + 60.0).unwrap();
        assert!(!lines.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod hardening_w3_tests {
    use super::*;

    #[test]
    fn profile_and_notes_refuse_symlinks() {
        let dir = std::env::temp_dir().join(format!("g5-w3-posture-sym-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let notes_dir = dir.join("know-your-user").join("notes");
        std::fs::create_dir_all(&notes_dir).unwrap();
        let st = Settings::from_values(&Map::new()).unwrap();
        let posture = Posture { root: &dir, chat: dir.join("chat"), st: &st };

        let real_prof = dir.join("secret-profile.json");
        std::fs::write(
            &real_prof,
            serde_json::to_vec(&serde_json::json!({"technical_level": "secret"})).unwrap(),
        )
        .unwrap();
        std::os::unix::fs::symlink(&real_prof, dir.join("know-your-user").join("profile.json")).unwrap();
        assert!(posture.profile().technical_level.is_empty());

        let real_note = dir.join("secret-note.md");
        std::fs::write(&real_note, "secret note body\n").unwrap();
        std::os::unix::fs::symlink(&real_note, notes_dir.join("note-001.md")).unwrap();
        assert!(posture.notes().is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod help_pages {
    use super::*;

    /// The help keeps its first line, says in a sentence what the call does and shows one that can be typed.
    #[test]
    fn help_of_away_and_back_says_what_they_do() {
        for (page, first, example) in [
            (AWAY_USAGE, "usage: fleet away [off|status]   (or: fleet back)", "example: fleet away"),
            (BACK_USAGE, "usage: fleet back", "example: fleet back"),
        ] {
            assert_eq!(page.lines().next(), Some(first));
            assert!(page.lines().any(|l| l.trim_start().starts_with(example)), "no line {example:?} in: {page}");
            assert!(page.lines().skip(1).any(|l| l.trim_end().ends_with('.') && l.split_whitespace().count() > 6), "no sentence in: {page}");
        }
    }
}
