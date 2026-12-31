//! A project as its settings give it: where its main is, and the commands that judge a change of it.
//!
//! Two keys hold every project: land.next.projects has one row per project, NAME={"url":..,"trunk":..,"types":[..],..}
//! with the fields of kinds::Project, and land.next.on names those that enter by this system. A row alone changes nothing.

use crate::kinds::{Answer, Check, Digest, Fault, Place, Project, TestId};
use crate::right::Entry;
use fleetd_infra::routeread::normalize_remote;
use serde::de::DeserializeOwned;
use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub const PROJECTS: &str = "land.next.projects";
pub const ON: &str = "land.next.on";

const SHAPE: &str = r#"'NAME={"url":"..","trunk":"main","secrets":[..],"types":[..],"test":[..],"proof":"..","tests":[..],"parts":[..],"dangers":{..},"dangers_mode":"flag","door_core_ms":N,"chosen_core_ms":N,"joined":"behind","readers":"fleet","families":{"AUTHOR":"FAMILY"},"requests":{..}}'"#;

/// A project that lists its tests by this script gets the text this program was built with: a change does not run its own, and
/// no copy stands in a settings file and goes stale.
const LISTER: &str = "scripts/land-tests-cargo";
const LISTER_TEXT: &str = include_str!("../../../../scripts/land-tests-cargo");

/// The project as its settings have it now, for whoever sends its commands.
pub type Now = Arc<dyn Fn() -> Arc<Project> + Send + Sync>;

/// One whose settings nobody reads again.
pub fn fixed(project: Project) -> Now {
    let project = Arc::new(project);
    Arc::new(move || Arc::clone(&project))
}

/// The project of this name out of the rows of land.next.projects. The refusal says which setting to write.
pub fn named(name: &str, rows: &[String]) -> Result<Project, Fault> {
    let row = rows.iter().filter_map(|r| r.split_once('=')).find(|(n, _)| n.trim() == name).map(|(_, v)| v.trim());
    let Some(row) = row.filter(|r| !r.is_empty()) else {
        return Err(Fault(format!("project {name} has no entry in {PROJECTS}, so how to check and publish a change of it is unknown. Next: fleet settings set {PROJECTS} --add {SHAPE} --because TEXT")));
    };
    let unread = |e: String| Fault(format!("the entry of project {name} in {PROJECTS} does not read: {e}. Next: write it again as {SHAPE}"));
    let mut doc: serde_json::Map<String, serde_json::Value> = serde_json::from_str(row).map_err(|e| unread(e.to_string()))?;
    doc.insert("name".into(), name.into());
    let project: Project = serde_json::from_value(doc.into()).map_err(|e| unread(e.to_string()))?;
    if project.url.is_empty() || project.trunk.is_empty() || name.contains('/') || name.starts_with('.') {
        return Err(unread("url and trunk must be named, and the name must be one word a file can have".into()));
    }
    if let Some((who, family)) = project.families.iter().find(|(who, family)| who.trim().is_empty() || !fleetd_infra::seatfamily::names_a_family(who.trim(), family.trim())) {
        return Err(unread(format!("families names {family:?} for {who:?}, which is no model family. Leave an author out whose family nobody knows: then two readers of two families read his changes")));
    }
    check_tests_parts(&project.tests_parts)?;
    Ok(project)
}

/// Required disjoint parts when `tests_parts` partitions `scripts/land-tests` via `--all <part>`.
const LAND_TESTS_PARTS: [&str; 3] = ["cargo", "go", "release"];

/// The part `cargo` as two jobs: both of them stand for it, one of them or one beside it is refused.
const CARGO_HALVES: [&str; 2] = ["cargo-low", "cargo-rest"];

/// Optional fast additive parts allowed alongside the complete disjoint set in `tests_parts`.
const OPTIONAL_LAND_TESTS_PARTS: [&str; 1] = ["source"];

/// Validates `Project::tests_parts`: refuses empty commands, and when any part invokes `scripts/land-tests` with `--all <part>`,
/// requires the complete disjoint set (`cargo` or both of its halves, `go`, `release`) with no missing or duplicate part (allowing optional additive
/// fast parts such as `source` alongside the complete set), so a partial configuration never silently drops `release`
/// (or `go` / `cargo`) and reports green.
pub fn check_tests_parts(parts: &[Vec<String>]) -> Result<(), Fault> {
    if parts.is_empty() {
        return Ok(());
    }
    if parts.iter().any(Vec::is_empty) {
        return Err(Fault("tests_parts holds an empty command".into()));
    }
    let (mut named, mut cargo_alone): (Vec<&str>, Vec<&str>) = (Vec::new(), Vec::new());
    for cmd in parts {
        // A row may wrap its command in `sh -c "..."`, as the live `tests` does: the words inside count as well.
        let words: Vec<&str> = cmd.iter().flat_map(|w| w.split(|c: char| c.is_whitespace() || "\"';&|()".contains(c))).filter(|w| !w.is_empty()).collect();
        let runs = |script: &str| words.iter().any(|w| w.strip_suffix(script).is_some_and(|before| before.is_empty() || before.ends_with('/')));
        let Some(pos) = words.iter().position(|w| *w == "--all") else {
            continue;
        };
        if runs("scripts/land-tests") {
            named.extend(words.get(pos + 1));
        } else if runs("scripts/land-tests-cargo") {
            cargo_alone.push(match words.iter().position(|w| *w == "--half").and_then(|at| words.get(at + 1)) {
                None => "cargo",
                Some(&"low") => CARGO_HALVES[0],
                Some(&"rest") => CARGO_HALVES[1],
                Some(_) => "cargo with an unknown half",
            });
        }
    }
    // The Cargo lister alone is a whole project that has only Rust; beside a part of land-tests it is the Cargo part.
    if named.is_empty() && cargo_alone.iter().all(|p| *p == "cargo") {
        return Ok(());
    }
    named.append(&mut cargo_alone);
    let mut seen = std::collections::BTreeSet::new();
    for &p in &named {
        if !LAND_TESTS_PARTS.contains(&p) && !CARGO_HALVES.contains(&p) && !OPTIONAL_LAND_TESTS_PARTS.contains(&p) {
            return Err(Fault(format!(
                "tests_parts names unknown land-tests part {p:?}; expected all of {} (cargo may be {}; optional: {})",
                LAND_TESTS_PARTS.join(", "),
                CARGO_HALVES.join(" and "),
                OPTIONAL_LAND_TESTS_PARTS.join(", ")
            )));
        }
        if !seen.insert(p) {
            return Err(Fault(format!("tests_parts names land-tests part {p:?} more than once")));
        }
    }
    let halves: Vec<&str> = CARGO_HALVES.iter().copied().filter(|h| seen.contains(h)).collect();
    if !halves.is_empty() {
        if seen.contains("cargo") {
            return Err(Fault(format!("tests_parts names `cargo` and {}: those Rust tests would run twice", halves.join(", "))));
        }
        if let Some(other) = CARGO_HALVES.iter().find(|h| !seen.contains(*h)) {
            return Err(Fault(format!("tests_parts is incomplete: missing land-tests part(s) {other} (got {}); refusing to run green without them", named.join(", "))));
        }
        seen.insert("cargo");
    }
    let missing: Vec<&str> = LAND_TESTS_PARTS.iter().copied().filter(|p| !seen.contains(p)).collect();
    if !missing.is_empty() {
        return Err(Fault(format!(
            "tests_parts is incomplete: missing land-tests part(s) {} (got {}); refusing to run green without them",
            missing.join(", "),
            named.join(", ")
        )));
    }
    Ok(())
}

/// A change is published only where the right to publish was judged: the address and branch of the registered checkout. When
/// the settings name another place, neither is chosen.
pub fn goes_where(project: &Project, judged: &Entry) -> Result<(), Fault> {
    // One repository has several addresses: a checkout on https, the engine's row on SSH.
    let here = normalize_remote(&project.url);
    // An address that names nothing is no other's equal.
    if !here.is_empty() && here == normalize_remote(&judged.url) && project.trunk == judged.branch {
        return Ok(());
    }
    Err(Fault(format!(
        "{} publishes to {} {}, but {PROJECTS} says {} {}. Next: make the two the same",
        judged.root.display(), judged.url, judged.branch, project.url, project.trunk
    )))
}

/// Whether changes of this project enter by this system now: None, or what it says that it is off, with the write that took
/// it out of the list, for one that is off without a name behind it is noticed by nobody.
pub fn off(name: &str, on: &[String], history: impl FnOnce() -> Vec<String>) -> Option<String> {
    if on.iter().any(|n| n.trim() == name) {
        return None;
    }
    let quoted = format!("'{name}'");
    // One history row is written by the store's own line, and that line changed shape: a list write used to be
    // rendered `old -> new` and now says only the words it added and dropped (`+in -out`). Read both, so a row
    // written before the change still answers and a row written after it does too.
    let took_out = |row: &&String| {
        if let Some((before, after)) = row.split_once(" -> ") {
            return before.contains(&quoted)
                && !after.split(" by ").next().unwrap_or_default().contains(&quoted);
        }
        // The words a write dropped are the ones it took out; the ones it added are not.
        row.split(" by ")
            .next()
            .map(|head| head.split(' ').any(|w| w.starts_with('-') && w.contains(&quoted)))
            .unwrap_or(false)
    };
    let by = history().iter().rev().find(took_out).map_or_else(|| "nobody has turned it on yet".to_owned(), |row| format!("the write that turned it off: {row}"));
    Some(format!("the landing engine is off for {name}: {ON} does not name it ({by}). Next: its owner turns it on with: fleet settings set {ON} --add {name} --because TEXT"))
}

/// The words the job of this check is sent with.
pub fn job<'a>(project: &'a Project, check: &Check) -> &'a [String] {
    let own = match check {
        Check::Secrets => &project.jobs.secrets,
        Check::Types(_) => &project.jobs.types,
        Check::Lints => &project.jobs.lints,
        Check::Test(_) => &project.jobs.test,
    };
    own.as_ref().unwrap_or(&project.job)
}

/// A setting's text with the place and the test put in. Each word is put in once, by its place in the setting: a test's name
/// that itself holds "{commit}" stays as it is.
fn filled(text: &str, place: &Place, [part, program, name]: [&str; 3]) -> String {
    let (mut out, mut rest) = (String::new(), text);
    while let Some(at) = rest.find('{') {
        let (before, tail) = rest.split_at(at);
        out.push_str(before);
        let words = [("{commit}", place.commit.as_str()), ("{parent}", place.parent.as_str()), ("{part}", part), ("{program}", program), ("{name}", name)];
        let (word, value) = words.into_iter().find(|(w, _)| tail.starts_with(w)).unwrap_or(("{", "{"));
        out.push_str(value);
        rest = &tail[word.len()..];
    }
    out + rest
}

/// The rows that a project's `tests` command printed. The tools it runs write to the same output, so a row may begin in the
/// middle of a line and have their words behind it. One that does not read is said loudly and costs no other row; where none
/// reads that is a fault. `by` names the output.
pub fn rows<T: DeserializeOwned>(by: &str, printed: &str) -> Result<Vec<T>, Fault> {
    const ROW: &str = "{\"test\"";
    let (mut rows, mut unread) = (Vec::new(), Vec::new());
    for line in printed.lines() {
        let mut rest = line;
        while let Some(at) = rest.find(ROW) {
            rest = &rest[at..];
            let mut read = serde_json::Deserializer::from_str(rest).into_iter::<T>();
            let next = match read.next() {
                Some(Ok(row)) => {
                    rows.push(row);
                    read.byte_offset()
                }
                Some(Err(e)) => {
                    unread.push(format!("{e}: {line}"));
                    ROW.len()
                }
                None => break,
            };
            rest = &rest[next..];
        }
    }
    let Some(first) = unread.first() else { return Ok(rows) };
    let why = format!("{by}: {} rows of tests do not read and {} do. The first: {first}", unread.len(), rows.len());
    if rows.is_empty() {
        return Err(Fault(why));
    }
    eprintln!("!!!! {why}");
    Ok(rows)
}

/// One line of the project's `tests` command: a test that is there, or, when it was asked to run some, what one answered.
#[derive(Debug, Deserialize)]
pub struct Row {
    pub test: TestId,
    #[serde(default)]
    pub danger: bool,
    /// The door's type check on this tree stands for it: behind main it is asked again only on a tree the door has not passed.
    #[serde(default)]
    pub door: bool,
    /// A digest of all it can read there.
    #[serde(default)]
    pub reads: Option<Digest>,
    #[serde(default)]
    pub passed: Option<bool>,
    /// It ran and said by itself that it can say nothing there, and why.
    #[serde(default)]
    pub skipped: Option<String>,
    /// The runner listed or built its program cleanly and this test is not there (deleted, renamed, or ignored).
    #[serde(default)]
    pub gone: bool,
    #[serde(default)]
    pub core_ms: Option<u64>,
}

impl Row {
    pub fn is_answer(&self) -> bool {
        self.passed.is_some() || self.skipped.is_some() || self.gone
    }
}

#[derive(Debug, Deserialize)]
struct WholeList {
    listed: usize,
}

/// Finds the whole-listing marker `{"listed":N}` in a part job's output, returning `(before, N, after)`.
pub fn whole_listed_split(printed: &str) -> Option<(&str, usize, &str)> {
    const MARK: &str = "{\"listed\"";
    let mut offset = 0;
    for line in printed.split_inclusive('\n') {
        let mut rel = 0;
        while let Some(at) = line[rel..].find(MARK) {
            let start = rel + at;
            let mut read = serde_json::Deserializer::from_str(&line[start..]).into_iter::<WholeList>();
            match read.next() {
                Some(Ok(w)) => {
                    let abs_start = offset + start;
                    let abs_end = abs_start + read.byte_offset();
                    return Some((&printed[..abs_start], w.listed, &printed[abs_end..]));
                }
                Some(Err(_)) => rel = start + MARK.len(),
                None => break,
            }
        }
        offset += line.len();
    }
    None
}

pub fn splice_lister(mut cmd: Vec<String>) -> Vec<String> {
    if let Some(n) = cmd.iter().position(|w| w == LISTER) {
        cmd.splice(n..=n, ["-c".to_owned(), LISTER_TEXT.to_owned()]);
    }
    cmd
}

/// Whether a part's command reads `$FAB_INPUT_DIR/carried.tsv`: our own `scripts/land-tests` and `scripts/land-tests-cargo`, and
/// a project's program whose words say `--carried`. Any other sees no carried file and no changed input path.
pub fn reads_carried(part_cmd: &[String]) -> bool {
    part_cmd.iter().any(|w| w == "--carried")
        || part_cmd
            .iter()
            .flat_map(|w| w.split(|c: char| c.is_whitespace() || "\"';&|()".contains(c)))
            .any(|w| {
                ["scripts/land-tests", "scripts/land-tests-cargo"]
                    .iter()
                    .any(|s| w.strip_suffix(s).is_some_and(|before| before.is_empty() || before.ends_with('/')))
            })
}

/// The tests a whole part listed, each with what it reads: every one of them stands before the count its command prints, or
/// this is no list. `by` names the output.
pub fn listed_rows(by: &str, printed: &str) -> Result<Vec<Row>, Fault> {
    let Some((before, expected, _)) = whole_listed_split(printed) else {
        return Err(Fault(format!("{by} ended before its whole listing")));
    };
    let listed: Vec<Row> = rows::<Row>(by, before)?.into_iter().filter(|r| !r.is_answer()).collect();
    if listed.len() != expected {
        return Err(Fault(format!("{by} listed {} tests before its whole-line, expected {expected}", listed.len())));
    }
    Ok(listed)
}

/// How the reason begins of a job that ran no such test: it is not there any more, or it skips itself.
pub const RAN_NOTHING: &str = "ran nothing: it ended without an error";

/// Why a test asked alone could not tell on this box, in the words its command ends with beside exit 125: "ran nothing: WHY".
pub fn ran_nothing(printed: &str) -> Option<&str> {
    printed.lines().rev().find_map(|line| line.strip_prefix("ran nothing: ")).map(str::trim).filter(|why| !why.is_empty())
}

/// Why a test has no answer that is not there any more, deleted, renamed, or ignored: that is an answer of its own.
/// Both older single-test runners and `--run` runners via `Row::gone` produce it; the engine reads it off their proofs.
pub const NO_SUCH_TEST: &str = "no such test there";

/// The answer of a check whose command ended without an error and printed this. A test passed only where the project's own
/// words for a pass of it stand in its output (`Project::proof`); any other check has passed.
pub fn passed(project: &Project, check: &Check, place: &Place, printed: &str) -> Answer {
    let Check::Test(test) = check else { return Answer::Passed };
    let [part, program, name] = test.clone().into();
    let words = filled(&project.proof, place, [&part, &program, &name]);
    if words.trim().is_empty() {
        return Answer::NotAnswered(format!("ran nothing that shows: the row of {} has no \"proof\", the words of its output when a test passed. Next: add them in {PROJECTS}", project.name));
    }
    if printed.lines().any(|line| line.starts_with(&words)) {
        return Answer::Passed;
    }
    Answer::NotAnswered(format!("{RAN_NOTHING}, and no line of its output begins with {words:?}. The test is not there, or skipped itself"))
}

/// The project's own command for one check on one place, or None when it has none, or none for these parts.
/// {commit} and {parent} are the place; an argument with {part} is repeated once per part of a type check.
pub fn command(project: &Project, check: &Check, place: &Place) -> Option<Vec<String>> {
    let one = |arg: &String, ids: [&str; 3]| filled(arg, place, ids);
    let argv: Vec<String> = match check {
        Check::Secrets => project.secrets.iter().map(|a| one(a, [""; 3])).collect(),
        Check::Lints => project.lints.iter().map(|a| one(a, [""; 3])).collect(),
        Check::Types(parts) => {
            let by_part = |a: &String| a.contains("{part}");
            if parts.is_empty() && project.types.iter().any(by_part) {
                return None;
            }
            let each = |a: &String| if by_part(a) { parts.iter().map(|p| one(a, [p, "", ""])).collect() } else { vec![one(a, [""; 3])] };
            project.types.iter().flat_map(each).collect()
        }
        Check::Test(test) => {
            let [part, program, name] = test.clone().into();
            project.test.iter().map(|a| one(a, [&part, &program, &name])).collect()
        }
    };
    (!argv.is_empty()).then_some(argv)
}

/// Where a project's log is and how old a proof may be: the settings file of its standing runner, which holds both.
#[derive(Debug, Clone, Deserialize)]
pub struct Kept {
    pub project: Project,
    pub log: PathBuf,
    #[serde(default)]
    pub engine: Numbers,
}

/// What a reader wants of the engine's numbers.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct Numbers {
    #[serde(default)]
    pub out: OutNumbers,
    #[serde(default)]
    pub behind: BehindNumbers,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct BehindNumbers {
    /// How long a job of a round of main may take: a whole part of the tests, or many tests of one. 0: not said.
    #[serde(default)]
    pub wall_ms: u64,
    /// The pause between two whole rounds of main that its people asked for. 0: none.
    #[serde(default)]
    pub apart_ms: u64,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct OutNumbers {
    #[serde(default)]
    pub tests_at: Vec<String>,
}

impl Kept {
    pub fn parse(settings: &Path, text: &[u8]) -> Result<Self, Fault> {
        serde_json::from_slice(text).map_err(|e| Fault(format!("{}: {e}", settings.display())))
    }

    pub fn read(settings: &Path) -> Result<Self, Fault> {
        let text = std::fs::read(settings).map_err(|e| Fault(format!("{}: {e}", settings.display())))?; // fail-open-allow: the error goes out with its path
        Self::parse(settings, &text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row_with_parts(parts: serde_json::Value) -> Vec<String> {
        let doc = serde_json::json!({
            "url": "/tmp/p",
            "trunk": "main",
            "secrets": ["s"],
            "types": ["t"],
            "test": ["x"],
            "tests": ["list"],
            "tests_parts": parts,
            "parts": [],
            "door_core_ms": 1,
            "chosen_core_ms": 1
        });
        vec![format!("fleet={doc}")]
    }

    /// danger: false-green: tests_parts that omits release (or go/cargo) would silently drop tests and report green
    #[test]
    fn named_refuses_incomplete_land_tests_parts_and_accepts_complete_set() {
        let cmd = |part: &str| serde_json::json!(["python3", "scripts/land-tests", "python3", "scripts/land-tests-cargo", "rust", "--all", part]);
        // Missing release: must refuse!
        let err = named("fleet", &row_with_parts(serde_json::json!([cmd("cargo"), cmd("go")]))).unwrap_err();
        assert!(err.0.contains("release"), "must name missing release part: {}", err.0);
        // Missing go: must refuse!
        let err = named("fleet", &row_with_parts(serde_json::json!([cmd("cargo"), cmd("release")]))).unwrap_err();
        assert!(err.0.contains("go"), "must name missing go part: {}", err.0);
        // Missing cargo: must refuse!
        let err = named("fleet", &row_with_parts(serde_json::json!([cmd("go"), cmd("release")]))).unwrap_err();
        assert!(err.0.contains("cargo"), "must name missing cargo part: {}", err.0);
        // Duplicate part: must refuse!
        let err = named("fleet", &row_with_parts(serde_json::json!([cmd("cargo"), cmd("go"), cmd("go"), cmd("release")]))).unwrap_err();
        assert!(err.0.contains("more than once"), "must refuse duplicate part: {}", err.0);
        // Unknown part: must refuse!
        let err = named("fleet", &row_with_parts(serde_json::json!([cmd("cargo"), cmd("go"), cmd("bogus")]))).unwrap_err();
        assert!(err.0.contains("bogus"), "must refuse unknown part: {}", err.0);
        // Complete set (cargo, go, release): accepted!
        assert!(named("fleet", &row_with_parts(serde_json::json!([cmd("cargo"), cmd("go"), cmd("release")]))).is_ok());
        // Complete set + optional fast "source" part: accepted!
        assert!(named("fleet", &row_with_parts(serde_json::json!([cmd("source"), cmd("cargo"), cmd("go"), cmd("release")]))).is_ok());
        // "source" alone or without release: still refused (cannot drop full round coverage)!
        let err = named("fleet", &row_with_parts(serde_json::json!([cmd("source")]))).unwrap_err();
        assert!(err.0.contains("cargo") && err.0.contains("go") && err.0.contains("release"), "must name missing parts: {}", err.0);
        let err = named("fleet", &row_with_parts(serde_json::json!([cmd("source"), cmd("cargo"), cmd("go")]))).unwrap_err();
        assert!(err.0.contains("release"), "must name missing release part: {}", err.0);
        // Duplicate "source": refused!
        let err = named("fleet", &row_with_parts(serde_json::json!([cmd("source"), cmd("source"), cmd("cargo"), cmd("go"), cmd("release")]))).unwrap_err();
        assert!(err.0.contains("more than once"), "must refuse duplicate source part: {}", err.0);
        // Wrapped in a shell, as the live row's `tests` is: judged all the same.
        let wrapped = |part: &str| serde_json::json!(["sh", "-c", "[ ! -e scripts/land-tests ] || set -- python3 scripts/land-tests \"$@\"; exec \"$@\"", "tests", "python3", "scripts/land-tests-cargo", "rust", "--all", part]);
        let err = named("fleet", &row_with_parts(serde_json::json!([wrapped("cargo"), wrapped("go")]))).unwrap_err();
        assert!(err.0.contains("release"), "a wrapped part is a part: {}", err.0);
        assert!(named("fleet", &row_with_parts(serde_json::json!([wrapped("cargo"), wrapped("go"), wrapped("release")]))).is_ok());
        let line = |part: &str| serde_json::json!(["sh", "-c", format!("exec python3 scripts/land-tests python3 scripts/land-tests-cargo rust --all {part}")]);
        let err = named("fleet", &row_with_parts(serde_json::json!([line("cargo"), line("release")]))).unwrap_err();
        assert!(err.0.contains("missing land-tests part(s) go"), "one shell line is read too: {}", err.0);
        // The Cargo lister by itself: the Cargo part beside others, a whole project of Rust alone.
        let direct = serde_json::json!(["python3", "scripts/land-tests-cargo", "rust", "--all"]);
        let err = named("fleet", &row_with_parts(serde_json::json!([direct, cmd("go")]))).unwrap_err();
        assert!(err.0.contains("missing land-tests part(s) release"), "{}", err.0);
        assert!(named("fleet", &row_with_parts(serde_json::json!([direct, cmd("go"), cmd("release")]))).is_ok());
        assert!(named("fleet", &row_with_parts(serde_json::json!([direct]))).is_ok());
        // The two halves of `cargo` stand for it: both, never one, never beside it.
        let half = |h: &str| serde_json::json!(["python3", "scripts/land-tests-cargo", "rust", "--all", "--half", h]);
        for (low, rest) in [(cmd("cargo-low"), cmd("cargo-rest")), (half("low"), half("rest"))] {
            assert!(named("fleet", &row_with_parts(serde_json::json!([low, rest, cmd("go"), cmd("release")]))).is_ok());
            for one in [&low, &rest] {
                let err = named("fleet", &row_with_parts(serde_json::json!([one, cmd("go"), cmd("release")]))).unwrap_err();
                assert!(err.0.contains("missing land-tests part(s) cargo-"), "one half is refused: {}", err.0);
                assert!(named("fleet", &row_with_parts(serde_json::json!([one]))).is_err(), "one half alone is refused");
            }
            let err = named("fleet", &row_with_parts(serde_json::json!([cmd("cargo"), low, rest, cmd("go"), cmd("release")]))).unwrap_err();
            assert!(err.0.contains("run twice"), "{}", err.0);
        }
        // Empty tests_parts (other projects): accepted!
        assert!(named("fleet", &row_with_parts(serde_json::json!([]))).is_ok());
    }
}
