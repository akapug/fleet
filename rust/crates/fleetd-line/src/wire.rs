//! The home's door, version 1, as this side sees it: what it says there, and the one way it is asked. The shapes are the
//! home's own (fleetd_room::wire).

use crate::Agents;
use fleetd_infra::curlcfg::curl_quote;
use fleetd_room::wire::{AgentsView, HomeView, PageView, PostBody, ProjectView, Shown};
use fleetd_room::{Kind, Said};
use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{sync_channel, Receiver};
use std::time::{Duration, Instant};

/// All a Fleet may read, a page at a time.
pub const HISTORY: &str = "/v1/fleet/events";
/// No event and no answer is longer; one that is ends the connection.
const LONGEST: u64 = 8 << 20;
/// A home that let one call of a line wait in vain is not asked anything else for so long: its thread is free for the questions
/// that hang on that home's word (waiting.rs).
const QUIET: Duration = Duration::from_secs(12);
thread_local! { static SILENT: std::cell::Cell<Option<Instant>> = const { std::cell::Cell::new(None) }; }
/// What stands where the line's own key stood.
const BLANK: &str = "[key left out]";

fn said(request_id: String, work: &str, said: Said) -> PostBody {
    PostBody { request_id, said: Said { work_id: Some(work.into()), ..said }, mark: None }
}

/// "We have it": the home gives a piece of work to the first Fleet that says so. `after` so many of the same person's, which
/// the page says beside it. That post has an id of its own: one id with two wordings would be refused as no repeat.
pub fn accept(work: &str, after: usize) -> PostBody {
    let (id, body) = if after == 0 { (format!("accept-{work}"), None) } else { (format!("accept-after-{work}"), Some(format!("after {after} earlier questions of yours"))) };
    said(id, work, Said { kind: Kind::Work, state: Some(ACCEPTED.into()), body, ..Said::default() })
}
pub const ACCEPTED: &str = "accepted";

/// What an agent says first: a message of its own, under no question and about no piece of work.
pub fn first(request_id: String, agent: &str, body: &str, calls: Vec<String>) -> PostBody {
    let mentions = (!calls.is_empty()).then_some(calls);
    PostBody { request_id, said: Said { kind: Kind::Message, agent_id: Some(agent.into()), body: Some(body.into()), mentions, ..Said::default() }, mark: None }
}

/// The answer; it ends the piece of work. Those it `calls` get it as a question of their own.
pub fn reply(work: &str, to: &str, body: &str, calls: Vec<String>) -> PostBody {
    let mentions = (!calls.is_empty()).then_some(calls);
    said(format!("reply-{work}"), work, Said { reply_to: Some(to.into()), body: Some(body.into()), mentions, ..Said::default() })
}

/// What its agent says after that, in our row `row`: one message more under the question. Those it `calls` get it as the
/// answer's do: the work is over, so the home counts a circle of agents by the two of them, hour by hour.
pub fn further(work: &str, row: &str, to: &str, body: &str, calls: Vec<String>) -> PostBody {
    PostBody { request_id: format!("{FURTHER}{row}"), ..reply(work, to, body, calls) }
}
pub(crate) const FURTHER: &str = "further-";

/// Ends a piece of work without an answer, and says why: this Fleet's words, never put in the agent's mouth.
pub fn closed(work: &str, why: &str) -> PostBody {
    said(format!("closed-{work}"), work, Said { kind: Kind::Work, state: Some("closed".into()), body: Some(why.into()), ..Said::default() })
}

/// Words about a piece of work that stays open: a message under the question, which ends nothing, so the answer still goes as ever.
pub fn meanwhile(work: &str, agent: &str, to: &str, body: &str) -> PostBody {
    let said = Said { kind: Kind::Message, agent_id: Some(agent.into()), reply_to: Some(to.into()), body: Some(body.into()), ..Said::default() };
    PostBody { request_id: format!("quiet-{work}"), said, mark: None }
}

/// Words from the home, as one part of a path or a query: letters that need no other form stay as they are.
pub(crate) fn enc(s: &str) -> String {
    s.bytes().map(|b| match b {
        b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
        _ => format!("%{b:02X}"),
    }).collect()
}

/// A post as it stands there now.
#[derive(serde::Deserialize)]
pub struct Posted {
    pub event: Shown,
}

/// What the home answered: its status, 0 for none, and what it said, when that reads.
pub type Got<T> = (u16, Option<T>);

/// The project a line joins, of those its home shows: a key opens one, whatever it is called there.
pub(crate) fn joined(projects: &[ProjectView], name: &str) -> Option<usize> {
    projects.iter().position(|p| [&p.id, &p.name].iter().any(|w| w.eq_ignore_ascii_case(name))).or((projects.len() == 1).then_some(0))
}

/// A home, as a line asks it.
pub trait Home {
    fn post(&self, room: &str, post: &PostBody) -> Got<Posted>;
    /// The same, with the home's own words where it did not take the post; empty where it said none.
    fn post_said(&self, room: &str, post: &PostBody) -> (u16, Option<Posted>, String) {
        let (status, posted) = self.post(room, post);
        (status, posted, String::new())
    }
    /// What this Fleet may see: its project there, the rooms and the agents.
    fn names(&self) -> Got<HomeView>;
    /// The same, with the home's own words where it refused (403 and after): one line, at most 200 letters, control characters out, and never a key of ours.
    fn names_said(&self) -> (u16, Option<HomeView>, String) {
        let (status, view) = self.names();
        (status, view, String::new())
    }
    /// "These are our agents in it", all of them: one that is missing is there no more. A home that knows no such word
    /// (404) keeps those that its owner let in.
    /// `machine` is the public key of this computer, which the home shows the others in the room.
    fn agents(&self, seats: &Agents, machine: Option<&str>) -> Got<AgentsView>;
    /// The message `root` with the newest answers under it.
    fn thread(&self, room: &str, root: &str) -> Got<PageView>;
    /// One page of `history`, the newest first; `before` goes back from it.
    fn page(&self, history: &str, before: Option<&str>) -> Got<PageView>;
    /// The one message `id` of `project` as it is now, how its words came and what its writer is there now; what we may not
    /// read, and what is gone, is not in the answer. A home without that address says 404. Whoever asks waits seconds for it.
    fn message(&self, project: &str, id: &str) -> Got<Value>;
    /// The signed word of a home whose room went elsewhere. A home without that address says 404.
    fn moved(&self, _machine: &[u8; 32]) -> Got<Value> { (404, None) }
    /// Only the saved old home, authenticated as the same line, can answer for a completed return.
    fn returned(&self, _old: &Curl, _machine: &[u8; 32], _id: &str) -> Got<Value> { (0, None) }
    /// Asks the home at `new` for our key to its project `project`, signed with this computer's key.
    fn follow_key(&self, _new: &str, _project: &str, _seed: &[u8; 32]) -> Got<Value> { (0, None) }
    /// Which key of ours this home is asked with: a mark that changes with it and tells nothing of it. None: with none.
    fn key_mark(&self) -> Option<String> { None }
}

/// The home by its address, asked with curl as Fleet's other calls out of the house are. The key goes in by curl's own
/// standard input: it stands in no argument, no file and no log.
#[derive(Clone)]
pub struct Curl {
    pub url: String,
    pub key: String,
}

impl Curl {
    fn move_poll(&self, machine: &[u8; 32], id: Option<&str>) -> Got<Value> {
        self.heard(|| {
            let (cmd, mut config) = self.ask("/v1/fleet/move", None);
            let key = fleetd_infra::crypto::hex_encode(machine);
            let suffix = id.map_or_else(String::new, |id| format!(" {id}"));
            config.extend_from_slice(format!("header = \"Fleet-Follow: 2 {key}{suffix}\"\n").as_bytes());
            let (status, reply, _) = self.send_for_said(30, cmd, &config);
            (status, reply)
        })
    }

    fn ask(&self, path: &str, body: Option<&str>) -> (Command, Vec<u8>) {
        let mut config = Vec::new();
        let mut line = |name: &str, value: &str| {
            config.extend_from_slice(name.as_bytes());
            config.extend_from_slice(b" = ");
            curl_quote(&mut config, value.as_bytes());
            config.push(b'\n');
        };
        line("url", &format!("{}{path}", self.url));
        line("header", &format!("Authorization: Bearer {}", self.key));
        line("header", "Fleet-Core: 1");
        if let Some(body) = body {
            line("header", "Content-Type: application/json");
            // Whatever goes to the room comes through here. An agent that is asked for the file its key stands in may write
            // it out, and no line carries its own key to the people in the room. Only as it is written: not spelled another way.
            line("data-binary", &if self.key.is_empty() { body.into() } else { body.replace(&self.key, BLANK) });
        }
        let mut cmd = Command::new("curl");
        // No address of another scheme and no redirect: the key goes to the home the setting names, or nowhere.
        cmd.args(["-q", "--silent", "--globoff", "--proto", if self.url.starts_with("https") { "=https" } else { "=http" }, "--connect-timeout", "10", "--config", "-"])
            .env_clear().env("PATH", "/usr/local/bin:/usr/bin:/bin");
        (cmd, config)
    }

    fn call<T: DeserializeOwned>(&self, path: &str, body: Option<&str>) -> Got<T> {
        self.call_for(30, path, body)
    }

    /// One call of the line's own thread, or at once no answer after one that waited in vain.
    fn heard<T>(&self, call: impl FnOnce() -> Got<T>) -> Got<T> {
        if SILENT.get().is_some_and(|at| at.elapsed() < QUIET) { return (0, None); }
        Curl::timed(call)
    }

    fn heard_said<T>(&self, call: impl FnOnce() -> (u16, Option<T>, String)) -> (u16, Option<T>, String) {
        if SILENT.get().is_some_and(|at| at.elapsed() < QUIET) { return (0, None, String::new()); }
        let (began, (status, said, why)) = (Instant::now(), call());
        SILENT.set((status == 0 && began.elapsed().as_secs() >= 3).then(Instant::now));
        (status, said, why)
    }

    fn timed<T>(call: impl FnOnce() -> Got<T>) -> Got<T> {
        let (began, got) = (Instant::now(), call());
        SILENT.set((got.0 == 0 && began.elapsed().as_secs() >= 3).then(Instant::now));
        got
    }

    pub(crate) fn call_for<T: DeserializeOwned>(&self, seconds: u64, path: &str, body: Option<&str>) -> Got<T> {
        let (status, said, _) = self.call_for_said(seconds, path, body);
        (status, said)
    }

    /// One call, keeping what the home said of a refusal in its own words: `error`, `why` or `message` of its JSON, or its plain body as it came (the console answers a stranger in plain text).
    pub(crate) fn call_for_said<T: DeserializeOwned>(&self, seconds: u64, path: &str, body: Option<&str>) -> (u16, Option<T>, String) {
        let (cmd, config) = self.ask(path, body);
        self.send_for_said(seconds, cmd, &config)
    }

    fn send_for_said<T: DeserializeOwned>(&self, seconds: u64, mut cmd: Command, config: &[u8]) -> (u16, Option<T>, String) {
        cmd.args(["--max-time", &seconds.to_string(), "--write-out", "\n%{http_code}"]);
        let got = fleetd_infra::child::capped(&mut cmd, Some(config), Duration::from_secs(seconds + 5), LONGEST as usize);
        let Some(text) = got.ok().filter(|got| got.ok()).map(|got| got.out_text()) else { return (0, None, String::new()) };
        let (text_body, status) = text.rsplit_once('\n').unwrap_or_default();
        let status = status.parse().unwrap_or(0);
        let said = serde_json::from_str::<Value>(text_body).ok();
        let words = ["error", "why", "message"].iter().filter_map(|k| said.as_ref().and_then(|said| said[*k].as_str())).collect::<Vec<_>>().join(": ");
        let words = if words.is_empty() { text_body.trim().to_owned() } else { words };
        // The key is never echoed: whatever the home repeats of it stands here as the mark of a blank one.
        let words = words.replace(&self.key, BLANK).chars().filter(|c| !c.is_control()).collect::<String>()
            .split_whitespace().collect::<Vec<_>>().join(" ").chars().take(200).collect();
        (status, said.and_then(|said| serde_json::from_value(said).ok()), if (200..300).contains(&status) { String::new() } else { words })
    }

    /// No road of this Fleet took the notice of these cards: the home rings the person whose key this is. -> how many devices of
    /// his it reached. A home without that address says 404.
    /// `room`: the one there where they stand, for the page that opens and whether he made it quiet.
    pub fn ring(&self, request_id: &str, cards: &[&str], room: Option<&str>) -> Got<u64> {
        let (status, said) = self.call_for::<Value>(15, "/v1/fleet/ring", Some(&json!({"request_id": request_id, "cards": cards, "room": room}).to_string()));
        (status, said.and_then(|said| said["rang"].as_u64()))
    }

    /// One page of a room, or of the thread under `root` in it: the newest, or the one before `before`.
    pub(crate) fn rows(&self, room: &str, root: Option<&str>, before: Option<&str>, limit: usize) -> Got<PageView> {
        let thread = root.map(|root| format!("/{}/thread", enc(root))).unwrap_or_default();
        self.call(&format!("/v1/rooms/{}/events{thread}?limit={limit}{}", enc(room), before.map(|b| format!("&before={}", enc(b))).unwrap_or_default()), None)
    }

    /// The native events cursor belongs to the home. A missing mode or cursor is not an empty result.
    pub(crate) fn search_room(&self, room: &str, words: &str, meaning: bool, before: Option<&str>, until: Instant, left: &mut usize) -> Result<PageView, &'static str> {
        let (mode, limit) = if meaning { ("meaning", 20) } else { ("exact", 200) };
        let mut body = json!({"mode":mode, "words":words, "limit":limit});
        if let Some(cursor) = before { body["before"] = cursor.into(); }
        let (mut cmd, config) = self.ask(&format!("/v1/rooms/{}/search", enc(room)), Some(&body.to_string()));
        let time = until.saturating_duration_since(Instant::now());
        let short = "search incomplete: time or byte limit reached";
        *left = left.checked_sub(config.len()).ok_or(short)?;
        if time.as_millis() == 0 || *left == 0 { return Err(short); }
        cmd.args(["--max-time", &format!("{:.3}", time.as_secs_f64()), "--write-out", "\n%{http_code}"]);
        let got = fleetd_infra::child::capped(&mut cmd, Some(&config), time, *left).map_err(|_| short)?;
        if !got.ok() || Instant::now() >= until { return Err("does not answer or exceeded the search budget"); }
        *left = left.checked_sub(got.out.len()).ok_or(short)?;
        let unsupported = if meaning { "meaning search unsupported or refused" } else { "exact search unsupported or refused" };
        if got.out.ends_with(b"\n503") { return Err("does not answer now"); }
        let text = got.out.strip_suffix(b"\n200").ok_or(unsupported)?;
        let page: Value = serde_json::from_slice(text).map_err(|_| unsupported)?;
        if page["mode"] != mode || page.get("older").is_none() || (meaning && !page["older"].is_null()) { return Err(unsupported); }
        serde_json::from_value(page).map_err(|_| unsupported)
    }

    /// One claim or answer. Unlike ordinary room posts, nothing retries or outlives the turn.
    pub(crate) fn voice<T: DeserializeOwned>(&self, path: &str, body: Option<&str>, until: fleetd_infra::time::Deadline) -> Option<T> {
        let (mut cmd, mut config) = self.ask(path, body);
        config.extend_from_slice(b"header = \"Cache-Control: no-store\"\n");
        let left = until.remaining();
        if left.as_millis() == 0 { return None; }
        cmd.args(["--max-time", &format!("{:.3}", left.as_secs_f64()), "--write-out", "\n%{http_code}"]);
        let got = fleetd_infra::child::capped(&mut cmd, Some(&config), left, 2 << 20).ok()?;
        if !got.ok() || until.remaining().is_zero() { return None; }
        serde_json::from_slice(got.out.strip_suffix(b"\n200")?).ok()
    }

    /// `POST NEW/auth/take-in/follow`, as the new home reads it (the words it takes a computer in by): no key of ours goes with
    /// it, and what it answers holds one, so nothing of it is logged.
    fn signed_follow(new: &str, project: &str, seed: &[u8; 32]) -> Got<Value> {
        let Some((scheme, rest)) = new.split_once("://") else { return (0, None) };
        let origin = format!("{scheme}://{}", rest.split('/').next().unwrap_or_default());
        let (path, body) = ("/auth/take-in/follow", json!({"project": project}).to_string());
        let time = (fleetd_infra::time::now_epoch() as i64).to_string();
        let words = format!("fleet-take-in/1\n{origin}\nPOST\n{path}\n{time}\n{}", fleetd_infra::crypto::sha256_hex(body.as_bytes()));
        let hex = fleetd_infra::crypto::hex_encode;
        let mut config = Vec::new();
        let mut line = |name: &str, value: &str| {
            config.extend_from_slice(name.as_bytes());
            config.extend_from_slice(b" = ");
            curl_quote(&mut config, value.as_bytes());
            config.push(b'\n');
        };
        line("url", &format!("{origin}{path}"));
        line("header", "Content-Type: application/json");
        line("header", &format!("x-hub-key: {}", hex(&fleetd_infra::crypto::ed25519_public_key(seed))));
        line("header", &format!("x-hub-time: {time}"));
        line("header", &format!("x-hub-signature: {}", hex(&fleetd_infra::crypto::ed25519_sign(seed, words.as_bytes()))));
        line("data-binary", &body);
        let mut cmd = Command::new("curl");
        cmd.args(["-q", "--silent", "--globoff", "--proto", if scheme == "https" { "=https" } else { "=http" }, "--connect-timeout", "10", "--max-time", "30", "--write-out", "\n%{http_code}", "--config", "-"])
            .env_clear().env("PATH", "/usr/local/bin:/usr/bin:/bin");
        let got = fleetd_infra::child::capped(&mut cmd, Some(&config), Duration::from_secs(35), 64 << 10);
        let Some(text) = got.ok().filter(|got| got.ok()).map(|got| got.out_text()) else { return (0, None) };
        let (body, status) = text.rsplit_once('\n').unwrap_or_default();
        (status.parse().unwrap_or(0), serde_json::from_str(body).ok())
    }

    /// The open connection, from `after` on; `speech` says that this line takes spoken turns.
    pub(crate) fn follow_stream(&self, after: &str, speech: bool) -> std::io::Result<Stream> {
        let (mut cmd, mut config) = self.ask(&format!("/v1/stream?after={}", enc(after)), None);
        if speech { config.extend_from_slice(b"header = \"Fleet-Voice: 1\"\n"); }
        let mut child = cmd.args(["--no-buffer", "--include"]).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn()?;
        let (stdin, out) = (child.stdin.take(), child.stdout.take());
        let (tx, lines) = sync_channel(64);
        let stream = Stream { child, lines };
        stdin.ok_or(std::io::ErrorKind::BrokenPipe)?.write_all(&config)?;
        let mut out = BufReader::new(out.ok_or(std::io::ErrorKind::BrokenPipe)?);
        std::thread::Builder::new().name("fleetd-room-read".into()).spawn(move || loop {
            let mut line = Vec::new();
            match (&mut out).take(LONGEST).read_until(b'\n', &mut line) {
                Ok(_) if line.last() == Some(&b'\n') => {}
                _ => break,
            }
            if tx.send(String::from_utf8_lossy(&line).trim_end_matches(['\r', '\n']).to_owned()).is_err() {
                break;
            }
        })?;
        Ok(stream)
    }
}

impl Home for Curl {
    fn key_mark(&self) -> Option<String> {
        (!self.key.is_empty()).then(|| fleetd_infra::crypto::sha256_hex(format!("fleet-line-key\0{}", self.key).as_bytes())[..16].to_owned())
    }
    fn moved(&self, machine: &[u8; 32]) -> Got<Value> {
        self.move_poll(machine, None)
    }
    fn returned(&self, old: &Curl, machine: &[u8; 32], id: &str) -> Got<Value> {
        if !fleetd_infra::crypto::is_lower_hex(id, 32) { return (0, None); }
        old.move_poll(machine, Some(id))
    }
    fn follow_key(&self, new: &str, project: &str, seed: &[u8; 32]) -> Got<Value> { Curl::signed_follow(new, project, seed) }
    fn post(&self, room: &str, post: &PostBody) -> Got<Posted> {
        let (status, posted, _) = self.post_said(room, post);
        (status, posted)
    }
    fn post_said(&self, room: &str, post: &PostBody) -> (u16, Option<Posted>, String) {
        let Ok(body) = serde_json::to_string(post) else { return (0, None, String::new()) };
        let (status, said) = self.heard(|| self.call::<Value>(&format!("/v1/rooms/{}/events", enc(room)), Some(&body)));
        let words = |said: &Value| ["error", "why", "message"].iter().filter_map(|k| said[*k].as_str()).collect::<Vec<_>>().join(": ").chars().take(200).collect();
        let why = said.as_ref().filter(|_| !(200..=299).contains(&status)).map(words).unwrap_or_default();
        (status, said.and_then(|said| serde_json::from_value(said).ok()), why)
    }
    fn names(&self) -> Got<HomeView> {
        self.heard(|| self.call("/v1/home", None))
    }
    fn names_said(&self) -> (u16, Option<HomeView>, String) {
        self.heard_said(|| self.call_for_said::<HomeView>(30, "/v1/home", None))
    }
    fn agents(&self, seats: &Agents, machine: Option<&str>) -> Got<AgentsView> {
        // Whose agent it is stands beside one of another project alone; a home that has no use for the word passes it over.
        let list: Vec<Value> = seats.iter().map(|(seat, of)| match of {
            Some(of) if !of.is_empty() => json!({"id": seat, "name": seat, "project": of}),
            _ => json!({"id": seat, "name": seat}),
        }).collect();
        let mut said = json!({"agents": list});
        if let Some(key) = machine {
            said["machine"] = key.into();
        }
        self.heard(|| self.call("/v1/fleet/agents", Some(&said.to_string())))
    }
    fn thread(&self, room: &str, root: &str) -> Got<PageView> {
        self.heard(|| self.rows(room, Some(root), None, 50))
    }
    fn page(&self, history: &str, before: Option<&str>) -> Got<PageView> {
        self.heard(|| self.call(&format!("{history}?limit=50{}", before.map(|b| format!("&before={}", enc(b))).unwrap_or_default()), None))
    }
    fn message(&self, project: &str, id: &str) -> Got<Value> {
        Curl::timed(|| self.call_for(5, &format!("/groupchat/{}/messages-by-ids?ids={}", enc(project), enc(id)), None))
    }
}

/// The lines of one open connection; it closes when this goes.
pub struct Stream {
    child: Child,
    pub lines: Receiver<String>,
}

impl Drop for Stream {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// What came over an open connection.
#[derive(Debug, PartialEq)]
pub enum Came {
    /// The status in the answer's head, when it is no 200.
    Refused(u16),
    Frame { id: Option<String>, event: String, data: Value },
}

/// Reads an answer with its head, then text/event-stream, line by line. A frame cut before its empty line never comes out.
#[derive(Default)]
pub struct Reader {
    past_head: bool,
    id: Option<String>,
    event: String,
    data: String,
    too_long: bool,
}

impl Reader {
    /// The answer's head is over, and it was a yes.
    pub fn open(&self) -> bool {
        self.past_head
    }

    pub fn line(&mut self, line: &str) -> Option<Came> {
        if !self.past_head {
            self.past_head = line.is_empty();
            let status = line.strip_prefix("HTTP/").and_then(|l| l.split_whitespace().nth(1)).and_then(|s| s.parse().ok());
            return status.filter(|s| *s != 200).map(Came::Refused);
        }
        if line.is_empty() {
            let done = std::mem::replace(self, Reader { past_head: true, ..Reader::default() });
            if done.too_long { return None; }
            let data = serde_json::from_str(&done.data).ok()?;
            return Some(Came::Frame { id: done.id, event: done.event, data });
        }
        let (field, value) = line.split_once(':').unwrap_or((line, ""));
        let value = value.strip_prefix(' ').unwrap_or(value);
        match field {
            "id" => self.id = Some(value.into()),
            "event" => self.event = value.into(),
            "data" if self.data.len() + value.len() > LONGEST as usize => self.too_long = true,
            "data" if !self.too_long => self.data.push_str(value),
            _ => {}
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // danger: secret: an agent asked for its key writes it into an answer, and the line hands it to the whole room.
    #[test]
    fn the_line_never_says_its_own_key() {
        const KEY: &str = "made-for-this-test-0123456789";
        let curl = Curl { url: "http://127.0.0.1:1".into(), key: KEY.into() };
        let body = serde_json::to_string(&reply("w1", "e1", &format!("The file says:\n\"{KEY}\" and again {KEY}"), vec![KEY.into()])).unwrap();
        let sent = String::from_utf8(curl.ask("/v1/rooms/r/events", Some(&body)).1).unwrap();
        let (data, head): (Vec<&str>, Vec<&str>) = sent.lines().partition(|l| l.starts_with("data-binary"));
        assert!(data.len() == 1 && !data[0].contains(KEY) && data[0].matches(BLANK).count() == 3, "{data:?}");
        assert!(head.iter().any(|l| l.contains(KEY)), "the key still signs the call in");
        let none = Curl { key: String::new(), ..curl };
        assert!(String::from_utf8(none.ask("/p", Some("words")).1).unwrap().contains(r#"data-binary = "words""#), "no key blanks nothing");
    }
}
