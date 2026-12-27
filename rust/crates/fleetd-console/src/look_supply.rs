
use crate::render::esc;
use std::fmt::Write as _;

/// One headline number. A number that did not read is `None` and is said in words, never drawn as 0.
pub(crate) struct Fact {
    pub label: &'static str,
    pub value: Option<u64>,
    pub note: String,
    pub href: String,
    pub warn: bool,
}

/// The headline numbers of a page, side by side; a phone puts two in a row.
pub(crate) fn facts(items: &[Fact]) -> String {
    let mut out = String::from("<div class=\"facts\">");
    for f in items {
        let big = f.value.map_or_else(|| "not read".to_owned(), |n| n.to_string());
        let class = match (f.value, f.warn) { (None, _) => " unread", (Some(n), true) if n > 0 => " warn", _ => "" };
        let _ = write!(out, "<a class=\"fact{class}\" href=\"{}\"><b>{big}</b> <span>{}</span><small>{}</small></a>", esc(&f.href), esc(f.label), esc(&f.note));
    }
    out.push_str("</div>");
    out
}

/// What is left of a whole, as a bar. A part past the whole fills it.
pub(crate) fn left_bar(left: f64, whole: f64, low: bool) -> String {
    let pct = if whole > 0.0 { share(left, Some(whole)) } else { 0.0 };
    format!("<i class=\"left{}\"><i style=\"width:{pct:.0}%\"></i></i>", if low { " low" } else { "" })
}

/// How much of a pool is left, as a share of the whole pool, on every page that says it: a pool of three accounts holds 300,
/// so 101 left is a third. `left` and `whole` are in the pool's own points, 100 an account.
pub(crate) fn share(left: f64, whole: Option<f64>) -> f64 {
    let pct = (left / whole.filter(|w| *w > 0.0).unwrap_or(100.0) * 100.0).clamp(0.0, 100.0);
    if pct == 0.0 { 0.0 } else { pct }
}

/// Something quiet, folded to one line.
pub(crate) fn folded(line: &str, body: &str) -> String {
    format!("<details class=\"quiet\"><summary>{}</summary>{body}</details>", esc(line))
}

/// Hours in the words a person plans with: "under an hour", "15 hours", "4.5 days".
pub(crate) fn hours_words(h: f64) -> String {
    match h {
        h if h < 1.0 => "under an hour".into(),
        h if h.round() <= 1.0 => "1 hour".into(),
        h if h < 48.0 => format!("{h:.0} hours"),
        h => format!("{:.1} days", h / 24.0),
    }
}

/// A page that draws its own tab strip and did not read: the strip stays, so the way out does too, and the reason is said.
pub(crate) fn unread_page(key: &str, route: &str, above: &str, data: &crate::backing::PageData, query: &serde_json::Map<String, serde_json::Value>) -> String {
    let why = data.sources.iter().find_map(|s| s.why.as_deref()).unwrap_or("source unreadable");
    format!(r#"<section class="panel" data-view="{key}">{}{above}<p class="notice warn"><span class="pill warn">UNKNOWN</span> {}</p></section>"#, crate::navplan::strip(key, route, query, true), esc(why))
}
