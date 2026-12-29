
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
    /// Why it cannot go on, and since when; drawn.
    pub trouble: Option<String>,
    /// The helper places it leaves free while tasks wait, where that is so.
    pub idle: Option<String>,
    pub promises: Vec<(String, String)>,
}

/// "How it is going": a row an agent, which opens its lane at the box where he writes; then the way to every agent.
pub(crate) fn going(agents: &[Going], seats: &serde_json::Value) -> String {
    let mut out = String::from("<h2>How it is going</h2><div class=\"going\">");
    if agents.is_empty() {
        match seats["total"].as_u64() {
            Some(0) => out.push_str(&no_agents(seats["left"].as_u64().unwrap_or(0))),
            _ => out.push_str("<p class=\"sub\">No agent could be read here.</p>"),
        }
    }
    for a in agents {
        let (class, age) = a.age.as_deref().map_or((" class=\"none\"", ""), |age| ("", age));
        let door = if a.lane { format!("/chat/{}", crate::pages_b2::qenc(&fleetd_chat::store::dm_room(&a.seat))) } else { format!("/seats?seat={}", crate::pages_b2::qenc(&a.seat)) };
        let _ = write!(
            out, "<div class=\"go\">{}<a class=\"open\" href=\"{door}#write\"><b>{}</b><small>{age}</small><span{class}>{}</span></a>",
            a.mood, esc(&a.seat), esc(&a.words)
        );
        if let Some(why) = &a.trouble { let _ = write!(out, "<p class=\"bad\">{why}</p>"); }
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
    out + "</div><p><a class=\"lone\" href=\"/seats\">All agents</a></p>"
}

/// An agents' list that read and has nobody in it: how many have left, and how to add one (README.md's own commands).
pub(crate) fn no_agents(left: u64) -> String {
    let none = match left { 0 => "You have no agents yet.".to_owned(), 1 => "You have no agents now; 1 is archived.".to_owned(), n => format!("You have no agents now; {n} are archived.") };
    format!(r#"<p class="sub">{none}</p><p class="sub">Start an agent, from your project's folder: <code>fleet seat add app-claude --approve-start</code>, then <code>fleet seat spawn app-claude</code></p>"#)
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
