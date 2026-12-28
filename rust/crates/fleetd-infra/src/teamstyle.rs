//! A TEAM STYLE is a theme for the team: a file of POSTS beside the real agents, never a new agent. An agent keeps
//! its name, key and face; the style names the post it wears ("Tactical", never Worf; "Engineering", never La Forge).
//! The file carries the same few keys for every style — `places`, `areas` — and every key is optional: what
//! a style does not name falls back to the plain word, so a new place or area of ours never breaks a style.
//!
//! WHERE: shipped styles in the release's `contrib/cultures/NAME/style.json` and `culture/NAME/style.json`; own ones
//! in the fleet home (`<global>/cultures/NAME/style.json`, the installed-cultures dir), same form, and own ones win
//! over shipped ones of one name. The pick is ONE setting, `fleet.team_style`, default `plain`: plain is itself such
//! a file, and with plain nothing anywhere looks or reads different from today.
//!
//! WHAT A STYLE IS NOT (the law of the class): a style never carries rules, skills, rights, hooks, settings or how
//! much an agent talks; it is not selected through `fleet.culture` (a culture carries rules, a style must not). The
//! words live in one small data file; the machinery lives nowhere in it.
//!
//! The one function is [`title_for`]: it knows no style by name.

use serde_json::Value;
use std::path::Path;

/// The setting that picks the style: one choice, plain by default.
pub const SETTING: &str = "fleet.team_style";

/// The default and fallback style: plain is itself such a file.
pub const PLAIN: &str = "plain";

/// The file each style carries, beside its other culture files.
pub const FILE: &str = "style.json";

/// The running release root: `FLEET_RELEASE_ROOT` when it is a directory, else the release tree this binary lives in
/// (`<releases|releases-staging>/<name>/`), the same reading `fleetd-store`'s `products::running_release_root` takes.
/// Replicated here (fleetd-infra sits below fleetd-store, so it cannot borrow it) so the one function below is
/// self-contained and every caller that reads a style gets the same release the running fleet does.
pub fn release_root() -> Option<std::path::PathBuf> {
    if let Some(p) = std::env::var_os("FLEET_RELEASE_ROOT").filter(|v| !v.is_empty()).map(std::path::PathBuf::from).filter(|p| p.is_dir()) {
        return Some(p);
    }
    let exe = std::env::current_exe().and_then(|p| std::fs::canonicalize(&p).or(Ok(p))).ok()?;
    let (bin, tree) = (exe.parent()?.to_path_buf(), exe.parent()?.parent()?.to_path_buf());
    let ch = tree.parent()?.file_name()?.to_owned();
    (bin.file_name()?.to_str() == Some("bin") && (ch == crate::release_estate::RELEASES_DIR || ch == crate::release_estate::STAGING_RELEASES_DIR))
        .then_some(tree)
}

/// The largest style file this reader decodes.
const MAX_BYTES: u64 = 1 << 16;

/// A style's words: the two maps of `style.json`, every entry optional.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Style {
    /// place -> title (person, chief, lead, expert, reviewer, builder, worker, helper, ...)
    pub places: Vec<(String, String)>,
    /// area -> post (our real areas: console, landing, accounts, rules, boxes, local models, memory, ...)
    pub areas: Vec<(String, String)>,
}

impl Style {
    /// The word a style names for `place`, else the place itself: the plain word is always there.
    pub fn place<'a>(&'a self, place: &'a str) -> &'a str {
        self.places.iter().find(|(k, _)| k.eq_ignore_ascii_case(place)).map_or(place, |(_, v)| v.as_str())
    }

    /// The post for an area as an agent's record writes it (a whole sentence): of the style's area keys, the one that
    /// stands first in the text as whole words wins, the longer one where two start together.
    fn area(&self, area: &str) -> Option<&str> {
        let text = area.to_ascii_lowercase();
        let edge = |c: Option<char>| !c.is_some_and(char::is_alphanumeric);
        let first = |key: &str| {
            let key = key.to_ascii_lowercase();
            text.match_indices(&key).find(|(at, _)| edge(text[..*at].chars().next_back()) && edge(text[at + key.len()..].chars().next())).map(|(at, _)| at)
        };
        self.areas.iter().filter(|(k, _)| !k.is_empty()).filter_map(|(k, v)| Some(((first(k)?, std::cmp::Reverse(k.len())), v.as_str()))).min_by_key(|(at, _)| *at).map(|(_, v)| v)
    }

    /// The post of `place`: a rank of the chain wears its rank; everybody below wears the post of the thing they look
    /// after, where named.
    pub fn title<'a>(&'a self, place: &'a str, area: &str) -> &'a str {
        let ranked = matches!(place, "person" | "chief" | "lead");
        let post = if ranked { None } else { self.area(area) };
        post.unwrap_or_else(|| self.place(place))
    }
}

/// The style chosen in `<global>/settings.json` (`fleet.team_style`), read as every setting is (so a pick with an end
/// ends), normalized: a style name is the culture name
/// law (`[a-z0-9][a-z0-9-]*`), and anything else reads as `plain` (the default, never an error).
pub fn chosen(global: &Path) -> String {
    name_of(Some(&crate::settings_read::ShippedSettings::load(global).value(SETTING)))
}

/// One name under the culture name law, else `plain`.
fn name_of(raw: Option<&Value>) -> String {
    let Some(Value::String(s)) = raw else { return PLAIN.to_owned() };
    let s = s.trim();
    let b = s.as_bytes();
    let ok = !b.is_empty()
        && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit())
        && b.iter().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-');
    if ok { s.to_owned() } else { PLAIN.to_owned() }
}

/// The style's directory, own first: `<global>/cultures/<name>` (the installed-cultures dir, same form as shipped),
/// then the release's `culture/<name>`, then the release's `contrib/cultures/<name>`. Own ones win over shipped
/// ones of one name. `release_root` is the running release, or None where it does not read.
pub fn style_dir(global: &Path, name: &str, release_root: Option<&Path>) -> Option<std::path::PathBuf> {
    let own = global.join("cultures").join(name);
    if own.is_dir() {
        return Some(own);
    }
    let rel = release_root?;
    for base in [rel.join("culture"), rel.join("contrib").join("cultures")] {
        let dir = base.join(name);
        if dir.is_dir() {
            return Some(dir);
        }
    }
    None
}

/// The words of one style: its `style.json` where it has one (an unreadable or malformed file reads as no words,
/// never a fault of the page), else the empty style whose every word falls back to the plain one.
pub fn words(dir: &Path) -> Style {
    let Ok(bytes) = std::fs::read(dir.join(FILE)) else { return Style::default() };
    if bytes.len() as u64 > MAX_BYTES {
        return Style::default();
    }
    let Ok(Value::Object(doc)) = serde_json::from_slice::<Value>(&bytes) else { return Style::default() };
    let map = |key: &str| doc.get(key).and_then(Value::as_object).map(|m| {
        m.iter().filter_map(|(k, v)| v.as_str().map(|w| (k.clone(), w.to_owned()))).collect()
    });
    Style {
        places: map("places").unwrap_or_default(),
        areas: map("areas").unwrap_or_default(),
    }
}

pub fn title_for(global: &Path, place: &str, area: &str) -> Option<String> {
    title_under(global, place, area, release_root().as_deref())
}

/// The one function with the release root named, so a test (and any caller that already reads the release once)
/// passes the environment and paths explicitly instead of setting a process-wide variable.
pub fn title_under(global: &Path, place: &str, area: &str, rel: Option<&Path>) -> Option<String> {
    Some(worn_under(global, rel)?.title(place, area).to_owned())
}

/// The chosen style's words, for whoever draws a post for each of many agents: read once, then [`Style::title`] for each.
/// None where [`title_for`] draws nothing.
pub fn worn(global: &Path) -> Option<Style> { worn_under(global, release_root().as_deref()) }

fn worn_under(global: &Path, rel: Option<&Path>) -> Option<Style> {
    let name = chosen(global);
    // Plain is the default and is itself such a file: with it, nothing is drawn and nothing differs from today.
    if name == PLAIN {
        return None;
    }
    let dir = style_dir(global, &name, rel)?;
    let style = words(&dir);
    // A style with nothing to say stays short: no words, nothing drawn.
    (!(style.places.is_empty() && style.areas.is_empty())).then_some(style)
}

/// The styles that carry a `style.json`, in the order [`style_dir`] resolves a name: own first, then shipped.
/// `fleet culture style list` names them; a folder with no style file is no style.
pub fn listed(global: &Path, release_root: Option<&Path>) -> Vec<(String, std::path::PathBuf)> {
    let mut out = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    let mut bases: Vec<(std::path::PathBuf, bool)> = Vec::new();
    let own = global.join("cultures");
    if own.is_dir() {
        bases.push((own, true));
    }
    if let Some(rel) = release_root {
        bases.push((rel.join("culture"), false));
        bases.push((rel.join("contrib").join("cultures"), false));
    }
    for (top, _own) in bases {
        let Ok(entries) = std::fs::read_dir(&top) else { continue };
        let mut names: Vec<std::path::PathBuf> = entries.flatten().map(|e| e.path()).collect();
        names.sort();
        for dir in names {
            let Some(name) = dir.file_name().and_then(|n| n.to_str()).map(str::to_owned) else { continue };
            if seen.contains(&name) || name.starts_with('.') || !dir.is_dir() {
                continue;
            }
            if !dir.join(FILE).is_file() {
                continue;
            }
            seen.insert(name.clone());
            out.push((name, dir));
        }
    }
    out
}

/// `fleet culture style copy NAME NEW`: make a copy of a style to start from, into the fleet home's own layer
/// (own ones win over shipped ones of one name). The new name follows the culture name law.
pub fn copy(global: &Path, name: &str, new: &str, release_root: Option<&Path>) -> Result<std::path::PathBuf, String> {
    let bad = |why: String| Err(format!("fleet culture style copy: {why}"));
    let valid = |n: &str| {
        let b = n.as_bytes();
        !b.is_empty()
            && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit())
            && b.iter().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
    };
    if !valid(new) {
        return bad(format!("'{new}' is not a style name: a style name is lowercase letters, digits and dashes"));
    }
    let src = style_dir(global, name, release_root).filter(|d| d.join(FILE).is_file()).ok_or_else(|| format!("no style '{name}' to copy from (fleet culture style list names them)"))?;
    let dst = global.join("cultures").join(new);
    if dst.exists() {
        return bad(format!("'{}' already exists in your own layer; choose another name", dst.display()));
    }
    std::fs::create_dir_all(&dst).map_err(|e| format!("fleet culture style copy: {}: {e}", dst.display()))?;
    std::fs::copy(src.join(FILE), dst.join(FILE)).map_err(|e| format!("fleet culture style copy: {}: {e}", dst.display()))?;
    Ok(dst.join(FILE))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn title_for_draws_nothing_when_plain_is_chosen() {
        let dir = std::env::temp_dir().join(format!("ts-plain-{}", std::process::id()));
        std::fs::create_dir_all(&dir).ok();
        std::fs::write(dir.join("settings.json"), b"{}").ok();
        assert_eq!(title_for(&dir, "lead", ""), None, "plain (the default) draws nothing: nothing differs from today");
        assert_eq!(title_for(&dir, "reviewer", "console"), None);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn title_for_draws_the_chosen_styles_word_for_a_place_it_names() {
        let dir = std::env::temp_dir().join(format!("ts-starfleet-{}", std::process::id()));
        let shipped = dir.join("release").join("contrib").join("cultures").join("starfleet");
        std::fs::create_dir_all(&shipped).ok();
        std::fs::write(
            shipped.join(FILE),
            br#"{"places": {"chief": "Number One", "builder": "Engineering"}}"#,
        )
        .ok();
        std::fs::write(dir.join("settings.json"), br#"{"fleet.team_style": "starfleet"}"#).ok();
        let rel = dir.join("release");
        let chief = title_under(&dir, "chief", "", Some(&rel));
        let builder = title_under(&dir, "builder", "", Some(&rel));
        let lead = title_under(&dir, "lead", "", Some(&rel));
        assert_eq!(chief.as_deref(), Some("Number One"));
        assert_eq!(builder.as_deref(), Some("Engineering"));
        // A place the style does not name falls back to the plain word, still drawn (the style is chosen).
        assert_eq!(lead.as_deref(), Some("lead"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn title_for_reads_the_chosen_styles_words_and_their_own_layer_wins() {
        let dir = std::env::temp_dir().join(format!("ts-chosen-{}", std::process::id()));
        let shipped = dir.join("release").join("contrib").join("cultures").join("starfleet");
        std::fs::create_dir_all(&shipped).ok();
        std::fs::write(
            shipped.join(FILE),
            br#"{"places": {"chief": "Number One", "reviewer": "Tactical"}, "areas": {"console": "Operations"}}"#,
        )
        .ok();
        std::fs::write(dir.join("settings.json"), format!(r#"{{"{SETTING}": "starfleet"}}"#)).ok();
        let rel = dir.join("release");
        assert_eq!(chosen(&dir), "starfleet");
        let d = style_dir(&dir, "starfleet", Some(&rel)).expect("the shipped dir");
        let style = words(&d);
        assert_eq!(style.place("chief"), "Number One");
        assert_eq!(style.place("lead"), "lead", "a place the style does not name falls back to the plain word");
        assert_eq!(style.area("the console, every page"), Some("Operations"));
        // Own ones win over shipped ones of one name.
        let own = dir.join("cultures").join("starfleet");
        std::fs::create_dir_all(&own).ok();
        std::fs::write(own.join(FILE), br#"{"places": {"chief": "Captain"}}"#).ok();
        let d = style_dir(&dir, "starfleet", Some(&rel)).expect("the own dir");
        assert_eq!(words(&d).place("chief"), "Captain");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_malformed_style_file_reads_as_no_words_and_a_bad_pick_reads_as_plain() {
        let dir = std::env::temp_dir().join(format!("ts-bad-{}", std::process::id()));
        std::fs::create_dir_all(&dir).ok();
        let own = dir.join("cultures").join("broken");
        std::fs::create_dir_all(&own).ok();
        std::fs::write(own.join(FILE), b"{not json").ok();
        assert_eq!(words(&own), Style::default());
        std::fs::write(dir.join("settings.json"), br#"{"fleet.team_style": "../escape"}"#).ok();
        assert_eq!(chosen(&dir), "plain");
        std::fs::remove_dir_all(&dir).ok();
    }
}