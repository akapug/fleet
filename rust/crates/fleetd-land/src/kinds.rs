//! The words the parts of this crate exchange. The log keeps them as JSON, so a field is added, never renamed.

use crate::danger::Pattern;
use crate::enter_merge::Join;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};

/// A full Git object id: 40 or 64 lower-case hex digits, never an abbreviation, a ref or the null id. Its digits are held once.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Oid(Arc<str>);

impl TryFrom<String> for Oid {
    type Error = String;
    fn try_from(s: String) -> Result<Self, String> {
        if fleetd_infra::crypto::is_full_sha(&s) && s.bytes().any(|b| b != b'0') {
            static COMMITS: Once<str> = LazyLock::new(Default::default);
            Ok(Self(held_once(&COMMITS, s)))
        } else {
            Err(format!("not a full Git object id: {s:?}"))
        }
    }
}

impl From<Oid> for String {
    fn from(o: Oid) -> String {
        o.0.as_ref().to_owned()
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

/// A text that many rows say again, as a file's path, a subject line or a seat's name. Held once, as a commit.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(from = "String", into = "String")]
pub struct Text(Arc<str>);

/// A digest of all that a check read, as its runner told it: tests of one crate often read the same, and each fold of a log
/// names them again.
pub type Digest = Text;

impl From<String> for Text {
    fn from(s: String) -> Self {
        static TEXTS: Once<str> = LazyLock::new(Default::default);
        Self(held_once(&TEXTS, s))
    }
}

impl From<&str> for Text {
    fn from(s: &str) -> Self {
        s.to_owned().into()
    }
}

impl Text {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Text {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<Text> for String {
    fn from(d: Text) -> String {
        d.0.as_ref().to_owned()
    }
}

impl PartialEq<str> for Text {
    fn eq(&self, other: &str) -> bool {
        *self.0 == *other
    }
}

impl std::ops::Deref for Text {
    type Target = str;
    fn deref(&self) -> &str {
        &self.0
    }
}

/// The files of a change, or the parts of a check. A list is held once: the landings of a log name few different
/// ones, and every fold of the log, its checkpoint and each answer about the parts had a copy of its own.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(from = "BTreeSet<String>")]
pub struct Names(Arc<BTreeSet<String>>);

impl From<BTreeSet<String>> for Names {
    fn from(names: BTreeSet<String>) -> Self {
        static LISTS: Once<BTreeSet<String>> = LazyLock::new(Default::default);
        Self(held_once(&LISTS, names))
    }
}

impl<const N: usize> From<[String; N]> for Names {
    fn from(names: [String; N]) -> Self {
        BTreeSet::from(names).into()
    }
}

impl Default for Names {
    fn default() -> Self {
        BTreeSet::new().into()
    }
}

impl FromIterator<String> for Names {
    fn from_iter<I: IntoIterator<Item = String>>(names: I) -> Self {
        names.into_iter().collect::<BTreeSet<_>>().into()
    }
}

impl<'a> IntoIterator for &'a Names {
    type Item = &'a String;
    type IntoIter = std::collections::btree_set::Iter<'a, String>;
    fn into_iter(self) -> Self::IntoIter {
        self.0.iter()
    }
}

impl Names {
    pub fn is_none(&self) -> bool {
        self.0.is_empty()
    }
}

impl std::ops::Deref for Names {
    type Target = BTreeSet<String>;
    fn deref(&self) -> &BTreeSet<String> {
        &self.0
    }
}

/// One change for its whole life: it keeps its id when it is taken out and comes back with a new tip.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ChangeId(pub String);

/// ONE test: a part of the project (a crate, a package, a folder), the program or file that holds it, and its name there.
/// A part or a program alone is a suite and does not read.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TestId(Arc<[String; 3]>);

impl Serialize for TestId {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match crate::log::test_number(&self.0) {
            Some(n) => n.serialize(s),
            None => self.0.serialize(s),
        }
    }
}

impl<'de> Deserialize<'de> for TestId {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Test;
        impl<'de> serde::de::Visitor<'de> for Test {
            type Value = TestId;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a test's part, program and name, or the number of one named before")
            }
            fn visit_u64<E: serde::de::Error>(self, n: u64) -> Result<TestId, E> {
                crate::log::test_named(n).map(TestId).ok_or_else(|| E::custom(format!("test {n} was not named before")))
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<TestId, A::Error> {
                let words: [String; 3] = [
                    seq.next_element()?.ok_or_else(|| serde::de::Error::custom("a test of no part"))?,
                    seq.next_element()?.ok_or_else(|| serde::de::Error::custom("a test of no program"))?,
                    seq.next_element()?.ok_or_else(|| serde::de::Error::custom("a test of no name"))?,
                ];
                let id = TestId::try_from(words).map_err(serde::de::Error::custom)?;
                crate::log::test_recorded(id.0.clone());
                Ok(id)
            }
        }
        d.deserialize_any(Test)
    }
}

/// What is held, and how many they may be before the next sweep.
pub(crate) type Once<T> = LazyLock<Mutex<(HashSet<Arc<T>>, usize)>>;

/// Each name is held once: a day of the log names 18,000 tests 650,000 times, and as strings of their own they were more than
/// half of what the log took in memory; each of those tests then remembers up to seven commits. What nothing holds any more goes
/// when the set has doubled.
pub(crate) fn held_once<T: ?Sized + Eq + std::hash::Hash>(all: &Once<T>, name: impl std::borrow::Borrow<T> + Into<Arc<T>>) -> Arc<T> {
    let mut all = all.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(held) = all.0.get(name.borrow()) {
        return held.clone();
    }
    if all.0.len() >= all.1 {
        all.0.retain(|n| Arc::strong_count(n) > 1);
        all.1 = 1024.max(all.0.len() * 2);
    }
    let held = name.into();
    all.0.insert(held.clone());
    held
}

/// A mutex's guard, a poisoned one taken as it stands: what a part that died mid-hold wrote is whole or gone, and the next
/// holder goes on with what is there.
pub(crate) fn held<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl TestId {
    pub fn part(&self) -> &str {
        &self.0[0]
    }
    /// Its package and the program in it.
    pub fn program(&self) -> &[String] {
        &self.0[..2]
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
        static NAMES: Once<[String; 3]> = LazyLock::new(Default::default);
        Ok(Self(held_once(&NAMES, s)))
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
    /// A change to this door, its veto list, or its two buttons: ALWAYS read first by another family,
    /// even when `dangers_mode` is `flag`, so no change can take away its own flag.
    Door,
    /// The author explicitly passed `fleet land enter --read-first`: hold for another family's read even when
    /// `dangers_mode` is `flag` or no path danger fired.
    Asked,
}

impl Danger {
    /// Canonical `snake_case` rule name matching serde and settings (e.g. `one_way_migration`).
    pub fn name(self) -> &'static str {
        match self {
            Danger::Deletes => "deletes",
            Danger::OneWayMigration => "one_way_migration",
            Danger::Money => "money",
            Danger::Login => "login",
            Danger::Public => "public",
            Danger::Guard => "guard",
            Danger::Door => "door",
            Danger::Asked => "asked",
        }
    }

    pub fn human_words(self) -> &'static str {
        match self {
            Danger::Deletes => "touches code that deletes data",
            Danger::OneWayMigration => "changes data one way",
            Danger::Money => "touches money",
            Danger::Login => "touches logins",
            Danger::Guard => "touches a guard",
            Danger::Public | Danger::Door | Danger::Asked => self.name(),
        }
    }

    /// [Touched::needs_a_word], of one danger.
    pub fn needs_a_word(self) -> Option<&'static str> {
        match self {
            Danger::Deletes => Some("deletes data"),
            Danger::OneWayMigration => Some("migrates one way"),
            Danger::Money => Some("touches money"),
            Danger::Login => Some("touches a login"),
            Danger::Public | Danger::Guard | Danger::Door | Danger::Asked => None,
        }
    }

    /// Whether this danger ALWAYS keeps its reader before landing, even when `dangers_mode` is `flag`.
    pub fn always_read_first(self) -> bool {
        matches!(self, Danger::Door | Danger::Asked)
    }

    /// Urgency tier for veto lists and first-rank reading order (0 = most urgent: data deletions on top).
    pub fn veto_rank(self) -> u8 {
        match self {
            Danger::Deletes | Danger::OneWayMigration => 0,
            Danger::Money | Danger::Login => 1,
            Danger::Public | Danger::Guard | Danger::Door | Danger::Asked => 2,
        }
    }
}

/// How the door treats a change with a `Danger` (other than `Danger::Door`, which ALWAYS stays read-first).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DangersMode {
    /// Permissive door: the change lands carrying its dangers and `"unread"`, asks a reader of another
    /// family at landing (first rank), and stands in the console Work "Landed, yours to veto" list.
    #[default]
    Flag,
    /// Blocking door: refuses with `Refusal::ReadFirst` until another family has read the tip.
    ReadFirst,
}

impl DangersMode {
    fn usual(&self) -> bool {
        *self == Self::Flag
    }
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
    /// The words of the job that only lists the tests of a head, in place of those in `tests` and of the warm boxes'. It builds and
    /// lists every test and runs none of them, so it needs none of the round's cores: a project that leaves it out sends the
    /// listing with the words it has always sent.
    #[serde(default)]
    pub list: Option<Vec<String>>,
}

/// A name and address as they are published.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Person {
    pub name: String,
    pub email: String,
}

/// Whose tests run behind main.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TestsBehind {
    /// The engine's: it lists them by `tests` and runs them.
    #[default]
    Engine,
    /// The project has a keeper of its own. The engine lists and runs none, and `tests` is empty.
    Own,
}

impl TestsBehind {
    fn usual(&self) -> bool {
        *self == Self::Engine
    }
}

/// What a landing is on main.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Commits {
    /// A merge whose second parent is the author's tip.
    #[default]
    Merge,
    /// One commit with one parent: the same merged tree, and the author's words as its message.
    Squash,
}

/// How a project whose changes are pull requests of a forge takes one in ([crate::enter]'s `request`): the forge's own squash merge
/// makes it main, so the request ends as merged.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Requests {
    /// The forge's own client, with the login it has on this machine.
    pub client: String,
    /// HOST/OWNER/NAME, where the project's url does not say it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    /// One call of it may take so long.
    pub wall_ms: u64,
    /// The project's own look at the words and names that a landing would publish, asked before anything is merged. `{message}` is a
    /// file with the words; `{commit}`, on `{parent}`, is a commit that is never published, with everybody the forge may name in it.
    /// It ends with an error where main may not have them. Empty: none.
    #[serde(default)]
    pub look: Vec<String>,
}

/// The pull request that a change is, and who asked for it to land. Its author may be another one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    pub number: u64,
    pub by: String,
}

/// Default days to keep packed closed logs (`*.until-*.zst`) beside the active log.
pub const DEFAULT_LOG_KEEP_DAYS: u64 = 30;

fn default_log_keep_days() -> u64 {
    DEFAULT_LOG_KEEP_DAYS
}

fn is_default_log_keep_days(days: &u64) -> bool {
    *days == DEFAULT_LOG_KEEP_DAYS
}

impl Commits {
    fn usual(&self) -> bool {
        *self == Self::Merge
    }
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
    /// Path patterns of every file that says what the `secrets` scan asks: its programs, rules, lists and allow rows, not the files
    /// it judges. When a landing touches one, a change that was scanned before it is scanned again before it goes in. Empty: the
    /// project has not said which they are, and each `Danger::Guard` path counts as one.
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
    /// Optional list of part commands that each list and run their own part of the tests in one job, side by side on a new head:
    /// each prints its listing rows (and may start running linked binaries right away), prints `{"listed": N}` once its listing
    /// is whole, and prints its answer rows (one counts as it comes when its own listing
    /// row, the same test and reads, came before it, and the others once `{"listed": N}` arrives). Put the warm-cache/heaviest part
    /// (Cargo) first: only part 0's runner box is remembered for follow-up runs. Empty: list with `tests` and ask in a second job.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tests_parts: Vec<Vec<String>>,
    /// Path patterns of every file that says how the tests run and not what one of them reads: the lock file, the root's and the
    /// test runner's configuration, the test scripts and their lists. An answer from before a landing that touched one is not
    /// carried over it where a commit is asked about ([`crate::answered::one`]). `tests` should digest these files into every
    /// test: else a commit after such a landing stays unfinished until its tests have run again by age.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tests_whole_on: Vec<Pattern>,
    /// Prints one line a part: its folder, then the folders of the parts it builds against, separated by blanks. A file belongs to
    /// the part with the longest folder above it; a file in no part belongs to all of them.
    pub parts: Vec<String>,
    /// Which paths are a danger: path patterns per kind. Read from the head the
    /// change lands on, never from the change, so that no change can take itself off the list.
    #[serde(default)]
    pub dangers: BTreeMap<Danger, Vec<Pattern>>,
    /// Whether changes with a danger land flagged (`flag`, the default) or wait for another family (`read_first`).
    /// Changes to the door itself, its veto list, or its two buttons (`Danger::Door`) ALWAYS stay read-first.
    #[serde(default, skip_serializing_if = "DangersMode::usual")]
    pub dangers_mode: DangersMode,
    /// The folder of the Git hooks every push to main goes through; one that is not absolute is in the project's checkout.
    #[serde(default)]
    pub guard: Option<PathBuf>,
    /// How files that both sides changed are joined when Git's merge of their lines calls it a conflict, per path pattern.
    #[serde(default)]
    pub joins: BTreeMap<String, Join>,
    #[serde(default)]
    pub publish_after: PublishAfter,
    /// An author's seat name to so many milliseconds after it asked: until then its change is not pushed, so that its reader's
    /// no comes while main does not have it. The checks run meanwhile and nobody else waits. A counting answer of
    /// `fleet land read` ends it at once. No name: it goes when its checks have passed.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub reader_wait_ms: BTreeMap<String, u64>,
    /// Where a change is type-checked again that others landed beside while it was checked.
    #[serde(default)]
    pub joined: Joined,
    #[serde(default)]
    pub readers: Readers,
    /// The model family of an author whom no seat record names one of, by the name the engine knows him by: that of his seat, or
    /// what stands in his address before the "@". What a record says stands before this. An author who is in neither needs two
    /// readers ([crate::readers]).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub families: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Commits::usual")]
    pub commits: Commits,
    /// With `"commits": "squash"`: who every commit made here names as author and committer, in place of the lane's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub person: Option<Person>,
    /// Its changes can come as pull requests. None: `--request` is refused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requests: Option<Requests>,
    /// The project's own look at a change's lines ([crate::judge]). It can add a danger to those of `dangers`, and take none
    /// away. Empty: none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub judge: Vec<String>,
    #[serde(default, skip_serializing_if = "TestsBehind::usual")]
    pub tests_behind: TestsBehind,
    /// Words for the runner of the jobs, before the command: how urgent, on how many cores. For every job without its own.
    #[serde(default)]
    pub job: Vec<String>,
    /// The words of one kind of check, in place of those in `job`.
    #[serde(default)]
    pub jobs: Jobs,
    /// The most time of tests and checks, added up, that may be spent on a change before it is on main.
    pub door_core_ms: u64,
    /// The most time its chosen tests may take after it, added up.
    pub chosen_core_ms: u64,
    /// Days to keep packed closed logs (`*.until-*.zst`) beside the active log (default 30).
    /// The newest closed pack always stays so readers (such as `answered::closed_ms`) still know when the log was last folded.
    #[serde(default = "default_log_keep_days", skip_serializing_if = "is_default_log_keep_days")]
    pub log_keep_days: u64,
}

impl Project {
    /// How long this author's change is held for its reader ([Project::reader_wait_ms]). None: no reader is named for him.
    pub fn reader_ms(&self, author: &str) -> Option<u64> {
        self.reader_wait_ms.get(crate::desk::seat_of(author).trim()).copied()
    }

    /// The reason that may take this change past a no. Not that of an author a reader is named for: that reader lifts it.
    pub fn reason_past_no<'a>(&self, c: &'a Change) -> Option<&'a str> {
        c.because.as_deref().filter(|_| self.reader_ms(&c.author).is_none())
    }

    /// The family of an author: as it is recorded, else as `families` has it, else [crate::readers::UNKNOWN].
    pub fn family_of(&self, author: &str, recorded: &str) -> String {
        if !crate::readers::is_unknown(recorded) {
            return recorded.to_owned();
        }
        let name = crate::desk::seat_of(author).trim();
        // "Name <local@host>" and "local@host". A forge writes its own addresses as NUMBER+LOGIN@host.
        let (before, address) = name.strip_suffix('>').and_then(|n| n.rsplit_once('<')).map_or((name, name), |(n, a)| (n.trim(), a));
        let local = address.split_once('@').map(|(local, _)| local.split_once('+').filter(|(n, _)| n.bytes().all(|b| b.is_ascii_digit())).map_or(local, |(_, login)| login));
        let named = |who: &str| self.families.iter().find(|(n, _)| n.trim().eq_ignore_ascii_case(who)).map(|(_, family)| family.trim().to_owned());
        [Some(before), Some(address), local].into_iter().flatten().filter(|w| !w.is_empty()).find_map(named).unwrap_or_else(|| crate::readers::UNKNOWN.into())
    }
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
    /// The author's title, empty line and body for the commit on main of a project that squashes ([Commits::Squash]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// What `--because` said: it takes a change that is not read first past a no that its author was refused for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub because: Option<String>,
    /// It lands by its forge's merge call and not by a push.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request: Option<Request>,
    /// The author explicitly asked `fleet land enter --read-first`: wait for another family's read even under `flag`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub read_first: bool,
    /// What `--reader SEAT` named beside `--read-first`: the ONE seat that is asked to read this change. None as today:
    /// the door asks by the pair rule. A seat of another family may still say yes or no, and the wait and the order of
    /// the asks after it stand as they are.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reader: Option<String>,
}

/// The landing that brought another change's commits with its own.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Through {
    pub change: ChangeId,
    pub commit: Oid,
}

/// So many of its chosen tests a row names, the first. A round of the standing runner asks all that is due, so the
/// rank only orders one job: of the tests that had a rank and went red in that day's log, 95 in 100 stood among the
/// first 512, of about 2,800 chosen a change. All the names were 4 of every 7 bytes of a log.
pub const NAMED_CHOSEN: usize = 512;

/// What a change touches, read from the merged tree and never from its author.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Touched {
    pub paths: Names,
    /// Parts of the project with a changed file, and those that build against one of them or read one of its files.
    pub parts: Names,
    #[serde(default)]
    pub dangers: BTreeSet<Danger>,
    /// By danger: the path (`PATH`, when matched by path) or line (`FILE:LINE`, when matched by words) that raised it.
    /// Absent in older log rows: readers fall back to the danger's rule name alone.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub danger_where: BTreeMap<Danger, String>,
    /// Tests chosen for all this that the row does not name: those past [NAMED_CHOSEN].
    #[serde(default, skip_serializing_if = "crate::log::is_zero")]
    pub unnamed: u64,
}

impl Touched {
    /// Records dangers raised by the project's judge (`Project::judge`), keeping `FILE:LINE` when named.
    pub fn add_judged(&mut self, said: &BTreeMap<Danger, String>) {
        for (&danger, why) in said {
            self.dangers.insert(danger);
            if let Some((loc, has_line)) = crate::judge::where_of(why, &self.paths) {
                if has_line || !self.danger_where.contains_key(&danger) {
                    self.danger_where.insert(danger, loc);
                }
            }
        }
    }

    /// Formats one danger flag as `RULE: PATH` / `RULE: FILE:LINE` when known, else `RULE`.
    pub fn danger_label(&self, danger: Danger) -> String {
        match self.danger_where.get(&danger).map(String::as_str).map(str::trim).filter(|s| !s.is_empty()) {
            Some(at) => format!("{}: {at}", danger.name()),
            None => danger.name().to_owned(),
        }
    }

    /// Formats every danger flag of this change as `RULE: PATH` / `RULE: FILE:LINE` (or bare `RULE`).
    pub fn danger_labels(&self) -> Vec<String> {
        self.dangers.iter().map(|&d| self.danger_label(d)).collect()
    }

    /// [danger_labels] with the words for people ([Danger::human_words]) in place of the rule's name:
    /// `WORDS: PATH` / `WORDS: FILE:LINE` when the flag names where it fired, else bare `WORDS`.
    pub fn human_labels(&self) -> Vec<String> {
        self.dangers.iter().map(|&d| match self.danger_where.get(&d).map(String::as_str).map(str::trim).filter(|s| !s.is_empty()) {
            Some(at) => format!("{}: {at}", d.human_words()),
            None => d.human_words().to_owned(),
        }).collect()
    }

    /// Why no machine takes it out by itself. What deleted or migrated one way does not come back with the commit. Money and
    /// logins do, but putting their older code back while nobody looks can cost more than a red test.
    pub fn needs_a_word(&self) -> Option<&'static str> {
        self.dangers.iter().find_map(|d| d.needs_a_word())
    }
}

/// The only things that are ever run. There is no word for a suite.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Check {
    /// Secrets and private names in what the change adds.
    Secrets,
    /// The project's own type check or compile of the named parts with their tests. A project without one has none.
    Types(Names),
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
    /// Whether the test itself said it cannot tell on this box (skipped, or exit 125 with `failure_class == "test"`),
    /// as opposed to a lost box, timeout, killed job, or fab infra refusal (exit 125 with `infra` or missing class).
    pub fn cannot_tell(&self) -> bool {
        match self {
            Self::NotAnswered(why) => {
                why.starts_with(SKIPPED)
                    || why
                        .strip_prefix("exit Some(125), ")
                        .is_some_and(|rest| rest.trim_end().ends_with(" test"))
            }
            _ => false,
        }
    }
    /// Whether the test's own command is not there on this place (exit 127): no run of it can answer there,
    /// so asking it again comes to the same.
    pub fn command_missing(&self) -> bool {
        matches!(self, Self::NotAnswered(why) if why.starts_with("exit Some(127)"))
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
    pub inputs: Option<Digest>,
    pub runner: String,
    pub job: String,
    pub started_ms: u64,
    pub ended_ms: u64,
    pub core_ms: u64,
    /// What the runner itself spent on the tests, not the whole wall of the job.
    #[serde(default, skip_serializing_if = "none_of_it")]
    pub tests_ms: u64,
}

/// All that a change may wait for on its way in. A line, a slot and another change have no word here. The hold for a reader is
/// `Landed::reader_ms`: a new word here makes a landed row that an older version cannot read, and it then decides nothing.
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

/// One command, several legs: for fleet's own project `scripts/land-secrets-check` runs checks' leak,
/// outside-writers, danger-tests and export-decides and the source checks, and a failure of any answers as this one
/// check. Its name has to say more than the leak scan, or another leg's refusal reads as a secret finding.
pub const SECRETS: &str = "the look at what the change adds (names, secrets, danger tests, source checks)";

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

pub(crate) fn none_of_it(ms: &u64) -> bool {
    *ms == 0
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Waited {
    pub on: WaitedOn,
    pub ms: u64,
    /// Of `ms`, so much behind a take-out that goes in first. A field and no new word, so that older readers of the log go on.
    #[serde(default, skip_serializing_if = "none_of_it")]
    pub take_out_ms: u64,
}

/// Why an empty choice owes nothing: the chooser had the project's list of tests and said one of these.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoneOwed {
    /// No listed test points at what the change touched.
    NoTest,
    /// Those that do each cost more than `chosen_core_ms`.
    TooCostly,
}

/// A change on main.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Landed {
    pub change: ChangeId,
    pub author: String,
    pub place: Place,
    pub touched: Touched,
    /// The tests `choose` named for it, the first [NAMED_CHOSEN] of them. They run behind it, first in line.
    #[serde(default)]
    pub chosen: Vec<TestId>,
    /// Set when `chosen` is empty and nothing was owed. Absent: a test was owed, or nobody can say, as in every older row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub none_owed: Option<NoneOwed>,
    pub asked_at_ms: u64,
    /// What it waited for on its way in, and how long.
    #[serde(default)]
    pub waited: Vec<Waited>,
    /// Set when this commit takes another change out.
    #[serde(default)]
    pub undoes: Option<ChangeId>,
    /// True when this change landed with dangers under `dangers_mode = "flag"` without another family having read it first.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unread: bool,
    /// How many lines the change added and took away, counted from the merge the engine already has. Absent: nobody counted
    /// it, as in every row written before this, or where the count was not at hand.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lines: Option<LineCounts>,
    /// So long it was held back for its author's reader ([Project::reader_wait_ms]). A field and no word of `waited`: a program
    /// without it passes over it, and can read the log after a way back.
    #[serde(default, skip_serializing_if = "none_of_it")]
    pub reader_ms: u64,
    /// Where the secrets look was made for this change when it was put on a newer main after its checks (`waited` holds
    /// `swap`). The scan reads only the lines the change ADDS (`git diff parent commit`); the same change on a newer main
    /// adds no other line, so a pass at `place` counts for the secrets check of this landing. Absent when that place is the
    /// landed place itself, or the swap could alter the added lines (a merge with a real conflict cure): then the landed
    /// commit needs its own look, as today. One field and no new word of `waited`: a program without it reads the row as today.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub looked_at: Option<Place>,
}

impl Landed {
    /// A landing of which nothing is named or counted: no test, no wait, nothing taken out and nothing unread.
    pub fn plain(change: ChangeId, author: String, place: Place, asked_at_ms: u64) -> Self {
        Self { change, author, place, touched: Touched::default(), chosen: vec![], none_owed: None, asked_at_ms, waited: vec![], undoes: None, unread: false, lines: None, reader_ms: 0, looked_at: None }
    }
}

/// The lines a change added and took away, split by whether the file it lands in is a test or a part of the product.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LineCounts {
    /// Lines added and taken away in files that are tests.
    pub tests: (u64, u64),
    /// Lines added and taken away in the rest: the product, its documents, everything that is not a test.
    pub code: (u64, u64),
}

impl Landed {
    /// It came onto main another way than by the door: with no record of its own it goes by the name of its commit.
    pub fn by_hand(&self) -> bool {
        self.change.0 == self.place.commit.as_str()
    }

    /// The one line the landed answer ends with: how many lines of test the change added and took away for how many of code.
    /// None where nobody counted it.
    pub fn line_words(&self) -> Option<String> {
        let l = self.lines?;
        let (t_add, t_gone) = l.tests;
        let (c_add, c_gone) = l.code;
        Some(format!("tests +{t_add} -{t_gone}, code +{c_add} -{c_gone}"))
    }

    /// The row as it is kept: the names past [NAMED_CHOSEN] only counted.
    pub fn kept(mut self) -> Self {
        self.touched.unnamed += self.chosen.len().saturating_sub(NAMED_CHOSEN) as u64;
        self.chosen.truncate(NAMED_CHOSEN);
        self.chosen.shrink_to_fit();
        self
    }

    /// How many tests were chosen for it, named here or not.
    pub fn chosen_count(&self) -> u64 {
        self.chosen.len() as u64 + self.touched.unnamed
    }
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
    /// The look at what the change adds (names, secrets, danger tests, source checks) or the type check of the merged tree failed.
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
