//! Tagged rows (gen3 fleetd/chatread/tags.py): six tags a seat or a program writes as text, sealed into the row's `tagged`
//! field at the sender's door. A text that opens (past the lead every row may carry) with a tag, and is nothing but tags and
//! at most a meld marker, is sealed when every element is of the form and every record a program can read agrees; anything
//! else goes out as speech with one note. Nothing is refused at the door; the commit holds a sealed field to the one the
//! door would seal. Which program may state which fact, about what, is data: factkinds.json beside this file (gen3's).
//!
//! The records a check reads: the roster and the rooms (this crate); the task board, lanes and trunk ancestry are duty 8's
//! and duty 4's (ledger py_file:fleetd/lanesread.py), and with no work source bound here they answer UNKNOWN, as gen3's do
//! when `lanesread.bound()` is None, so such a tag goes out as speech with that note.

use crate::address::scan_while;
use crate::meld::block::{is_py_space, py_trim};
use crate::names::names_match;
use serde_json::{json, Map, Value};
use std::sync::OnceLock;

mod projection;
pub use projection::lines;

pub const FIELD: &str = "tagged";
pub const TAGS: [(&str, &[&str]); 6] = [
    ("say", &[]),
    ("fact", &["kind", "about", "is", "by", "at", "covers", "rests-on"]),
    ("claim", &["about", "state", "by", "until"]),
    ("ask", &["id", "of", "wants", "until", "reverts-to"]),
    ("verdict", &["re", "about", "is", "covers"]),
    ("finding", &["breaks", "shows", "affects"]),
];
const REQUIRED: [(&str, &[&str]); 4] = [("fact", &["kind", "about"]), ("claim", &["about", "state"]), ("ask", &["of", "wants"]), ("verdict", &["re", "is"])];
const CHOICES: [(&str, &str, &[&str]); 2] = [("claim", "state", &["taken", "held", "released"]), ("verdict", "is", &["agree", "fix", "decline", "answer"])];
const EXAMPLES: [(&str, &str); 6] = [
    ("say", "<say>text</say>"),
    ("fact", r#"<fact kind="landed" about="tip:SHA"/>"#),
    ("claim", r#"<claim about="task/N" state="taken"/>"#),
    ("ask", r#"<ask of="SEAT" wants="verdict:tip:SHA">text</ask>"#),
    ("verdict", r#"<verdict re="ROWID" is="agree">text</verdict>"#),
    ("finding", r#"<finding breaks="verdict:tip:SHA" affects="PATH">text</finding>"#),
];

fn attrs_of(tag: &str) -> Option<&'static [&'static str]> { TAGS.iter().find(|(t, _)| *t == tag).map(|(_, a)| *a) }
fn example(tag: &str) -> &'static str { EXAMPLES.iter().find(|(t, _)| *t == tag).map_or(EXAMPLES[0].1, |(_, e)| *e) }
fn attr_get<'a>(attrs: &'a [(String, String)], key: &str) -> Option<&'a str> { attrs.iter().find(|(a, _)| a == key).map(|(_, v)| v.as_str()) }
fn vstr<'a>(v: &'a Value, key: &str) -> Option<&'a str> { v.get(key).and_then(Value::as_str) }

pub(crate) fn starts_lit(cs: &[char], i: usize, lit: &str) -> bool {
    let n = lit.chars().count();
    i + n <= cs.len() && cs[i..i + n].iter().copied().eq(lit.chars())
}

/// One element: (tag, attrs in the order written, body).
pub type Element = (String, Vec<(String, String)>, Option<String>);

/// classify._LEAD_TOKENS: `(?:(?:@[A-Za-z0-9._-]+|\[[A-Za-z][A-Za-z0-9\s;:.,/-]*\])[\s,:]*)*` -> where the lead ends.
pub fn lead_end(cs: &[char]) -> usize {
    let mut i = 0;
    loop {
        let j = if cs.get(i) == Some(&'@') {
            let e = scan_while(cs, i + 1, |c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
            if e == i + 1 { return i; }
            e
        } else if cs.get(i) == Some(&'[') && cs.get(i + 1).is_some_and(char::is_ascii_alphabetic) {
            let e = scan_while(cs, i + 2, |c| c.is_ascii_alphanumeric() || is_py_space(c) || matches!(c, ';' | ':' | '.' | ',' | '/' | '-'));
            if cs.get(e) != Some(&']') { return i; }
            e + 1
        } else {
            return i;
        };
        i = scan_while(cs, j, |c| is_py_space(c) || matches!(c, ',' | ':'));
    }
}

/// `opened`: the tag a text opens with past its lead, or None.
pub fn opened(text: &str) -> Option<&'static str> {
    let cs: Vec<char> = text.chars().collect();
    let i = lead_end(&cs);
    if cs.get(i) != Some(&'<') { return None; }
    TAGS.iter().map(|(t, _)| *t).find(|&tag| {
        starts_lit(&cs, i + 1, tag) && cs.get(i + 1 + tag.len()).is_some_and(|&c| is_py_space(c) || c == '/' || c == '>')
    })
}

/// html.unescape, for the entities a tag's attribute writes (named ones this door renders, and numeric ones).
fn unescape(s: &str) -> String {
    let (mut out, mut rest) = (String::with_capacity(s.len()), s);
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        let tail = &rest[at..];
        let semi = tail.find(';').filter(|&n| n <= 10);
        let got = semi.and_then(|n| match &tail[1..n] {
            "amp" => Some('&'), "lt" => Some('<'), "gt" => Some('>'), "quot" => Some('"'), "apos" => Some('\''),
            e if e.starts_with("#x") || e.starts_with("#X") => u32::from_str_radix(&e[2..], 16).ok().and_then(char::from_u32),
            e if e.starts_with('#') => e[1..].parse::<u32>().ok().and_then(char::from_u32),
            _ => None,
        });
        if let (Some(c), Some(n)) = (got, semi) {
            out.push(c);
            rest = &tail[n + 1..];
        } else {
            out.push('&');
            rest = &tail[1..];
        }
    }
    out.push_str(rest);
    out
}

/// html.escape(quote=True) — `tags._esc`: a program-built tag body's own escaping.
pub(crate) fn escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&#x27;")
}

fn name_at(cs: &[char], i: usize) -> usize {
    if cs.get(i).is_some_and(char::is_ascii_lowercase) { scan_while(cs, i + 1, |c| c.is_ascii_lowercase() || c == '-') } else { i }
}

/// `_element`: (the element at cs[i], the next index), or why not.
fn element(cs: &[char], i: usize) -> Result<(Element, usize), String> {
    let all = TAGS.iter().map(|(t, _)| *t).collect::<Vec<_>>().join(", ");
    let e = if cs.get(i) == Some(&'<') { name_at(cs, i + 1) } else { i + 1 };
    let tag: String = if e > i + 1 { cs[i + 1..e].iter().collect() } else { String::new() };
    if tag.is_empty() || attrs_of(&tag).is_none() {
        return Err(format!("only the six tags open a tagged row ({all})"));
    }
    let (mut j, mut attrs): (usize, Vec<(String, String)>) = (e, Vec::new());
    loop {
        // \s+([a-z][a-z-]*)\s*=\s*(?:"([^"<]*)"|'([^'<]*)')
        let k = scan_while(cs, j, is_py_space);
        let ne = if k > j { name_at(cs, k) } else { k };
        let m = if ne > k { scan_while(cs, ne, is_py_space) } else { break };
        if cs.get(m) != Some(&'=') { break; }
        let q_at = scan_while(cs, m + 1, is_py_space);
        let Some(&q) = cs.get(q_at).filter(|c| "\"'".contains(**c)) else { break };
        let v = scan_while(cs, q_at + 1, |c| c != q && c != '<');
        if cs.get(v) != Some(&q) { break; }
        let key: String = cs[k..ne].iter().collect();
        if attrs.iter().any(|(k2, _)| *k2 == key) { return Err(format!("<{tag}> names {key} twice")); }
        let raw: String = cs[q_at + 1..v].iter().collect();
        attrs.push((key, py_trim(&unescape(&raw)).to_string()));
        j = v + 1;
    }
    let k = scan_while(cs, j, is_py_space);
    let selfclose = cs.get(k) == Some(&'/');
    let gt = k + usize::from(selfclose);
    if cs.get(gt) != Some(&'>') {
        return Err(format!("<{tag}> is not closed with > or />, or an attribute is not name=\"value\""));
    }
    if selfclose { return Ok(((tag, attrs, None), gt + 1)); }
    let (close, start) = (format!("</{tag}>"), gt + 1);
    let Some(at) = (start..=cs.len().saturating_sub(close.len())).find(|&p| starts_lit(cs, p, &close)) else {
        return Err(format!("<{tag}> has no </{tag}>"));
    };
    Ok(((tag, attrs, Some(cs[start..at].iter().collect())), at + close.len()))
}

fn sorted_join<'a>(items: impl Iterator<Item = &'a str>) -> Option<String> {
    let mut v: Vec<&str> = items.collect();
    v.sort_unstable();
    (!v.is_empty()).then(|| v.join(", "))
}

/// `_valid`: why an element is not one of the form, or None.
fn valid(el: &Element) -> Option<String> {
    let (tag, attrs, body) = el;
    let allowed = attrs_of(tag).unwrap_or(&[]);
    if let Some(extra) = sorted_join(attrs.iter().map(|(k, _)| k.as_str()).filter(|k| !allowed.contains(k))) {
        let takes = if allowed.is_empty() { "no attributes".to_string() } else { allowed.join(", ") };
        return Some(format!("<{tag}> takes {takes}; it has {extra}"));
    }
    if let Some(empty) = sorted_join(attrs.iter().filter(|(_, v)| v.is_empty()).map(|(k, _)| k.as_str())) {
        return Some(format!("<{tag}> has an empty {empty}"));
    }
    let missing: Vec<&str> = REQUIRED.iter().find(|(t, _)| *t == tag)
        .map(|(_, r)| r.iter().copied().filter(|k| attr_get(attrs, k).is_none()).collect()).unwrap_or_default();
    if !missing.is_empty() { return Some(format!("<{tag}> needs {}", missing.join(", "))); }
    for (t, key, words) in CHOICES {
        if t == tag && attr_get(attrs, key).is_some_and(|v| !words.contains(&v)) {
            return Some(format!("<{tag} {key}=> is one of {}", words.join("|")));
        }
    }
    if tag == "say" && body.as_deref().is_none_or(|b| py_trim(b).is_empty()) {
        return Some(format!("<{tag}> carries its words inside it"));
    }
    if tag == "finding" && attrs.is_empty() { return Some("<finding> names what it breaks, shows or affects".into()); }
    if tag == "ask" && !attr_get(attrs, "wants").unwrap_or("").contains(':') {
        return Some("<ask wants=> is kind:about, as wants=\"verdict:tip:SHA\"".into());
    }
    None
}

/// `_TAIL` at i: `\[(?:YIELD|HOLD|DONE|ABORT)\]\s*\Z`.
fn tail_at(cs: &[char], i: usize) -> bool {
    ["[YIELD]", "[HOLD]", "[DONE]", "[ABORT]"].into_iter().any(|tag| {
        starts_lit(cs, i, tag) && cs[i + tag.len()..].iter().all(|&c| is_py_space(c))
    })
}

/// `parse`: Ok(Some(elements)) for a tagged row, Ok(None) for plain speech, Err(why) for one that opens with a tag and
/// is not of the form. Never panics.
pub fn parse(text: &str) -> Result<Option<Vec<Element>>, String> {
    if opened(text).is_none() { return Ok(None); }
    let all: Vec<char> = text.chars().collect();
    let rest = &all[lead_end(&all)..];
    let (mut i, mut out) = (0usize, Vec::new());
    loop {
        i = scan_while(rest, i, char::is_whitespace);
        if i >= rest.len() || tail_at(rest, i) { break; }
        if rest[i] != '<' {
            return Err("the words after the tag are outside any tag; put them in <say>...</say> or inside the tag".into());
        }
        let (el, next) = element(rest, i)?;
        if let Some(why) = valid(&el) { return Err(why); }
        out.push(el);
        i = next;
    }
    Ok(Some(out))
}

/// `seal`: the typed field, [{tag, attrs}] with attrs sorted by name. Bodies stay in the text.
pub fn seal(elements: &[Element]) -> Value {
    Value::Array(elements.iter().map(|(tag, attrs, _)| {
        let mut sorted: Vec<&(String, String)> = attrs.iter().collect();
        sorted.sort();
        let a: Map<String, Value> = sorted.into_iter().map(|(k, v)| (k.clone(), json!(v))).collect();
        json!({"tag": tag, "attrs": a})
    }).collect())
}

/// `sealed_of`: the field a text's own tags make, with no record consulted.
pub fn sealed_of(text: &str) -> Option<Value> {
    match parse(text) {
        Ok(Some(els)) if !els.is_empty() => Some(seal(&els)),
        _ => None,
    }
}

/// `render`: one element's text; a body never carries its own close.
pub fn render(tag: &str, attrs: &[(&str, String)], body: Option<&str>) -> String {
    let mut head = vec![format!("<{tag}")];
    for k in attrs_of(tag).unwrap_or(&[]) {
        if let Some((_, v)) = attrs.iter().find(|(a, v)| a == k && !v.is_empty()) {
            head.push(format!("{k}=\"{}\"", escape(v)));
        }
    }
    let head = head.join(" ");
    match body {
        None => format!("{head}/>"),
        Some(b) => format!("{head}>{}</{tag}>", b.replace(&format!("</{tag}>"), &format!("&lt;/{tag}>"))),
    }
}

/// `form`: a row's sealed field, or None; a field of the wrong shape is no seal at all.
pub fn form(row: &Map<String, Value>) -> Option<&Vec<Value>> {
    let field = row.get(FIELD)?.as_array().filter(|f| !f.is_empty())?;
    if crate::render::truthy(row.get("redacted")) { return None; }
    field.iter().all(|item| {
        vstr(item, "tag").is_some_and(|t| attrs_of(t).is_some())
            && item.get("attrs").and_then(Value::as_object).is_some_and(|a| a.values().all(Value::is_string))
    }).then_some(field)
}

/// A check's answer: YES, NO or UNKNOWN (a record that did not read).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Answer { Yes, No, Unknown }

/// The records a tag's check reads (`LiveChecks`); each answers (YES|NO|UNKNOWN, detail).
pub trait Checks {
    fn task(&self, reference: &str) -> (Answer, String);
    fn task_closed(&self, reference: &str) -> (Answer, String);
    fn lane(&self, name: &str) -> (Answer, String);
    fn landed(&self, sha: &str) -> (Answer, String);
    fn seat(&self, name: &str) -> (Answer, String);
    fn row(&self, reference: &str, room: Option<&str>) -> (Answer, String);
}

/// The work records (the task fold, lanes, trunk ancestry) a resident with no work source bound reads: UNKNOWN, as gen3's.
pub const NO_WORK_SOURCE: &str = "no work source is bound here";

/// `kinds()`: {kind: row} from factkinds.json.
fn kinds() -> &'static Vec<Value> {
    static K: OnceLock<Vec<Value>> = OnceLock::new();
    K.get_or_init(|| {
        let doc: Value = serde_json::from_str(include_str!("factkinds.json")).expect("factkinds.json is valid JSON");
        doc.get("kinds").and_then(Value::as_array).cloned().unwrap_or_default()
    })
}

/// `subject`: (type, value) of `tip:SHA`, `task/N`, `lane/NAME`, `seat:NAME`; a bare word is its own type.
pub fn subject(about: &str) -> (&str, &str) {
    match [about.find(':'), about.find('/')].into_iter().flatten().filter(|&i| i > 0).min() {
        Some(c) => (&about[..c], &about[c + 1..]),
        None => (about, ""),
    }
}

/// `tags.PAGE_WANTS`: what an obligation's page wants.
pub const PAGE_WANTS: &str = "discharged:obligation:";

/// `tags.paged_ask`: is `row` an obligation's page (a sealed `<ask id=ID wants="discharged:obligation:ID">`)?
pub fn paged_ask(row: &Map<String, Value>) -> bool {
    form(row).is_some_and(|field| field.iter().any(|item| {
        vstr(item, "tag") == Some("ask") && item.get("attrs").is_some_and(|a| {
            vstr(a, "id").filter(|id| !id.is_empty()).is_some_and(|id| vstr(a, "wants").and_then(|w| w.strip_prefix(PAGE_WANTS)) == Some(id))
        })
    }))
}

pub fn bare(name: &str) -> &str { name.strip_prefix("seat:").unwrap_or(name) }

fn check(tag: &str, attrs: &[(String, String)], sender: &str, room: Option<&str>, checks: &dyn Checks) -> (Answer, String) {
    if let Some(by) = attr_get(attrs, "by") {
        if !names_match(bare(by), [sender.to_string()].iter()) {
            return (Answer::No, format!("by={by}, and a row states only its own sender's word (it is from {sender})"));
        }
    }
    match tag {
        "claim" => {
            let about = attr_get(attrs, "about").unwrap_or("");
            match subject(about) {
                ("task", _) => checks.task(about),
                ("lane", value) => checks.lane(value),
                _ => (Answer::No, "a claim is about task/N or lane/NAME".into()),
            }
        }
        "fact" => {
            let kind = attr_get(attrs, "kind").unwrap_or("");
            let Some(row) = kinds().iter().find(|r| vstr(r, "kind") == Some(kind)) else {
                return (Answer::No, format!("no fact kind {} in factkinds.json (one line there adds one)", crate::render::py_repr(&json!(kind))));
            };
            let by: Vec<String> = row.get("by").and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect()).unwrap_or_default();
            if !by.iter().any(|b| b == "*") && !names_match(sender, by.iter()) {
                return (Answer::No, format!("{sender} may not state {kind} facts ({} may)", by.join(", ")));
            }
            let about = attr_get(attrs, "about").unwrap_or("");
            let ((kind_of, value), want) = (subject(about), vstr(row, "about").unwrap_or(""));
            if kind_of != want { return (Answer::No, format!("a {kind} fact is about {want}:..., not {about}")); }
            match vstr(row, "record").unwrap_or("none") {
                "none" => (Answer::Yes, "stated".into()),
                "trunk-ancestry" => checks.landed(value),
                "task-closed" => checks.task_closed(&format!("task/{value}")),
                other => (Answer::Unknown, format!("fact kind {kind} names a record no checker reads ({other})")),
            }
        }
        "ask" => checks.seat(attr_get(attrs, "of").unwrap_or("")),
        "verdict" => checks.row(attr_get(attrs, "re").unwrap_or(""), room),
        _ => (Answer::Yes, String::new()),
    }
}

/// Ids a sealed `verdict` tag answers (`attrs.re`), in order: `tagged` is the door's sealed form ([`seal`]). A row the
/// door sealed as `<verdict re="ROWID" is="agree">text</verdict>` answers ROWID as surely as a `reply_to` does
/// (task/13914: the measured room row carried both).
pub(crate) fn answer_ids(tagged: Option<&Value>) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(Value::Array(items)) = tagged {
        for item in items {
            if item.get("tag").and_then(Value::as_str) != Some("verdict") { continue; }
            if let Some(re) = item.get("attrs").and_then(|a| a.get("re")).and_then(Value::as_str).filter(|s| !s.is_empty()) {
                out.push(re.to_string());
            }
        }
    }
    out
}

pub fn note(tag: &str, why: &str) -> String {
    format!("fleet chat: this row opened with <{tag}> and went out as plain speech, so its readers act on the prose and not the form: {why}. A form that passes: {}", example(tag))
}

/// `door`: (the sealed field or None, the note or None). Nothing is refused.
pub fn door(text: &str, sender: &str, room: Option<&str>, checks: &dyn Checks) -> (Option<Value>, Option<String>) {
    let Some(first) = opened(text) else { return (None, None) };
    let elements = match parse(text) {
        Ok(Some(els)) => els,
        Ok(None) => return (None, None),
        Err(why) => return (None, Some(note(first, &why))),
    };
    for (tag, attrs, _) in &elements {
        match check(tag, attrs, sender, room, checks) {
            (Answer::Yes, _) => {}
            (Answer::No, detail) => return (None, Some(note(tag, &detail))),
            (Answer::Unknown, detail) => return (None, Some(note(tag, &format!("UNKNOWN, the record did not read ({detail})")))),
        }
    }
    (Some(seal(&elements)), None)
}

/// `commit_check`: why a committed row's sealed field may not stand, or None. A record that does not read now refuses nothing.
pub fn commit_check(text: &str, field: &Value, sender: &str, room: Option<&str>, checks: &dyn Checks) -> Option<String> {
    let row = Map::from_iter([(FIELD.into(), field.clone())]);
    let elements = match parse(text) {
        Ok(Some(els)) if !els.is_empty() && form(&row).is_some() && seal(&els) == *field => els,
        _ => return Some("chat.post: a sealed form is the one its row's text opens with".into()),
    };
    for (tag, attrs, _) in &elements {
        if let (Answer::No, detail) = check(tag, attrs, sender, room, checks) {
            return Some(format!("chat.post: the sealed <{tag}> does not stand: {detail}"));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fake;
    impl Checks for Fake {
        fn task(&self, r: &str) -> (Answer, String) {
            (Answer::Unknown, format!("{NO_WORK_SOURCE} ({r})"))
        }
        fn task_closed(&self, r: &str) -> (Answer, String) {
            self.task(r)
        }
        fn lane(&self, r: &str) -> (Answer, String) {
            self.task(r)
        }
        fn landed(&self, r: &str) -> (Answer, String) {
            self.task(r)
        }
        fn seat(&self, n: &str) -> (Answer, String) {
            if n == "bob" { (Answer::Yes, n.into()) } else { (Answer::No, format!("no seat {n} on the roster")) }
        }
        fn row(&self, r: &str, _room: Option<&str>) -> (Answer, String) {
            (Answer::Yes, r.into())
        }
    }

    #[test]
    fn the_door_seals_a_form_and_speaks_the_rest() {
        let (field, note) = door(r#"@bob <ask of="bob" wants="verdict:tip:abc">look &amp; see</ask> [YIELD]"#, "alice", None, &Fake);
        assert_eq!(note, None);
        assert_eq!(field.unwrap(), json!([{"tag": "ask", "attrs": {"of": "bob", "wants": "verdict:tip:abc"}}]));
        let (field, note) = door(r#"<ask of="carol" wants="verdict:x">?</ask>"#, "alice", None, &Fake);
        assert!(field.is_none() && note.unwrap().contains("no seat carol on the roster"));
        let (_, note) = door("<say>hi</say> and more", "alice", None, &Fake);
        assert!(note.unwrap().contains("the words after the tag are outside any tag"));
        let (_, note) = door(r#"<claim about="task/12" state="taken"/>"#, "alice", None, &Fake);
        assert!(note.unwrap().contains("UNKNOWN, the record did not read (no work source is bound here"));
        assert_eq!(door("plain words <say>x</say>", "alice", None, &Fake), (None, None));
        let text = r#"<verdict re="0123456789ab" is="agree">ok</verdict>"#;
        let sealed = door(text, "alice", None, &Fake).0.unwrap();
        assert_eq!(commit_check(text, &sealed, "alice", None, &Fake), None);
        assert!(commit_check("<say>other</say>", &sealed, "alice", None, &Fake).is_some());
        assert_eq!(render("ask", &[("of", "bob".into()), ("wants", "a:b".into())], Some("x </ask> y")), r#"<ask of="bob" wants="a:b">x &lt;/ask> y</ask>"#);
    }

    // The read-side receiver: `form` reads a row's own sealed field back, `parse`/`sealed_of` seal what a
    // sender typed. These port the receiver tests the delivery-a lane carried (its tags.rs was the receiver
    // half only); on this, the full sender+receiver module, they keep that coverage.
    #[test]
    fn the_receiver_reads_only_a_well_formed_seal() {
        let row = json!({"tagged": [{"tag": "ask", "attrs": {"of": "seat-b", "wants": "verdict:tip:abc"}}]})
            .as_object()
            .cloned()
            .unwrap();
        let got = form(&row).expect("a sealed ask reads");
        assert_eq!(got[0]["tag"], json!("ask"));
        assert_eq!(bare(got[0]["attrs"]["of"].as_str().unwrap()), "seat-b");
        let bad = json!({"tagged": [{"tag": "nope", "attrs": {}}]}).as_object().cloned().unwrap();
        assert!(form(&bad).is_none(), "an unknown tag is no seal");
        let redacted = json!({"tagged": [{"tag": "say", "attrs": {}}], "redacted": {"at": "x"}})
            .as_object()
            .cloned()
            .unwrap();
        assert!(form(&redacted).is_none(), "a redacted row carries no seal");
    }

    #[test]
    fn parse_seals_what_the_sender_typed() {
        let elements = parse("@a <ask of=\"seat:b\" wants=\"verdict:tip:abc\">go</ask>").expect("parses");
        let elements = elements.expect("a tagged text parses");
        assert_eq!(elements.len(), 1);
        assert_eq!(elements[0].0, "ask");
        let field = sealed_of("<fact kind=\"landed\" about=\"tip:abc\"/>").unwrap();
        assert_eq!(field[0]["tag"], json!("fact"));
        assert!(parse("plain speech").unwrap().is_none());
        assert!(sealed_of("<ask of=\"a\">no wants</ask>").is_none());
    }
}
