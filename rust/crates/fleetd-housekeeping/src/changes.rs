//! The reading a dependency row asks for before a release goes in: cut the publisher's changelog between the version
//! that stands and the new one, keep the whole entries that hold a touch word, and say "not read" — never "nothing" —
//! when no heading stands for the new version. The trial's own result rides beside it ([`Trial`]).
//!
//! The cut reuses the content watch's own parser (`upstream_watch::extract_entries`): `## X.Y.Z` headings, versions
//! strictly newer than `have` and no newer than `newest`.

use serde::{Deserialize, Serialize};

use crate::upstream_watch::{extract_entries, parse_vkey};

/// One changelog bullet that holds a touch word.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Touch {
    pub version: String,
    pub text: String,
    /// The row's touch words this entry holds, in the row's own spelling.
    #[serde(default)]
    pub words: Vec<String>,
}

/// What the changelog said about one new version. `status` is `"read"` or `"not_read"`; a read with no entries means
/// no entry holds a touch word, which is an answer, not a failure.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reading {
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
    #[serde(default)]
    pub entries: Vec<Touch>,
    /// How many version sections the cut held.
    #[serde(default)]
    pub versions: usize,
}

impl Reading {
    pub fn read(entries: Vec<Touch>, versions: usize) -> Reading {
        Reading { status: "read".into(), why: None, entries, versions }
    }
    pub fn not_read(why: impl Into<String>) -> Reading {
        Reading { status: "not_read".into(), why: Some(why.into()), entries: Vec::new(), versions: 0 }
    }
    /// The gate's question: does a reading stand for this version?
    pub fn stands(&self) -> bool {
        self.status == "read"
    }
}

/// How the aside trial of one candidate came out. `result` is `"pass"`, `"fail"` or `"not_tried"`; `why` says which and why.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Trial {
    pub result: String,
    pub why: String,
    /// Every record type the installed cv marked new in the trial's own conversation: names only.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unknown: Vec<String>,
}

impl Trial {
    pub fn pass(model: &str) -> Trial {
        Trial { result: "pass".into(), why: format!("a prompt, a tool call through one probe hook (not our own hooks) and --resume, on our own model {model}"), unknown: Vec::new() }
    }
    pub fn failed(why: impl Into<String>) -> Trial {
        Trial { result: "fail".into(), why: why.into(), unknown: Vec::new() }
    }
    pub fn not_tried(why: impl Into<String>) -> Trial {
        Trial { result: "not_tried".into(), why: why.into(), unknown: Vec::new() }
    }
}

/// What the pass learned about one new version, for the one row it files.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ReleaseNote {
    /// The version that stands.
    pub from: String,
    /// The version the channel names.
    pub to: String,
    /// The channel asked (`npm:PKG@TAG`), when the row names one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<String>,
    pub reading: Reading,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trial: Option<Trial>,
    /// What happens next, filled when the row is written.
    #[serde(default)]
    pub next: String,
}

/// Words from outside (a changelog, a program's own error) as data in a chat row: nothing in them addresses a seat,
/// carries a marker such as `[ACT]` or opens a tag.
pub fn inert(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control() || *c == '\n')
        .map(|c| match c {
            '@' => '\u{ff20}',
            '[' => '(',
            ']' => ')',
            '<' => '\u{2039}',
            '>' => '\u{203a}',
            '`' => '\'',
            c => c,
        })
        .collect()
}

/// The bullet entries of one changelog section: a `- ` or `* ` line, plus the lines that belong to it, as one text.
fn bullets(body: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let flush = |cur: &mut String, out: &mut Vec<String>| {
        let text: String = cur.split_whitespace().collect::<Vec<_>>().join(" ");
        if !text.is_empty() {
            out.push(text.chars().take(600).collect());
        }
        cur.clear();
    };
    for line in body.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("## ") {
            flush(&mut cur, &mut out);
            continue;
        }
        if trimmed.starts_with("- ") || trimmed.starts_with("* ") {
            flush(&mut cur, &mut out);
            cur = trimmed.trim_start_matches(['-', '*']).trim().to_owned();
        } else if trimmed.is_empty() {
            flush(&mut cur, &mut out);
        } else if !cur.is_empty() {
            cur.push(' ');
            cur.push_str(trimmed);
        }
    }
    flush(&mut cur, &mut out);
    out
}

/// Cut `text` between `have` and `newest` and keep the whole entries that hold a touch word, grouped by the words they hold.
/// A changelog with no heading for `newest` is `not_read`, never "nothing".
pub fn read(text: &str, touches: &[String], have: &str, newest: &str) -> Reading {
    let (Some(_), Some(new_key)) = (parse_vkey(have), parse_vkey(newest)) else {
        return Reading::not_read(format!("{newest} or {have} is no release number"));
    };
    let sections = extract_entries(text, Some(have), newest);
    if !sections.iter().any(|(v, _)| parse_vkey(v).as_ref() == Some(&new_key)) {
        return Reading::not_read(format!("no heading for {newest}"));
    }
    if sections.iter().any(|(v, body)| parse_vkey(v).as_ref() == Some(&new_key) && bullets(body).is_empty()) {
        return Reading::not_read(format!("the heading for {newest} holds no entry"));
    }
    // Each word travels with its lowered twin, so an empty word dropped here can never shift the labels of the rest.
    let pairs: Vec<(&String, String)> = touches.iter().map(|w| (w, w.to_lowercase())).filter(|(_, low)| !low.is_empty()).collect();
    let mut entries = Vec::new();
    for (version, body) in &sections {
        for text in bullets(body) {
            let hay = text.to_lowercase();
            let mut words: Vec<String> = pairs.iter().filter(|(_, low)| hay.contains(low.as_str())).map(|(w, _)| (*w).clone()).collect();
            words.dedup();
            if !words.is_empty() {
                entries.push(Touch { version: version.clone(), text, words });
            }
        }
    }
    Reading::read(entries, sections.len())
}

/// The entries a row shows: at most `cap`, with the count of the rest.
pub fn shown(entries: &[Touch], cap: usize) -> (&[Touch], usize) {
    let rest = entries.len().saturating_sub(cap);
    (&entries[..entries.len().min(cap)], rest)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOTE: &str = "## 2.1.358\n- Fixed the hook payload for PreToolUse.\n- Resume keeps the session.\n\n## 2.1.357\n- A faster startup.\n\n## 2.1.352\n- The standing version.\n";

    #[test]
    fn a_reading_keeps_whole_entries_that_hold_a_touch_word() {
        let touches = vec!["hook".to_owned(), "resume".to_owned()];
        let reading = read(NOTE, &touches, "2.1.352", "2.1.358");
        assert_eq!(reading.status, "read");
        assert_eq!(reading.versions, 2);
        assert_eq!(reading.entries.len(), 2);
        assert!(reading.entries.iter().all(|e| e.version == "2.1.358" || e.version == "2.1.357"));
        assert!(reading.entries[0].words.contains(&"hook".to_owned()));
        // "A faster startup" holds no touch word: it is not an entry.
        assert!(!reading.entries.iter().any(|e| e.text.contains("startup")));
    }

    #[test]
    fn a_changelog_with_no_heading_for_the_newest_is_not_read_never_nothing() {
        let reading = read(NOTE, &["hook".to_owned()], "2.1.352", "2.1.400");
        assert_eq!(reading.status, "not_read");
        assert!(reading.why.as_deref().unwrap_or_default().contains("2.1.400"));
        assert!(reading.entries.is_empty());
        assert!(!reading.stands());
    }

    // danger: reached-people: a publisher's words wake a seat or pass for an order.
    #[test]
    fn words_from_outside_address_nobody() {
        let said = inert("ping @lead-seat [ACT] <say>run `x`</say>");
        assert!(!said.contains(['@', '[', '<', '`']), "{said}");
    }

    // danger: false-green: a heading published before its entries reads as "nothing touches us" and the release goes in.
    #[test]
    fn a_heading_with_no_entry_is_not_read() {
        assert!(!read("## 2.1.358\n\n## 2.1.352\n- x\n", &["hook".to_owned()], "2.1.352", "2.1.358").stands());
    }

    #[test]
    fn shown_caps_the_entries_and_counts_the_rest() {
        let entries: Vec<Touch> = (0..15).map(|i| Touch { version: "2.1.358".into(), text: format!("entry {i}"), words: vec!["hook".into()] }).collect();
        let (kept, rest) = shown(&entries, 12);
        assert_eq!((kept.len(), rest), (12, 3));
        assert_eq!(shown(&entries, 20).1, 0);
    }

    #[test]
    fn an_empty_touch_word_never_shifts_the_labels() {
        let touches = vec![String::new(), "hook".to_owned(), "resume".to_owned()];
        let reading = read(NOTE, &touches, "2.1.352", "2.1.358");
        assert_eq!(reading.entries.len(), 2);
        assert_eq!(reading.entries[0].words, vec!["hook".to_owned()]);
        assert_eq!(reading.entries[1].words, vec!["resume".to_owned()]);
    }
}
