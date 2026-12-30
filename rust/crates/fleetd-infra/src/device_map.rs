//! `console.worker_devices`: which network device each registered worker is, as `alias/stable-node-ID` words.
use serde_json::Value;
use std::collections::BTreeMap;

pub const KEY: &str = "console.worker_devices";

/// The `name/ID` words of a setting as ID to name. None when one word is malformed or an ID appears twice.
pub fn pairs(words: Option<&Value>) -> Option<BTreeMap<&str, &str>> {
    let mut pairs = BTreeMap::new();
    for entry in words?.as_array()? {
        let (name, id) = entry.as_str()?.split_once('/')?;
        if name.is_empty()
            || name.contains(char::is_whitespace)
            || name.contains(char::is_control)
            || id.is_empty()
            || !id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
            || pairs.insert(id, name).is_some()
        {
            return None;
        }
    }
    Some(pairs)
}

/// The list as shipped, empty, where nobody set it: every reader that admits or keeps an owner's device refuses a list
/// that does not read, and on a fresh install none is written. A list that stands stays as it is.
pub fn state_shipped(settings: &mut serde_json::Map<String, Value>) {
    settings.entry(KEY).or_insert_with(|| Value::Array(Vec::new()));
}

/// A worker's own short name, as the network names a device: the first label, lowercase.
pub fn short_name(alias: &str) -> String {
    alias.split('.').next().unwrap_or(alias).to_ascii_lowercase()
}

/// Whether `pairs` states `alias`'s device. An ID that only repeats the alias, or a word for "none", is a guess and
/// states nothing. A worker off the network says so: `alias/no-tailnet-alias`.
pub fn states(pairs: &BTreeMap<&str, &str>, alias: &str) -> bool {
    pairs.iter().any(|(id, name)| {
        *name == alias
            && !id.eq_ignore_ascii_case(alias)
            && !id.eq_ignore_ascii_case(&short_name(alias))
            && !["null", "none", "unknown", "todo"].iter().any(|w| id.eq_ignore_ascii_case(w))
    })
}

/// The commands that state `alias`'s device, keeping every other pair. The ID is read from the node, never typed.
pub fn supply(pairs: &BTreeMap<&str, &str>, alias: &str) -> String {
    let kept: String = pairs.iter().filter(|(_, name)| **name != alias).map(|(id, name)| format!("{name}/{id},")).collect();
    format!(
        "ID=$(ssh {alias} tailscale status --self --json | jq -er .Self.ID) && fleet settings set {KEY} '{kept}'{alias}/\"$ID\" \
         --because 'the device {alias} is' (a node with no Tailscale: ID=no-tailnet-{} in place of the ssh)",
        short_name(alias)
    )
}
