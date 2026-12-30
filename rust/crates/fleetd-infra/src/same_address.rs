
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::filecache::{hold_newest, FileStamp};
use crate::routeread::plain_address;

pub const SETTING: &str = "projects.same_address";
/// How a word of it is written.
pub const FORM: &str = "<old address>=<new address>, both as HOST/OWNER/NAME (e.g. github.com/example/shop=github.com/example/store)";

/// By a new address: the one before it.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct SameAddress(BTreeMap<String, String>);

/// The two addresses of a word, or why it names none.
fn pair(word: &str) -> Result<(String, String), String> {
    let full = |side: &str| {
        let low = side.to_lowercase();
        let parts: Vec<&str> = low.trim_start_matches('/').split('/').collect();
        let named = parts.iter().all(|p| !matches!(*p, "" | "." | "..")) && (low.starts_with('/') || parts.len() > 2);
        if named && !low.contains(|c: char| c.is_whitespace() || c.is_control() || "@*?=\\".contains(c)) && plain_address(&low) == low {
            Ok(low)
        } else {
            Err("one side is no full address (no https://, no user, no .git at the end)".to_owned())
        }
    };
    let (old, new) = word.split_once('=').ok_or("it has no = between two addresses")?;
    let (old, new) = (full(old)?, full(new)?);
    if old == new { Err("both sides are the same address".into()) } else { Ok((old, new)) }
}

/// Why the setting does not take this word; None: it does.
pub fn word_error(word: &str) -> Option<String> {
    pair(word).err()
}

impl SameAddress {
    /// A word that does not read says nothing. The first word on a new address counts, and none that closes a ring: an
    /// address has one project.
    pub fn of<S: AsRef<str>>(words: &[S]) -> Self {
        let mut known = Self::default();
        for (old, new) in words.iter().filter_map(|w| pair(w.as_ref()).ok()) {
            if !known.0.contains_key(&new) && known.first(old.clone()) != new {
                known.0.insert(new, old);
            }
        }
        known
    }

    /// The first address of the project that has this one, which must be normalized; one no word names is its own.
    pub fn first(&self, mut address: String) -> String {
        while let Some(old) = self.0.get(&address) {
            address.clone_from(old);
        }
        address
    }

    /// The other names, as OWNER/NAME, of the GitHub repository that has this one.
    pub fn other_github_names(&self, slug: &str) -> Vec<String> {
        let own = format!("github.com/{}", slug.to_lowercase());
        let first = self.first(own.clone());
        let mut all: Vec<&String> = self.0.iter().flat_map(|(new, old)| [new, old]).filter(|a| **a != own && self.first((*a).clone()) == first).collect();
        all.sort();
        all.dedup();
        all.into_iter().filter_map(|a| a.strip_prefix("github.com/")).map(str::to_owned).collect()
    }

    /// As the settings file of this fleet says it. One that does not read says what it said before, so a project does not
    /// lose its state folder for the length of a bad read; before the first good read it says nothing.
    pub fn read(global: &Path) -> Arc<Self> {
        /// A word with an end (_settings_until) ends without a write; a look this old is taken again.
        const FRESH: Duration = Duration::from_secs(30);
        static HELD: Mutex<Vec<(PathBuf, FileStamp, Instant, Arc<SameAddress>)>> = Mutex::new(Vec::new());
        let path = global.join("settings.json");
        let Some(stamp) = FileStamp::of_file(&path) else { return Arc::default() };
        let held = || HELD.lock().unwrap_or_else(|e| e.into_inner());
        let before = held().iter().find(|h| h.0 == path).map(|h| (h.1, h.2, Arc::clone(&h.3)));
        if let Some((_, _, known)) = before.as_ref().filter(|(at, looked, _)| *at == stamp && stamp.settled() && looked.elapsed() < FRESH) {
            return Arc::clone(known);
        }
        let settings = crate::settings_read::ShippedSettings::load(global);
        if settings.broken().is_some() {
            return before.map(|(_, _, known)| known).unwrap_or_default();
        }
        let known = Arc::new(Self::of(&settings.words(SETTING)));
        hold_newest(&mut held(), 8, (path, stamp, Instant::now(), Arc::clone(&known)), |a, b| a.0 == b.0);
        known
    }

    /// Of the fleet home this process's environment names.
    pub fn here() -> Arc<Self> {
        crate::fabhome::fleet_home_in(&crate::fabhome::process_env).map(|home| Self::read(&home.join("_global"))).unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // danger: lost-data: the two languages say one project of different addresses, and its jobs and its state part.
    #[test]
    fn the_shared_table_reads_the_same_here() {
        let doc: serde_json::Value = serde_json::from_str(include_str!("../../../../go/client/internal/fabd/testdata/same-address.json")).unwrap();
        for case in doc["cases"].as_array().unwrap() {
            let words: Vec<&str> = case["words"].as_array().unwrap().iter().map(|w| w.as_str().unwrap()).collect();
            let known = SameAddress::of(&words);
            for (url, first) in case["first"].as_object().unwrap() {
                assert_eq!(known.first(plain_address(url)), first.as_str().unwrap(), "{url} by {words:?}");
            }
        }
        for word in doc["refused"].as_array().unwrap() {
            assert!(word_error(word.as_str().unwrap()).is_some(), "{word}");
        }
    }
}
