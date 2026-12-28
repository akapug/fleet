//! Which file names read as a secret's: `go/client/internal/fabd/secret-names.json`, the one list. The fab clients leave such an
//! untracked file out of what they send, and the config editors (here and in the console) do not open one.

use std::path::Path;
use std::sync::LazyLock;

#[derive(serde::Deserialize)]
struct Names {
    is: Vec<String>,
    starts: Vec<String>,
    ends: Vec<String>,
    holds: Vec<String>,
    not_held: Vec<String>,
    source: Vec<String>,
}

static NAMES: LazyLock<Names> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../../../../go/client/internal/fabd/secret-names.json")).expect("the built-in list of secret names parses")
});

/// Whether `path`'s file name is a secret's. A source file is none for holding a word.
pub fn is_secret_filename(path: &Path) -> bool {
    let mut name = path.file_name().and_then(|n| n.to_str()).unwrap_or("").trim().to_ascii_lowercase();
    if NAMES.is.contains(&name) || NAMES.starts.iter().any(|w| name.starts_with(w)) || NAMES.ends.iter().any(|w| name.ends_with(w)) {
        return true;
    }
    if NAMES.source.iter().any(|w| name.ends_with(w)) {
        return false;
    }
    for word in &NAMES.not_held {
        name = name.replace(word, "");
    }
    NAMES.holds.iter().any(|w| name.contains(w))
}
