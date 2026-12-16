//! The keeper's reads of the tree it judges, at one sha (gen3 land/runner.py words, land/pushhook/pushtests.py quiet_of,
//! land/keeper.py rust_building and rust_reaching): one `git grep` or `cat-file --batch` a question, kept for the sha.

use crate::land::git;
use fleetd_infra::regex::Regex;
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::Duration;

/// gen3 land/runner.py GUARDED_FILE: the file whose presence says the tree ships its guarded runner.
pub const GUARDED_FILE: &str = "tests/__main__.py";
/// gen3 land/keeper.py TESTS: the root the keeper reads modules under.
pub const TESTS: &str = "tests";
/// gen3 land/pushhook/pushtests.py QUIET_NAME.
pub const QUIET_NAME: &str = "FLEET_TEST_QUIET";
/// gen3 land/checks/cargodomain.py RUST_BUILD_IMPORT: how a test module imports tests/rustbuild.py.
const RUST_BUILD_IMPORT: &str = r"(?m)^[ \t]*(?:from[ \t]+tests[ \t]+import[ \t][^\n#]*\brustbuild\b|from[ \t]+tests\.rustbuild[ \t]+import\b|import[ \t]+tests\.rustbuild\b)";

/// What a part's request reads of the tree at the judged sha. An Err is Unread: the request is not made on a guess.
pub trait TreeRead {
    /// gen3 land/runner.py words: an operator's words as written, else the tree's guarded runner when it ships one,
    /// else plain unittest (a tree that does not read answers plain unittest, never a refusal).
    fn runner(&self, configured: &[String]) -> Vec<String>;
    /// gen3 quiet_of: the `modules` whose source declares FLEET_TEST_QUIET at top level.
    fn quiet(&self, modules: &[String]) -> Result<BTreeSet<String>, String>;
    /// gen3 rust_building: the `modules` that import tests/rustbuild.py themselves.
    fn rust_building(&self, modules: &[String]) -> Result<BTreeSet<String>, String>;
    /// gen3 rust_reaching: rust_building's, and every module under the tests root importing one of them, transitively.
    fn rust_reaching(&self, modules: &[String]) -> Result<BTreeSet<String>, String>;
}

/// gen3 land/checks/select.py module_name: the dotted module of a repo-relative .py path, or None.
pub fn module_name(path: &str) -> Option<String> {
    let stem = path.strip_suffix(".py")?;
    let mut parts: Vec<&str> = stem.split('/').collect();
    if parts.last() == Some(&"__init__") {
        parts.pop();
    }
    (!parts.is_empty() && parts.iter().all(|p| identifier(p))).then(|| parts.join("."))
}

fn identifier(p: &str) -> bool {
    let mut cs = p.chars();
    cs.next().is_some_and(|c| c == '_' || c.is_alphabetic()) && cs.all(|c| c == '_' || c.is_alphanumeric())
}

fn escape(s: &str) -> String {
    s.chars().flat_map(|c| if c.is_ascii_alphanumeric() || c == '_' { vec![c] } else { vec!['\\', c] }).collect()
}

/// gen3 pushtests.declares_quiet: an assignment to FLEET_TEST_QUIET at the module's top level (a line at column 0,
/// alone or in a chained assignment). Python's ast also skips such a line inside a top-level string, which this does not.
pub fn declares_quiet(text: &str) -> bool {
    if !text.contains(QUIET_NAME) {
        return false;
    }
    let re = Regex::new(r"(?m)^(?:[A-Za-z_][A-Za-z0-9_]*[ \t]*=[ \t]*)*FLEET_TEST_QUIET[ \t]*=(?:[^=]|$)").expect("a fixed pattern");
    re.is_match(text)
}

/// gen3 imports_module: whether one source line of `path` imports `module` (dotted).
pub fn imports_module(text: &str, path: &str, module: &str) -> bool {
    let (pkg, leaf) = module.rsplit_once('.').unwrap_or(("", module));
    let (pkg_e, leaf_e, module_e) = (escape(pkg), escape(leaf), escape(module));
    let mut forms = vec![
        format!(r"from[ \t]+{pkg_e}[ \t]+import[ \t][^\n#]*\b{leaf_e}\b"),
        format!(r"from[ \t]+{module_e}[ \t]+import\b"),
        format!(r"import[ \t]+{module_e}\b"),
    ];
    if module_name(path).map(|n| n.rsplit_once('.').map(|(p, _)| p.to_owned()).unwrap_or_default()).as_deref() == Some(pkg) {
        forms.push(format!(r"from[ \t]+\.[ \t]+import[ \t][^\n#]*\b{leaf_e}\b"));
        forms.push(format!(r"from[ \t]+\.{leaf_e}[ \t]+import\b"));
    }
    forms.iter().any(|f| Regex::new(&format!(r"^[ \t]*{f}")).is_ok_and(|re| re.is_match(text)))
}

/// The tree at one sha, read through git in `top`, each answer kept for the sha.
pub struct GitTree {
    top: PathBuf,
    sha: String,
    bound: Duration,
    building: OnceLock<Result<BTreeSet<String>, String>>,
    reach: OnceLock<Result<BTreeSet<String>, String>>,
}

impl GitTree {
    pub fn new(top: impl Into<PathBuf>, sha: &str, bound: Duration) -> GitTree {
        GitTree { top: top.into(), sha: sha.to_owned(), bound, building: OnceLock::new(), reach: OnceLock::new() }
    }

    /// gen3 _grep_at: [(path, line text)] of one `git grep` of the tests root at the sha.
    fn grep(&self, words: &str, fixed: bool, what: &str) -> Result<Vec<(String, String)>, String> {
        let ran = git::run(&self.top, &["grep", "-n", "-I", if fixed { "-F" } else { "-E" }, "-e", words, &self.sha, "--", TESTS], self.bound, &[]);
        if ran.code != 0 && ran.code != 1 {
            return Err(format!("reading {what} at {}: {}", git::short(&self.sha), git::py_strip(&ran.err)));
        }
        Ok(ran
            .out
            .lines()
            .filter_map(|hit| {
                let mut it = hit.splitn(4, ':');
                let (_rev, path, _line, text) = (it.next()?, it.next()?, it.next()?, it.next()?);
                Some((path.to_owned(), text.to_owned()))
            })
            .collect())
    }

    fn all_building(&self) -> Result<&BTreeSet<String>, String> {
        self.building
            .get_or_init(|| {
                let re = Regex::new(RUST_BUILD_IMPORT).map_err(|e| e.to_string())?;
                Ok(self
                    .grep("rustbuild", true, "Rust-building modules")?
                    .into_iter()
                    .filter(|(_, text)| re.is_match(text))
                    .filter_map(|(path, _)| module_name(&path))
                    .collect())
            })
            .as_ref()
            .map_err(Clone::clone)
    }

    fn all_reaching(&self) -> Result<&BTreeSet<String>, String> {
        self.reach
            .get_or_init(|| {
                let mut reach = self.all_building()?.clone();
                let mut frontier = reach.clone();
                while !frontier.is_empty() {
                    let leaves: BTreeSet<String> = frontier.iter().map(|m| escape(m.rsplit('.').next().unwrap_or(m))).collect();
                    let pattern = format!(r"^[[:space:]]*(from|import)[[:space:]].*\b({})\b", leaves.into_iter().collect::<Vec<_>>().join("|"));
                    let mut found = BTreeSet::new();
                    for (path, text) in self.grep(&pattern, false, "modules importing a Rust build")? {
                        if let Some(name) = module_name(&path) {
                            if !reach.contains(&name) && frontier.iter().any(|m| imports_module(&text, &path, m)) {
                                found.insert(name);
                            }
                        }
                    }
                    reach.extend(found.iter().cloned());
                    frontier = found;
                }
                Ok(reach)
            })
            .as_ref()
            .map_err(Clone::clone)
    }
}

impl TreeRead for GitTree {
    fn runner(&self, configured: &[String]) -> Vec<String> {
        if !configured.is_empty() {
            return configured.to_vec();
        }
        let ran = git::run(&self.top, &["ls-tree", "--name-only", &self.sha, "--", GUARDED_FILE], self.bound, &[]);
        let words: &[&str] = if ran.ok() && git::py_strip(&ran.out) == GUARDED_FILE { &super::plan::GUARDED } else { &super::plan::PLAIN };
        words.iter().map(|w| (*w).to_owned()).collect()
    }

    fn quiet(&self, modules: &[String]) -> Result<BTreeSet<String>, String> {
        if modules.is_empty() {
            return Ok(BTreeSet::new());
        }
        let paths: Vec<(String, [String; 2])> = modules
            .iter()
            .map(|m| {
                let stem = m.replace('.', "/");
                (m.clone(), [format!("{stem}.py"), format!("{stem}/__init__.py")])
            })
            .collect();
        let asked: String = paths.iter().flat_map(|(_, both)| both.iter().map(|p| format!("{}:{p}\n", self.sha))).collect();
        let ran = git::run_input(&self.top, &["cat-file", "--batch"], self.bound, &[], Some(asked.as_bytes()));
        if !ran.ok() {
            return Err(format!("reading FLEET_TEST_QUIET at {}: {}", git::short(&self.sha), git::py_strip(&ran.err)));
        }
        let out = ran.out.as_bytes();
        let mut at = 0;
        let mut quiet = BTreeSet::new();
        for (module, both) in &paths {
            let mut text: Option<String> = None;
            for _ in both {
                let Some(end) = out[at..].iter().position(|b| *b == b'\n').map(|e| at + e) else {
                    return Err(format!("reading FLEET_TEST_QUIET at {}: git's answer ended early", git::short(&self.sha)));
                };
                let header: Vec<&str> = std::str::from_utf8(&out[at..end]).unwrap_or("").split_whitespace().collect();
                at = end + 1;
                if let [_, "blob", size] = header.as_slice() {
                    let size: usize = size.parse().map_err(|_| "a cat-file header without a size".to_owned())?;
                    let body = out.get(at..at + size).ok_or("git's answer ended inside a blob")?;
                    text.get_or_insert_with(|| String::from_utf8_lossy(body).into_owned());
                    at += size + 1;
                }
            }
            if text.as_deref().is_some_and(declares_quiet) {
                quiet.insert(module.clone());
            }
        }
        Ok(quiet)
    }

    fn rust_building(&self, modules: &[String]) -> Result<BTreeSet<String>, String> {
        let all = self.all_building()?;
        Ok(modules.iter().filter(|m| all.contains(*m)).cloned().collect())
    }

    fn rust_reaching(&self, modules: &[String]) -> Result<BTreeSet<String>, String> {
        let all = self.all_reaching()?;
        Ok(modules.iter().filter(|m| all.contains(*m)).cloned().collect())
    }
}
