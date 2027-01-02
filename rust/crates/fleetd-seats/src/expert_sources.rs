use crate::expert_demovb::{with_head, Rest, HEAD_BYTES};
use crate::experts::{floor_char, git, holds_secret, parse_iso, word_count, Knobs, SeedRow, SeedTask};
use crate::pytext::epoch_ts;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// How long the reading of helpers' conversations may take, and one `cv show` of a keeper's summaries (4 min for 5 GB).
const HELPERS_FOR: Duration = Duration::from_secs(120);
const SUMMARIES_FOR: Duration = Duration::from_secs(420);
/// The first bytes of a helper's conversation hold its brief, the last ones its report.
const BRIEF_BYTES: u64 = 256 * 1024;
const REPORT_BYTES: u64 = 1024 * 1024;
const REPORT_CHARS: usize = 4000;
const COMMIT_CHARS: usize = 1000;
const LINE_CHARS: usize = 900;
/// The owner's words in the head: all together, and one message; what is longer stands whole below.
const HEAD_WORDS: usize = 18_000;
const HEAD_WORD: usize = 700;
const PAGE_CHARS: usize = 24_000;
/// Conversations whose summaries are read: a named keeper's newest two, else the newest of the two agents who wrote most.
const KEEPER_SESSIONS: usize = 2;
const SUMMARY_BYTES: usize = 128 << 20;
const SHAS: usize = 300;
/// A subject's page is read whole: about 25,000 tokens.
pub(crate) const SUBJECT_BYTES: usize = 80_000;
const SUBJECT_ROWS: usize = 8;
const SUBJECT_COMMITS: usize = 60;
/// A row's score halves for each so many days since its newest comment.
const ROW_HALF_DAYS: f64 = 21.0;
const SUBJECT_FILES: usize = 3;
/// A helper's last long texts are its reports.
const LONG_TEXT: usize = 600;
const LONG_TEXTS: usize = 3;
const LONG_CHARS: usize = 6_000;
const LONG_TAIL: u64 = 8 * 1024 * 1024;
/// One file's head comment, its functions, and all files together.
const HEAD_CHARS: usize = 14_000;
const NAMES_CHARS: usize = 5_000;
const PLACES_CHARS: usize = 30_000;
const SECTION_CHARS: usize = 4_000;
const DOCS_BYTES: usize = 16_000;
const DOC_FILES: usize = 40;

/// One message of the owner, as `<global>/.state/owner-words.jsonl` keeps it.
struct Said {
    at: String,
    id: String,
    seat: String,
    session: String,
    speaker: String,
    text: String,
}

/// Every message of the owner that he has not taken back. The record also says whose conversation a session was.
pub(crate) struct Words(Vec<Said>);

impl Words {
    /// No record reads as no words; one that is there and does not read is said.
    pub(crate) fn read(global: &Path) -> Result<Words, String> {
        let lines = |name: &str| -> Result<Vec<Value>, String> {
            let path = global.join(".state").join(name);
            match fleetd_infra::fs::read_regular(&path) {
                Ok(bytes) => Ok(String::from_utf8_lossy(&bytes).lines().filter_map(|l| serde_json::from_str(l).ok()).collect()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
                Err(e) => Err(format!("{} did not read: {e}", path.display())),
            }
        };
        let gone: HashSet<String> = lines("owner-words.withdrawn.jsonl")?.iter().filter_map(|r| r["id"].as_str().map(str::to_owned)).collect();
        let word = |r: &Value, key: &str| r[key].as_str().unwrap_or_default().to_owned();
        let said = lines("owner-words.jsonl")?.iter().filter(|r| !r["id"].as_str().is_some_and(|id| gone.contains(id))).map(|r| Said {
            at: word(r, "at"), id: word(r, "id"), seat: word(r, "seat"), session: word(r, "session"), speaker: word(r, "speaker"),
            text: typed(&word(r, "text")),
        }).collect();
        Ok(Words(said))
    }

    /// The conversations of agent `name`, newest first: the one its record names, then those the owner spoke to it in.
    fn sessions(&self, state_root: Option<&Path>, name: &str) -> Vec<String> {
        let now = state_root.and_then(|root| crate::record::record_read(root, name).ok().flatten())
            .and_then(|r| r.get("session").and_then(Value::as_str).map(str::to_owned));
        let mut all: Vec<String> = now.into_iter().collect();
        for s in self.0.iter().rev().filter(|s| s.seat == name && !s.session.is_empty()) {
            if !all.contains(&s.session) { all.push(s.session.clone()); }
        }
        all
    }
}

/// What he typed: a text he pasted is not his word.
fn typed(text: &str) -> String {
    let (mut out, mut rest) = (String::new(), text);
    while let Some(at) = rest.find("<pasted_content") {
        out.push_str(&rest[..at]);
        out.push_str("[pasted text]");
        rest = rest[at..].find("</pasted_content").and_then(|end| rest[at + end..].find('>').map(|close| &rest[at + end + close + 1..])).unwrap_or("");
    }
    out.push_str(rest);
    out.trim().to_owned()
}

/// Whose conversations a build takes as its keeper's.
#[derive(Clone, Default)]
pub(crate) struct Keeper {
    pub name: String,
    pub sessions: Vec<String>,
}

impl Keeper {
    /// `--session WHO`: an agent's name (its own conversations, by its record) or one conversation's id, and whose that is.
    pub(crate) fn of(words: &Words, state_root: Option<&Path>, who: &str) -> Result<Keeper, String> {
        let own = words.sessions(state_root, who);
        if !own.is_empty() {
            return Ok(Keeper { name: who.to_owned(), sessions: own });
        }
        if who.len() < 6 || !who.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-') {
            return Err(format!("--session {who:?} is neither an agent with a conversation nor a conversation's id"));
        }
        let name = words.0.iter().rev().find(|s| s.session.starts_with(who) && !s.seat.is_empty()).map(|s| s.seat.clone());
        Ok(Keeper { name: name.unwrap_or_else(|| "an agent no record names".to_owned()), sessions: vec![who.to_owned()] })
    }

    pub(crate) fn said(&self) -> String {
        let one = self.sessions.first().map_or("", String::as_str);
        format!("{} conversation(s) of {}, the newest {}", self.sessions.len().min(KEEPER_SESSIONS), self.name, &one[..floor_char(one, 8)])
    }
}

/// What a build names, for [`gather`].
pub(crate) struct Sources<'a> {
    pub global: &'a Path,
    pub state_root: Option<&'a Path>,
    pub k: &'a Knobs,
    pub topic: &'a str,
    pub repo: Option<&'a str>,
    pub words: &'a [String],
    pub rows: &'a [SeedRow],
    pub tasks: &'a [SeedTask],
    pub keeper: Option<&'a Keeper>,
    pub now: f64,
    /// The most bytes the memory may take.
    pub room: usize,
    /// The words of a build that named nothing ([`subject_words`]); empty for one that named its sources.
    pub subject: &'a [String],
    /// Nothing later than this goes into a subject's page.
    pub until: Option<f64>,
}

/// The memory, how much of each kind it holds, and what stayed out with why.
#[derive(Default)]
pub(crate) struct Gathered {
    pub text: String,
    pub counts: Value,
    pub left: Vec<String>,
}

/// The one text under way: no line twice, no harness text, nothing with a secret's shape.
#[derive(Default)]
struct Page {
    rest: Rest,
    seen: HashSet<String>,
    left: Vec<String>,
}

impl Page {
    fn clean(&mut self, text: &str) -> String {
        let secret = holds_secret(text);
        let mut out: Vec<&str> = Vec::new();
        for line in text.lines() {
            let bare = line.trim_start();
            if bare.starts_with("<system-reminder") || bare.starts_with("</system-reminder") || (secret && holds_secret(line)) { continue; }
            let key = plain(line);
            if key.len() >= 40 && !self.seen.insert(key) { continue; }
            out.push(line.trim_end());
        }
        let out = out.join("\n");
        if secret && holds_secret(&out) {
            self.left.push("a text with a secret's shape".to_owned());
            return String::new();
        }
        out.trim().to_owned()
    }

    fn part(&mut self, title: &str) {
        self.rest.text.push_str("\n\n");
        self.rest.marks.push((self.rest.text.len(), title.to_owned()));
        self.rest.text.push_str(&format!("## {title}\n"));
    }

    fn block(&mut self, title: &str, text: &str) {
        self.rest.marks.push((self.rest.text.len(), title.to_owned()));
        self.rest.text.push_str(&format!("### {title}\n{text}\n"));
    }
}

/// A line without its marks and spaces, so the same words under another bullet are the same line.
fn plain(line: &str) -> String {
    let mut out = String::new();
    for word in line.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()) {
        out.push_str(&word.to_lowercase());
        out.push(' ');
    }
    out
}

/// The first `most` bytes, ended at a line, and where the whole stands.
fn cut(text: &str, most: usize, whole: &str) -> String {
    if text.len() <= most { return text.to_owned(); }
    let end = floor_char(text, most);
    let end = text[..end].rfind('\n').filter(|at| *at > end / 2).unwrap_or(end);
    format!("{}\n[cut here; whole: {whole}]", text[..end].trim_end())
}

fn names(text: &str, ids: &[String], bare: bool) -> bool {
    let whole = |needle: &str| text.match_indices(needle).any(|(at, _)| {
        !text[..at].ends_with(|c: char| c.is_alphanumeric()) && !text[at + needle.len()..].starts_with(|c: char| c.is_alphanumeric())
    });
    ids.iter().any(|id| whole(id) || id.rsplit('/').next().is_some_and(|n| bare && n.len() >= 4 && n.bytes().all(|b| b.is_ascii_digit()) && whole(n)))
}

fn says(text: &str, words: &[String]) -> bool {
    let text = text.to_lowercase();
    words.iter().any(|w| w.len() > 2 && text.contains(&w.to_lowercase()))
}

fn said_text(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts.iter().filter(|p| p["type"] == "text").filter_map(|p| p["text"].as_str()).collect::<Vec<_>>().join("\n"),
        _ => String::new(),
    }
}

/// What a helper was asked: the first words said to it, without the lines fleet put under them.
fn brief(path: &Path) -> Option<String> {
    let head = fleetd_infra::transcript::head(path, BRIEF_BYTES).ok()?;
    let row = String::from_utf8_lossy(&head).lines().filter_map(|l| serde_json::from_str::<Value>(l).ok()).find(|r| r["type"] == "user")?;
    let asked = said_text(&row["message"]["content"]);
    Some(asked.split("\n\n[fleet wrote the lines below").next().unwrap_or_default().to_owned())
}

/// What a helper said, each with when, newest first.
fn spoken(path: &Path, bytes: u64) -> Vec<(String, String)> {
    let Ok((tail, _)) = fleetd_infra::transcript::tail(path, bytes) else { return Vec::new() };
    String::from_utf8_lossy(&tail).lines().rev().filter(|l| l.contains("\"assistant\"")).filter_map(|l| serde_json::from_str::<Value>(l).ok()).filter_map(|row| {
        let text = said_text(&row["message"]["content"]);
        (row["type"] == "assistant" && !text.trim().is_empty()).then(|| (row["timestamp"].as_str().unwrap_or_default().to_owned(), text))
    }).collect()
}

/// A helper's id and what it was called when it was started.
fn helper_name(path: &Path) -> (String, String) {
    let agent = path.file_name().and_then(|n| n.to_str()).and_then(fleetd_infra::transcript::stem).unwrap_or("?").to_owned();
    let what = fleetd_infra::fs::read_regular(&path.with_file_name(format!("{agent}.meta.json"))).ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok()).and_then(|m| m["description"].as_str().map(str::to_owned)).unwrap_or_default();
    (agent, what)
}

/// What a helper reported and when: its last text, or the last long one when a short line followed it.
fn report(path: &Path) -> Option<(String, String)> {
    let mut last = spoken(path, REPORT_BYTES);
    last.truncate(3);
    // A helper still at work ends on a word like "waiting": no report yet.
    let at = last.iter().position(|(_, t)| t.len() >= 200).or_else(|| last.iter().position(|(_, t)| t.len() >= 80))?;
    Some(last.swap_remove(at))
}

/// The conversations of the helpers these sessions started, written to since `since`, newest first.
fn helpers(global: &Path, k: &Knobs, sessions: &BTreeSet<String>, since: f64) -> Vec<PathBuf> {
    let homes = crate::home::config_homes(&k.hook_homes, global.parent().unwrap_or(global));
    let roots: BTreeSet<PathBuf> = homes.iter().filter_map(|h| std::fs::canonicalize(h.join("projects")).ok()).collect();
    let mut found: BTreeMap<String, (f64, PathBuf)> = BTreeMap::new();
    for project in roots.iter().flat_map(|r| std::fs::read_dir(r).into_iter().flatten().flatten()) {
        for file in sessions.iter().flat_map(|s| std::fs::read_dir(project.path().join(s).join("subagents")).into_iter().flatten().flatten()) {
            let name = file.file_name().to_string_lossy().into_owned();
            let (Some(stem), Ok(meta)) = (fleetd_infra::transcript::stem(&name), file.metadata()) else { continue };
            let at = meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0.0, |d| d.as_secs_f64());
            if meta.is_file() && at >= since { found.insert(stem.to_owned(), (at, file.path())); }
        }
    }
    let mut found: Vec<(f64, PathBuf)> = found.into_values().collect();
    found.sort_by(|a, b| b.0.total_cmp(&a.0));
    found.into_iter().map(|(_, path)| path).collect()
}

/// A commit message without the lines programs add; None for a landing or a merge, which says nothing of its own.
fn own_words(body: &str) -> Option<String> {
    let kept = |l: &&str| !["Fleet-", "Land-Record:", "Co-authored-by:", "Co-Authored-By:", "Signed-off-by:"].iter().any(|t| l.starts_with(t));
    let body = body.lines().filter(kept).collect::<Vec<_>>().join("\n").trim().to_owned();
    (body.lines().count() >= 2 || !["land ", "merge ", "Merge "].iter().any(|t| body.starts_with(t))).then_some(body)
}

/// The commits on main that name a row, or that a row names, newest first: when, sha, and what the message says.
fn commits(repo: &str, ids: &[String], texts: &str) -> Vec<(String, String, String)> {
    const FORMAT: &str = "--format=%cI%x1f%h%x1f%B%x1e";
    let any: Vec<&str> = ids.iter().map(String::as_str).filter(|id| id.bytes().all(|b| b.is_ascii_alphanumeric() || b"/-_".contains(&b))).collect();
    let grep = format!("--grep=(^|[^[:alnum:]/])({})([^[:alnum:]]|$)", any.join("|"));
    let mut shas: Vec<&str> = Vec::new();
    let mut at = 0_usize;
    for token in texts.split(|c: char| !c.is_ascii_alphanumeric()) {
        let before = at.checked_sub(1).and_then(|i| texts.as_bytes().get(i));
        at += token.len() + texts[at + token.len()..].chars().next().map_or(0, char::len_utf8);
        // git cuts a sha to 8 where a repository is small.
        let hex = (8..=40).contains(&token.len()) && token.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
        // A job's id is hex behind an underscore.
        if hex && before != Some(&b'_') && !shas.contains(&token) && shas.len() < SHAS { shas.push(token); }
    }
    let main = if git(repo, &["rev-parse", "--verify", "--quiet", "origin/main"]).is_some_and(|d| d.ok()) { "origin/main" } else { "HEAD" };
    let mut runs: Vec<Vec<&str>> = Vec::new();
    if !any.is_empty() { runs.push(vec!["log", "-E", "-n", "300", &grep, FORMAT, main, "--"]); }
    if !shas.is_empty() { runs.push([&["log", "--no-walk", "--ignore-missing", FORMAT][..], &shas, &["--"]].concat()); }
    let mut found: BTreeMap<String, (String, String)> = BTreeMap::new();
    for done in runs.iter().filter_map(|args| git(repo, args)).filter(|d| d.finished() && d.ok()) {
        for one in done.out_text().split('\u{1e}') {
            let mut parts = one.trim_start().splitn(3, '\u{1f}');
            if let (Some(at), Some(sha), Some(body)) = (parts.next(), parts.next(), parts.next()) {
                let Some(body) = own_words(body) else { continue };
                found.insert(sha.to_owned(), (at.to_owned(), body));
            }
        }
    }
    let mut found: Vec<(String, String, String)> = found.into_iter().map(|(sha, (at, body))| (at, sha, body)).collect();
    found.sort_by(|a, b| parse_iso(Some(&json!(b.0))).unwrap_or(0.0).total_cmp(&parse_iso(Some(&json!(a.0))).unwrap_or(0.0)));
    found
}

/// The pages `texts` name that lie in one of the journal folders `dirs`, the most named first: `journal/DAY/12-plan.md` is
/// found from its end on, and a bare `13-more.md` beside a page found before it.
fn pages(dirs: &[String], texts: &str) -> Vec<PathBuf> {
    let dirs: Vec<PathBuf> = dirs.iter().filter_map(|d| std::fs::canonicalize(d).ok()).collect();
    let mut found: Vec<(usize, PathBuf)> = Vec::new();
    let mut beside: BTreeSet<PathBuf> = BTreeSet::new();
    for name in texts.split(|c: char| !(c.is_ascii_alphanumeric() || "/._-~".contains(c))).map(|t| t.trim_end_matches('.')).filter(|t| t.ends_with(".md")) {
        let parts: Vec<&str> = name.split('/').filter(|p| !p.is_empty() && !p.starts_with('.') && *p != "~").collect();
        let real = (0..parts.len()).flat_map(|n| dirs.iter().chain(&beside).map(|d| d.join(parts[n..].join("/"))).collect::<Vec<_>>())
            .find_map(|p| std::fs::canonicalize(p).ok().filter(|p| p.is_file() && dirs.iter().any(|d| p.starts_with(d))));
        let Some(page) = real else { continue };
        match found.iter_mut().find(|(_, p)| *p == page) {
            Some((times, _)) => *times += 1,
            None => {
                beside.extend(page.parent().map(Path::to_path_buf));
                found.push((1, page));
            }
        }
    }
    // A page's name begins with its day: of two named alike, the newer one.
    found.sort_by(|a, b| b.cmp(a));
    found.into_iter().map(|(_, page)| page).collect()
}

/// The summaries one conversation wrote of itself, newest first. Index only: `cv show --frozen`.
fn summaries(s: &Sources<'_>, session: &str) -> Result<Vec<String>, String> {
    let until = Instant::now() + SUMMARIES_FOR;
    loop {
        let mut cmd = std::process::Command::new(s.k.cv()?);
        cmd.args(["show", "--frozen", "--kind", "compaction_boundary,compaction_summary", "--summaries", "--json", session]);
        crate::sessions_catalog::apply_cv_env(&mut cmd, s.global, s.k.cv_tmpdir.as_deref().unwrap_or(""));
        let left = until.saturating_duration_since(Instant::now());
        let got = fleetd_infra::child::capped(&mut cmd, None, left, SUMMARY_BYTES).map_err(|e| format!("cv show failed: {e}"))?;
        // One cv read at a time on a computer: another one's turn is waited for.
        if got.code() == Some(crate::sessions::CV_BUSY_EXIT) && left > Duration::from_secs(20) {
            std::thread::sleep(Duration::from_secs(10));
            continue;
        }
        if !got.finished() || !got.ok() { return Err(format!("cv show answered {}", got.code().map_or("nothing in time".to_owned(), |c| c.to_string()))); }
        let rows: Vec<Value> = fleetd_infra::json::decode(&got.out).map_err(|e| format!("cv show returned non-JSON: {e}"))?;
        return Ok(rows.iter().rev().filter_map(|r| r["summary"].as_str()).map(str::to_owned).collect());
    }
}

/// Three words after one another, as a set: two lines that share a third of them say the same thing.
pub(crate) fn shingles(line: &str) -> HashSet<u64> {
    let words = plain(line);
    let words: Vec<&str> = words.split(' ').filter(|w| !w.is_empty()).collect();
    words.windows(3).map(|w| {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        w.hash(&mut h);
        h.finish()
    }).collect()
}

/// The most bytes each of `lens` may take so that together they fit `room`: small ones whole, the large share the rest.
fn share(lens: &[usize], room: usize) -> usize {
    let mut lens = lens.to_vec();
    lens.sort_unstable();
    let mut room = room;
    for (at, len) in lens.iter().enumerate() {
        let each = room / (lens.len() - at);
        if *len > each { return each; }
        room -= len;
    }
    usize::MAX
}

/// The memory of what a build names, at most `room` bytes: the head an expert reads after every summary, then the whole texts. Nothing named, nothing gathered.
pub(crate) fn gather(s: &Sources<'_>, words: &Words) -> Gathered {
    if !s.subject.is_empty() {
        return subject_page(s, words);
    }
    if s.rows.is_empty() && s.tasks.is_empty() && s.keeper.is_none() {
        return Gathered::default();
    }
    let ids: Vec<String> = s.tasks.iter().filter_map(|t| t.value["id"].as_str().map(str::to_owned)).collect();
    let texts: String = s.tasks.iter().map(|t| t.text.as_str()).chain(s.rows.iter().map(|r| r.text.as_str())).collect::<Vec<_>>().join("\n");
    let mut page = Page::default();
    let all = s.room.saturating_sub(HEAD_BYTES);
    let title = format!("What the fleet learned about {} (made {}). Newest truth wins: where two lines disagree, the later one holds. Times are UTC.",
        s.topic, epoch_ts(s.now).chars().take(10).collect::<String>());

    // The owner first: what the rows name by its id, then what says one of the words, the newest when there is no room for all.
    let named: HashSet<&str> = texts.split(|c: char| !c.is_ascii_alphanumeric()).filter(|t| t.len() == 8).collect();
    let mut his: Vec<(bool, &Said)> = words.0.iter().filter(|w| !w.text.is_empty())
        .map(|w| (w.id.get(..8).is_some_and(|id| named.contains(id)), w)).filter(|(id, w)| *id || says(&w.text, s.words)).collect();
    his.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.at.cmp(&a.1.at)));
    let (mut taken, mut used) = (Vec::new(), 0);
    for (_, w) in &his {
        let who = if w.speaker.is_empty() { String::new() } else { format!("{}, ", w.speaker) };
        let to = if w.seat.is_empty() { "an agent" } else { &w.seat };
        let line = format!("- {} [{who}{}, to {to}]: \"{}\"", w.at.get(..16).unwrap_or(&w.at), w.id.get(..8).unwrap_or(&w.id), w.text.split_whitespace().collect::<Vec<_>>().join(" "));
        if used + line.len() > all / 5 || holds_secret(&line) { continue; }
        used += line.len();
        taken.push((&w.at, line));
    }
    let n_words = taken.len();
    if his.len() > n_words { page.left.push(format!("{} older messages of the owner", his.len() - n_words)); }
    // The head holds the first of them, each cut to one screen; what does not fit there stands whole below.
    let (mut first, mut more, mut used) = (Vec::new(), Vec::new(), 0);
    for (at, line) in taken {
        let short = &line[..floor_char(&line, HEAD_WORD)];
        let fits = used + short.len() <= HEAD_WORDS;
        if fits {
            used += short.len();
            first.push((at, if short.len() < line.len() { format!("{short} [...]") } else { line.clone() }));
        }
        if !fits || short.len() < line.len() { more.push((at, line)); }
    }
    first.sort();
    more.sort();
    let first: Vec<String> = first.into_iter().map(|(_, line)| line).collect();

    let stands: Vec<String> = s.tasks.iter().map(|t| {
        let word = |key: &str| t.value[key].as_str().unwrap_or_default().split_whitespace().collect::<Vec<_>>().join(" ");
        let holder = t.value["by"][0].as_str().map(|o| format!(", {}", o.trim_start_matches('@'))).unwrap_or_default();
        let line = format!("- {} [{}{holder}] {}{}", word("id"), word("status"), word("title"), if word("next").is_empty() { String::new() } else { format!(". Next: {}", word("next")) });
        line[..floor_char(&line, 360)].to_owned()
    }).collect();

    // A long row keeps what it is and its newest comments.
    let mut blocks: Vec<(String, String)> = s.rows.iter().map(|r| (format!("message {}", r.value["id"].as_str().unwrap_or("?")), r.text.clone()))
        .chain(s.tasks.iter().map(|t| (t.value["id"].as_str().unwrap_or("?").to_owned(), t.text.clone()))).collect();
    for (_, text) in &mut blocks { *text = page.clean(text); }
    let most = share(&blocks.iter().map(|b| b.1.len()).collect::<Vec<_>>(), all.saturating_sub(page.rest.text.len()) / 2);
    page.part("THE ROWS: what was done, tried, dropped and measured");
    for (id, text) in &blocks {
        let text = if text.len() <= most { text.clone() } else {
            let (head, tail) = (floor_char(text, most / 5), floor_char(text, text.len() - most / 5 * 4));
            let tail = text[tail..].find('\n').map_or(tail, |n| tail + n + 1);
            format!("{}\n[the middle is left out; whole: fab task show {id} --comments]\n{}", text[..head].trim_end(), &text[tail..])
        };
        page.block(id, &text);
    }

    // Who worked on the rows: their agents, and of those agents' helpers the ones whose brief names a row.
    let mut by: BTreeMap<String, usize> = BTreeMap::new();
    for name in s.tasks.iter().flat_map(|t| t.value["by"].as_array().into_iter().flatten()).chain(s.rows.iter().map(|r| &r.value["from"])).filter_map(Value::as_str) {
        *by.entry(name.trim_start_matches('@').split('/').next().unwrap_or(name).to_owned()).or_default() += 1;
    }
    by.remove("");
    let mut sessions: BTreeSet<String> = by.keys().flat_map(|name| words.sessions(s.state_root, name)).collect();
    sessions.extend(s.keeper.into_iter().flat_map(|k| k.sessions.iter().cloned()));
    let since = s.tasks.iter().filter_map(|t| t.value["since"].as_f64()).fold(f64::MAX, f64::min);
    let (mut n_reports, mut unread, started) = (0, 0, Instant::now());
    let room = all.saturating_sub(page.rest.text.len()) / 2;
    page.part("REPORTS of the helpers whose brief names a row, newest first");
    let from = page.rest.text.len();
    for path in if ids.is_empty() { Vec::new() } else { helpers(s.global, s.k, &sessions, if since < f64::MAX { since } else { 0.0 }) } {
        if started.elapsed() > HELPERS_FOR || page.rest.text.len() - from > room { unread += 1; continue; }
        if !brief(&path).is_some_and(|b| names(&b, &ids, false)) { continue; }
        let Some((at, text)) = report(&path) else { continue };
        let text = page.clean(&text);
        if text.is_empty() { continue; }
        let (agent, what) = helper_name(&path);
        page.block(&format!("{} {agent}: {what}", at.get(..16).unwrap_or(&at)), &cut(&text, REPORT_CHARS, &format!("cv show {agent}")));
        n_reports += 1;
    }
    if unread > 0 { page.left.push(format!("{unread} older conversations of helpers, not read")); }

    let room = all.saturating_sub(page.rest.text.len()) / 3 * 2;
    page.part("PAGES a row or a report names");
    let from = page.rest.text.len();
    let mut n_pages = 0;
    for path in pages(&s.k.journal_dirs, &format!("{texts}\n{}", page.rest.text)) {
        let name = path.display().to_string();
        let text = fleetd_infra::fs::read_regular(&path).map(|b| page.clean(&String::from_utf8_lossy(&b))).unwrap_or_default();
        if text.is_empty() { continue; }
        // The last page that comes in gets the room that is left; less than a screen of it says nothing.
        let most = PAGE_CHARS.min(room.saturating_sub(page.rest.text.len() - from));
        if most < text.len().min(4_000) { page.left.push(name); continue; }
        page.block(&name, &cut(&text, most, &name));
        n_pages += 1;
    }

    let room = all.saturating_sub(page.rest.text.len()) / 2;
    let found = s.repo.map_or_else(Vec::new, |repo| commits(repo, &ids, &texts));
    page.part("COMMITS that name a row, or that a row names, newest first");
    let (from, mut n_commits) = (page.rest.text.len(), 0);
    for (at, sha, body) in &found {
        if page.rest.text.len() - from > room { break; }
        let body = page.clean(body);
        if body.is_empty() { continue; }
        page.rest.text.push_str(&format!("- {} {sha} {}\n", at.get(..10).unwrap_or(at), cut(&body, COMMIT_CHARS, &format!("git show {sha}"))));
        n_commits += 1;
    }
    if found.len() > n_commits { page.left.push(format!("{} commits", found.len() - n_commits)); }

    // The keepers: the one a build names, else the two who wrote the most on the rows. Their summaries' lines about them.
    let mut most: Vec<(&String, &usize)> = by.iter().collect();
    most.sort_by(|a, b| b.1.cmp(a.1));
    let keepers: Vec<Keeper> = s.keeper.map_or_else(|| most.iter().take(KEEPER_SESSIONS)
        .map(|(name, _)| Keeper { name: (*name).clone(), sessions: words.sessions(s.state_root, name).into_iter().take(1).collect() })
        .filter(|k| !k.sessions.is_empty()).collect(), |named| vec![named.clone()]);
    let said = keepers.iter().map(Keeper::said).collect::<Vec<_>>().join(", ");
    let mut n_lines = 0;
    if !said.is_empty() {
        page.part(&format!("WHAT {} KEPT OF IT over its own summaries, newest first (a line above is newer truth)", keepers.iter().map(|k| k.name.as_str()).collect::<Vec<_>>().join(" and then ")));
    }
    let mut kept: Vec<HashSet<u64>> = Vec::new();
    let (from, room, kinds) = (page.rest.text.len(), all.saturating_sub(page.rest.text.len()), keepers.iter().map(|k| k.sessions.len().min(KEEPER_SESSIONS)).sum::<usize>());
    for (at, session) in keepers.iter().flat_map(|k| k.sessions.iter().take(KEEPER_SESSIONS)).enumerate() {
        let texts = match summaries(s, session) {
            Ok(texts) => texts,
            Err(why) => { page.left.push(format!("the summaries of {session} ({why})")); continue }
        };
        for line in texts.iter().flat_map(|t| t.lines()).filter(|l| if ids.is_empty() { says(l, s.words) } else { names(l, &ids, true) }) {
            if page.rest.text.len() - from >= room / kinds * (at + 1) { break; }
            let line = page.clean(line);
            let own = shingles(&line);
            if own.len() < 6 || kept.iter().any(|k| own.intersection(k).count() * 3 > own.len().min(k.len())) { continue; }
            page.rest.text.push_str(&format!("- {}\n", line[..floor_char(&line, LINE_CHARS)].trim_start_matches(['-', '*', ' '])));
            kept.push(own);
            n_lines += 1;
        }
    }
    if !more.is_empty() {
        page.part("MORE OF THE OWNER'S WORDS, whole, oldest first");
        for (_, line) in more { page.rest.text.push_str(&format!("{line}\n")); }
    }
    Gathered {
        text: with_head(&title, &first, &stands, &page.rest),
        counts: json!({"rows": s.tasks.len() + s.rows.len(), "owner_words": n_words, "reports": n_reports, "pages": n_pages, "commits": n_commits,
            "keeper": said, "keeper_lines": n_lines}),
        left: page.left,
    }
}

/// The words a build that names nothing is about: its topic's and its `--words`.
pub(crate) fn subject_words(topic: &str, words: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for word in std::iter::once(topic).chain(words.iter().map(String::as_str))
        .flat_map(|w| w.split(|c: char| !(c.is_alphanumeric() || c == '-' || c == '_'))).map(str::to_lowercase)
    {
        if word.len() > 1 && !out.contains(&word) { out.push(word); }
    }
    out
}

fn says_one(text: &str, words: &[String]) -> bool {
    words.iter().any(|w| word_count(text, w) > 0)
}

/// A row's comments up to `until`: when, who, what.
fn comments(row: &SeedTask, until: Option<f64>) -> impl Iterator<Item = (f64, &str, &str)> {
    row.value["comments"].as_array().into_iter().flatten().filter_map(move |c| {
        let at = c["at"].as_f64().unwrap_or(0.0);
        until.is_none_or(|u| at <= u).then(|| (at, c["by"].as_str().unwrap_or("?"), c["text"].as_str().unwrap_or_default()))
    })
}

/// The rows of a subject, best first, at most eight: those whose title says every word; when no title does, those whose
/// title says one and whose title and comments say all. Each score is weighed by how long before `now` the row's newest
/// comment was written; a row far weaker than the best stays out.
pub(crate) fn choose_rows(subject: &[String], until: Option<f64>, now: f64, rows: Vec<SeedTask>) -> Vec<SeedTask> {
    let mut found: Vec<(bool, f64, f64, SeedTask)> = Vec::new();
    for row in rows {
        if until.is_some_and(|u| row.value["since"].as_f64().is_some_and(|at| at > u)) { continue; }
        let title = row.value["title"].as_str().unwrap_or_default();
        let body = comments(&row, until).map(|c| c.2).collect::<Vec<_>>().join("\n");
        let in_title: Vec<usize> = subject.iter().map(|w| word_count(title, w)).collect();
        let in_body: Vec<usize> = subject.iter().map(|w| word_count(&body, w)).collect();
        let least = |n: &[usize]| n.iter().copied().min().unwrap_or(0);
        let whole = least(&in_title) > 0;
        let score = if whole {
            (10 * least(&in_title).min(3) + least(&in_body).min(20)) as f64
        } else if in_title.iter().any(|n| *n > 0) && in_title.iter().zip(&in_body).all(|(a, b)| a + b > 0) {
            least(&in_body).min(8) as f64 / 2.0
        } else {
            continue;
        };
        let newest = comments(&row, until).map(|c| c.0).reduce(f64::max).or_else(|| row.value["since"].as_f64()).unwrap_or(0.0);
        let score = score * 0.5_f64.powf((now - newest).max(0.0) / (ROW_HALF_DAYS * 86_400.0));
        found.push((whole, score, newest, row));
    }
    if found.iter().any(|f| f.0) { found.retain(|f| f.0); }
    found.sort_by(|a, b| b.1.total_cmp(&a.1).then(b.2.total_cmp(&a.2)));
    let best = found.first().map_or(0.0, |f| f.1);
    found.into_iter().filter(|f| f.1 * 3.0 >= best).take(SUBJECT_ROWS).map(|f| f.3).collect()
}

/// An old text without the numbers of lines: `a.rs:12-40` keeps the file, "at line 88" goes.
fn ageless(text: &str) -> String {
    let digits = |s: &str| s.len() - s.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    // The bytes of "12", "12-40", "12 to 40" at the start of `s`.
    let range = |s: &str| {
        let mut n = digits(s);
        if n == 0 { return 0; }
        for dash in ["-", "\u{2013}", " to ", " and "] {
            if let Some(more) = s[n..].strip_prefix(dash).map(digits).filter(|m| *m > 0) {
                n += dash.len() + more;
                break;
            }
        }
        n
    };
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    while let Some(c) = text[at..].chars().next() {
        let rest = &text[at..];
        if c == ':' && range(&rest[1..]) > 0 {
            let name = out.rsplit(|c: char| !(c.is_ascii_alphanumeric() || "_./-".contains(c))).next().unwrap_or_default();
            if [".rs", ".py", ".go", ".ts", ".js", ".md", ".toml", ".sh"].iter().any(|e| name.ends_with(e)) {
                while let Some((sep, n)) = [":", ","].iter().find_map(|sep| text[at..].strip_prefix(*sep).map(range).filter(|n| *n > 0).map(|n| (sep.len(), n))) {
                    at += sep + n;
                }
                continue;
            }
        }
        if !out.ends_with(|c: char| c.is_alphanumeric()) {
            let found = ["lines ", "Lines ", "line ", "Line "].iter().find_map(|w| rest.strip_prefix(*w).map(range).filter(|n| *n > 0).map(|n| w.len() + n));
            if let Some(n) = found.filter(|n| !rest[*n..].starts_with(|c: char| c.is_alphanumeric())) {
                if out.ends_with("at ") { out.truncate(out.len() - 3); }
                at += n;
                if out.ends_with('(') && text[at..].starts_with(')') {
                    out.pop();
                    at += 1;
                }
                while out.ends_with(' ') && !text[at..].starts_with(|c: char| c.is_alphanumeric()) { out.pop(); }
                continue;
            }
        }
        out.push(c);
        at += c.len_utf8();
    }
    out
}

/// A file as the commit the repository stands on holds it.
fn held(repo: &str, path: &str) -> Option<String> {
    git(repo, &["show", &format!("HEAD:{path}")]).filter(|d| d.ok()).map(|d| d.out_text().to_string())
}

fn git_lines(repo: &str, args: &[&str]) -> Vec<String> {
    git(repo, args).filter(|d| d.ok()).map(|d| d.out_text().lines().filter(|l| !l.is_empty()).map(str::to_owned).collect()).unwrap_or_default()
}

/// A commit of the subject: when, sha, its message, the files it touched.
struct Commit {
    at: f64,
    sha: String,
    body: String,
    names: Vec<String>,
}

/// The commits whose first line says one of `words`, newest first.
fn subject_commits(repo: &str, words: &[String], until: Option<f64>) -> Vec<Commit> {
    // Every word is letters, digits, `-` and `_` ([`subject_words`]), so it is its own pattern.
    let grep = format!("--grep={}", words.join("|"));
    let before = until.map(|u| format!("--until=@{}", u as i64));
    let mut args = vec!["log", "-i", "-E", "-n", "400", &grep, "--format=%x1e%cI%x1f%h%x1f%B%x1f", "--name-only"];
    args.extend(before.as_deref());
    args.extend(["HEAD", "--"]);
    let Some(done) = git(repo, &args).filter(|d| d.ok()) else { return Vec::new() };
    let mut out: Vec<Commit> = done.out_text().split('\u{1e}').filter_map(|one| {
        let mut parts = one.splitn(4, '\u{1f}');
        let (at, sha, body, names) = (parts.next()?, parts.next()?, own_words(parts.next()?)?, parts.next()?);
        says_one(body.lines().next().unwrap_or_default(), words).then(|| Commit {
            at: parse_iso(Some(&json!(at))).unwrap_or(0.0),
            sha: sha.to_owned(),
            names: names.lines().filter(|l| !l.is_empty()).map(str::to_owned).collect(),
            body,
        })
    }).collect();
    out.truncate(SUBJECT_COMMITS);
    out
}

/// The files of the subject: named after it, and of those the most touched by its commits.
fn subject_files(tracked: &[String], words: &[String], commits: &[Commit]) -> Vec<String> {
    let mut touched: BTreeMap<&str, usize> = BTreeMap::new();
    for name in commits.iter().flat_map(|c| &c.names) { *touched.entry(name).or_default() += 1; }
    let there: HashSet<&str> = tracked.iter().map(String::as_str).collect();
    let mut files: Vec<(&str, usize)> = touched.into_iter()
        .filter(|(f, _)| there.contains(f) && says_one(f, words) && !f.contains("test") && !f.contains("fixture")).collect();
    files.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
    files.into_iter().map(|(f, _)| f.to_owned()).collect()
}

/// What a file says of itself, and its functions with their lines as they are now, in at most about `room` bytes.
fn places(path: &str, body: &str, room: usize) -> String {
    let mark = if path.ends_with(".rs") { "//!" } else if path.ends_with(".py") || path.ends_with(".sh") { "#" } else { "//" };
    let head: Vec<&str> = body.lines().skip_while(|l| l.starts_with("#!")).map_while(|l| l.strip_prefix(mark)).map(|l| l.strip_prefix(' ').unwrap_or(l)).collect();
    let mut names = Vec::new();
    for (at, line) in body.lines().enumerate() {
        let mut line = line.trim_start();
        if line.starts_with("mod tests") || line.starts_with("pub mod tests") { break; }
        if let Some(rest) = line.strip_prefix("pub") {
            line = rest.strip_prefix('(').and_then(|r| r.split_once(')').map(|(_, r)| r)).unwrap_or(rest).trim_start();
        }
        for skip in ["const ", "async ", "unsafe "] { line = line.strip_prefix(skip).unwrap_or(line); }
        let Some(rest) = ["fn ", "def ", "func "].iter().find_map(|k| line.strip_prefix(k)) else { continue };
        let name: String = rest.chars().take_while(|c| c.is_alphanumeric() || *c == '_').collect();
        if !name.is_empty() { names.push(format!("{name} {}", at + 1)); }
    }
    // The functions take their share first, the head comment what is left; each says where it is cut.
    let names = names.join(", ");
    let end = floor_char(&names, NAMES_CHARS.min(room));
    let mut functions = String::new();
    if end > 0 {
        let more = if end < names.len() { " [more: read the file]" } else { "" };
        functions = format!("Functions and today's lines: {}{more}\n", &names[..end]);
    }
    if head.is_empty() { return functions; }
    let most = HEAD_CHARS.min(room.saturating_sub(functions.len()));
    format!("What the file says of itself:\n{}\n{functions}", cut(&ageless(&head.join("\n")), most, path))
}

/// The sections of the repository's documents whose heading says the subject, and how many did not fit.
fn sections(repo: &str, words: &[String], page: &mut Page) -> (Vec<(String, String)>, usize) {
    let pattern = format!("^#{{1,6}} .*({})", words.join("|"));
    let files = git_lines(repo, &["grep", "-l", "-i", "-E", "-e", &pattern, "HEAD", "--", "*.md"]);
    let (mut out, mut used, mut left) = (Vec::new(), 0, 0);
    let past = |f: &str| { let f = f.to_lowercase(); ["changelog", "design", "plan"].iter().any(|w| f.contains(w)) };
    for file in files.iter().filter_map(|f| f.strip_prefix("HEAD:")).filter(|f| !past(f)).take(DOC_FILES) {
        let Some(body) = held(repo, file) else { continue };
        let mut found: Vec<(usize, Vec<&str>)> = Vec::new();
        let (mut open, mut fenced) = (false, false);
        for line in body.lines() {
            if line.starts_with("```") { fenced = !fenced; }
            let level = line.len() - line.trim_start_matches('#').len();
            if !fenced && level > 0 && line[level..].starts_with(' ') {
                open &= found.last().is_some_and(|f| level > f.0);
                if !open && says_one(line, words) {
                    found.push((level, Vec::new()));
                    open = true;
                }
            }
            if let Some(section) = found.last_mut().filter(|_| open) { section.1.push(line); }
        }
        for (_, lines) in found {
            if used >= DOCS_BYTES { left += 1; continue; }
            let text = page.clean(&ageless(&lines.join("\n")));
            let text = cut(&text, SECTION_CHARS.min(DOCS_BYTES - used), file);
            if text.is_empty() { continue; }
            used += text.len();
            out.push((file.to_owned(), text));
        }
    }
    (out, left)
}

/// One dated text of the page: a row's comment (part 0), a helper's report (1) or a commit (2).
struct Item {
    part: usize,
    at: f64,
    row: usize,
    who: String,
    text: String,
}

fn day(at: f64) -> String {
    epoch_ts(at).chars().take(16).collect::<String>().replace('T', " ")
}

/// The page of a subject, read whole: where things are today, then the rows, reports and commits newest first, then the
/// documents. Empty when no row and no commit says the subject.
fn subject_page(s: &Sources<'_>, words: &Words) -> Gathered {
    let repo = s.repo.filter(|r| Path::new(r).is_dir());
    let tracked = repo.map_or_else(Vec::new, |r| git_lines(r, &["ls-tree", "-r", "--name-only", "HEAD"]));
    // A word that names most files says nothing of which files, commits and documents are the subject's.
    let mut choosing: Vec<String> = s.subject.iter().filter(|w| tracked.iter().filter(|f| word_count(f, w) > 0).count() * 2 <= tracked.len()).cloned().collect();
    if choosing.is_empty() { choosing = s.subject.to_vec(); }
    let ids: Vec<String> = s.tasks.iter().filter_map(|t| t.value["id"].as_str().map(str::to_owned)).collect();
    let mut found = repo.map_or_else(Vec::new, |r| subject_commits(r, &choosing, s.until));
    let files = subject_files(&tracked, &choosing, &found);
    let mut page = Page::default();
    if ids.is_empty() && found.is_empty() {
        return Gathered { left: vec![format!("no row and no commit says {}", s.subject.join(", "))], ..Gathered::default() };
    }

    let mut items: Vec<Item> = Vec::new();
    for (row, task) in s.tasks.iter().enumerate() {
        items.extend(comments(task, s.until).map(|(at, by, text)| Item { part: 0, at, row, who: by.to_owned(), text: text.to_owned() }));
    }
    let names_by: BTreeSet<&str> = s.tasks.iter().flat_map(|t| t.value["by"].as_array().into_iter().flatten()).filter_map(Value::as_str)
        .map(|name| name.trim_start_matches('@').split('/').next().unwrap_or(name)).filter(|n| !n.is_empty()).collect();
    let sessions: BTreeSet<String> = names_by.into_iter().flat_map(|name| words.sessions(s.state_root, name)).collect();
    let since = s.tasks.iter().filter_map(|t| t.value["since"].as_f64()).fold(f64::MAX, f64::min);
    let (started, mut read, mut unread) = (Instant::now(), 0, 0);
    for path in if ids.is_empty() { Vec::new() } else { helpers(s.global, s.k, &sessions, if since < f64::MAX { since } else { 0.0 }) } {
        if started.elapsed() > HELPERS_FOR || read > SUBJECT_BYTES { unread += 1; continue; }
        if !brief(&path).is_some_and(|b| names(&b, &ids, false)) { continue; }
        let (agent, what) = helper_name(&path);
        let long = spoken(&path, LONG_TAIL).into_iter().filter(|(_, t)| t.len() >= LONG_TEXT)
            .filter_map(|(at, text)| Some((parse_iso(Some(&json!(at)))?, text)))
            .filter(|(at, _)| s.until.is_none_or(|u| *at <= u)).take(LONG_TEXTS);
        for (at, text) in long {
            let text = cut(&text, LONG_CHARS, &format!("cv show {agent}"));
            read += text.len();
            items.push(Item { part: 1, at, row: 0, who: format!("{agent}: {what}"), text });
        }
    }
    if unread > 0 { page.left.push(format!("{unread} older conversations of helpers, not read")); }
    // The commits that name a chosen row, and those its comments and reports name by sha alone.
    if let Some(repo) = repo.filter(|_| !ids.is_empty()) {
        let texts = items.iter().map(|i| i.text.as_str()).collect::<Vec<_>>().join("\n");
        for (at, sha, body) in commits(repo, &ids, &texts) {
            let at = parse_iso(Some(&json!(at))).unwrap_or(0.0);
            if s.until.is_none_or(|u| at <= u) && !found.iter().any(|c| c.sha == sha) { found.push(Commit { at, sha, body, names: Vec::new() }); }
        }
    }
    items.extend(found.into_iter().map(|c| Item { part: 2, at: c.at, row: 0, who: c.sha, text: c.body }));

    // Newest first, so a line said twice stands at its newest place.
    items.sort_by(|a, b| b.at.total_cmp(&a.at));
    for item in &mut items {
        let (who, text) = (&item.who, page.clean(&ageless(&item.text)));
        item.text = match item.part {
            // A word or two of a comment says nothing.
            0 if text.len() > 60 => format!("- {} {who}: {text}\n", day(item.at)),
            1 if !text.is_empty() => format!("### {}Z {who}\n{text}\n", day(item.at)),
            2 if !text.is_empty() => format!("- {} {who} {}\n", day(item.at).get(..10).unwrap_or_default(), cut(&text, COMMIT_CHARS, &format!("git show {who}")).replace('\n', "\n  ")),
            _ => String::new(),
        };
    }
    items.retain(|i| !i.text.is_empty());

    let head = repo.and_then(|r| git_lines(r, &["rev-parse", "--short=8", "HEAD"]).pop()).unwrap_or_default();
    let mut out = format!(
        "What was learned about {}, gathered {} UTC for an agent that goes on with this work{}. You are its expert now.\nNewest first; where two lines disagree, the one with the later date holds. Places are given by name: a line number in an old text is out of date by birth, so old texts have none; the numbers in part 1 were read today.\nA count, a version or the state of a row is as of the date beside it: look it up again before you use it.\n",
        s.subject.join(" "), day(s.now), s.until.map_or_else(String::new, |u| format!(", holding nothing later than {} UTC", day(u))),
    );
    let (mut named, from) = (Vec::new(), out.len());
    if let Some(repo) = repo {
        for file in files {
            if named.len() == SUBJECT_FILES { break; }
            let Some(body) = held(repo, &file) else { continue };
            // The heading, the file's line and the words around a cut are not the file's.
            let room = PLACES_CHARS.saturating_sub(out.len() - from + 300);
            if room < 500 {
                page.left.push(format!("the places of {file}"));
                continue;
            }
            let text = page.clean(&places(&file, &body, room));
            // A file that says nothing of itself and has no function gives no place.
            if text.is_empty() { continue; }
            if named.is_empty() { out.push_str(&format!("\n## 1. THE PLACES AS THEY STAND TODAY (commit {head})\n")); }
            out.push_str(&format!("### {file}\n{text}\n"));
            named.push(file);
        }
    }
    let (docs, docs_left) = repo.map_or_else(Default::default, |r| sections(r, &choosing, &mut page));
    let mut said = String::new();
    if !docs.is_empty() {
        said.push_str("\n## 5. WHAT THE DOCUMENTS OF THE REPOSITORY SAY TODAY\n");
        for (file, text) in &docs { said.push_str(&format!("From {file}:\n{text}\n")); }
    }
    if docs_left > 0 { page.left.push(format!("{docs_left} sections of documents")); }

    let rows: Vec<String> = s.tasks.iter().map(|t| {
        let word = |key: &str| t.value[key].as_str().unwrap_or_default();
        // How a row stands is today's, so a page held to a time says nothing of it.
        let state = if s.until.is_some() || word("status").is_empty() { String::new() } else { format!(" [{}]", word("status")) };
        format!("### {}{state} {}\n", word("id"), ageless(&page.clean(word("title"))))
    }).collect();
    let titles = ["2. THE ROWS: what was asked and found, newest first", "3. REPORTS of those who did the work, newest first", "4. WHAT CHANGED AND WHY, from the commits, newest first"];
    let fixed = out.len() + said.len() + rows.iter().map(String::len).sum::<usize>() + titles.iter().map(|t| t.len() + 5).sum::<usize>();
    let lens: Vec<usize> = (0..3).map(|p| items.iter().filter(|i| i.part == p).map(|i| i.text.len()).sum()).collect();
    let most = share(&lens, s.room.min(SUBJECT_BYTES).saturating_sub(fixed));
    // Each part takes its newest until its share is full; all that is older stays out.
    let (mut used, mut out_of) = ([0_usize; 3], [0_usize; 3]);
    items.retain(|i| {
        used[i.part] = used[i.part].saturating_add(i.text.len());
        let fits = used[i.part] <= most;
        if !fits { out_of[i.part] += 1; }
        fits
    });
    for (n, what) in out_of.iter().zip(["older comments of rows", "older reports", "older commits"]) {
        if *n > 0 { page.left.push(format!("{n} {what}")); }
    }

    if !rows.is_empty() {
        out.push_str(&format!("\n## {}\n", titles[0]));
        // The row with the newest comment first; one with none last.
        let mut order: Vec<usize> = items.iter().filter(|i| i.part == 0).map(|i| i.row).collect();
        order.extend(0..rows.len());
        let mut done = HashSet::new();
        for row in order.into_iter().filter(|r| done.insert(*r)) {
            out.push_str(&rows[row]);
            for item in items.iter().filter(|i| i.part == 0 && i.row == row) { out.push_str(&item.text); }
        }
    }
    for (part, title) in titles.iter().enumerate().skip(1) {
        if items.iter().any(|i| i.part == part) {
            out.push_str(&format!("\n## {title}\n"));
            for item in items.iter().filter(|i| i.part == part) { out.push_str(&item.text); }
        }
    }
    out.push_str(&said);
    let count = |part: usize| items.iter().filter(|i| i.part == part).count();
    let out = out.trim_end().to_owned();
    Gathered {
        counts: json!({"rows": ids.len(), "row_ids": ids, "reports": count(1), "commits": count(2), "files": named, "documents": docs.len(), "bytes": out.len()}),
        text: out,
        left: page.left,
    }
}
