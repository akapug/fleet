//! The words the five parts exchange. All of them are written to the log as JSON, so a field is added, never renamed.

use crate::danger::Pattern;
use crate::enter_merge::Join;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

/// A full Git object id: 40 or 64 lower-case hex digits, never an abbreviation, a ref or the null id.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Oid(String);

impl TryFrom<String> for Oid {
    type Error = String;
    fn try_from(s: String) -> Result<Self, String> {
        let hex = s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
        if matches!(s.len(), 40 | 64) && hex && s.bytes().any(|b| b != b'0') {
            Ok(Self(s))
        } else {
            Err(format!("not a full Git object id: {s:?}"))
        }
    }
}

impl From<Oid> for String {
    fn from(o: Oid) -> String {
        o.0
    }
}

impl Oid {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Oid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// One change for its whole life: it keeps its id when it is taken out and comes back with a new tip.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ChangeId(pub String);

/// ONE test: a part of the project (a crate, a package, a folder), the program or file that holds it, and its name there.
/// A part or a program alone is a suite and does not read.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "[String; 3]", into = "[String; 3]")]
pub struct TestId(Arc<[String; 3]>);

/// Each name is held once: a day of the log names 18,000 tests 650,000 times, and as strings of their own they were more than
/// half of what the log took in memory. A name that nothing holds any more goes when the set has doubled.
fn held_once(name: [String; 3]) -> Arc<[String; 3]> {
    // The names held, and how many they may be before the next sweep.
    type Names = (HashSet<Arc<[String; 3]>>, usize);
    static NAMES: LazyLock<Mutex<Names>> = LazyLock::new(Default::default);
    let mut names = NAMES.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(held) = names.0.get(&name) {
        return held.clone();
    }
    if names.0.len() >= names.1 {
        names.0.retain(|n| Arc::strong_count(n) > 1);
        names.1 = 1024.max(names.0.len() * 2);
    }
    let held = Arc::new(name);
    names.0.insert(held.clone());
    held
}

impl TestId {
    pub fn part(&self) -> &str {
        &self.0[0]
    }
    pub fn name(&self) -> &str {
        &self.0[2]
    }
}

impl TryFrom<[String; 3]> for TestId {
    type Error = String;
    fn try_from(s: [String; 3]) -> Result<Self, String> {
        if s.iter().any(|w| w.trim().is_empty() || w.trim_matches(|c| ".*%:/".contains(c)).is_empty()) {
            return Err(format!("not one test (part, program, name): {s:?}"));
        }
        Ok(Self(held_once(s)))
    }
}

impl From<TestId> for [String; 3] {
    fn from(t: TestId) -> [String; 3] {
        Arc::unwrap_or_clone(t.0)
    }
}

impl fmt::Display for TestId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {} {}", self.0[0], self.0[1], self.0[2])
    }
}

/// Why a change goes out: a test that turned red with it, or the word of a person or an alarm. Most real bad landings had no
/// test that could see them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Because {
    Test(TestId),
    Word { by: String, why: String },
}

impl fmt::Display for Because {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Test(test) => write!(f, "because of the test {test}"),
            Self::Word { by, why } => write!(f, "on the word of {by} ({why})"),
        }
    }
}

/// What another family must have read before the change enters, because its failure would be silent or permanent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Danger {
    Deletes,
    OneWayMigration,
    Money,
    Login,
    Public,
    Guard,
}

/// Another family's yes to one exact tip. A newer commit has none of its own; the door looks whether it holds the same change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadFirst {
    pub family: String,
    pub tip: Oid,
}

/// Where the type check of main joined with a change stands, when main moved after the change was checked.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Joined {
    /// Behind it, on the newest head: a pass counts as long as the text merges. A head that does not build loses one
    /// change of the two. Not for a change that migrates one way, nor for parts that do not build on main now.
    #[default]
    Behind,
    /// Before it: a pass counts only where the others touched none of its parts.
    Door,
}

/// Who may say that he has read a change of this project, besides that his key is proved and his family is not the author's.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Readers {
    /// Any seat of the estate. To land stays with the team.
    #[default]
    Fleet,
    /// Its team alone.
    Team,
}

/// What a change must have before it is put on main. A change with a `Danger` always has its chosen tests first.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PublishAfter {
    /// Nothing is built for one change: its chosen tests run behind it, on a newer head, with those of the changes near it.
    #[default]
    Types,
    /// The scoreboard's second arm.
    ChosenTests,
}

/// How the jobs of each kind of check are sent.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Jobs {
    #[serde(default)]
    pub secrets: Option<Vec<String>>,
    #[serde(default)]
    pub types: Option<Vec<String>>,
    #[serde(default)]
    pub lints: Option<Vec<String>>,
    #[serde(default)]
    pub test: Option<Vec<String>>,
    /// Building and listing all tests of a head; running some of them is `test`.
    #[serde(default)]
    pub tests: Option<Vec<String>>,
}

/// What the landing system knows of one repository. All of it comes from that project's settings; nothing here is built in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Project {
    pub name: String,
    pub url: String,
    pub trunk: String,
    /// Commands as argument lists. In `types` an argument `{part}` is repeated per part; `test` has `{part}`, `{program}` and
    /// `{name}`. Empty: the project has no such check.
    pub secrets: Vec<String>,
    /// Path patterns of files that define or configure the `secrets` scan (its rules, patterns, or allow lists). When a move
    /// of main touches any of them (or a `Danger::Guard` path), a previously scanned change is scanned again before entering.
    #[serde(default)]
    pub secrets_files: Vec<Pattern>,
    pub types: Vec<String>,
    /// Asked behind main, once of the newest head: a red is told to who can have brought it, and holds nothing.
    #[serde(default)]
    pub lints: Vec<String>,
    pub test: Vec<String>,
    /// How a line of `test`'s output begins when that very test ran and passed, with `{part}`, `{program}` and `{name}`. An end
    /// without an error alone is no pass: a test that is not there, or skips itself, ends so too. Empty: no pass of it counts.
    #[serde(default)]
    pub proof: String,
    /// Builds what the tests need and prints every single test on a line of its own:
    /// `{"test": [part, program, name], "run": [command], "cwd": "folder", "danger": true}`. Where it runs tests it prints for each
    /// of them `"passed": true` or `false`, or `"skipped": "why"` for one that says by itself that it can say nothing there.
    #[serde(default)]
    pub tests: Vec<String>,
    /// Prints one line a part: its folder, then the folders of the parts it builds against, separated by blanks. A file belongs to
    /// the part with the longest folder above it; a file in no part belongs to all of them.
    pub parts: Vec<String>,
    /// Which paths are a danger: path patterns per kind. Read from the head the
    /// change lands on, never from the change, so that no change can take itself off the list.
    #[serde(default)]
    pub dangers: BTreeMap<Danger, Vec<Pattern>>,
    /// The folder of the Git hooks every push to main goes through; one that is not absolute is in the project's checkout.
    #[serde(default)]
    pub guard: Option<PathBuf>,
    /// How files that both sides changed are joined when Git's merge of their lines calls it a conflict, per path pattern.
    #[serde(default)]
    pub joins: BTreeMap<String, Join>,
    #[serde(default)]
    pub publish_after: PublishAfter,
    /// Where a change is type-checked again that others landed beside while it was checked.
    #[serde(default)]
    pub joined: Joined,
    #[serde(default)]
    pub readers: Readers,
    /// Words for the runner of the jobs, before the command: how urgent, on how many cores. For every job without its own.
    #[serde(default)]
    pub job: Vec<String>,
    /// The words of one kind of check, in place of those in `job`.
    #[serde(default)]
    pub jobs: Jobs,
    /// The most core time that may be spent on a change before it is on main.
    pub door_core_ms: u64,
    /// The most core time its chosen tests may take after it.
    pub chosen_core_ms: u64,
}

/// What an author hands in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Change {
    pub id: ChangeId,
    /// The registered project and the seat that asks: who may put a change into which repository is asked of these two.
    pub project: String,
    pub author: String,
    pub author_family: String,
    pub tip: Oid,
    /// The head of main its author worked on.
    pub base: Oid,
    pub asked_at_ms: u64,
    #[serde(default)]
    pub read: Option<ReadFirst>,
    /// Set when it is on main without a commit of its own: another one brought it. It goes out with that one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub through: Option<Through>,
}

/// The landing that brought another change's commits with its own.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Through {
    pub change: ChangeId,
    pub commit: Oid,
}

/// What a change touches, read from the merged tree and never from its author.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Touched {
    pub paths: BTreeSet<String>,
    /// Parts of the project with a changed file, and those that build against one of them or read one of its files.
    pub parts: BTreeSet<String>,
    #[serde(default)]
    pub dangers: BTreeSet<Danger>,
}

impl Touched {
    /// Whether taking the commit out does not take back what it did.
    pub fn for_good(&self) -> bool {
        self.dangers.iter().any(|d| matches!(d, Danger::Deletes | Danger::OneWayMigration))
    }
}

/// The only things that are ever run. There is no word for a suite.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Check {
    /// Secrets and private names in what the change adds.
    Secrets,
    /// The project's own type check or compile of the named parts with their tests. A project without one has none.
    Types(BTreeSet<String>),
    /// The project's lints over all of a head that is on main. A project without any has none.
    Lints,
    Test(TestId),
}

/// An exact place to run something: a commit, its tree and the head it stands on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Place {
    pub commit: Oid,
    pub tree: Oid,
    pub parent: Oid,
}

/// Three answers. "Not answered yet" is neither a pass nor a failure: a lost box, a refused job, a timeout.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Answer {
    Passed,
    Failed,
    NotAnswered(String),
}

/// How the reason begins of a test that ran and said by itself that it can say nothing there.
const SKIPPED: &str = "skipped by itself: ";

impl Answer {
    pub fn skipped(why: &str) -> Self {
        Self::NotAnswered(format!("{SKIPPED}{why}"))
    }
    pub fn is_skipped(&self) -> bool {
        matches!(self, Self::NotAnswered(why) if why.starts_with(SKIPPED))
    }
}

/// What one run proved: which check, on which exact place, how. A bare "green" does not exist.
/// A pass counts on the same tree, or where the recorded inputs are the same; no inputs recorded is never "the same".
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Proof {
    pub check: Check,
    pub place: Place,
    pub answer: Answer,
    /// A digest of everything the check read (files, command, tool versions). None: not recorded, so it counts only here.
    #[serde(default)]
    pub inputs: Option<String>,
    pub runner: String,
    pub job: String,
    pub started_ms: u64,
    pub ended_ms: u64,
    pub core_ms: u64,
}

/// All that a change may wait for on its way in. A line, a slot and another change have no word here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitedOn {
    Secrets,
    Types,
    /// Another change was faster: merged again onto the new head.
    Swap,
    /// Only a change with a `Danger`, or the scoreboard's second arm.
    ChosenTests,
}

/// One command, two legs: for fleet's own project `scripts/land-secrets-check` runs checks' `--only leak` scan and
/// the kept-client patch check, and a failure of either answers as this one check. Every name of it has to say both
/// legs, or a patch that no longer applies reads as a secret finding.
pub const SECRETS: &str = "the look at what the change adds (names, secrets, kept patches)";

impl fmt::Display for WaitedOn {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Secrets => SECRETS,
            Self::Types => "the type check",
            Self::Swap => "a faster change",
            Self::ChosenTests => "its chosen tests",
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Waited {
    pub on: WaitedOn,
    pub ms: u64,
}

/// A change on main.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Landed {
    pub change: ChangeId,
    pub author: String,
    pub place: Place,
    pub touched: Touched,
    /// The tests `choose` named for it. They run behind it, first in line.
    #[serde(default)]
    pub chosen: Vec<TestId>,
    pub asked_at_ms: u64,
    /// What it waited for on its way in, and how long.
    #[serde(default)]
    pub waited: Vec<Waited>,
    /// Set when this commit takes another change out.
    #[serde(default)]
    pub undoes: Option<ChangeId>,
}

/// Why a change did not enter. Its author gets it at once, with what to do.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Refusal {
    Conflict {
        with: Vec<ChangeId>,
        paths: Vec<String>,
        /// By path: what a rule of the project said of the file.
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        words: BTreeMap<String, String>,
    },
    /// The look at what the change adds (names, secrets, kept patches) or the type check of the merged tree failed.
    Red(Box<Proof>),
    /// Another family reads this tip first.
    ReadFirst(BTreeSet<Danger>),
    /// This seat may not put a change into this project.
    NotAllowed(String),
    /// The project's own pre-push refuses what the change holds, in these words.
    Hook(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Entered {
    Landed(Box<Landed>),
    Refused(Refusal),
}

/// The part itself could not work (a box gone, Git unreadable). Never the change's fault, never a red.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fault(pub String);
