
use super::{pyrepr, repr, Halt};
use crate::clock;
use crate::record::{self, Record, Row};
use crate::settings::Settings;
use crate::text::strerror;
use crate::verbs::{said, Say};
use fleetd_chat::owneraway;
use crate::Tasks;
use serde_json::{Map, Value};
use std::fs;
use std::io::{self, BufRead, Read, Seek, SeekFrom};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};

pub(crate) const AWAY_USAGE: &str = concat!(
    "usage: fleet away [off|status]   (or: fleet back)\n",
    "Tells every agent that the owner is away: they go on by themselves. off ends it, status only reads it.\n",
    "example: fleet away",
);
pub(crate) const BACK_USAGE: &str = concat!(
    "usage: fleet back\n",
    "Ends away and prints the report of that time: what landed, what is open, who stayed quiet.\n",
    "example: fleet back",
);
pub(crate) const WHOAMI_USAGE: &str =
    "usage: fleet whoami\n       fleet whoami note <text...> [--topic T] [--supersedes <note-name>]";
const NOTE_USAGE: &str =
    "usage: fleet whoami note <text...> [--topic T] [--supersedes <note-name>]";
pub(crate) const CENSUS_MOVED: &str = "fleet away census: retired; its census is the morning report's quiet line, printed by `fleet back` on your return and any time by `fab goal report --since 12h`";
const LOUD_NAMED: usize = 5;
const UNREAD_NAMED: usize = 3;
const SESSION_CHARS: usize = 8;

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

enum Notice {
    Set {
        text: String,
        by: String,
        door: String,
        ts: Option<String>,
    },
    None,
    Unknown(String),
    Ignored(String),
}

impl Posture<'_> {
    fn marker(&self) -> PathBuf {
        owneraway::path(&self.chat)
    }

    fn notice_path(&self) -> PathBuf {
        self.chat.join(&self.st.notice_file)
    }

    fn away(&self, say: &mut Say, args: &[String], seat: Option<&str>, t: &Tasks) -> i32 {
        if args.first().is_some_and(|a| a == "census") {
            say.err(CENSUS_MOVED);
            return 2;
        }
        if args.len() > 1
            || args
                .first()
                .is_some_and(|a| !["off", "back", "--off", "status"].contains(&a.as_str()))
        {
            say.err(AWAY_USAGE);
            return 2;
        }
        if args.first().is_some_and(|a| a == "status") {
            for line in self.status_lines() {
                say.out(&line);
            }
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
            if let Notice::Set { text, .. } = self.read_notice() {
                say.out(&format!(
                    "your fleet notice is still showing to agents: {} — clear it from the web console",
                    quote(&text)
                ));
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
                say.out("away — the progress chart will show on agent stops while you are out");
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

    fn read_notice(&self) -> Notice {
        let path = self.notice_path();
        let file = match open_unfollowed(&path) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Notice::None,
            Err(e) => {
                return Notice::Unknown(format!(
                    "cannot read the notice at {}: {}",
                    path.display(),
                    strerror(&e)
                ))
            }
        };
        let mut raw = Vec::new();
        let unreadable = |class: &str| {
            Notice::Unknown(format!(
                "the notice at {} is unreadable ({class})",
                path.display()
            ))
        };
        if file
            .take(self.st.notice_read_bytes as u64)
            .read_to_end(&mut raw)
            .is_err()
        {
            return unreadable("OSError");
        }
        let Ok(text) = String::from_utf8(raw) else {
            return unreadable("UnicodeDecodeError");
        };
        let rec: Value = match fleetd_infra::json::decode(text.as_bytes()) {
            Ok(rec) => rec,
            Err(_) => return unreadable("JSONDecodeError"),
        };
        let words = rec.get("text").and_then(Value::as_str).unwrap_or("");
        if words.trim().is_empty() || words.chars().count() > self.st.notice_max {
            return Notice::Unknown(
                "the notice file does not hold a notice this console wrote".into(),
            );
        }
        let door = rec.get("door");
        let Some(door) = door.and_then(Value::as_str).filter(|d| self.owner_rail(d)) else {
            return Notice::Ignored(format!(
                "the file names door {}, which is not one of the owner's doors",
                pyrepr(door)
            ));
        };
        Notice::Set {
            text: words.to_owned(),
            by: rec
                .get("by")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            door: door.to_owned(),
            ts: rec.get("ts").and_then(Value::as_str).map(str::to_owned),
        }
    }

    fn owner_rail(&self, door: &str) -> bool {
        owneraway::is_owner_rail(door, &self.st.prompt_door_prefix)
    }

    fn prompt_seat<'d>(&self, door: &'d str) -> Option<&'d str> {
        let prefix = self.st.prompt_door_prefix.as_str();
        door.strip_prefix(prefix)
            .filter(|s| !prefix.is_empty() && !s.is_empty())
    }

    fn status_lines(&self) -> [String; 2] {
        let first = match owneraway::read(&self.chat) {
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
            owneraway::Flag::Present => "away:   not marked away".into(),
            owneraway::Flag::Unknown(why) => {
                format!("away:   UNKNOWN ({why}); this is not the same as present")
            }
        };
        let second = match self.read_notice() {
            Notice::Set { text, by, door, ts } => format!(
                "notice: {}, set {} by {} from {}",
                quote(&text),
                ts.as_deref()
                    .filter(|t| !t.is_empty())
                    .unwrap_or("at an unknown time"),
                if by.is_empty() { "the owner" } else { &by },
                match self.prompt_seat(&door) {
                    Some(seat) => format!("owner prompt in {seat}"),
                    None => format!("the {door} console"),
                }
            ),
            Notice::None => "notice: none".into(),
            Notice::Ignored(why) => format!("notice: IGNORED ({why}); agents are not shown it"),
            Notice::Unknown(why) => {
                format!("notice: UNKNOWN ({why}); this is not the same as none")
            }
        };
        [first, second]
    }

    fn morning(&self, t: &Tasks, since: f64) -> Vec<String> {
        report_lines(t, self.st, since)
            .unwrap_or_else(|why| vec![format!("goals and tasks: UNKNOWN — {why}")])
    }

    fn quiet_roots(&self) -> Result<Vec<PathBuf>, &'static str> {
        let bound: Vec<PathBuf> = self
            .st
            .quiet_roots
            .iter()
            .filter(|r| r.starts_with('/'))
            .map(PathBuf::from)
            .collect();
        if !bound.is_empty() {
            return Ok(bound);
        }
        if self.st.hook_homes.is_empty() {
            return Err("no transcript root is bound (follow.quiet_roots) and door.hook_homes names no config home");
        }
        let fleet_home = self.root.parent().unwrap_or(self.root);
        let mut out: Vec<PathBuf> = Vec::new();
        for home in fleetd_seats::home::config_homes(&self.st.hook_homes, fleet_home) {
            if let Ok(real) = fs::canonicalize(home.join("projects")) {
                if real.is_dir() && !out.contains(&real) {
                    out.push(real);
                }
            }
        }
        if out.is_empty() {
            return Err("no config home door.hook_homes names holds a projects directory");
        }
        Ok(out)
    }

    fn quiet_line(&self, since: f64, until: f64) -> String {
        let roots = match self.quiet_roots() {
            Ok(roots) => roots,
            Err(why) => return format!("seats quiet while you were away: UNKNOWN — {why}"),
        };
        let (mut sessions, mut loud, mut unknown, mut unread) = (
            0usize,
            Vec::<(String, usize)>::new(),
            Vec::new(),
            Vec::new(),
        );
        for root in &roots {
            if !root.is_dir() {
                unread.push(root.display().to_string());
                continue;
            }
            let Ok(paths) = transcripts(root) else {
                unread.push(root.display().to_string());
                continue;
            };
            for path in paths {
                let name: String = path
                    .file_name()
                    .map(|n| n.to_string_lossy().chars().take(SESSION_CHARS).collect())
                    .unwrap_or_default();
                let meta = match fs::metadata(&path) {
                    Ok(meta) => meta,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                    Err(_) => {
                        unknown.push(name);
                        continue;
                    }
                };
                if mtime(&meta) < since {
                    continue;
                }
                match self.narration(&path, since, until) {
                    None => unknown.push(name),
                    Some(n) => {
                        sessions += 1;
                        if n > 0 {
                            match loud.iter_mut().find(|(k, _)| *k == name) {
                                Some(slot) => slot.1 = n,
                                None => loud.push((name, n)),
                            }
                        }
                    }
                }
            }
        }
        let mut tail = String::new();
        if !unknown.is_empty() {
            tail = format!(
                " ({} session{} UNKNOWN: {})",
                unknown.len(),
                plural(unknown.len()),
                unknown
                    .iter()
                    .take(LOUD_NAMED)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
        if !unread.is_empty() {
            tail += &format!(
                " ({} transcript root{} unreadable: {})",
                unread.len(),
                plural(unread.len()),
                unread
                    .iter()
                    .take(UNREAD_NAMED)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
        let roots_said = format!(
            " across {} transcript root{}",
            roots.len(),
            plural(roots.len())
        );
        if !loud.is_empty() {
            let total: usize = loud.iter().map(|(_, n)| n).sum();
            let mut top = loud.clone();
            top.sort_by_key(|a| std::cmp::Reverse(a.1));
            let top: Vec<String> = top
                .iter()
                .take(LOUD_NAMED)
                .map(|(k, n)| format!("{k} {n}"))
                .collect();
            return format!(
                "seats quiet while you were away: NO — {total} narrating text block{} in {} of {sessions} sessions ({}){roots_said}{tail}",
                plural(total),
                loud.len(),
                top.join(", ")
            );
        }
        if (!unknown.is_empty() || !unread.is_empty()) && sessions == 0 {
            return format!("seats quiet while you were away: UNKNOWN{tail}");
        }
        if !unknown.is_empty() || !unread.is_empty() {
            return format!(
                "seats quiet while you were away: UNKNOWN — no narration in the {sessions} session{} read{roots_said}; the rest unread{tail}",
                plural(sessions)
            );
        }
        format!("seats quiet while you were away: yes — no narration in {sessions} session{}{roots_said}", plural(sessions))
    }

    fn narration(&self, path: &Path, since: f64, until: f64) -> Option<usize> {
        let mut file = fleetd_infra::transcript::open_own(path).ok()?;
        let size = file.metadata().ok()?.len();
        let start = self.window_start(&mut file, size, since).ok()?;
        if size.saturating_sub(start) > self.st.census_max_scan_bytes {
            return None;
        }
        file.seek(SeekFrom::Start(start)).ok()?;
        let marker = self.st.turn_marker.trim();
        let mut reader = io::BufReader::new(file.take(self.st.census_max_scan_bytes.saturating_add(1)));
        let (mut n, mut raw, mut scanned) = (0, Vec::new(), 0u64);
        loop {
            raw.clear();
            let got = reader.read_until(b'\n', &mut raw).ok()?;
            if got == 0 {
                break;
            }
            scanned = scanned.saturating_add(got as u64);
            if scanned > self.st.census_max_scan_bytes {
                return None;
            }
            if !contains(&raw, b"\"assistant\"") {
                continue;
            }
            let Ok(Value::Object(rec)) = fleetd_infra::json::decode::<Value>(&raw) else {
                continue;
            };
            if rec.get("type").and_then(Value::as_str) != Some("assistant") {
                continue;
            }
            match record_epoch(rec.get("timestamp")) {
                Some(at) if since <= at && at <= until => {}
                _ => continue,
            }
            let content = rec
                .get("message")
                .and_then(|m| m.get("content"))
                .and_then(Value::as_array);
            for block in content.into_iter().flatten() {
                if block.get("type").and_then(Value::as_str) != Some("text") {
                    continue;
                }
                let text = match block.get("text") {
                    Some(Value::String(s)) => s.trim().to_owned(),
                    None | Some(Value::Null) => String::new(),
                    Some(other) => super::py(Some(other)).trim().to_owned(),
                };
                if text.is_empty()
                    || text == marker
                    || (!text.contains('\n') && text.chars().count() <= self.st.ending_max_chars)
                {
                    continue;
                }
                n += 1;
            }
        }
        Some(n)
    }

    fn window_start(&self, file: &mut fs::File, size: u64, since: f64) -> io::Result<u64> {
        let (mut lo, mut hi) = (0u64, size);
        while hi - lo > self.st.quiet_probe_bytes {
            let mid = lo + (hi - lo) / 2;
            file.seek(SeekFrom::Start(mid))?;
            let mut reader = io::BufReader::new(&mut *file);
            let mut raw = Vec::new();
            reader.read_until(b'\n', &mut raw)?;
            let mut at = None;
            for _ in 0..self.st.quiet_probe_lines {
                raw.clear();
                if reader.read_until(b'\n', &mut raw)? == 0 {
                    break;
                }
                at = match fleetd_infra::json::decode::<Value>(&raw) {
                    Ok(Value::Object(rec)) => record_epoch(rec.get("timestamp")),
                    _ => None,
                };
                if at.is_some() {
                    break;
                }
            }
            if at.is_none_or(|at| at >= since) {
                hi = mid;
            } else {
                lo = mid;
            }
        }
        Ok(lo)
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

    // writes: fleet's own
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
    let mut lines = t.with_record(|r| {
        r.refresh()?;
        report(r, st, since, until)
    })?;
    lines.push(Posture { root: t.root(), chat: t.chat_dir(), st }.quiet_line(since, until));
    Ok(lines)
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

fn transcripts(root: &Path) -> io::Result<Vec<PathBuf>> {
    let mut top: std::collections::BTreeMap<String, PathBuf> = std::collections::BTreeMap::new();
    let mut subdirs = Vec::new();
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_file() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if let Some(stem) = fleetd_infra::transcript::stem(&name) {
                let path = entry.path();
                if !fleetd_infra::transcript::is_packed(&path) || !top.contains_key(stem) {
                    top.insert(stem.to_owned(), path);
                }
            }
        } else if kind.is_dir() {
            subdirs.push(entry.path());
        }
    }
    let mut out: Vec<PathBuf> = top.into_values().collect();
    for dir in subdirs {
        let mut inner: std::collections::BTreeMap<String, PathBuf> = std::collections::BTreeMap::new();
        for sub in fs::read_dir(dir)? {
            let sub = sub?;
            if !sub.file_type()?.is_file() {
                continue;
            }
            let name = sub.file_name().to_string_lossy().into_owned();
            if let Some(stem) = fleetd_infra::transcript::stem(&name) {
                let path = sub.path();
                if !fleetd_infra::transcript::is_packed(&path) || !inner.contains_key(stem) {
                    inner.insert(stem.to_owned(), path);
                }
            }
        }
        out.extend(inner.into_values());
    }
    Ok(out)
}

fn record_epoch(ts: Option<&Value>) -> Option<f64> {
    let at = fleetd_infra::time::UtcTimestamp::parse_iso_utc(ts?.as_str()?)?;
    let (secs, nanos) = at.unix_parts();
    Some(secs as f64 + f64::from(nanos) / 1e9)
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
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

fn quote(text: &str) -> String {
    format!("“{text}”")
}

fn or_dash<'a>(s: &'a str, dash: &'a str) -> &'a str {
    if s.is_empty() {
        dash
    } else {
        s
    }
}

fn plural(n: usize) -> &'static str {
    if n == 1 {
        ""
    } else {
        "s"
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
    fn narration_profile_and_notes_refuse_symlinks() {
        let dir = std::env::temp_dir().join(format!("g5-w3-posture-sym-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let notes_dir = dir.join("know-your-user").join("notes");
        std::fs::create_dir_all(&notes_dir).unwrap();
        let st = Settings::from_values(&Map::new()).unwrap();
        let posture = Posture { root: &dir, chat: dir.join("chat"), st: &st };

        let real_tx = dir.join("tx.jsonl");
        let link_tx = dir.join("tx-link.jsonl");
        let row = serde_json::json!({
            "type": "assistant",
            "timestamp": "2026-11-30T00:53:20Z",
            "message": {"content": [{"type": "text", "text": "line one\nline two"}]},
        });
        std::fs::write(&real_tx, format!("{row}\n")).unwrap();
        std::os::unix::fs::symlink(&real_tx, &link_tx).unwrap();
        assert_eq!(posture.narration(&real_tx, 0.0, 2e9), Some(1));
        assert!(posture.narration(&link_tx, 0.0, 2e9).is_none());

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

    #[test]
    fn a_packed_transcript_is_scanned_by_quiet_line() {
        use fleetd_infra::transcript::stored_frame;

        let dir = std::env::temp_dir().join(format!("g5-posture-packed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let proj = dir.join("proj-a");
        std::fs::create_dir_all(&proj).unwrap();
        let st = Settings::from_values(&Map::new()).unwrap();
        let posture = Posture { root: &dir, chat: dir.join("chat"), st: &st };

        let row = serde_json::json!({
            "type": "assistant",
            "timestamp": "2026-11-30T00:53:20Z",
            "message": {"content": [{"type": "text", "text": "line one\nline two"}]},
        });
        let plain = format!("{row}\n");
        let packed = proj.join("sess-1.jsonl.zst");
        std::fs::write(&packed, stored_frame(plain.as_bytes())).unwrap();

        let listed = transcripts(&dir).unwrap();
        assert_eq!(listed, vec![packed.clone()], "transcripts() must list packed .jsonl.zst: {listed:?}");
        assert_eq!(posture.narration(&packed, 0.0, 2e9), Some(1), "narration() must count packed narrating block");

        // When plain sibling also exists, transcripts() deduplicates to the plain path (open_own joins both).
        let plain_path = proj.join("sess-1.jsonl");
        std::fs::write(&plain_path, &plain).unwrap();
        let deduped = transcripts(&dir).unwrap();
        assert_eq!(deduped, vec![plain_path.clone()], "transcripts() must dedup plain over packed: {deduped:?}");

        // Corrupt zst must return None (UNKNOWN).
        std::fs::remove_file(&plain_path).unwrap();
        std::fs::write(&packed, b"corrupt-zst").unwrap();
        assert_eq!(posture.narration(&packed, 0.0, 2e9), None, "corrupt zst must return None");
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
