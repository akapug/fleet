//! The home's door, version 1, as this side sees it: what it says there, and the one way it is asked. The shapes are the
//! home's own (fleetd_room::wire).

use fleetd_infra::curlcfg::curl_quote;
use fleetd_room::wire::{AgentsView, HomeView, PageView, PostBody, ProjectView, Shown};
use fleetd_room::{Kind, Said};
use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{sync_channel, Receiver};
use std::time::Duration;

/// All a Fleet may read, a page at a time.
pub const HISTORY: &str = "/v1/fleet/events";
/// No event and no answer is longer; one that is ends the connection.
const LONGEST: u64 = 8 << 20;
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

/// The answer; it ends the piece of work. Those it `calls` get it as a question of their own.
pub fn reply(work: &str, to: &str, body: &str, calls: Vec<String>) -> PostBody {
    let mentions = (!calls.is_empty()).then_some(calls);
    said(format!("reply-{work}"), work, Said { reply_to: Some(to.into()), body: Some(body.into()), mentions, ..Said::default() })
}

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
    /// What this Fleet may see: its project there, the rooms and the agents.
    fn names(&self) -> Got<HomeView>;
    /// "These are our agents in it", all of them: one that is missing is there no more. A home that knows no such word
    /// (404) keeps those that its owner let in.
    fn agents(&self, seats: &BTreeSet<String>) -> Got<AgentsView>;
    /// The message `root` with the newest answers under it.
    fn thread(&self, room: &str, root: &str) -> Got<PageView>;
    /// One page of `history`, the newest first; `before` goes back from it.
    fn page(&self, history: &str, before: Option<&str>) -> Got<PageView>;
}

/// The home by its address, asked with curl as Fleet's other calls out of the house are. The key goes in by curl's own
/// standard input: it stands in no argument, no file and no log.
#[derive(Clone)]
pub struct Curl {
    pub url: String,
    pub key: String,
}

impl Curl {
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
        let (mut cmd, config) = self.ask(path, body);
        cmd.args(["--max-time", "30", "--write-out", "\n%{http_code}"]);
        let got = fleetd_infra::child::capped(&mut cmd, Some(&config), Duration::from_secs(35), LONGEST as usize);
        let Some(text) = got.ok().filter(|got| got.ok()).map(|got| got.out_text()) else { return (0, None) };
        let (body, status) = text.rsplit_once('\n').unwrap_or_default();
        (status.parse().unwrap_or(0), serde_json::from_str(body).ok())
    }

    /// One page of a room, or of the thread under `root` in it: the newest, or the one before `before`.
    pub(crate) fn rows(&self, room: &str, root: Option<&str>, before: Option<&str>, limit: usize) -> Got<PageView> {
        let thread = root.map(|root| format!("/{}/thread", enc(root))).unwrap_or_default();
        self.call(&format!("/v1/rooms/{}/events{thread}?limit={limit}{}", enc(room), before.map(|b| format!("&before={}", enc(b))).unwrap_or_default()), None)
    }

    /// The open connection, from `after` on.
    pub fn stream(&self, after: &str) -> std::io::Result<Stream> {
        let (mut cmd, config) = self.ask(&format!("/v1/stream?after={}", enc(after)), None);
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
    fn post(&self, room: &str, post: &PostBody) -> Got<Posted> {
        let Ok(body) = serde_json::to_string(post) else { return (0, None) };
        self.call(&format!("/v1/rooms/{}/events", enc(room)), Some(&body))
    }
    fn names(&self) -> Got<HomeView> {
        self.call("/v1/home", None)
    }
    fn agents(&self, seats: &BTreeSet<String>) -> Got<AgentsView> {
        let list: Vec<Value> = seats.iter().map(|seat| json!({"id": seat, "name": seat})).collect();
        self.call("/v1/fleet/agents", Some(&json!({"agents": list}).to_string()))
    }
    fn thread(&self, room: &str, root: &str) -> Got<PageView> {
        self.rows(room, Some(root), None, 50)
    }
    fn page(&self, history: &str, before: Option<&str>) -> Got<PageView> {
        self.call(&format!("{history}?limit=50{}", before.map(|b| format!("&before={}", enc(b))).unwrap_or_default()), None)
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
            let data = serde_json::from_str(&done.data).ok()?;
            return Some(Came::Frame { id: done.id, event: done.event, data });
        }
        let (field, value) = line.split_once(':').unwrap_or((line, ""));
        let value = value.strip_prefix(' ').unwrap_or(value);
        match field {
            "id" => self.id = Some(value.into()),
            "event" => self.event = value.into(),
            "data" => self.data.push_str(value),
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
