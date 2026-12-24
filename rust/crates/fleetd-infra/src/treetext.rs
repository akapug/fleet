//! A text file of the tree that the program ships: a release holds it (`include_str!`), a debug build reads it.
//!
//! The shipped settings change in one landing of four, and a text that is compiled in builds its crate and every crate above
//! it again, though no line of code changed. So `tree_text!(include_str!("shipped_fleet.json"))` is `include_str!` itself in
//! a release, and in a debug build one read a process, at the first use. The words `include_str!("...")` stay in the source:
//! what maps a file to its readers (the land gate, the push tests, the reach check, the landing's test list) reads them there.
//!
//! Which tree is read: that of the package cargo runs (`CARGO_MANIFEST_DIR` as it stands in the environment), else the one
//! the program was built in. So a test program that a warm build folder kept from another checkout reads the files of the
//! checkout it tests, never those of the old one. A file that does not read ends the process with its path.
//!
//! A debug build that leaves its tree (scripts/install) is built with the feature `text-compiled-in`, and holds the text.

/// The text of a file of this tree: `tree_text!(include_str!("path beside this source file"))`.
#[cfg(any(not(debug_assertions), feature = "text-compiled-in"))]
#[macro_export]
macro_rules! tree_text {
    (include_str!($path:literal)) => {
        include_str!($path)
    };
}

/// The text of a file of this tree: `tree_text!(include_str!("path beside this source file"))`.
#[cfg(all(debug_assertions, not(feature = "text-compiled-in")))]
#[macro_export]
macro_rules! tree_text {
    (include_str!($path:literal)) => {{
        static TEXT: std::sync::OnceLock<&'static str> = std::sync::OnceLock::new();
        *TEXT.get_or_init(|| $crate::treetext::read(env!("CARGO_MANIFEST_DIR"), file!(), $path))
    }};
}

/// The file `path` beside the source file `source` (`file!()`, from the workspace's folder), of the tree this run is of.
/// Every caller of one file gets the same text at the same address.
#[cfg(all(debug_assertions, not(feature = "text-compiled-in")))]
pub fn read(built_in: &str, source: &str, path: &str) -> &'static str {
    use std::path::{Path, PathBuf};
    static READ: std::sync::Mutex<Vec<(PathBuf, &'static str)>> = std::sync::Mutex::new(Vec::new());
    let of = |package: &Path| package.parent().and_then(Path::parent).map(Path::to_path_buf);
    let run = std::env::var_os("CARGO_MANIFEST_DIR").and_then(|p| of(Path::new(&p))).filter(|w| w.join("crates/fleetd-infra/Cargo.toml").is_file());
    let workspace = run.or_else(|| of(Path::new(built_in))).unwrap_or_default();
    let beside = workspace.join(source).with_file_name(path);
    let at = beside.canonicalize().unwrap_or_else(|e| panic!("{}: {e}: a debug build reads this file from its source tree", beside.display()));
    let mut held = READ.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some((_, text)) = held.iter().find(|(have, _)| *have == at) {
        return text;
    }
    let text = std::fs::read_to_string(&at).unwrap_or_else(|e| panic!("{}: {e}", at.display()));
    let text: &'static str = Box::leak(text.into_boxed_str());
    held.push((at, text));
    text
}
