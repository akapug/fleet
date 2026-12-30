
use crate::render::esc;
use std::fmt::Write as _;

/// The page's answer in one line: `lead` stands out, `rest` (escaped by its caller) says what is behind it.
pub(crate) fn headline(id: &str, lead: &str, rest: &str, warn: bool) -> String {
    let tone = if warn { " warn" } else { "" };
    format!("<p class=\"headline{tone}\" id=\"{}\"><b>{}</b> {rest}</p>", esc(id), esc(lead))
}

/// What is wrong, at most `shown` of it (each escaped by its caller), then how many more there are.
pub(crate) fn reasons(all: &[String], shown: usize) -> String {
    let mut out = String::from("<ul class=\"reasons\">");
    for one in all.iter().take(shown) {
        let _ = write!(out, "<li>{one}</li>");
    }
    if all.len() > shown {
        let _ = write!(out, "<li>and {} more</li>", all.len() - shown);
    }
    out + "</ul>"
}

/// One agent on Home: what it last said has changed, and what is wrong with it where something is.
pub(crate) struct Going {
    pub seat: String,
    /// Whether a lane with it is written in; one without has its box on the agent's own page.
    pub lane: bool,
    /// Its mood's cell, drawn (crate::pages_people_trace).
    pub mood: String,
    /// How old its words are; None where there are none, and `words` says why.
    pub age: Option<String>,
    pub words: String,
    /// How its turns ended where it said more than its status line, newest first (crate::sensors `answers`).
    pub said: Vec<Said>,
    /// When he last wrote to it; 0 where he never did.
    pub wrote: f64,
    /// The box he answers in, drawn, in the one row the address opens (`/?to=NAME`).
    pub open: Option<String>,
    /// Why it cannot go on, and since when; drawn.
    pub trouble: Option<String>,
    /// The press that starts it again, drawn, where its program ended and nobody stopped it.
    pub acts: String,
    /// The helper places it leaves free while tasks wait, where that is so.
    pub idle: Option<String>,
    pub promises: Vec<(String, String)>,
}

/// What one turn ended with, when, and how long ago that is.
pub(crate) struct Said { pub text: String, pub at: f64, pub age: String, pub cut: bool }

impl Going {
    /// When it said what he has not answered; 0 where nothing waits.
    pub(crate) fn waits(&self) -> f64 { self.said.first().map(|s| s.at).filter(|at| *at > self.wrote).unwrap_or(0.0) }

    /// What it said to him, folded to its beginning under a row's status line: paler once he wrote after it, since he answers
    /// some of them twice. Opened, assets/console_parts.js asks the row's address for the whole of it and the box; without
    /// script the link leads there.
    fn answer(&self) -> String {
        let Some(newest) = self.said.first() else { return String::new() };
        let (seat, waits) = (esc(&self.seat), self.waits() > 0.0);
        let age = if self.age.as_deref() == Some(&newest.age) { String::new() } else { format!("<small>{}</small> ", newest.age) };
        let whole = self.open.as_deref().map_or_else(String::new, |write| {
            let one = |s: &Said| format!("<p class=\"sub\">{} ago{}</p><div class=\"words\">{}</div>", s.age, if s.cut { ", only its first part" } else { "" }, paragraphs(&s.text));
            let earlier: String = self.said[1..].iter().filter(|s| s.at > self.wrote).map(one).rev().collect();
            let earlier = if earlier.is_empty() { earlier } else { format!("<details><summary>What it said before that</summary>{earlier}</details>") };
            format!("<div id=\"at-{seat}\" class=\"at\">{earlier}{}{write}</div>", one(newest))
        });
        format!(
            "<details class=\"saying{}\" data-seat=\"{seat}\"{}><summary><a href=\"/?to={}\">{age}{}</a></summary>{whole}</details>",
            if waits { "" } else { " old" }, if self.open.is_some() { " open" } else { "" }, crate::pages_b2::qenc(&self.seat), esc(&crate::chat::opening(&newest.text))
        )
    }
}

/// A text as the paragraphs he can answer: a point of a list is one of its own.
fn paragraphs(text: &str) -> String {
    let point = |line: &str| line.strip_prefix(['-', '*', '\u{2022}']).is_some_and(|rest| rest.starts_with(' '))
        || line.split_once(['.', ')']).is_some_and(|(n, rest)| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) && rest.starts_with(' '));
    let (mut all, mut within): (Vec<(bool, String)>, bool) = (Vec::new(), false);
    for line in crate::chat::unmarked(text).0.lines().map(str::trim_end) {
        let point = point(line.trim_start());
        match all.last_mut().filter(|_| within && !point) {
            _ if line.is_empty() => {}
            Some((_, words)) => { words.push('\n'); words.push_str(line); }
            None => all.push((point, line.to_owned())),
        }
        within = !line.is_empty();
    }
    all.iter().map(|(point, words)| format!("<p{}>{}</p>", if *point { " class=\"li\"" } else { "" }, crate::decisions::linked_text(words))).collect()
}

/// "How it is going": a row an agent, which opens its lane at the box where he writes; then the way to every agent. Those
/// with something he has not answered stand first (Console::going), and one line says how many more have.
pub(crate) fn going(agents: &[Going], seats: &serde_json::Value) -> String {
    let mut out = String::from("<h2>How it is going</h2><div class=\"going\">");
    if agents.is_empty() {
        match seats["total"].as_u64() {
            Some(0) => out.push_str(&no_agents(seats["left"].as_u64().unwrap_or(0))),
            // The count reads and nobody has a row, as when the last one was just archived: an empty list, not a failed read.
            Some(_) => out.push_str("<p class=\"sub\">No word from an agent to show.</p>"),
            None => out.push_str("<p class=\"sub\">No agent could be read here.</p>"),
        }
    }
    let shown = |(at, a): &(usize, &Going)| *at < crate::home_work::AGENTS_SHOWN || a.open.is_some();
    for (_, a) in agents.iter().enumerate().filter(shown) {
        let (class, age) = a.age.as_deref().map_or((" class=\"none\"", ""), |age| ("", age));
        let door = if a.lane { format!("/chat/{}", crate::pages_b2::qenc(&fleetd_chat::store::dm_room(&a.seat))) } else { format!("/seats?seat={}", crate::pages_b2::qenc(&a.seat)) };
        let words = if a.words.is_empty() { String::new() } else { format!("<span{class}>{}</span>", esc(&a.words)) };
        let _ = write!(out, "<div class=\"go\">{}<a class=\"open\" href=\"{door}#write\"><b>{}</b><small>{age}</small>{words}</a>{}", a.mood, esc(&a.seat), a.answer());
        if let Some(why) = &a.trouble { let _ = write!(out, "<p class=\"bad\">{why}</p>"); }
        if !a.acts.is_empty() { let _ = write!(out, "<p class=\"ag-act\">{}</p>", a.acts); }
        if let Some(idle) = &a.idle { let _ = write!(out, "<p class=\"idle\">{}</p>", esc(idle)); }
        if !a.promises.is_empty() {
            let items: Vec<String> = a
                .promises
                .iter()
                .map(|(age, sentence)| format!("{} <small>({} ago)</small>", esc(sentence), esc(age)))
                .collect();
            let _ = write!(out, "<p class=\"promises\"><b>Open promises:</b> {}</p>", items.join("; "));
        }
        out.push_str("</div>");
    }
    let more = match agents.iter().enumerate().filter(|one| !shown(one) && one.1.waits() > 0.0).count() {
        0 => String::new(),
        n => format!("<a class=\"lone\" href=\"/chat?tab=agents\">{n} more {} said something</a> ", if n == 1 { "has" } else { "have" }),
    };
    let _ = write!(out, "</div><p>{more}<a class=\"lone\" href=\"/seats\">All agents</a></p>");
    out
}

/// An agents' list that read and has nobody in it: how many have left, and how to add one (README.md's own commands).
pub(crate) fn no_agents(left: u64) -> String {
    let none = match left { 0 => "You have no agents yet.".to_owned(), 1 => "You have no agents now; 1 is archived.".to_owned(), n => format!("You have no agents now; {n} are archived.") };
    format!(r#"<p class="sub">{none}</p><details><summary>Add an agent</summary><p class="sub">No page adds one yet. In your project's folder, run <code>fleet seat add app-claude --approve-start</code>, then <code>fleet seat spawn app-claude</code></p></details>"#)
}

/// Home's own list of what a new owner has not set up yet, each a link to the page it stands on; none once all is done.
pub(crate) fn to_set_up(no_project: bool, no_phone: bool) -> String {
    let steps: String = [(no_project, "/projects", "Add a project"), (no_phone, "/settings#messages", "Get messages on your phone")]
        .iter().filter(|step| step.0).map(|(_, page, words)| format!(r#"<p><a class="lone" href="{page}">{words}</a></p>"#)).collect();
    if steps.is_empty() { steps } else { format!("<h2>Still to set up</h2>{steps}") }
}

/// Short facts, each under its name: a line for every value (escaped by its caller).
pub(crate) fn facts(all: &[(&str, Vec<String>)]) -> String {
    let rows: String = all.iter().map(|(name, lines)| format!("<dt>{}</dt><dd>{}</dd>", esc(name), lines.join("<br>"))).collect();
    format!("<dl class=\"brief\">{rows}</dl>")
}

/// The first screen's tiles, three across on a desktop and two on a phone.
pub(crate) fn status_tiles(tiles: &str) -> String {
    format!("<div class=\"tiles status\">{tiles}</div>")
}

/// The first `max` characters of a line, with an ellipsis when it was longer.
pub(crate) fn clipped(line: &str, max: usize) -> String {
    match line.char_indices().nth(max) {
        Some((at, _)) => format!("{}...", line[..at].trim_end()),
        None => line.to_owned(),
    }
}
