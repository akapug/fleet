//! The line→guard→field mapping, from the census's own rung fold (`rungs.<guard>.<seat>.<rung>`):
//!   Don't build it twice   → argv-guard rungs `class-brief` + `brief-lines` (a spawn brief without
//!   prior art is refused; `angles` is one of its required lines, already inside).
//!   Don't guess            → `hub-load-guard` under argv-guard and stop-guard (a load claim without
//!   figures is refused; vacuity and the other claim checks are words only).
//!   Don't repeat a mistake → the edit-checks rung's own checks (failopen, wallclock, decisionliterals);
//!   the census keeps their firings under "(unlabeled)", so beside them the count is
//!   the owner's second-time list (`said_twice::week`, the same one reader Home's
//!   day line reads), over the census's own days.
//!   Don't make work wait   → idleseat, chat.reach_s, land.admit.backlog_minutes write no friction rows, so
//!   beside them the count is fab's queue now (the same bound reply the Nodes tile reads).
//!   Don't ship it dead     → the land gate writes no per-check friction rows, so beside them the count is the
//!   default-off census's overdue switches (`off_census::evaluate_shipped`, the same
//!   reading the stack's default-off item reads).
//! The "Always" footer counts argv-guard's owner-door, public-push and force-push rungs.

use crate::backing::PageData;
use crate::pages_b1::unread_why;
use crate::render::esc;
use serde_json::Value;
use std::fmt::Write as _;

/// Thousands-separated count, the way the census's own text report groups its numbers.
pub(crate) fn grouped(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) { out.push(','); }
        out.push(c);
    }
    out
}

/// One rung's refusals across every seat, from the sums the reader made (`fires.<guard>.<rung>`, estate_readers
/// `compact_census`). `None` only when the census carried no fold at all: inside a read fold an absent guard or rung is a
/// measured 0, since the fold lists only what fired.
fn rung_fires(doc: &Value, guard: &str, rung: &str) -> Option<u64> {
    Some(doc.get("fires")?.as_object()?.get(guard).and_then(|g| g.get(rung)).and_then(Value::as_u64).unwrap_or(0))
}

/// Several rungs of one guard summed; `None` when the census carried no fold at all.
fn rungs_fires(doc: &Value, guard: &str, rungs: &[&str]) -> Option<u64> {
    rungs.iter().try_fold(0u64, |acc, rung| Some(acc + rung_fires(doc, guard, rung)?))
}

/// Every rung under one guard summed, "(unlabeled)" included: the guard's whole weekly firing.
fn guard_fires(doc: &Value, guard: &str) -> Option<u64> {
    Some(doc.get("fires")?.as_object()?.get(guard).and_then(Value::as_object).into_iter().flat_map(|g| g.values()).filter_map(Value::as_u64).sum())
}

/// The count cell: the grouped number, or why there is none: "not read", or the line's own word. Never 0 for a read that
/// did not happen.
fn count(n: Option<u64>, why: Option<&'static str>) -> String {
    n.map_or_else(|| format!("<em>{}</em>", why.unwrap_or("not read")), |n| format!("<b>{}</b>", grouped(n)))
}

/// One line of the compact: the rule, what keeps it, its weekly count, and an optional honest note
/// under the guard for the part of the rule the census cannot count.
struct Line {
    rule: &'static str,
    guard: &'static str,
    fires: Option<u64>,
    /// Why a line's count did not read, for the lines the census names no row for: `off` when no reader runs
    /// on this fleet, `not read` otherwise. `None` for the census's own lines.
    why: Option<&'static str>,
    note: String,
}

/// A count beside the census's own: what the census carries no row for, read from the one source that
/// exists for it. `Some(n)` is a read that happened; `None` is a read that did not happen, and the page
/// then says why in one word, never a number it did not read. Each source names its own count field:
/// the second-time list `count`, the default-off census `overdue`, fab's queue `queued`.
fn fact_count(fact: &Value) -> Option<u64> {
    if fact.get("state").and_then(Value::as_str) != Some("ok") { return None; }
    ["count", "overdue", "queued"]
        .iter()
        .find_map(|key| fact.get(*key).and_then(Value::as_u64))
}

/// Why a line's count did not read: `None` when the read happened, so the cell shows its number; `off` when no
/// reader runs on this fleet (the second-time reader's own answer, nothing repeats to count); `not read` otherwise.
fn why(fact: &Value) -> Option<&'static str> {
    if fact.get("state").and_then(Value::as_str) == Some("ok") { return None; }
    Some(match fact.get("state").and_then(Value::as_str) {
        Some("off") => "off",
        _ => "not read",
    })
}

/// The five lines and the "Always" footer, each count read from the census where the census names it,
/// and from the one source that exists beside it where it does not.
fn lines(doc: &Value, extra: &[(&str, &Value)]) -> Vec<Line> {
    let brief = rungs_fires(doc, "argv-guard", &["class-brief", "brief-lines"]);
    let guess = match (rung_fires(doc, "argv-guard", "hub-load-guard"), rung_fires(doc, "stop-guard", "hub-load-guard")) {
        (Some(a), Some(b)) => Some(a + b),
        _ => None,
    };
    let edit_checks = guard_fires(doc, "edit-checks");
    let fact = |key: &str| extra.iter().find(|(k, _)| *k == key).map(|(_, v)| *v).unwrap_or(&Value::Null);
    let repeat = fact("repeat");
    let wait = fact("wait");
    let dead = fact("dead");
    vec![
        Line {
            rule: "Don't build it twice.",
            guard: "a helper whose brief does not name the earlier work is refused",
            fires: brief,
            why: None,
            note: String::new(),
        },
        Line {
            rule: "Don't guess.",
            guard: "a claim that a machine is busy, without its figures, is refused",
            fires: guess,
            why: None,
            note: String::new(),
        },
        Line {
            rule: "Don't repeat a mistake, and don't swing.",
            guard: "every commit is checked for known mistakes",
            fires: fact_count(repeat),
            why: why(repeat),
            note: edit_checks.map_or_else(
                || "the refusals of edits did not read".to_owned(),
                |n| format!("edits were refused {n} times"),
            ),
        },
        Line {
            rule: WAIT,
            guard: "idle agents and unanswered messages are chased",
            fires: fact_count(wait),
            why: why(wait),
            note: "the jobs waiting".to_owned(),
        },
        Line {
            rule: "Don't ship it dead.",
            guard: "every landing is checked for code that is never run or left switched off",
            fires: fact_count(dead),
            why: why(dead),
            note: "counted: parts left switched off past the date they were to be switched on".to_owned()
                + &dead.get("said").and_then(Value::as_str).map_or_else(String::new, |said| format!("; {said}")),
        },
    ]
}

const WAIT: &str = "Don't make work wait.";

/// The page body: heading, the census's own freshness line, the five lines as a phone-safe table,
/// and the Always footer.
pub(crate) fn draw(data: &PageData, _settings: &crate::settings::ConsoleSettings) -> String {
    let doc = data.facts.get("document").cloned().unwrap_or(Value::Null);
    let days = doc.get("days").and_then(Value::as_i64).unwrap_or(7);
    let total = doc.get("total").and_then(Value::as_u64);
    let week = match total {
        Some(n) => format!("{} refusals in the last {} days", grouped(n), days),
        None => format!("the last {} days", days),
    };
    let mut unread = String::new();
    // The counts beside the census have sources of their own, so the lines stand without it.
    if data.state == "unknown" {
        let _ = write!(unread, "<p class=\"notice warn\">The refusals of this week were not read: {}.</p>", esc(&unread_why(data)));
    }
    // `unreadable` is null on a clean census and the failure's own words otherwise.
    if let Some(why) = doc.get("unreadable").and_then(Value::as_str) {
        let _ = write!(unread, "<p class=\"notice warn\">The refusals of this week were not read: {}.</p>", esc(why));
    }
    // The counts the census carries no row for, each its own read beside it (estate_readers::read_compact).
    let extra: Vec<(&str, &Value)> = ["repeat", "wait", "dead"]
        .iter()
        .filter_map(|key| data.facts.get(*key).map(|v| (*key, v)))
        .collect();
    // A count of this moment stands under its own heading, never under the week's.
    let (mut rows, mut now) = (String::new(), String::new());
    for line in lines(&doc, &extra) {
        let note = if line.note.is_empty() { String::new() } else { format!("<br><small>{}</small>", esc(&line.note)) };
        let (into, when) = if line.rule == WAIT { (&mut now, "Waiting") } else { (&mut rows, "This week") };
        let _ = write!(
            into,
            "<tr><td data-l=\"The line\"><b>{}</b></td><td data-l=\"Kept by\">{}{}</td><td data-l=\"{when}\">{}</td></tr>",
            esc(line.rule), esc(line.guard), note, count(line.fires, line.why)
        );
    }
    let always = rungs_fires(&doc, "argv-guard", &["owner-door", "public-push", "force-push"]);
    let always_cell = format!("{}{}", count(always, None), if always.is_some() { " together" } else { "" });
    let _ = write!(
        rows,
        "<tr><td data-l=\"The line\"><b>Always.</b> <small>the door and the push rules</small></td><td data-l=\"Kept by\">refusals at the owner's own acts, public pushes and forced pushes</td><td data-l=\"This week\">{always_cell}</td></tr>"
    );
    let full_text = draw_constitution(data.facts.get("constitution_md").and_then(Value::as_str));
    format!(
        "<h1>The Rainbow Compact <small>page one of the constitution — what we owe the work</small></h1>\
         <p class=\"sub\">Each line, the guard that keeps it, and how often it fired this week — {week}. A count that did not read says not read, never 0.</p>\
         {unread}\
         <div class=\"scroll\"><table class=\"cols\"><thead><tr><th>The line</th><th>Kept by</th><th>This week</th></tr></thead><tbody>{rows}</tbody></table></div>\
         <h2>Now</h2><div class=\"scroll\"><table class=\"cols\"><thead><tr><th>The line</th><th>Kept by</th><th>Waiting</th></tr></thead><tbody>{now}</tbody></table></div>\
         {full_text}"
    )
}

/// Format inline markdown (`**bold**` and `` `code` ``) after full HTML escaping so raw tags never inject.
fn md_inline(line: &str) -> String {
    let mut out = String::with_capacity(line.len() + 16);
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i..].starts_with(b"**") {
            if let Some(end) = line[i + 2..].find("**") {
                out.push_str("<b>");
                out.push_str(&esc(&line[i + 2..i + 2 + end]));
                out.push_str("</b>");
                i += end + 4;
                continue;
            }
        }
        if bytes[i] == b'`' {
            if let Some(end) = line[i + 1..].find('`') {
                out.push_str("<code>");
                out.push_str(&esc(&line[i + 1..i + 1 + end]));
                out.push_str("</code>");
                i += end + 2;
                continue;
            }
        }
        let ch = line[i..].chars().next().unwrap();
        let next = i + ch.len_utf8();
        out.push_str(&esc(&line[i..next]));
        i = next;
    }
    out
}

/// Compact escaped Markdown-to-HTML renderer for CONSTITUTION.md (headings, ordered/unordered lists, paragraphs).
fn md_to_html(md: &str) -> String {
    let (mut out, mut list, mut para) = (String::with_capacity(md.len() + 256), "", Vec::<String>::new());
    let flush_para = |out: &mut String, para: &mut Vec<String>| {
        if !para.is_empty() {
            let _ = write!(out, "<p>{}</p>", md_inline(&para.join(" ")));
            para.clear();
        }
    };
    let close_list = |out: &mut String, list: &mut &str| {
        if !list.is_empty() {
            let _ = write!(out, "</{list}>");
            *list = "";
        }
    };
    for raw in md.lines() {
        let t = raw.trim();
        if t.is_empty() {
            flush_para(&mut out, &mut para);
            close_list(&mut out, &mut list);
            continue;
        }
        if let Some(h) = t.strip_prefix("### ") {
            flush_para(&mut out, &mut para);
            close_list(&mut out, &mut list);
            let _ = write!(out, "<h4>{}</h4>", md_inline(h));
        } else if let Some(h) = t.strip_prefix("## ") {
            flush_para(&mut out, &mut para);
            close_list(&mut out, &mut list);
            let _ = write!(out, "<h3>{}</h3>", md_inline(h));
        } else if let Some(h) = t.strip_prefix("# ") {
            flush_para(&mut out, &mut para);
            close_list(&mut out, &mut list);
            let _ = write!(out, "<h2>{}</h2>", md_inline(h));
        } else if let Some(item) = t.strip_prefix("- ").or_else(|| t.strip_prefix("* ")) {
            flush_para(&mut out, &mut para);
            if list != "ul" {
                close_list(&mut out, &mut list);
                out.push_str("<ul>");
                list = "ul";
            }
            let _ = write!(out, "<li>{}</li>", md_inline(item));
        } else if let Some((num, rest)) = t.split_once(". ").filter(|(n, _)| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())) {
            let _ = num;
            flush_para(&mut out, &mut para);
            if list != "ol" {
                close_list(&mut out, &mut list);
                out.push_str("<ol>");
                list = "ol";
            }
            let _ = write!(out, "<li>{}</li>", md_inline(rest));
        } else {
            close_list(&mut out, &mut list);
            para.push(t.to_owned());
        }
    }
    flush_para(&mut out, &mut para);
    close_list(&mut out, &mut list);
    out
}

/// Extract Page One's "What every agent can count on" section plus a folded full copy of CONSTITUTION.md.
fn draw_constitution(md: Option<&str>) -> String {
    let Some(md) = md.filter(|s| !s.trim().is_empty()) else {
        return r#"<p class="sub">Full Rainbow Compact text: not read on this host.</p>"#.to_owned();
    };
    let mut rights = String::new();
    if let Some(start) = md.find("## What every agent can count on") {
        let rest = &md[start..];
        let end = rest[3..].find("\n## ").or_else(|| rest[3..].find("\n# ")).map_or(rest.len(), |i| i + 3);
        let section = &rest[..end];
        let _ = write!(rights, "<section class=\"compact-rights\">{}</section>", md_to_html(section));
    }
    format!(
        "{rights}<details class=\"quiet\"><summary>Read the full Rainbow Compact (Page One &amp; Articles 0&ndash;XVI)</summary>{}</details>",
        md_to_html(md)
    )
}
