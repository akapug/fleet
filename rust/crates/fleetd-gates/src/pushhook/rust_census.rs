//! One Rust census that follows `tests.*` helpers transitively, warm Rust target leasing,
//! and build-only helper prebuild hooks (gen3 `d951e8de44a3`: `land/checks/cargodomain.py`,
//! `land/pushhook/pushtests.py`, `land/keeper.py`, `tests/__main__.py`).

use fleetd_infra::regex::Regex;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

/// Module-level build-only hook attribute name (`tests/__main__.py` `PREBUILD_HOOK`).
pub const PREBUILD_HOOK: &str = "FLEET_TEST_PREBUILD";

const RUST_BUILD_IMPORT: &str = r"(?m)^[ \t]*(?:from[ \t]+tests[ \t]+import[ \t][^\n#]*\brustbuild\b|from[ \t]+tests\.rustbuild[ \t]+import\b|import[ \t]+tests\.rustbuild\b)";
const TESTS_IMPORT: &str = r"(?m)^[ \t]*(?:from[ \t]+(tests(?:\.\w+)*)[ \t]+import[ \t]+([^\n#(]*)|import[ \t]+(tests(?:\.\w+)+))";

/// Whether `text` directly imports `tests/rustbuild.py` (gen3 `cargodomain.builds_rust`).
pub fn builds_rust(text: &str) -> bool {
    text.contains("rustbuild")
        && Regex::new(RUST_BUILD_IMPORT)
            .expect("fixed regex")
            .is_match(text)
}

/// The `tests.*` modules `text` may import, in source order (gen3 `cargodomain.tests_imports`).
pub fn tests_imports(text: &str) -> Vec<String> {
    let re = Regex::new(TESTS_IMPORT).expect("fixed regex");
    let mut out = Vec::new();
    for caps in re.captures_iter(text) {
        if let Some(plain) = caps.get(3) {
            out.push(plain.as_str().to_owned());
            continue;
        }
        if let (Some(pkg), Some(names)) = (caps.get(1), caps.get(2)) {
            let package = pkg.as_str();
            out.push(package.to_owned());
            for item in names.as_str().split(',') {
                if let Some(first) = item.split_whitespace().next() {
                    out.push(format!("{package}.{first}"));
                }
            }
        }
    }
    out
}

struct ModuleFacts {
    direct: bool,
    imports: Vec<String>,
}

/// gen3 `cargodomain.rust_builders`: the subset of `modules` that build Rust through `tests/rustbuild.py`,
/// directly or through any chain of imported `tests.*` helpers, terminating cleanly on cycles.
pub fn rust_builders<F>(modules: &[String], mut source: F) -> Vec<String>
where
    F: FnMut(&str) -> Option<String>,
{
    let mut facts: BTreeMap<String, Option<ModuleFacts>> = BTreeMap::new();
    let mut confirmed_true: BTreeSet<String> = BTreeSet::new();

    let mut reaches_rust = |root: &str| -> bool {
        if confirmed_true.contains(root) {
            return true;
        }
        let mut visited: BTreeSet<String> = BTreeSet::new();
        let mut queue: VecDeque<String> = VecDeque::new();
        visited.insert(root.to_owned());
        queue.push_back(root.to_owned());

        while let Some(module) = queue.pop_front() {
            if confirmed_true.contains(&module) {
                confirmed_true.insert(root.to_owned());
                return true;
            }
            let info = facts.entry(module.clone()).or_insert_with(|| {
                source(&module).map(|text| {
                    let direct = builds_rust(&text);
                    let imports = if direct {
                        Vec::new()
                    } else {
                        tests_imports(&text)
                            .into_iter()
                            .filter(|h| h.as_str() != module.as_str())
                            .collect()
                    };
                    ModuleFacts { direct, imports }
                })
            });
            let Some(info) = info.as_ref() else {
                continue;
            };
            if info.direct {
                confirmed_true.insert(module);
                confirmed_true.insert(root.to_owned());
                return true;
            }
            for helper in &info.imports {
                if visited.insert(helper.clone()) {
                    queue.push_back(helper.clone());
                }
            }
        }
        false
    };

    let mut out: Vec<String> = modules
        .iter()
        .filter(|m| reaches_rust(m))
        .cloned()
        .collect();
    out.sort();
    out.dedup();
    out
}

/// Warm Rust lease arguments shared by the push rung and trunk keeper (`d951e8de44a3`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RustLeaseRequest {
    pub leased_modules: Vec<String>,
    pub flags: Vec<String>,
    pub cargo_target_dir: Option<String>,
}

/// Determine whether a part or push-tests job requests `--compiler-use rust` with the warm
/// `CARGO_TARGET_DIR`, using the transitive [`rust_builders`] census.
pub fn rust_lease_args<F>(
    modules: &[String],
    rust_lease_enabled: bool,
    warm_target_dir: &str,
    source: F,
) -> RustLeaseRequest
where
    F: FnMut(&str) -> Option<String>,
{
    if !rust_lease_enabled {
        return RustLeaseRequest {
            leased_modules: Vec::new(),
            flags: Vec::new(),
            cargo_target_dir: None,
        };
    }
    let leased_modules = rust_builders(modules, source);
    if leased_modules.is_empty() {
        RustLeaseRequest {
            leased_modules,
            flags: Vec::new(),
            cargo_target_dir: None,
        }
    } else {
        RustLeaseRequest {
            leased_modules,
            flags: vec!["--compiler-use".to_owned(), "rust".to_owned()],
            cargo_target_dir: (!warm_target_dir.is_empty()).then(|| warm_target_dir.to_owned()),
        }
    }
}

/// Result of invoking a helper module's `FLEET_TEST_PREBUILD` hook during `--build-only`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HookOutcome {
    Built,
    Skipped(String),
    Failed(String),
}

/// Outcome of `tests/__main__.py` `helper_prebuilds` across loaded `tests.*` modules.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrebuildRunReport {
    pub ok: bool,
    pub called: Vec<String>,
    pub errors: Vec<String>,
}

/// gen3 `tests/__main__.py` `helper_prebuilds`: invoke each loaded `tests.*` module's
/// `FLEET_TEST_PREBUILD` hook once in sorted order; `HookOutcome::Skipped` (`unittest.SkipTest`)
/// is not a failure, whereas `HookOutcome::Failed` marks the run failed naming `module.FLEET_TEST_PREBUILD`.
pub fn run_build_only_helpers<F>(
    loaded_modules: &[String],
    mut run_hook: F,
) -> PrebuildRunReport
where
    F: FnMut(&str) -> Option<HookOutcome>,
{
    let mut names: Vec<String> = loaded_modules
        .iter()
        .filter(|m| m.starts_with("tests."))
        .cloned()
        .collect();
    names.sort();
    names.dedup();

    let mut report = PrebuildRunReport {
        ok: true,
        called: Vec::new(),
        errors: Vec::new(),
    };
    for name in names {
        let Some(outcome) = run_hook(&name) else {
            continue;
        };
        report.called.push(name.clone());
        match outcome {
            HookOutcome::Built | HookOutcome::Skipped(_) => {}
            HookOutcome::Failed(err) => {
                report.ok = false;
                report
                    .errors
                    .push(format!("prebuild-error: {name}.{PREBUILD_HOOK}: {err}"));
            }
        }
    }
    report
}

#[cfg(test)]
mod hardening_w4_tests {
    use super::*;

    #[test]
    fn rust_builders_does_not_poison_cycle_member_memo() {
        let modules = vec!["tests.a".to_owned(), "tests.b".to_owned()];
        let got = rust_builders(&modules, |m| match m {
            "tests.a" => Some("from tests import b, c\n".to_owned()),
            "tests.b" => Some("from tests import a\n".to_owned()),
            "tests.c" => Some("import tests.rustbuild\n".to_owned()),
            _ => None,
        });
        assert_eq!(got, vec!["tests.a".to_owned(), "tests.b".to_owned()]);
    }

    #[test]
    fn rust_builders_handles_deep_helper_chain_without_stack_overflow() {
        let depth: usize = 2500;
        let got = rust_builders(&["tests.m0".to_owned()], |m| {
            let idx = m.strip_prefix("tests.m")?.parse::<usize>().ok()?;
            if idx + 1 < depth {
                Some(format!("import tests.m{}\n", idx + 1))
            } else {
                Some("import tests.rustbuild\n".to_owned())
            }
        });
        assert_eq!(got, vec!["tests.m0".to_owned()]);
    }
}
