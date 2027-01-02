//! A project whose row says `"commits": "squash"` gets one commit a change, with one parent and the author's words.
//!
//! All else asks main who it holds: what is in already, what a branch brings that is new, who came in with whom. The store
//! keeps the second parent to itself, as a graft (`git replace`), so that Git reads main here as where every change is a
//! merge. A graft is never pushed. It is made again from main's own messages.
//!
//! Others read this main, so a commit's [super::Record] is not in its message: there stands [line] alone, and the record is
//! a note of the commit in the store, under [NOTES], never pushed. The log has it all; the note is for when the log is lost.

use super::history;
use crate::enter_merge::Merger;
use crate::kinds::Oid;
use fleetd_infra::attribution::{authoring_lines, has_vendor_address, py_casefold};
use fleetd_infra::fabhome;
use fleetd_infra::pyjson::PyJson;
use fleetd_store::settings::catalog::Catalog;
use fleetd_store::settings::products::Product;
use std::path::Path;

/// How the words must look, for whoever is refused.
const SHAPE: &str = "a title line, an empty line, then a body";

/// The words as they go on main: without the lines that credit a tool or name our own records.
pub fn words(text: &str) -> Result<String, String> {
    let text = uncredited(text);
    let mut rows = text.lines();
    match (rows.next(), rows.next(), rows.next()) {
        (Some(title), Some(""), Some(body)) if !title.is_empty() && !body.is_empty() => Ok(text.clone()),
        _ => Err(format!("its words are not {SHAPE}")),
    }
}

pub fn uncredited(text: &str) -> String {
    let (marks, models) = attribution_words();
    let mut lines: Vec<&str> = text.lines().map(str::trim_end).filter(|l| !credit(l, &marks, &models)).collect();
    // Where a credit stood between two empty lines, one is left.
    lines.dedup_by(|a, b| a.is_empty() && b.is_empty());
    lines.join("\n").trim_matches('\n').to_owned()
}

/// Which line comes off main: Fleet's own record, or a line the shared grammar reads as crediting a model.
fn credit(line: &str, marks: &[String], models: &[String]) -> bool {
    record(line) || link(line) || !authoring_lines(&bare(line), marks, models).is_empty()
}

/// A line that stands as a link at an AI vendor's domain: the harness's own session or share URL, which says which model
/// wrote it whatever display name is written over it. [`authoring_lines`] reads footers and `key:` lines only, so a bare
/// link on a line of its own is no hit there, and this is the one arm the shared grammar has no answer for; it reads the
/// domain through [`has_vendor_address`], the same [`AI_DOMAINS`] every other guard reads (attribution.rs:24, "a harness can
/// write a plain display name over its vendor's address or link").
///
/// THE LINE IS THE URL ALONE. A URL with something of its own beside it — a sentence of what the endpoint returns, a note of
/// what the share holds — is the author's words, not the harness's credit, and it stays on main however the vendor domain
/// stands in it. Past [bare]'s marks the line leads with the scheme and ends there, as the link this arm replaces led with
/// it.
fn link(line: &str) -> bool {
    let low = bare(line);
    let scheme = low.starts_with("https://") || low.starts_with("http://");
    scheme && !low[7..].contains([' ', '\t']) && has_vendor_address(&low)
}

/// Fleet's own record lines: the landing note and the seat that made it. The shared grammar says nothing of them, for they
/// name our own records rather than a model, and every one of them comes off main as it always has.
fn record(line: &str) -> bool {
    let low = bare(line);
    let key = low.split_once(':').map_or("", |(key, _)| key);
    !key.contains(' ') && (key.starts_with("fleet-") || key == "land-record")
}

/// A line read for what it LEADS with: the harness's own mark and any leading whitespace taken off, casefolded.
fn bare(line: &str) -> String {
    py_casefold(line.trim_start_matches(['\u{1f916}', ' ', '\t', '_', '*']))
}

/// The owner's attribution words, casefolded: `judge.attribution_marks` and `judge.attribution_models`, read fresh from the
/// estate on each landing so a long-lived `fleet-land` process sees words the owner adds or retires without a restart.
pub fn attribution_words() -> (Vec<String>, Vec<String>) {
    attribution_words_at(fabhome::fleet_home_in(&fabhome::process_env).as_deref())
}

/// The estate's two attribution lists over the fleet home this process stands in, each falling back to the shipped fleet
/// catalog's own default when the estate reads nothing (or when no fleet home is known, without reading `./settings.json`
/// from the current working directory): a landing is never left with fewer words than the catalog ships.
pub fn attribution_words_at(fleet_home: Option<&Path>) -> (Vec<String>, Vec<String>) {
    let fleet = fleet_home.map(|home| {
        let global = home.join("_global");
        Product::fleet(&global, Some(&fabhome::for_global(&global)), Catalog::shipped_fleet_arc())
    });
    let words = |key: &str| -> Vec<String> {
        let held = fleet.as_ref().and_then(|f| match f.lookup(key, None) {
            Some((PyJson::Array(items), _)) => Some(items),
            _ => None,
        });
        held.or_else(|| match Catalog::shipped_fleet_arc().default_of(key) {
            Some(PyJson::Array(items)) => Some(items.clone()),
            _ => None,
        })
        .unwrap_or_default()
            .into_iter()
            .filter_map(|w| w.as_str().map(py_casefold))
            .collect()
    };
    (words("judge.attribution_marks"), words("judge.attribution_models"))
}

/// Where the store keeps each commit's record.
pub const NOTES: &str = "refs/notes/land-record";

/// The message as it goes on main and the record that stays here. None: the message has no record.
pub fn parted<'a>(message: &'a str, number: u64, tip: Option<&Oid>) -> Option<(String, &'a str)> {
    let (words, record) = message.rsplit_once(super::RECORD)?;
    let tip = tip.map_or(String::new(), |t| format!(" {t}"));
    Some((format!("{words}{}{number}{tip}\n", super::RECORD), record.trim_end()))
}

/// What main says of a commit made here: its number, the count of main's own commits up to it, and the author's tip, which a
/// commit that takes one out has none of.
pub fn line(message: &str) -> Option<(u64, Option<Oid>)> {
    let mut said = message.lines().rev().find_map(|l| l.strip_prefix(super::RECORD))?.split(' ');
    let number = said.next()?.parse().ok()?;
    Some((number, said.next().and_then(|t| Oid::try_from(t.to_string()).ok())))
}

/// The words of a commit that takes `gone` out: its title, where main has it from here and so names nobody, and why.
pub fn taking_out(gone: &str, why: &str) -> String {
    let title = line(gone).and_then(|_| gone.lines().next()).unwrap_or("an earlier change");
    let title = format!("take out: {title}");
    words(&format!("{title}\n\n{why}")).unwrap_or(title)
}

/// Grafts every squash landing of main whose author's tip the store holds and that has no graft yet.
pub(super) fn remember(git: &Merger, head: &Oid) -> Result<(), String> {
    let landings = history::commits(git, &["--first-parent", "--grep=^Land-Record: [0-9]* [0-9a-f]*$", head.as_str()])?;
    let grafted = git.git(&["replace", "-l"])?;
    let mut new = false;
    for c in landings.iter().filter(|c| !grafted.lines().any(|g| g == c.place.commit.as_str())) {
        let Some((_, Some(tip))) = line(&c.message) else { continue };
        if git.holds_commit(&tip)? {
            git.git(&["replace", "--graft", c.place.commit.as_str(), c.place.parent.as_str(), tip.as_str()])?;
            new = true;
        }
    }
    // The processes that stay open read the grafts once, when they first need one.
    if new {
        git.forget();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attribution_words_at_reads_live_settings_and_ignores_cwd_when_none() {
        let base = std::env::temp_dir().join(format!("fleet-squash-attr-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let global = base.join("_global");
        std::fs::create_dir_all(&global).unwrap();
        std::fs::write(
            global.join("settings.json"),
            r#"{"judge.attribution_models": ["CustomModelOne"]}"#,
        )
        .unwrap();
        let (marks, models) = attribution_words_at(Some(&base));
        assert!(models.iter().any(|m| m == "custommodelone"), "expected live override: {models:?}");
        assert!(!marks.is_empty(), "shipped default marks kept when unset");
        // Live edit is picked up on the next call (no stale OnceLock).
        std::fs::write(
            global.join("settings.json"),
            r#"{"judge.attribution_models": ["CustomModelTwo"]}"#,
        )
        .unwrap();
        let (_, models2) = attribution_words_at(Some(&base));
        assert!(models2.iter().any(|m| m == "custommodeltwo"), "expected updated override: {models2:?}");
        assert!(!models2.iter().any(|m| m == "custommodelone"), "stale word must be gone: {models2:?}");
        // None fleet_home falls back directly to shipped catalog defaults.
        let (def_marks, def_models) = attribution_words_at(None);
        assert!(def_models.iter().any(|m| m == "claude"), "shipped defaults expected: {def_models:?}");
        assert!(!def_marks.is_empty());
        let _ = std::fs::remove_dir_all(&base);
    }
}
