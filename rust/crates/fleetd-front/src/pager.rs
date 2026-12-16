//! Pages: a list answer bigger than one page leaves the front as pages its client follows (client/PROTOCOL.md "Pages",
//! gen3 fleetd/pager.py). A route names the data member its text streams in (the table's `pages`: "stdout" for an
//! {stdout, stderr, exit} answer, "lines" for a {lines, notes, rc} one), and a client that follows pages says
//! `"pages": true`. An answer that fits one page goes out as it is. A bigger one goes out as {page, next_cursor}: the
//! start of the text (`lines` as "line\n" each) and a single-use cursor the same caller redeems with page.next. The last
//! page says `next_cursor: null` and carries `rest`, the answer with its streamed member emptied. The pages joined are
//! the text byte for byte. The answer is computed once; the front holds its text, never the client.

use fleetd_infra::crypto::{hex_encode, random_bytes};
use fleetd_infra::duty::Refusal;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// A page reply's own bytes past its text and `rest`: ok, data, the member names and a cursor. A wire shape, no policy.
const ENVELOPE_BYTES: usize = 256;

struct Held {
    owner: String,
    text: String,
    at: usize,
    rest: Value,
    until: Option<Instant>,
}

#[derive(Default)]
struct Hold {
    order: VecDeque<String>,
    by_cursor: HashMap<String, Held>,
    bytes: usize,
}

/// The held answers of one front.
pub struct Pager {
    page_bytes: usize,
    hold_for: Duration,
    held_bytes: usize,
    hold: Mutex<Hold>,
}

impl Pager {
    /// `page_bytes` is clamped inside the response bound, so a page and its envelope always fit one frame.
    pub fn new(
        page_bytes: usize,
        max_response_bytes: usize,
        hold_for: Duration,
        held_bytes: usize,
    ) -> Pager {
        Pager {
            page_bytes: page_bytes.min(max_response_bytes),
            hold_for,
            held_bytes,
            hold: Mutex::new(Hold::default()),
        }
    }

    /// The reply for a route answer `data` whose text streams in `member`: the whole answer when it fits a page, else
    /// its first page. A member that is absent or not text leaves the answer whole.
    pub fn first(
        &self,
        owner: &str,
        member: &str,
        data: Map<String, Value>,
    ) -> Result<Value, Refusal> {
        let (text, emptied) = match data.get(member) {
            Some(Value::String(s)) => (TextOf::One(s), Value::from("")),
            Some(Value::Array(lines)) => (TextOf::Lines(lines), Value::Array(Vec::new())),
            _ => return Ok(json!({"ok": true, "data": data})),
        };
        let mut rest = data.clone();
        rest.insert(member.to_string(), emptied);
        let rest = Value::Object(rest);
        let budget = self.budget(&rest)?;
        if text.encoded_len()? <= budget {
            return Ok(json!({"ok": true, "data": data}));
        }
        self.page(owner, text.joined()?, 0, rest, budget)
    }

    /// page.next: the page after `cursor`, for the caller it was given to; anything else is page_expired.
    pub fn next(&self, owner: &str, cursor: &str) -> Result<Value, Refusal> {
        let held = {
            let mut hold = self.hold.lock().unwrap_or_else(|e| e.into_inner());
            hold.expire(Instant::now());
            match hold.by_cursor.get(cursor) {
                Some(h) if h.owner == owner => hold.take(cursor),
                _ => None,
            }
        };
        let held = held.ok_or_else(|| Refusal::new("page_expired"))?;
        let budget = self.budget(&held.rest)?;
        self.page(owner, held.text, held.at, held.rest, budget)
    }

    /// The encoded bytes one page's text may take, inside the page with its envelope and `rest`.
    fn budget(&self, rest: &Value) -> Result<usize, Refusal> {
        let rest_bytes = fleetd_infra::json::encode(rest)
            .map(|b| b.len())
            .unwrap_or(usize::MAX);
        match self.page_bytes.checked_sub(ENVELOPE_BYTES.saturating_add(rest_bytes)) {
            Some(budget) if budget >= 16 => Ok(budget),
            _ => Err(Refusal::with(
                "response_too_large",
                format!(
                    "one page's envelope and the answer's rest take {} bytes of the {}-byte page, leaving no room for a page; ask for less",
                    ENVELOPE_BYTES.saturating_add(rest_bytes),
                    self.page_bytes
                ),
            )),
        }
    }

    /// The page of `text` from byte `at`: as many characters as encode within `budget`, at least one.
    fn page(
        &self,
        owner: &str,
        text: String,
        at: usize,
        rest: Value,
        budget: usize,
    ) -> Result<Value, Refusal> {
        let room = budget - 2;
        let (mut end, mut used) = (at, 0);
        for c in text[at..].chars() {
            let n = escaped_len(c);
            if used + n > room && end > at {
                break;
            }
            used += n;
            end += c.len_utf8();
        }
        let page = text[at..end].to_string();
        if end >= text.len() {
            return Ok(
                json!({"ok": true, "data": {"page": page, "next_cursor": null, "rest": rest}}),
            );
        }
        let cursor = self.keep(owner, text, end, rest)?;
        Ok(json!({"ok": true, "data": {"page": page, "next_cursor": cursor}}))
    }

    /// Hold the rest of `text` for a new cursor. The oldest held answers go first to make room; one answer past the
    /// whole hold is refused.
    fn keep(&self, owner: &str, text: String, at: usize, rest: Value) -> Result<String, Refusal> {
        if text.len() > self.held_bytes {
            return Err(Refusal::with(
                "response_too_large",
                format!(
                    "the answer is {} bytes, past fleetd.page_held_bytes ({}), the text the front may hold for its pages; ask for less (a narrower selector)",
                    text.len(),
                    self.held_bytes
                ),
            ));
        }
        let cursor = hex_encode(&random_bytes::<16>().map_err(|_| Refusal::new("internal_error"))?);
        let now = Instant::now();
        let mut hold = self.hold.lock().unwrap_or_else(|e| e.into_inner());
        hold.expire(now);
        while hold.bytes.saturating_add(text.len()) > self.held_bytes {
            let Some(oldest) = hold.order.front().cloned() else {
                break;
            };
            hold.take(&oldest);
        }
        hold.bytes += text.len();
        hold.order.push_back(cursor.clone());
        let held = Held {
            owner: owner.to_string(),
            text,
            at,
            rest,
            until: now.checked_add(self.hold_for),
        };
        hold.by_cursor.insert(cursor.clone(), held);
        Ok(cursor)
    }

    /// Live `(by_cursor, order, bytes)` counts for the heap census.
    pub(crate) fn census_counts(&self) -> (usize, usize, usize) {
        let hold = self.hold.lock().unwrap_or_else(|e| e.into_inner());
        (hold.by_cursor.len(), hold.order.len(), hold.bytes)
    }
}

impl Hold {
    fn take(&mut self, cursor: &str) -> Option<Held> {
        let held = self.by_cursor.remove(cursor)?;
        self.order.retain(|c| c != cursor);
        self.bytes -= held.text.len();
        Some(held)
    }

    fn expire(&mut self, now: Instant) {
        while let Some(oldest) = self.order.front() {
            match self.by_cursor.get(oldest) {
                Some(h) if h.until.is_none_or(|u| u > now) => break,
                _ => {
                    let oldest = oldest.clone();
                    self.take(&oldest);
                }
            }
        }
    }
}

enum TextOf<'a> {
    One(&'a str),
    Lines(&'a [Value]),
}

impl TextOf<'_> {
    /// The bytes the member takes in the whole answer, encoded as it is.
    fn encoded_len(&self) -> Result<usize, Refusal> {
        match self {
            TextOf::One(s) => Ok(str_len(s) + 2),
            TextOf::Lines(lines) => {
                let mut n = 2 + lines.len().saturating_sub(1);
                for line in lines.iter() {
                    n += str_len(
                        line.as_str()
                            .ok_or_else(|| Refusal::new("invalid_handler_response"))?,
                    ) + 2;
                }
                Ok(n)
            }
        }
    }

    /// The streamed text: a string as it is, lines as "line\n" each.
    fn joined(&self) -> Result<String, Refusal> {
        match self {
            TextOf::One(s) => Ok(s.to_string()),
            TextOf::Lines(lines) => {
                let mut out = String::new();
                for line in lines.iter() {
                    out.push_str(
                        line.as_str()
                            .ok_or_else(|| Refusal::new("invalid_handler_response"))?,
                    );
                    out.push('\n');
                }
                Ok(out)
            }
        }
    }
}

fn str_len(s: &str) -> usize {
    s.chars().map(escaped_len).sum()
}

/// The bytes one character takes inside a JSON string as the front encodes it (serde_json): quote and backslash and
/// the short control escapes take two, other controls six, anything else its UTF-8 bytes.
fn escaped_len(c: char) -> usize {
    match c as u32 {
        0x22 | 0x5c | 0x08 | 0x09 | 0x0a | 0x0c | 0x0d => 2,
        0x00..=0x1f => 6,
        _ => c.len_utf8(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_escaped_length_is_the_encoders() {
        let s = "a\"b\\c\n\t\u{1}\u{7f}é€😀 end";
        assert_eq!(
            str_len(s) + 2,
            fleetd_infra::json::encode(&Value::from(s)).unwrap().len()
        );
        let lines = vec![Value::from("x\"y"), Value::from("é")];
        assert_eq!(
            TextOf::Lines(&lines).encoded_len().unwrap(),
            fleetd_infra::json::encode(&Value::Array(lines.clone()))
                .unwrap()
                .len()
        );
    }

    fn pager(held: usize) -> Pager {
        Pager::new(64 << 10, 16 << 20, Duration::from_secs(30), held)
    }

    fn follow(p: &Pager, owner: &str, first: Value) -> String {
        let mut text = first["data"]["page"].as_str().unwrap().to_string();
        let mut next = first["data"]["next_cursor"].as_str().map(str::to_string);
        while let Some(c) = next {
            let page = p.next(owner, &c).unwrap();
            let body = fleetd_infra::json::encode(&page).unwrap();
            assert!(
                body.len() <= 64 << 10,
                "a page fits its bound: {}",
                body.len()
            );
            text.push_str(page["data"]["page"].as_str().unwrap());
            next = page["data"]["next_cursor"].as_str().map(str::to_string);
        }
        text
    }

    #[test]
    fn pages_join_to_the_text_and_each_fits() {
        let p = pager(1 << 30);
        let lines: Vec<Value> = (0..5000)
            .map(|i| Value::from(format!("{i} \"é\" \u{1}")))
            .collect();
        let joined: String = lines
            .iter()
            .map(|l| format!("{}\n", l.as_str().unwrap()))
            .collect();
        let data = json!({"lines": lines, "notes": [], "rc": 0});
        let first = p
            .first("o", "lines", data.as_object().unwrap().clone())
            .unwrap();
        assert!(fleetd_infra::json::encode(&first).unwrap().len() <= 64 << 10);
        assert_eq!(follow(&p, "o", first), joined);
    }

    #[test]
    fn the_hold_is_bounded_and_drops_the_oldest() {
        let p = pager(300_000);
        let big = json!({"stdout": "z".repeat(200_000)});
        let one = p
            .first("o", "stdout", big.as_object().unwrap().clone())
            .unwrap();
        let two = p
            .first("o", "stdout", big.as_object().unwrap().clone())
            .unwrap();
        let first_cursor = one["data"]["next_cursor"].as_str().unwrap();
        assert_eq!(
            p.next("o", first_cursor),
            Err(Refusal::new("page_expired")),
            "dropped for room"
        );
        assert_eq!(follow(&p, "o", two).len(), 200_000);
        let huge = json!({"stdout": "z".repeat(400_000)});
        assert_eq!(
            p.first("o", "stdout", huge.as_object().unwrap().clone())
                .unwrap_err()
                .reason,
            "response_too_large"
        );
    }
}

#[cfg(test)]
mod hardening_tests {
    use super::*;

    #[test]
    fn keep_does_not_panic_on_max_hold_duration() {
        let p = Pager::new(64 << 10, 16 << 20, Duration::MAX, 1 << 20);
        let big = json!({"stdout": "z".repeat(100_000)});
        let first = p
            .first("o", "stdout", big.as_object().unwrap().clone())
            .expect("Duration::MAX hold must not panic");
        let cursor = first["data"]["next_cursor"]
            .as_str()
            .expect("multi-page answer yields cursor");
        assert!(p.next("o", cursor).is_ok());
    }
}

#[cfg(test)]
mod page_bytes_default_tests {
    use super::*;
    use std::time::Duration;

    /// A full `task.list --all` of ~12k rows is ~8 MiB of text. Paged at 8 MiB it is ONE answer (the front copies all
    /// 8 MiB per call; two landing together were gate 2's 50-150 MB resident steps). Paged at 1 MiB -- the default the
    /// settings tooth in settings.rs pins -- the same answer streams in many pages, every one under the cap. This is the
    /// page-count evidence the gate-2 cure names; it compares the two page sizes, and settings.rs::defaults_are_gen3s
    /// pins that the DEFAULT is the 1 MiB one.
    fn paged(p: &Pager) -> (usize, usize) {
        let row = format!("{:<640}\n", "task row: id=t00001 status=open owner=<seat> title=----");
        let mut lines = Vec::with_capacity(12_000);
        for _ in 0..12_000 { lines.push(Value::from(row.clone())); }
        let mut data = Map::new();
        data.insert("lines".into(), Value::Array(lines));
        let first = p.first("owner", "lines", data).unwrap();
        let mut pages = 1;
        let mut biggest = fleetd_infra::json::encode(&first).unwrap().len();
        let mut next = first["data"]["next_cursor"].as_str().map(str::to_string);
        while let Some(c) = next {
            let page = p.next("owner", &c).unwrap();
            biggest = biggest.max(fleetd_infra::json::encode(&page).unwrap().len());
            pages += 1;
            next = page["data"]["next_cursor"].as_str().map(str::to_string);
            assert!(pages < 10_000, "pagination must terminate");
        }
        (pages, biggest)
    }

    #[test]
    fn twelve_thousand_rows_page_at_the_one_mib_cap_not_in_one_eight_mib_answer() {
        let default_page = crate::settings::Settings::defaults().page_bytes;
        assert_eq!(default_page, 1 << 20, "Settings::defaults().page_bytes must be 1 MiB");
        let eight = Pager::new(8 << 20, 16 << 20, Duration::from_secs(30), 1 << 30);
        let one = Pager::new(default_page, 16 << 20, Duration::from_secs(30), 1 << 30);
        let (p8, big8) = paged(&eight);
        let (p1, big1) = paged(&one);
        assert_eq!(p8, 1, "at 8 MiB the 12k-row answer still fits one page: {p8}");
        assert!(big8 > 7 << 20, "the 8 MiB page is the whole answer: {big8}");
        eprintln!("page_bytes tooth: 12k-row answer, 1 MiB -> {p1} pages, largest {big1} bytes; 8 MiB -> {p8} page, {big8} bytes");
        assert!(p1 > 1, "at the 1 MiB default the 12k-row answer must page (measured {p1} pages, largest {big1}; 8 MiB was {p8})");
        assert!(big1 <= default_page, "every default page fits its cap: {big1} of {default_page}");
    }
}
