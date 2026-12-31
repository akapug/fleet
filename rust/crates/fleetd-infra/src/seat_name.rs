
pub const SEAT_NAME_MAX: usize = 64;

pub fn valid_name(seat: &str) -> bool {
    if matches!(seat, "." | "..") {
        return false;
    }
    (1..=SEAT_NAME_MAX).contains(&seat.len())
        && seat.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

pub fn valid_registered_name(seat: &str) -> bool {
    let b = seat.as_bytes();
    valid_name(seat)
        && !seat.contains("..")
        && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit())
        && b.iter().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'-' | b'_' | b'.'))
}

pub fn valid_model(model: &str) -> bool {
    let body = model.strip_suffix("[1m]").unwrap_or(model).as_bytes();
    body.len() <= 100
        && body.first().is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'@')
        && body.iter().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'/' | b'@' | b'+' | b'-'))
}

/// The restart door's list of a seat's helpers, `<seat>.helpers.json`: it stands beside the record and is none.
pub const HELPERS_FILE: &str = ".helpers.json";

pub const CUTS_FILE: &str = "demokb.json";

/// The seat a file of the records folder (`<state>/seats`) is the record of, by its file name; None for every other
/// file there. Whoever lists that folder asks here, or a list beside a record reads as a second seat of that name
/// with no home.
pub fn record_of(file: &str) -> Option<&str> {
    file.strip_suffix(".json").filter(|_| !file.ends_with(HELPERS_FILE) && file != CUTS_FILE)
}

pub fn lineage_path(global_dir: &std::path::Path) -> std::path::PathBuf {
    global_dir.join(".state").join("actors.json")
}

/// [`current_names`] over one lineage document: `by_name` to its actor, and that actor's `canonical_name` when it is
/// another name.
pub fn current_names_of(
    doc: &serde_json::Map<String, serde_json::Value>,
) -> std::collections::BTreeMap<String, String> {
    let (Some(by_name), Some(actors)) = (
        doc.get("by_name").and_then(serde_json::Value::as_object),
        doc.get("actors").and_then(serde_json::Value::as_object),
    ) else {
        return std::collections::BTreeMap::new();
    };
    by_name
        .iter()
        .filter_map(|(name, aid)| {
            let canon = actors
                .get(aid.as_str()?)?
                .get("canonical_name")?
                .as_str()
                .filter(|c| !c.is_empty())?;
            let name = name.to_lowercase();
            (canon.to_lowercase() != name).then(|| (name, canon.to_owned()))
        })
        .collect()
}

/// Each name the rename lineage holds (casefolded) whose actor is now called something else, mapped to that current
/// name. Read once per change of `<global>/.state/actors.json`: the answer is kept against the file's stat key, so
/// every reader shares one read. A file changed in the last two seconds is read again each time (a write inside one
/// timestamp tick keeps its stat key). An absent or unreadable lineage is no evidence of a rename: empty.
pub fn current_names(global_dir: &std::path::Path) -> std::sync::Arc<std::collections::BTreeMap<String, String>> {
    use std::collections::BTreeMap;
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex, OnceLock};
    use std::time::{SystemTime, UNIX_EPOCH};
    type Kept = BTreeMap<PathBuf, (crate::tail::StatKey, Arc<BTreeMap<String, String>>)>;
    static KEPT: OnceLock<Mutex<Kept>> = OnceLock::new();
    const KEPT_MAX: usize = 32;
    const SETTLE_NS: i128 = 2_000_000_000;
    let Ok(path) = crate::fs::shared_target(&lineage_path(global_dir)) else { return Default::default() };
    let Ok(Some(key)) = crate::tail::stat_key(&path) else { return Default::default() };
    let kept = KEPT.get_or_init(Default::default);
    if let Some((_, names)) = kept.lock().ok().as_ref().and_then(|k| k.get(&path)).filter(|(at, _)| *at == key) {
        return names.clone();
    }
    let parsed = crate::fs::read_regular(&path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        .and_then(|v| v.as_object().cloned())
        .map(|doc| current_names_of(&doc))
        .unwrap_or_default();
    let names = Arc::new(parsed);
    let now_ns = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos() as i128);
    if now_ns - key.mtime_ns.max(key.ctime_ns) >= SETTLE_NS {
        if let Ok(mut kept) = kept.lock() {
            if kept.len() >= KEPT_MAX && !kept.contains_key(&path) { kept.clear(); }
            kept.insert(path, (key, names.clone()));
        }
    }
    names
}

/// Resolve a former seat name through `<global>/.state/actors.json` (`current_names`), keeping `name` unchanged when
/// `holds_record` says a live seat record still holds it (or fails to read). The one shared core below `fleetd-seats`
/// so crates `fleetd-seats` depends on (such as `fleetd-bones`) share the same reader without duplicating it.
pub fn current_name_with(
    global_dir: &std::path::Path,
    name: String,
    holds_record: impl FnOnce(&str) -> Result<bool, ()>,
) -> String {
    let current = current_names(global_dir);
    let Some(now) = current.get(&name.to_lowercase()).filter(|now| valid_name(now)) else { return name };
    match holds_record(&name) {
        Ok(false) => now.clone(),
        Ok(true) | Err(()) => name,
    }
}

#[cfg(test)]
mod tests {
    use super::{record_of, valid_model, valid_name, valid_registered_name};

    #[test]
    fn a_model_name_may_begin_with_an_at_sign_and_never_as_an_option_or_with_shell_words() {
        for ok in ["qwenlocal", "claude-opus-5-5[1m]", "maker/name:7b", "@cf/google/gemma-4-26b-a4b-it"] {
            assert!(valid_model(ok), "{ok:?}");
        }
        for bad in ["", "[1m]", "-x", "--model", ".x", "/etc/x", "a b", "@a;id", "@$(id)", "a\n", "é", &"x".repeat(101)] {
            assert!(!valid_model(bad), "{bad:?}");
        }
    }

    #[test]
    fn a_cut_owed_file_and_a_helper_list_are_no_seat_record() {
        assert!(record_of("demokb.json").is_none(), "the owed rows file is no seat: {:?}", record_of("demokb.json"));
        assert!(record_of("me.helpers.json").is_none(), "the helper list beside a record is no seat: {:?}", record_of("me.helpers.json"));
        assert_eq!(record_of("me.json"), Some("me"), "a real seat record is still a seat");
    }

    #[test]
    fn a_registered_name_starts_with_a_letter_or_digit_and_is_lowercase() {
        for ok in ["a", "seat-a_1", "9x", "a.b"] {
            assert!(valid_registered_name(ok), "{ok:?}");
        }
        for bad in ["--evil", "-x", ".hidden", "_x", "Seat", "a..b", ".", ""] {
            assert!(!valid_registered_name(bad), "{bad:?}");
        }
    }

    #[test]
    fn the_rule_refuses_the_two_path_words_and_keeps_valid_seat_names() {
        for ok in ["a", "a.b", ".hidden-ok", "-x", "_", "...", "a..b", "Seat-A_1", &"x".repeat(64)] {
            assert!(valid_name(ok), "{ok:?}");
        }
        for bad in ["", ".", "..", "a/b", "../x", "a b", "é", &"x".repeat(65)] {
            assert!(!valid_name(bad), "{bad:?}");
        }
    }
}
