//! `fleet-land`: the new landing system as one process that a person starts and stops by hand, one per project.
//!
//! The process holds the project's log and store and runs every part of the engine (fleetd-land engine.rs). Others hand it
//! orders as files in NAME.orders/ beside the log, and read the answer in a file beside the order. A process that died is
//! started again: what was asked and has no answer is entered again, the rest comes from the log.

use super::next;
use fleetd_infra::fabhome;
use fleetd_land::desk;
#[cfg(test)]
use fleetd_land::desk::Asked;
#[cfg(test)]
use fleetd_land::desk::Desk;
#[cfg(test)]
use fleetd_land::kinds::Answer;
#[cfg(test)]
use fleetd_land::kinds::Because;
#[cfg(test)]
use fleetd_land::engine::FALL_WORD;
#[cfg(test)]
use fleetd_land::kinds::Change;
#[cfg(test)]
use fleetd_land::kinds::ChangeId;
#[cfg(test)]
use fleetd_land::kinds::Check;
use fleetd_land::kinds::Fault;
#[cfg(test)]
use fleetd_land::kinds::Landed;
#[cfg(test)]
use fleetd_land::kinds::Oid;
use fleetd_land::kinds::Project;
#[cfg(test)]
use fleetd_land::kinds::Proof;
#[cfg(test)]
use fleetd_land::kinds::Refusal;
#[cfg(test)]
use fleetd_land::kinds::TestId;
#[cfg(test)]
use fleetd_land::kinds::Touched;
#[cfg(test)]
use fleetd_land::log::Ending;
#[cfg(test)]
use fleetd_land::log::Entry;
#[cfg(test)]
use fleetd_land::log::Event;
#[cfg(test)]
use fleetd_land::log::Log;
#[cfg(test)]
use fleetd_land::log::Rows;
use fleetd_land::right::To;
#[cfg(test)]
use fleetd_land::seams::Enter;
use fleetd_land::seams::Time;
use fleetd_land::seams::Wall;
#[cfg(test)]
use fleetd_land::take_out;
#[cfg(test)]
use fleetd_land::take_out::Trees;
#[cfg(test)]
use fleetd_land::take_out::BY_ROW;
#[cfg(test)]
use fleetd_land::take_out::GREEN_ON;
#[cfg(test)]
use fleetd_land::take_out::SAYS;
#[cfg(test)]
use fleetd_land::unread_book;
#[cfg(test)]
use fleetd_land::heads;
use fleetd_land::project;
#[cfg(test)]
use fleetd_land::readers;
use fleetd_land::right;
#[cfg(test)]
use fleetd_land::unread;
#[cfg(test)]
use fleetd_land::words;
#[cfg(test)]
use std::collections::BTreeSet;
#[cfg(test)]
use std::collections::HashMap;
#[cfg(test)]
use std::collections::HashSet;
use std::path::Path;
use std::path::PathBuf;
#[cfg(test)]
use std::process::Command;
#[cfg(test)]
use std::sync::atomic::Ordering;
#[cfg(test)]
use std::sync::mpsc::channel;
#[cfg(test)]
use std::sync::mpsc::Sender;
#[cfg(test)]
use std::sync::Arc;
#[cfg(test)]
use std::sync::Mutex;
#[cfg(test)]
use std::sync::PoisonError;
use std::time::Duration;

pub use super::stand_cli::cli;
pub(crate) use super::stand_settings::Kept;
#[cfg(test)]
pub(super) use super::stand_settings::numbers;
pub(super) use super::stand_settings::made;
pub(crate) use super::stand_settings::without_file;
pub(super) use super::stand_settings::Follows;
pub(super) use super::stand_settings::settings;
pub(super) use super::stand_settings::settings_in;
pub(crate) use super::stand_settings::starts_with;
pub(crate) use super::stand_settings::kept;
pub(super) use super::stand_settings::kept_in;
#[cfg(test)]
pub(super) use super::stand_settings::kept_from;
pub(super) use super::stand_settings::rehearsal;
pub(super) use super::stand_orders::Asks;
pub(super) use super::stand_orders::Paper;
pub use super::stand_orders::Seal;
#[cfg(test)]
pub(super) use super::stand_orders::Signed;
pub(crate) use super::stand_orders::cannot_sign;
pub(super) use super::stand_orders::proven;
pub(super) use super::stand_orders::came;
pub(super) use super::stand_orders::area_at;
pub(super) use super::stand_orders::with_lifecycle;
pub(super) use super::stand_orders::told_born;
pub(super) use super::stand_orders::open_red;
pub(super) use super::stand_orders::before_first;
pub(super) use super::stand_orders::began;
pub(super) use super::stand_orders::takes_orders;
pub(super) use super::stand_orders::STOOD;
pub(crate) use super::stand_orders::stood;
pub(super) use super::stand_orders::hand_over;
pub(super) use super::stand_orders::hand_over_taken;
pub use super::stand_orders::try_out;
pub(super) use super::stand_orders::Said;
pub(super) use super::stand_orders::Heard;
pub(super) use super::stand_orders::Whose;
pub(super) use super::stand_orders::whose;
pub(super) use super::stand_orders::HELPER_HEARS;
pub(super) use super::stand_orders::keep_helper;
pub(super) use super::stand_orders::note_landed;
pub(crate) use super::stand_orders::tell_from_here;
pub(super) use super::stand_orders::active;
pub(super) use super::stand_orders::lead_of;
pub(super) use super::stand_orders::landed;
pub(super) use super::stand_orders::to_authors;
pub(super) use super::stand_orders::Behind;
pub(super) use super::stand_orders::behind;
pub(super) use super::stand_orders::keep_behind;
pub(super) use super::stand_orders::follow_now;
pub(super) use super::stand_orders::caught_up;
pub(super) use super::stand_orders::red_ask_seen;
pub(super) use super::stand_orders::keep_red_ask;
#[cfg(test)]
pub(super) use super::stand_orders::NEWS;
pub(super) use super::stand_orders::untaken;
pub(super) use super::stand_orders::plain;
pub(super) use super::stand_orders::plain_undo;
pub(super) use super::stand_orders::reason;
pub(super) use super::stand_orders::preview;
pub(super) use super::stand_orders::enter;
pub(super) use super::stand_orders::PATIENCE;
pub(super) use super::stand_orders::LOOK;
#[cfg(test)]
pub(super) use super::stand_orders::STARTED_AGAIN;
pub(super) use super::stand_orders::OUTS;
pub(super) use super::stand_orders::TOLD_MS;
pub(super) use super::stand_orders::LOG_HELD_MS;
pub(super) use super::stand_orders::unnamed;
#[cfg(test)]
pub(super) use super::stand_orders::older_engine;
pub(super) use super::stand_orders::order;
#[cfg(test)]
pub(super) use super::stand_orders::waited;
#[cfg(test)]
pub(super) use super::stand_orders::waited_while;
pub(super) use super::stand_orders::stop;
pub(super) use super::stand_orders::stood_by;
pub(super) use super::stand_orders::ask_stop;
pub(super) use super::stand_orders::STOP;
pub(super) use super::stand_orders::Came;
pub(super) use super::stand_unread::reads;
#[cfg(test)]
pub(super) use super::stand_unread::records_in_front;
pub(super) use super::stand_unread::count_unread;
pub(super) use super::stand_unread::first_rank_unread;
pub(super) use super::stand_unread::unread_signed;
pub(super) use super::stand_unread::unread;
pub(super) use super::stand_unread::UNREAD;
#[cfg(test)]
pub(super) use super::stand_clerk::SILENT_EVERY_MS;
#[cfg(test)]
pub(super) use super::stand_clerk::GIVEN_UP_MS;
pub(super) use super::stand_clerk::Picker;
pub use super::stand_clerk::SeatNow;
pub use super::stand_clerk::SeatReader;
pub use super::stand_clerk::SeatReads;
pub use super::stand_clerk::hand_seat_reads;
#[cfg(test)]
pub(super) use super::stand_clerk::is_no_candidate;
#[cfg(test)]
pub(super) use super::stand_clerk::silent_twice;
#[cfg(test)]
pub(super) use super::stand_clerk::left_out;
#[cfg(test)]
pub(super) use super::stand_clerk::drop_part_authors;
pub(crate) use super::stand_clerk::tests_on_commit;
#[cfg(test)]
pub(super) use super::stand_clerk::ask_first_read;
#[cfg(test)]
pub(super) use super::stand_clerk::silent_asks;
#[cfg(test)]
pub(super) use super::stand_clerk::silent_due;
pub(super) use super::stand_clerk::role_trait_rows;
pub(super) use super::stand_clerk::pick_flagged_reader;
pub(super) use super::stand_clerk::flagged_tail;
pub(super) use super::stand_clerk::readers_elsewhere;
pub(super) use super::stand_clerk::unread_empty_not_a_switch_note;
pub(super) use super::stand_clerk::look_of;
#[cfg(test)]
pub(super) use super::stand_clerk::look_of_in;
pub(super) use super::stand_clerk::run;
#[cfg(test)]
pub(super) use super::stand_clerk::read_first_line;
#[cfg(test)]
pub(super) use super::stand_clerk::runs_with;
#[cfg(test)]
pub(super) use super::stand_clerk::MAX_ORDER_WORKERS;
#[cfg(test)]
pub(super) use super::stand_clerk::OrderPool;
#[cfg(test)]
pub(super) use super::stand_clerk::RedSaid;
#[cfg(test)]
pub(super) use super::stand_clerk::serve_again;
#[cfg(test)]
pub(super) use super::stand_clerk::ended;
#[cfg(test)]
pub(super) use super::stand_clerk::WAIT_BACK_MS;
#[cfg(test)]
pub(super) use super::stand_clerk::lane_stayed_out;
#[cfg(test)]
pub(super) use super::stand_clerk::Clerk;
#[cfg(test)]
pub(super) use super::stand_clerk::private_names;
#[cfg(test)]
pub(super) use super::stand_clerk::wait_out;
#[cfg(test)]
pub(super) use super::stand_clerk::format_jobs;

pub(super) const PREVIEW_LOOK: Duration = Duration::from_secs(30);

pub(super) fn home() -> Result<PathBuf, Fault> {
    fabhome::fleet_home_in(&|k| std::env::var(k).ok()).ok_or_else(|| Fault("no fleet home is known. Next: set FLEET_HOME".into()))
}

/// Hours, minutes and seconds of the day.
pub(super) fn utc(ms: u64) -> String {
    let s = ms / 1000 % 86_400;
    format!("{:02}:{:02}:{:02}Z", s / 3600, s / 60 % 60, s % 60)
}

pub(super) fn seat(home: &Path) -> String {
    seat_in(home, std::env::var("FLEET_CHAT_NAME").ok().as_deref())
}

pub(super) fn seat_in(home: &Path, raw: Option<&str>) -> String {
    let Some(raw) = raw.filter(|s| !s.is_empty()) else { return String::new() };
    let global = home.join("_global");
    fleetd_chat::current_seat_name(&global, &global.join("fleetd-front"), raw.to_owned())
}

pub(super) fn io(path: &Path) -> impl Fn(std::io::Error) -> Fault + '_ {
    move |e| Fault(format!("{}: {e}", path.display()))
}

pub(super) fn orders_of(home: &Path, name: &str) -> PathBuf {
    home.join(desk::DIR).join(format!("{name}.orders"))
}

/// Reads `land.next.projects` rows once through the stat-cached settings reader.
pub(crate) fn projects_words(home: &Path) -> Result<Vec<String>, Fault> {
    next::words_of(&settings(home), project::PROJECTS)
}

/// Extracts project names from already-read `land.next.projects` rows.
pub(crate) fn names_from(rows: &[String]) -> Vec<String> {
    rows.iter().filter_map(|row| Some(row.split_once('=')?.0.trim().to_string())).collect()
}

/// The room of a project, by its name.
pub(crate) fn room_of(home: &Path, fab_home: &Path, name: &str) -> Result<String, String> {
    let root = with_facts(home, |facts| right::checkout(name, facts)).map_err(|e| format!("{name}: {e}"))?;
    super::lead::room_of(home, fab_home, &root)
}

/// The project's checkout behind this folder, when the team of now lets this seat put a change there.
pub(super) fn judged(to: To, home: &Path, project: &Project, seat: &str, folder: &Path) -> Result<right::Entry, Fault> {
    // The project list refuses to name a project whose folder changed its time stamp while it was read.
    let mut left = 60;
    let entry = loop {
        let asked = with_facts(home, |facts| right::may(to, &right::Caller { name: seat, own: None, teams: true }, folder, facts));
        let unnamed = match &asked {
            Ok(entry) => entry.project.is_none(),
            Err(why) => why.contains("no registered project"),
        };
        if !unnamed || left == 0 {
            break asked.map_err(Fault)?;
        }
        left -= 1;
        eprintln!("the project list did not name {}; asked again in a second, {left} times more", folder.display());
        std::thread::sleep(Duration::from_secs(1));
    };
    if entry.project.as_deref() != Some(&project.name) {
        return Err(Fault(format!("{} belongs to the project {:?}, not {}", entry.lane.display(), entry.project, project.name)));
    }
    project::goes_where(project, &entry)?;
    Ok(entry)
}

/// What the right is judged by, as it is now.
pub(super) fn with_facts<T>(home: &Path, ask: impl FnOnce(&right::Facts) -> T) -> T {
    with_facts_in(home, &fabhome::beside(home), ask)
}

pub(super) fn with_facts_in<T>(home: &Path, fab_home: &Path, ask: impl FnOnce(&right::Facts) -> T) -> T {
    let global = home.join("_global");
    let now = Wall.now_ms() as f64 / 1000.0;
    let handed = |seat: &str, project: &str, lane_top: &Path| {
        super::lanetask::handed_land_row(&global, None, seat, project, lane_top)
    };
    ask(&right::Facts { global: &global, fab_home, trunk: &super::shared::trunk_of, slug: &crate::commitguard::hostpath::github_slug, anon_probe: None, native: &|| next::native_family(&settings_in(home, fab_home)), handed_land: Some(&handed), now })
}

/// A line of the standing process, with its time.
pub(super) fn say(what: &str) {
    println!("{} {what}", utc(Wall.now_ms()));
}

// What the tests of this file set up alike.
#[cfg(test)]
pub(super) mod test_bed {
    use super::*;
    use fleetd_land::kinds::Place;

    /// A folder of one test: empty when it begins, gone when it ends.
    pub(super) struct Scratch(PathBuf);
    impl std::ops::Deref for Scratch {
        type Target = PathBuf;
        fn deref(&self) -> &PathBuf { &self.0 }
    }
    impl Drop for Scratch {
        fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
    }
    pub(super) fn scratch(name: &str) -> Scratch {
        let at = std::env::temp_dir().join(format!("g5-stand-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&at);
        std::fs::create_dir_all(&at).unwrap();
        Scratch(at)
    }

    /// git as a seat with no settings of its own; what it printed, trimmed.
    pub(super) fn git_at(at: &Path, args: &[&str]) -> String {
        let ran = Command::new("git").arg("-C").arg(at).args(["-c", "user.name=ann", "-c", "user.email=ann@localhost"]).args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null").output().unwrap();
        assert!(ran.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&ran.stderr));
        String::from_utf8_lossy(&ran.stdout).trim().to_owned()
    }

    /// Adds and commits all that stands in `at`; the commit.
    pub(super) fn commit_all(at: &Path, message: &str) -> String {
        git_at(at, &["add", "-A"]);
        git_at(at, &["commit", "-qm", message]);
        git_at(at, &["rev-parse", "HEAD"])
    }

    pub(super) fn oid(n: u64) -> Oid { Oid::try_from(format!("{:040x}", n + 1)).unwrap() }
    pub(super) fn same_oid(digit: &str) -> Oid { Oid::try_from(digit.repeat(40)).unwrap() }
    /// A place whose commit, tree and parent are one.
    pub(super) fn place(at: &Oid) -> Place { Place { commit: at.clone(), tree: at.clone(), parent: at.clone() } }

    /// A change of ann's in project p, asked at 1 and standing on its own base.
    pub(super) fn change(id: &str, tip: &Oid) -> Change {
        Change { id: ChangeId(id.into()), project: "p".into(), author: "ann".into(), author_family: "claude".into(), tip: tip.clone(), base: tip.clone(),
            asked_at_ms: 1, read: None, through: None, message: None, because: None, request: None, read_first: false, reader: None }
    }

    /// The row of a project that says nothing but its url; `over` says more.
    pub(super) fn project_row(url: &str) -> serde_json::Value {
        serde_json::json!({"url": url, "trunk": "main", "secrets": [], "types": [], "test": [], "parts": [], "door_core_ms": 1, "chosen_core_ms": 1})
    }
    pub(super) fn toy_project(over: serde_json::Value) -> Project {
        let mut row = project_row("/x");
        row["name"] = "toy".into();
        row.as_object_mut().unwrap().extend(over.as_object().unwrap().clone());
        serde_json::from_value(row).unwrap()
    }

    pub(super) fn toy_out(only_asked: bool) -> take_out::Settings {
        serde_json::from_value(serde_json::json!({"red_runs": 1, "green_runs": 1, "cure_runs": 1, "each_at_once": 1, "commits_a_round": 1, "ask_again": 1, "guilty_a_red": 1, "out_an_hour": 5, "core_ms_a_red": 1, "wall_ms": 1, "only_asked": only_asked})).unwrap()
    }

    pub(super) fn all(log: &Rows) -> Vec<Entry> { log.after(0, usize::MAX).unwrap() }
    pub(super) fn last_seq(log: &Rows) -> u64 { all(log).last().unwrap().seq }
    pub(super) fn beat(part: &str, did: String) -> Event { Event::Beat { tally: None, part: part.into(), round: 0, did, ended: None } }
    pub(super) fn took_out(change: &str, commit: Oid, because: Because) -> Event {
        Event::TakenOut { change: ChangeId(change.into()), commit, because, reds: vec![] }
    }
    pub(super) fn by_the_system(why: &str) -> Because { Because::Word { by: "the landing system".into(), why: why.into() } }
    pub(super) fn falls_with_bad_a() -> Because { by_the_system("it stands on bad_a, which goes out: Test(t)") }
    pub(super) fn by_op() -> Because { Because::Word { by: "op".into(), why: "bad".into() } }

    pub(super) fn heard_at(at: &Path) -> Heard {
        serde_json::from_slice(&std::fs::read(at).unwrap_or_else(|e| panic!("{} must have been said: {e}", at.display()))).unwrap()
    }
    /// Every answer and ask written into `orders`, by the name of its file.
    pub(super) fn saids_in(orders: &Path) -> Vec<(String, Heard)> {
        std::fs::read_dir(orders).unwrap().flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "said"))
            .map(|p| (p.file_stem().unwrap().to_string_lossy().into_owned(), heard_at(&p))).collect()
    }

    /// A clerk with no fab, no rooms and no trees; `$say` takes each line it says.
    macro_rules! clerk {
        ($clerk:ident, $home:expr, $store:expr, $orders:expr, $log:expr, $project:expr, $out:expr, $say:expr) => {
            let desk = Desk::new($home);
            let (tell, _hear) = channel();
            let parts = |_: &Project, _: &Path, _: Arc<Rows>| -> Result<Arc<dyn Enter>, Fault> { Err(Fault("unused".into())) };
            let (words, follow, tries) = (|_: &Proof| None, || Ok(()), |_: &Oid, _: &Path| Err(Fault("unused".into())));
            let $clerk = Clerk { home: $home, fab: Path::new("no-fab-here"), project: $project, desk: &desk, parts: &parts, words: &words, log: $log, store: $store,
                rooms: None, orders: $orders, tell, say: $say, follow: &follow, hands: Mutex::default(), seen: Mutex::default(),
                reds: Mutex::new(RedSaid::open($orders)), trees: &NoTrees, out: $out, tries: &tries, given_up: Mutex::default(), waiting_back: Mutex::default(), unread_told: Mutex::default() };
        };
    }
    pub(super) use clerk;

    pub(super) struct NoTrees;
    impl Trees for NoTrees {
        fn place(&self, c: &Oid) -> Result<Place, Fault> { Ok(place(c)) }
        fn without(&self, h: &Place, _: &[&Landed]) -> Result<fleetd_land::take_out::Made, Fault> { Ok(fleetd_land::take_out::Made::Place(h.clone())) }
        fn tests_alone(&self, _: &Landed, _: &[String]) -> Result<Option<Place>, Fault> { Ok(None) }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use super::test_bed::*;
    use std::sync::atomic::AtomicUsize;


    #[test]
    fn the_ask_for_a_reading_begins_with_the_command_that_shows_the_whole_change() {
        let root = scratch("look-of");
        let home = root.join("home");
        // A repository of its own, as another project's is: the landing file names it under "unread"."repo".
        let repo = root.join("mains").join("toy.git");
        std::fs::create_dir_all(&repo).unwrap();
        let git = |args: &[&str]| git_at(&repo, args);
        git(&["init", "-q", "-b", "main"]);
        let head = || Oid::try_from(git(&["rev-parse", "HEAD"])).unwrap();
        std::fs::write(repo.join("a"), "one\n").unwrap();
        git(&["add", "a"]);
        git(&["commit", "-q", "-m", "first"]);
        let base = head();
        // The lane: TWO commits, each with its own file.
        std::fs::write(repo.join("b"), "two\n").unwrap();
        git(&["add", "b"]);
        git(&["commit", "-q", "-m", "second"]);
        std::fs::write(repo.join("c"), "three\n").unwrap();
        git(&["add", "c"]);
        git(&["commit", "-q", "-m", "third"]);
        let tip = head();
        assert_ne!(base, tip, "the lane is two commits: {base} {tip}");
        let landing = home.join(desk::DIR);
        std::fs::create_dir_all(&landing).unwrap();
        let unread = |repo: &Path| serde_json::json!({"repo": repo, "main": "main", "since_ms": 0, "first": [], "last": [],
            "families": [], "wide": 1, "hold_ms": 0, "due_ms": 0, "at_once": 1, "fill_ms": 0});
        std::fs::write(landing.join("toy.json"), serde_json::json!({"project": {"name": "toy", "url": "/nowhere", "trunk": "main", "secrets": []}, "unread": unread(&repo)}).to_string()).unwrap();

        // The command as it stands, run as it stands: it prints the files of BOTH commits, not the tip alone.
        let said = look_of(&home, "toy", &base, &tip, &tip);
        let argv: Vec<&str> = said.split_whitespace().collect();
        let named = repo.display().to_string();
        let after = format!("{base}..{tip}");
        let at_cmd = argv.iter().position(|w| *w == "-C").expect("the ask names a repository with -C: {said}");
        assert_eq!(argv[..at_cmd], ["look:", "git"], "{said}");
        assert_eq!(argv[at_cmd + 1], named.as_str(), "{said}");
        assert!(argv[at_cmd + 2..].contains(&after.as_str()), "{said}");
        let ran = Command::new("git").arg("-C").args(&argv[at_cmd + 1..at_cmd + 4]).output().unwrap();
        assert!(ran.status.success(), "{}", String::from_utf8_lossy(&ran.stderr));
        let diff = String::from_utf8_lossy(&ran.stdout);
        assert!(diff.contains("+++") && diff.contains("b") && diff.contains("c") && !diff.contains("/a"), "the whole change, not the tip: {diff}");
        assert!(said.contains(&format!("{after} (2 commits, 2 files changed, 2 insertions(+))")), "{said}");
        assert!(said.ends_with(&format!("; then say: fleet land read {tip} WORDS")), "{said}");

        // Post-land non-fast-forward merge where main moved ahead after the lane branched:
        // diff must compare parent..merge (not parent..lane_tip, which reverses main's commits),
        // while `fleet land read` must still name lane_tip (never the merge commit).
        git(&["checkout", "-q", "-b", "lane-branch", tip.as_str()]);
        git(&["checkout", "-q", "main"]);
        git(&["reset", "-q", "--hard", base.as_str()]);
        std::fs::write(repo.join("main_only"), "from main\n").unwrap();
        git(&["add", "main_only"]);
        git(&["commit", "-q", "-m", "main moved ahead"]);
        let main_parent = head();
        git(&["merge", "-q", "--no-ff", "-m", "merge lane-branch", "lane-branch"]);
        let merge_commit = head();
        let merged = look_of(&home, "toy", &main_parent, &merge_commit, &tip);
        assert!(merged.contains(&format!("diff {main_parent}..{merge_commit} (2 commits, 2 files changed, 2 insertions(+))")),
            "post-land look must diff parent..merge without reversing main_only: {merged}");
        assert!(merged.ends_with(&format!("; then say: fleet land read {tip} WORDS")),
            "post-land look must stamp the lane tip, never the merge commit: {merged}");
        assert!(!merged.ends_with(&format!("fleet land read {merge_commit} WORDS")), "{merged}");

        let stale = root.join("mains").join("stale.git");
        std::fs::create_dir_all(&stale).unwrap();
        let stale_git = |args: &[&str]| git_at(&stale, args);
        stale_git(&["init", "-q", "-b", "main"]);
        stale_git(&["commit", "-q", "--allow-empty", "-m", "an older checkout"]);
        let store = home.join(desk::DIR).join("toy");
        std::fs::create_dir_all(&store).unwrap();
        let bring = |args: &[&str]| git_at(&store, args);
        bring(&["init", "-q", "--bare"]);
        bring(&["fetch", "-q", repo.to_str().unwrap(), "+refs/heads/*:refs/heads/*"]);
        // The landing file names the working copy that has not fetched, as one of seconds ago does.
        std::fs::write(landing.join("toy.json"), serde_json::json!({"project": {"name": "toy", "url": "/nowhere", "trunk": "main", "secrets": []}, "unread": unread(&stale)}).to_string()).unwrap();
        let only_store = look_of(&home, "toy", &main_parent, &merge_commit, &tip);
        assert!(only_store.contains(&format!("-C {} diff {main_parent}..{merge_commit}", store.display())),
            "the ask must name the store's folder when the working copy holds neither commit: {only_store}");
        assert!(only_store.ends_with(&format!("; then say: fleet land read {tip} WORDS")), "{only_store}");
        // Neither holds it: the words of today, and they name the folder that was asked.
        let absent = same_oid("d");
        let nowhere = look_of(&home, "toy", &main_parent, &absent, &absent);
        assert!(nowhere == format!("look: not measured ({} holds no {absent}); then say: fleet land read {absent} WORDS",
            stale.display()), "{nowhere}");
        // No repository named and no store either: the same words of today, and the ask still goes out.
        let no_home = root.join("no-home");
        let unnamed = look_of(&no_home, "toy", &base, &tip, &tip);
        assert!(unnamed == format!("look: not measured (no repository named); then say: fleet land read {tip} WORDS"), "{unnamed}");
    }

    /// danger: lost-data: `assistant.command` words are argv elements — the catalog's `words` type takes any
    /// non-empty string and `effective_command` only trims — but the ask renders them `join(" ")`ed into a shell
    /// line, where `pa_hint.rs` gates the same render on a shell-safe charset. A configured word with shell
    /// metacharacters lands live in every flagged-read ask; a program path with a space names a command that is
    /// not there. Each word must go in shell-quoted (`fleetd_infra::shell::quote`), which leaves every ordinary
    /// word byte for byte as it is.
    #[test]
    fn the_who_else_uses_clause_carries_each_word_as_one_shell_word() {
        let root = scratch("look-of-users-quote");
        let home = root.join("home");
        let repo = root.join("mains").join("toy.git");
        std::fs::create_dir_all(&repo).unwrap();
        let git = |args: &[&str]| git_at(&repo, args);
        git(&["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("a"), "one\n").unwrap();
        git(&["add", "a"]);
        git(&["commit", "-q", "-m", "first"]);
        let base = Oid::try_from(git(&["rev-parse", "HEAD"])).unwrap();
        std::fs::write(repo.join("b"), "two\n").unwrap();
        git(&["add", "b"]);
        git(&["commit", "-q", "-m", "second"]);
        let tip = Oid::try_from(git(&["rev-parse", "HEAD"])).unwrap();
        let landing = home.join(desk::DIR);
        std::fs::create_dir_all(&landing).unwrap();
        let unread = serde_json::json!({"repo": repo, "main": "main", "since_ms": 0, "first": [], "last": [],
            "families": [], "wide": 1, "hold_ms": 0, "due_ms": 0, "at_once": 1, "fill_ms": 0});
        std::fs::write(landing.join("toy.json"), serde_json::json!({"project": {"name": "toy", "url": "/nowhere", "trunk": "main", "secrets": []}, "unread": unread}).to_string()).unwrap();

        // A program whose path has a space, installed where the configured word names it: the word itself
        // carries the '/', so the look-up checks the file, and PATH need hold nothing.
        let spaced = root.join("my tools");
        std::fs::create_dir_all(&spaced).unwrap();
        let prog = spaced.join("astool");
        std::fs::write(&prog, "#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&prog, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let none = std::ffi::OsString::new();
        let tool = prog.display().to_string();
        let said = look_of_in(&home, "toy", &base, &tip, &tip, Some(none.as_os_str()), &[tool.clone(), "pa".to_owned()]);
        let clause = said.split("who else uses what it changes: ").nth(1)
            .and_then(|rest| rest.split("; then say:").next())
            .expect("the clause is there where the program resolves").to_owned();
        // The clause, run as the shell a reader would run it, must reach the program: an unquoted path with a
        // space splits and the command is not there.
        let ran = std::process::Command::new("sh").arg("-c").arg(&clause).output().unwrap();
        assert!(ran.status.success(), "the clause must run the configured call: {clause} -> {}", String::from_utf8_lossy(&ran.stderr));

        // A word that begins with `~/` is found under the user's home: the ask names what was found, since a quoted
        // `~` stays a `~` to the shell.
        let said = look_of_in(&home, "toy", &base, &tip, &tip, Some(none.as_os_str()), &["~/my tools/astool".to_owned(), "pa".to_owned()]);
        let clause = said.split("who else uses what it changes: ").nth(1)
            .and_then(|rest| rest.split("; then say:").next()).unwrap().to_owned();
        let ran = std::process::Command::new("sh").arg("-c").arg(&clause).output().unwrap();
        assert!(ran.status.success(), "a program under the home must run as the ask names it: {clause} -> {}", String::from_utf8_lossy(&ran.stderr));

        // A word carrying shell syntax is one word to the shell, never a second command.
        let marker = root.join("marker");
        let hostile = vec![tool, format!("pa; touch {}", marker.display())];
        let said = look_of_in(&home, "toy", &base, &tip, &tip, Some(none.as_os_str()), &hostile);
        let clause = said.split("who else uses what it changes: ").nth(1)
            .and_then(|rest| rest.split("; then say:").next()).unwrap().to_owned();
        let _ = std::process::Command::new("sh").arg("-c").arg(&clause).output().unwrap();
        assert!(!marker.exists(), "a configured word must never become a second command in the ask: {clause}");
    }

    /// danger: refusal: the words of a reading are words, never another order of this shell
    #[test]
    fn read_with_a_flag_as_its_words_is_usage_and_not_a_yes() {
        let words = ["read", "shop", "0".repeat(40).as_str(), "--no", "it loses a row"].map(str::to_owned);
        assert_eq!(cli(&words), 2, "a flag among the words is usage, not a reading of {words:?}");
        let mut later = words;
        later.swap(3, 4);
        assert_eq!(cli(&later), 2, "a flag after words is not a yes either");
    }

    /// danger: refusal: a default stands in place of a number that a project's own file says
    #[test]
    fn a_file_that_says_every_number_gives_the_settings_it_says() {
        // Every number that has a default, each one unlike it.
        fn unlike(value: &mut serde_json::Value, n: &mut u64) {
            match value {
                serde_json::Value::Object(o) => o.values_mut().for_each(|v| unlike(v, n)),
                v => {
                    *n += 1;
                    *v = (*n).into();
                }
            }
        }
        let home = Path::new("/nobody");
        let mut doc = numbers(0);
        unlike(&mut doc, &mut 0);
        doc["project"] = serde_json::json!({"name": "shop", "url": "/shop.git", "trunk": "main", "secrets": [], "types": ["t"], "test": ["x"], "parts": [], "door_core_ms": 1, "chosen_core_ms": 1});
        doc["log"] = serde_json::json!(desk::log_of(home, "shop"));
        doc["fab"] = "/fab".into();
        let as_written: Kept = serde_json::from_value(doc.clone()).unwrap();
        let mut got = kept_from(home, home, "shop", Path::new("/shop.json"), Some(doc.to_string().as_bytes()), Err("unread")).unwrap();
        got.said = String::new();
        assert_eq!(format!("{got:?}"), format!("{as_written:?}"));
        // A file that leaves apart_ms out runs with the same half minute as no file at all.
        let mut missing = doc.clone();
        missing["engine"]["out"].as_object_mut().unwrap().remove("apart_ms");
        let got = kept_from(home, home, "shop", Path::new("/shop.json"), Some(missing.to_string().as_bytes()), Err("unread")).unwrap();
        assert_eq!(got.engine.out.apart_ms, 30_000);
    }

    #[test]
    fn the_read_after_book_takes_a_familys_word_from_the_seat_record() {
        let home = scratch("family");
        let seats = home.join("_global/fleetd-front/seats");
        std::fs::create_dir_all(&seats).unwrap();
        for (seat, record) in [
            ("agy-x", serde_json::json!({"family": "gemini-agy", "model": "claude-opus-5-6"})),
            ("agy-y", serde_json::json!({"family": "gemini-agy", "model": "gemini-4"})),
            ("qwen-z", serde_json::json!({"family": "qwen4", "model": "qwen4-35b"})),
            ("new-one", serde_json::json!({"family": "deepseek", "model": "deepseek-v4"})),
        ] {
            std::fs::write(seats.join(format!("{seat}.json")), record.to_string()).unwrap();
        }
        let list = |words: serde_json::Value| -> unread::Settings {
            serde_json::from_value(serde_json::json!({"repo": home.as_path(), "main": "m", "since_ms": 0, "first": [], "last": [], "families": words, "wide": 9, "hold_ms": 1, "due_ms": 1, "at_once": 1, "fill_ms": 1})).unwrap()
        };
        let mut s = list(serde_json::json!([["agy", "gemini"], ["qwen", "qwen"]]));
        records_in_front(&mut s, &home);
        // The model of the record decides where it is a Claude, the record's word where the list has none, else the list.
        let got = ["agy-x", "agy-y", "qwen-z", "new-one", "nobody"].map(|seat| s.family(seat).map(str::to_owned));
        assert_eq!(got, [Some("claude".into()), Some("gemini".into()), Some("qwen".into()), Some("deepseek".into()), None]);
    }

    /// danger: reached-people: a take-out or stays row emits synthetic comparison SHAs that exist in nobody's checkout
    #[test]
    fn format_jobs_groups_by_verdict_names_only_jobs_and_never_emits_comparison_shas() {
        let test = TestId::try_from(["shop", "suite", "one"].map(String::from)).unwrap();
        let other = TestId::try_from(["shop", "suite", "other"].map(String::from)).unwrap();
        let oid = |hex: &str| Oid::try_from(format!("{hex:0<40}")).unwrap();
        let red_sha = oid("1402754354abcdef");
        let green_sha = oid("9a39775766abcdef");
        let tree_sha = oid("deadbeef12345678");
        let parent_sha = oid("cafebabe87654321");
        let proof = |t: &TestId, commit: &Oid, answer: Answer, job: &str, runner: &str| {
            Event::Answered(Proof {
                check: Check::Test(t.clone()),
                place: fleetd_land::kinds::Place { commit: commit.clone(), tree: tree_sha.clone(), parent: parent_sha.clone() },
                answer,
                inputs: None,
                runner: runner.into(),
                job: job.into(),
                started_ms: 0,
                ended_ms: 0,
                core_ms: 1,
            tests_ms: 0 })
        };
        let rows = vec![
            Entry::new(1, 1, proof(&test, &red_sha, Answer::Failed, "job_A", "box-a")),
            Entry::new(2, 2, proof(&test, &red_sha, Answer::Failed, "job_B", "box-b")),
            Entry::new(3, 3, proof(&test, &green_sha, Answer::Passed, "job_C", "box-c")),
            Entry::new(4, 4, Event::PassedBatch(fleetd_land::log::PassedBatch {
                place: fleetd_land::kinds::Place { commit: green_sha.clone(), tree: tree_sha.clone(), parent: parent_sha.clone() },
                runner: "box-d".into(),
                job: "job_D".into(),
                started_ms: 0,
                ended_ms: 0,
                core_ms: 1,
                tests: vec![fleetd_land::log::PassedTest { test: test.clone(), inputs: None, core_ms: None }],
            })),
            // Duplicate of seq 4 must not double-count, unrelated test and seq > upto must be ignored.
            Entry::new(5, 5, proof(&test, &green_sha, Answer::Passed, "job_D", "box-d")),
            Entry::new(6, 6, proof(&other, &red_sha, Answer::Failed, "job_X", "box-x")),
            Entry::new(7, 7, proof(&test, &red_sha, Answer::Failed, "job_LATE", "box-z")),
        ];

        let line = format_jobs(&rows, &test, 6, "red with it", "green without it");
        assert_eq!(line, "red with it in job_A on box-a and job_B on box-b; green without it in job_C on box-c and job_D on box-d");
        for forbidden in ["14027543", "9a397757", "deadbeef", "cafebabe", "job_X", "job_LATE"] {
            assert!(!line.contains(forbidden), "must not contain {forbidden}: {line}");
        }

        // Shaky caller has no guilty change: says "red in ...", never "red with it".
        let shaky = format_jobs(&rows, &test, 3, "red", "green when asked again");
        assert_eq!(shaky, "red in job_A on box-a and job_B on box-b; green when asked again in job_C on box-c");
        assert!(!shaky.contains("red with it"), "{shaky}");

        // Three runs in one verdict use comma + " and "; empty runner omits " on ".
        let three = vec![
            Entry::new(1, 1, proof(&test, &red_sha, Answer::Failed, "job_1", "box-a")),
            Entry::new(2, 2, proof(&test, &red_sha, Answer::Failed, "job_2", "box-b")),
            Entry::new(3, 3, proof(&test, &red_sha, Answer::Failed, "job_3", "")),
        ];
        assert_eq!(format_jobs(&three, &test, 3, "red with it", "green without it"), "red with it in job_1 on box-a, job_2 on box-b and job_3");

        // Empty log yields empty string (caller falls back cleanly without dangling punctuation).
        assert_eq!(format_jobs(&[], &test, 10, "red with it", "green without it"), "");
    }

    /// danger: refusal: the start's own words said "owner veto + first-rank read (door stays read_first)" and every number on one line
    #[test]
    fn the_start_says_what_is_flagged_in_plain_words_and_one_line_a_part() {
        let project = |dangers: serde_json::Value, mode: &str| {
            toy_project(serde_json::json!({"dangers": dangers, "dangers_mode": mode}))
        };
        let flagged = project(serde_json::json!({"one_way_migration": ["db/**"], "guard": ["guard.py", "hooks/**"]}), "flag");
        assert_eq!(read_first_line(&flagged), "changes under one_way_migration (1 path), guard (2 paths) land flagged unread: another family's reader is asked first, and the owner can veto; changes to the landing door itself always wait for a read");
        let held = project(serde_json::json!({"guard": ["guard.py"]}), "read_first");
        assert_eq!(read_first_line(&held), "changes under guard (1 path) wait for another family to read them first");
        let none = project(serde_json::json!({}), "flag");
        assert_eq!(read_first_line(&none), "!!!! has NO danger rules: every change enters unread");
        let said = r#"{"door":{"check_ms":1},"engine":{"look_ms":2,"out":{"apart_ms":3}},"log":"/x.jsonl"}"#;
        assert_eq!(runs_with(said), [
            "runs with: door check_ms=1",
            "runs with: engine look_ms=2",
            "runs with: engine.out {\"apart_ms\":3}",
            "runs with: log /x.jsonl",
        ]);
        assert_eq!(runs_with("not json"), ["runs with: not json"]);
    }
    use std::sync::Barrier;
    use std::thread::ThreadId;

    #[test]
    fn order_pool_reuses_warm_threads_across_sequential_burst() {
        let seen = Mutex::new(HashSet::<ThreadId>::new());
        let done = AtomicUsize::new(0);
        let pool = OrderPool::new(MAX_ORDER_WORKERS, |tx: Sender<()>| {
            seen.lock().unwrap().insert(std::thread::current().id());
            done.fetch_add(1, Ordering::SeqCst);
            let _ = tx.send(());
        });
        let (tx, rx) = channel();

        std::thread::scope(|s| {
            let pool = &pool;
            for _ in 0..50usize {
                pool.submit(s, tx.clone());
                rx.recv().expect("sequential job completed");
                // An order that comes before its worker has gone back to wait starts one more thread, and may.
                let mut state = pool.state.lock().unwrap();
                while state.idle < state.workers {
                    state = pool.idle_cvar.wait(state).unwrap();
                }
            }
            pool.close();
        });

        assert_eq!(done.load(Ordering::SeqCst), 50);
        let distinct = seen.lock().unwrap().len();
        assert!(distinct <= 4, "expected warm thread reuse across 50 sequential orders, got {distinct} distinct threads");
    }

    #[test]
    fn order_pool_runs_concurrent_blocking_jobs_without_deadlock() {
        // Phase 1: warm up 1 idle worker, wait deterministically until it enters wait() (idle == 1),
        // then immediately submit 8 jobs synchronizing on a Barrier(8).
        // Proves concurrent bursts spawn additional workers even when an idle worker has not yet woken.
        enum Phase1 {
            Warm(Sender<()>),
            Wait(Arc<Barrier>),
        }
        let passed = AtomicUsize::new(0);
        let pool = OrderPool::new(8, |job: Phase1| match job {
            Phase1::Warm(tx) => {
                let _ = tx.send(());
            }
            Phase1::Wait(barrier) => {
                barrier.wait();
                passed.fetch_add(1, Ordering::SeqCst);
            }
        });
        let (warm_tx, warm_rx) = channel();
        let barrier = Arc::new(Barrier::new(8));

        std::thread::scope(|s| {
            let pool = &pool;
            pool.submit(s, Phase1::Warm(warm_tx));
            warm_rx.recv().expect("warmup completed");
            {
                let mut state = pool.state.lock().unwrap();
                while state.idle < 1 {
                    state = pool.idle_cvar.wait(state).unwrap();
                }
            }

            for _ in 0..8 {
                pool.submit(s, Phase1::Wait(Arc::clone(&barrier)));
            }
            pool.close();
        });
        assert_eq!(passed.load(Ordering::SeqCst), 8);

        // Phase 2: cap enforcement — 16 jobs on a pool of max_workers = 4 reach peak == 4 and never exceed 4 threads.
        let active = AtomicUsize::new(0);
        let peak = AtomicUsize::new(0);
        let total = AtomicUsize::new(0);
        let seen = Mutex::new(HashSet::<ThreadId>::new());
        let entered = Arc::new(Barrier::new(5));
        let release = Arc::new(Barrier::new(5));
        let capped = OrderPool::new(4, |hold: bool| {
            seen.lock().unwrap().insert(std::thread::current().id());
            let cur = active.fetch_add(1, Ordering::SeqCst) + 1;
            peak.fetch_max(cur, Ordering::SeqCst);
            if hold {
                entered.wait();
                release.wait();
            }
            active.fetch_sub(1, Ordering::SeqCst);
            total.fetch_add(1, Ordering::SeqCst);
        });
        std::thread::scope(|s| {
            let capped = &capped;
            for _ in 0..4 {
                capped.submit(s, true);
            }
            entered.wait();
            for _ in 0..12 {
                capped.submit(s, false);
            }
            capped.close();
            release.wait();
        });
        assert_eq!(total.load(Ordering::SeqCst), 16);
        assert_eq!(peak.load(Ordering::SeqCst), 4);
        assert_eq!(seen.lock().unwrap().len(), 4);
    }

    #[test]
    fn order_pool_drains_queued_work_and_exits_cleanly_on_close() {
        let started = Arc::new(Barrier::new(3));
        let release = Arc::new(Barrier::new(3));
        let done = AtomicUsize::new(0);
        let pool = OrderPool::new(2, |block: bool| {
            if block {
                started.wait();
                release.wait();
            }
            done.fetch_add(1, Ordering::SeqCst);
        });

        std::thread::scope(|s| {
            let pool = &pool;
            for _ in 0..2 {
                pool.submit(s, true);
            }
            // Wait until both workers are busy so the next 10 jobs sit in the queue.
            started.wait();
            for _ in 0..10 {
                pool.submit(s, false);
            }
            // Close while 2 jobs are running and 10 are queued, then release the blockers.
            pool.close();
            release.wait();
        });

        assert_eq!(done.load(Ordering::SeqCst), 12);
    }

    #[test]
    fn order_pool_serves_undo_behind_more_than_64_waiting_enters() {
        const WAITING_ENTERS: usize = 72;
        let all_waiting = Arc::new(Barrier::new(WAITING_ENTERS + 1));
        let release_enters = Arc::new(Barrier::new(WAITING_ENTERS + 1));
        let (undo_tx, undo_rx) = channel();
        enum Kind {
            Enter,
            Undo,
        }
        let pool = OrderPool::new(MAX_ORDER_WORKERS, |kind: Kind| match kind {
            Kind::Enter => {
                all_waiting.wait();
                release_enters.wait();
            }
            Kind::Undo => {
                let _ = undo_tx.send(());
            }
        });

        std::thread::scope(|s| {
            let pool = &pool;
            for _ in 0..WAITING_ENTERS {
                pool.submit(s, Kind::Enter);
            }
            all_waiting.wait();
            // All 72 enters (> 64) are blocked; an undo must still get a worker immediately.
            pool.submit(s, Kind::Undo);
            undo_rx.recv().expect("undo must get a worker behind > 64 waiting enters");
            pool.close();
            release_enters.wait();
        });
    }

    #[test]
    fn an_answer_of_an_engine_older_than_a_word_says_so_and_never_asks_the_same_again() {
        let said = |line: &str| Said { done: false, lines: vec![format!("not done: a signed order does not read: {line}. Next: ask the same again")] };
        for (line, want) in [
            (
                "unknown variant `hand`, expected one of `enter`, `request`, `undo` at line 1 column 9",
                "the running engine is older than the word hand; it comes with the engine's next program. No claim was made. Coordinate with the author and wait for the engine upgrade to claim the cure.",
            ),
            ("unknown variant 'reread', expected one of `enter`, `read`", "the running engine is older than the word reread; it comes with the engine's next program"),
            ("missing field `ask` at line 1 column 13", "not done: a signed order does not read: missing field `ask` at line 1 column 13. Next: ask the same again"),
        ] {
            let got = older_engine(said(line));
            assert!(!got.done);
            assert_eq!(got.lines, [want], "{line}");
            if want.starts_with("the running engine") {
                assert!(!got.lines.join(" ").contains("ask the same again"), "{line} must not say to ask the same again, got {:?}", got.lines);
            }
        }
        // Even an exact diagnostic can be quoted in a successful answer or an unrelated failure.
        let diagnostic = said("unknown variant `hand`, expected one of `enter`, `read`").lines.remove(0);
        for (done, line) in [
            (true, diagnostic.clone()),
            (false, format!("not done: the test quoted {diagnostic}")),
            (false, "not done: a signed order does not read: unknown variant `hand`, expected one of `open`, `closed`".into()),
            (false, "not done: a signed order does not read: invalid value: unknown variant `hand`".into()),
        ] {
            let got = older_engine(Said { done, lines: vec![line.clone()] });
            assert_eq!(got.done, done);
            assert_eq!(got.lines, [line]);
        }
    }

    /// danger: reached-people: first_rank_unread read unread.jsonl twice (kept + counted_whole_ms), splitting a stale
    /// count from a post-append freshness stamp and scanning the record twice for nothing.
    #[test]
    fn first_rank_unread_reads_unread_record_once_for_count_and_freshness() {
        use std::io::Write as _;
        let root = scratch("first-rank-single-read");
        let home = root.join("home");
        let landing = home.join(desk::DIR);
        std::fs::create_dir_all(&landing).unwrap();
        let unread_cfg = serde_json::json!({
            "repo": root.join("repo"), "main": "main", "since_ms": 0, "first": [{"core": ["src/**"]}], "last": [],
            "families": [["ann", "a"], ["bob", "b"]], "wide": 1, "hold_ms": 0, "due_ms": 0, "at_once": 1, "fill_ms": 0
        });
        std::fs::write(landing.join("toy.json"), serde_json::json!({"project": {"name": "toy", "url": "/nowhere", "trunk": "main", "secrets": []}, "unread": unread_cfg}).to_string()).unwrap();
        let record = unread_book::of(&desk::log_of(&home, "toy"));
        let now = Wall.now_ms();
        {
            let mut f = std::fs::File::create(&record).unwrap();
            let pad = "p".repeat(1024);
            for i in 1..=260u64 {
                let row = unread::Row::Commit(unread::Commit {
                    id: Oid::try_from(format!("{i:040x}")).unwrap(),
                    parents: if i == 1 { vec![] } else { vec![Oid::try_from(format!("{:040x}", i - 1)).unwrap()] },
                    came_ms: now.saturating_sub(60_000) + i,
                    seat: "ann".into(),
                    subject: format!("commit {i} {pad}").into(),
                    written: 1_700_000_000 + i,
                    files: vec![("src/lib.rs".into(), 5)],
                    reverts: None,
                    names: vec![],
                });
                writeln!(f, "{}", serde_json::to_string(&row).unwrap()).unwrap();
            }
            let counted = unread::Row::Counted {
                at_ms: now.saturating_sub(120_000),
                unread: 260,
                first: 260,
                oldest_ms: Some(now.saturating_sub(60_000)),
                oldest_first_ms: Some(now.saturating_sub(60_000)),
                read_bare: None,
                sample: None,
            };
            writeln!(f, "{}", serde_json::to_string(&counted).unwrap()).unwrap();
        }
        let file_len = std::fs::metadata(&record).unwrap().len();
        assert!(file_len > 250_000, "fixture should exceed 250 KiB, got {file_len}");

        #[cfg(target_os = "linux")]
        let rchar_now = || -> u64 {
            std::fs::read_to_string("/proc/thread-self/io")
                .expect("read /proc/thread-self/io")
                .lines()
                .find_map(|l| l.strip_prefix("rchar:")?.trim().parse::<u64>().ok())
                .expect("rchar")
        };

        #[cfg(target_os = "linux")]
        let before = rchar_now();
        let (n, whole) = first_rank_unread(&home, "toy").unwrap().expect("configured project");
        #[cfg(target_os = "linux")]
        let delta = rchar_now().saturating_sub(before);

        assert_eq!(n, 260);
        assert!(whole.contains("main read whole 2 min ago"), "{whole}");
        #[cfg(target_os = "linux")]
        assert!(
            delta < file_len + 64 * 1024,
            "first_rank_unread must read unread.jsonl once (<= {} B), read {delta} B",
            file_len + 64 * 1024
        );
    }
}

#[cfg(all(test, target_os = "linux"))]
mod untaken_stale_tests {
    use super::*;
    use super::test_bed::*;
    use std::time::SystemTime;

    #[test]
    fn untaken_reaps_stale_said_files_without_rereading_them_on_every_tick() {
        let root = scratch("untaken-stale");
        let orders = orders_of(&root, "toy");
        std::fs::create_dir_all(&orders).unwrap();
        let pad = "x".repeat(2048);
        let stale_time = SystemTime::now() - NEWS - Duration::from_secs(600);
        for i in 0..200 {
            let p = orders.join(format!("stale-{i:04}.said"));
            let body = serde_json::json!({"done": true, "lines": [pad]}).to_string();
            let f = std::fs::File::create(&p).unwrap();
            std::io::Write::write_all(&mut &f, body.as_bytes()).unwrap();
            f.set_modified(stale_time).unwrap();
        }
        // Keep one fresh addressed .said file (waiting out UNTAKEN) untouched.
        let fresh = orders.join("fresh-1.said");
        std::fs::write(
            &fresh,
            serde_json::json!({"done": true, "lines": ["ok"], "to": {"seat": "s", "about": "a"}}).to_string(),
        )
        .unwrap();

        let _ = untaken(&root);
        let r0 = fleetd_infra::proc::thread_read_bytes().expect("thread rchar");
        for _ in 0..10 {
            let _ = untaken(&root);
        }
        let warm_rchar = fleetd_infra::proc::thread_read_bytes().expect("thread rchar").saturating_sub(r0);
        assert!(
            warm_rchar < 64 * 1024,
            "10 ticks of untaken() over 200 stale .said files read {warm_rchar} B (expected < 64 KiB)"
        );
        assert!(fresh.exists(), "fresh .said file must not be removed prematurely");
    }

    #[test]
    fn waited_lock_probe_does_not_read_large_land_log() {
        let root = scratch("waited-probe");
        let log_path = desk::log_of(&root, "toy");
        std::fs::create_dir_all(log_path.parent().unwrap()).unwrap();
        // Seed a ~3 MiB valid landing log so Rows::open() has to read megabytes if called as a lock probe.
        {
            let rows = Rows::open(&log_path).unwrap();
            let pad = "p".repeat(1024);
            let mut batch = Vec::with_capacity(2048);
            for i in 0..2048 {
                batch.push(Event::Beat { tally: None, part: "behind".into(), round: i, did: format!("tick-{i}-{pad}"), ended: None });
            }
            rows.append_all(1_700_000_000_000, batch).unwrap();
        }
        assert!(std::fs::metadata(&log_path).unwrap().len() > 2 * 1024 * 1024);
        // A process that wrote just now would be one that is being started again.
        let long_ago = std::time::SystemTime::now() - 2 * STARTED_AGAIN;
        std::fs::File::options().append(true).open(&log_path).unwrap().set_modified(long_ago).unwrap();

        let paper = Paper::Hand(Asks::Read {
            project: "toy".into(),
            tip: "a".repeat(40),
            by: "seat-a".into(),
            said: None,
            why: None,
        });

        // Case 1: no standing process holds the log lock -> waited() reports idle ("no process stands")
        // without reading or parsing the multi-MB landing log.
        let r0 = fleetd_infra::proc::thread_read_bytes().expect("thread rchar");
        let err = waited(&root, "toy", &paper, Duration::from_millis(10)).unwrap_err();
        let unheld_rchar = fleetd_infra::proc::thread_read_bytes().expect("thread rchar").saturating_sub(r0);
        assert!(
            err.0.contains("no process stands for toy"),
            "unheld log must still report idle process: {}",
            err.0
        );
        assert!(
            unheld_rchar < 64 * 1024,
            "waited() lock probe over >2 MiB unheld log read {unheld_rchar} B (expected < 64 KiB)"
        );

        // Case 2: a standing process holds the log lock -> waited() treats it as running (returns Ok(None))
        // and still reads < 64 KiB.
        let _held = Rows::open(&log_path).unwrap();
        let r1 = fleetd_infra::proc::thread_read_bytes().expect("thread rchar");
        let res = waited(&root, "toy", &paper, Duration::from_millis(10)).unwrap();
        let held_rchar = fleetd_infra::proc::thread_read_bytes().expect("thread rchar").saturating_sub(r1);
        assert!(res.is_none(), "held log must return Ok(None) on timeout");
        assert!(
            held_rchar < 64 * 1024,
            "waited() lock probe over held log read {held_rchar} B (expected < 64 KiB)"
        );

        drop(_held);
    }

    #[test]
    fn a_wait_ends_when_no_process_has_stood_for_a_while() {
        let root = scratch("waited-gone");
        std::fs::create_dir_all(desk::log_of(&root, "toy").parent().unwrap()).unwrap();
        let paper = Paper::Hand(Asks::Read { project: "toy".into(), tip: "a".repeat(40), by: "seat-a".into(), said: None, why: None });
        // It comes back with these words and not with the "no process stands" of a wait that ran to its end.
        let err = waited_while(&root, "toy", &paper, Duration::from_secs(60), Duration::from_millis(500)).unwrap_err();
        assert!(err.0.starts_with(words::NOT_YET) && err.0.contains("no process has stood for toy"), "{}", err.0);
    }

    /// danger: reached-people: flagged-read asks must honour land.read.pairs and rotate across eligible readers instead of flooding one seat
    #[test]
    fn pick_flagged_reader_uses_pairs_and_round_robins() {
        let seats = vec![
            ("ann".into(), "claude".into()),
            ("codex-a".into(), "codex".into()),
            ("codex-b".into(), "codex".into()),
            ("gem-a".into(), "gemini".into()),
        ];
        let pairs = vec!["claude=codex".to_owned()];
        let home = std::env::temp_dir(); // no memo of any seat is there: the pair rule as today
        let seat_role = |_: &str| None;
        let pick = Picker::new(&home, &[], &seat_role);
        // Prefers codex over gemini for claude author, and alternates codex-a / codex-b by turn.
        let at = |turn: usize| pick_flagged_reader("ann", "claude", &seats, &pairs, turn, false, &pick);
        assert_eq!(at(0).map(|(s, r)| (s, r.word())), Some(("codex-a".to_owned(), "pair")));
        assert_eq!(at(1).map(|(s, r)| (s, r.word())), Some(("codex-b".to_owned(), "pair")));
        assert_eq!(at(2).map(|(s, r)| (s, r.word())), Some(("codex-a".to_owned(), "pair")));
        // Without a matching pair, rotates across all cross-family readers (codex-a, codex-b, gem-a).
        let bare = |turn: usize| pick_flagged_reader("ann", "claude", &seats, &[], turn, false, &pick);
        assert_eq!(bare(0).map(|(s, _)| s), Some("codex-a".to_owned()));
        assert_eq!(bare(1).map(|(s, _)| s), Some("codex-b".to_owned()));
        assert_eq!(bare(2).map(|(s, _)| s), Some("gem-a".to_owned()));
    }

    #[test]
    fn a_reader_that_ran_out_two_asks_is_asked_last_and_one_word_brings_it_back() {
        let root = scratch("silent-reader");
        let seats: Vec<(String, String)> = ["sil_a", "free_a"].iter().map(|s| ((*s).to_owned(), "gemini".to_owned())).collect();
        // As `alone::seat_record` reads them: the picker is given no seat with no record of its own.
        let seat_role = |seat: &str| Some(serde_json::json!({"seat": seat, "session_pid": 7}));
        let tip = same_oid("a");
        let change = Change { asked_at_ms: 0, ..change("lane/silent", &tip) };
        let place = place(&tip);
        // Two claims of sil_a, each of which ran out, and nothing of its own since.
        let out_twice = |at: u64| vec![
            Entry::new(1, at, Event::Reading { change: tip.clone(), by: "sil_a".into(), family: "gemini".into(), until_ms: at + 60_000 }),
            Entry::new(2, at + 60_000, Event::ReadingOver { change: tip.clone(), by: "sil_a".into() }),
            Entry::new(3, at + 900_000, Event::Reading { change: tip.clone(), by: "sil_a".into(), family: "gemini".into(), until_ms: at + 960_000 }),
            Entry::new(4, at + 960_000, Event::ReadingOver { change: tip.clone(), by: "sil_a".into() }),
        ];
        let quiet = |rows: &[Entry]| Picker::new(&root, &[], &seat_role).with_silent(rows);
        let at = |pick: &Picker<'_>| pick_flagged_reader("ann", "claude", &seats, &[], 0, false, pick).map(|(s, _)| s);
        let ask = quiet(&out_twice(1_000_000));
        assert_eq!(at(&ask).as_deref(), Some("free_a"), "the third ask goes at once to one who can answer");
        assert!(ask.silent.iter().any(|s| s == "sil_a"), "sil_a ran out two asks with no word since");
        // A change read by ANOTHER in time does not count against the one asked: its reading was done, whoever did it.
        let read_by_other = |at: u64| {
            let mut rows = out_twice(1_000_000);
            rows.push(Entry::new(5, at, Event::ReadAfter { change: tip.clone(), commits: vec![tip.clone()], by: "free_a".into(), family: "gemini".into(), fix: None, why: "read it".into() }));
            quiet(&rows)
        };
        assert!(!read_by_other(1_050_000).silent.iter().any(|s| s == "sil_a"), "a change read by another in time is no silence");
        assert!(!read_by_other(1_900_000).silent.iter().any(|s| s == "sil_a"), "and a read after the second ask ran out still answers it");
        // A read of it only AFTER the last ask ran out answers nothing: the seat that never read is asked last all the
        // same. Its own seat is not cleared by a word of its own it said AFTER the asks, as the case below says too.
        let late = read_by_other(2_000_000);
        assert!(late.silent.iter().any(|s| s == "sil_a"), "a read after the ask ran out answers nothing");
        assert_eq!(at(&late).as_deref(), Some("free_a"), "and the ask goes to the one that never answered");
        let main_commit = same_oid("b");
        let landed = vec![
            Entry::new(1, 2_000_000, Event::Reading { change: tip.clone(), by: "sil_a".into(), family: "gemini".into(), until_ms: 2_060_000 }),
            Entry::new(2, 2_060_000, Event::ReadingOver { change: tip.clone(), by: "sil_a".into() }),
            Entry::new(3, 2_800_000, Event::Reading { change: tip.clone(), by: "sil_a".into(), family: "gemini".into(), until_ms: 2_860_000 }),
            Entry::new(4, 2_860_000, Event::ReadingOver { change: tip.clone(), by: "sil_a".into() }),
            Entry::new(5, 2_900_000, Event::Asked(change.clone())),
            Entry::new(6, 2_910_000, Event::Landed(Landed::plain(change.id.clone(), "sil_a".into(), fleetd_land::kinds::Place { commit: main_commit.clone(), tree: tip.clone(), parent: tip.clone() }, 0))),
        ];
        let on_main = quiet(&landed);
        assert!(!on_main.silent.iter().any(|s| s == "sil_a"), "a change that went in answers the claim on the tip it was asked at");
        assert_eq!(at(&on_main).as_deref(), Some("sil_a"), "and the seat whose change went in is asked ahead of the one that never answered");
        // A post-land flagged read ask happens AFTER Asked + Landed (even at the same timestamp as Landed): that earlier
        // Landed event must NOT mark the post-land read ask answered, or a seat ignoring flagged reads is never marked silent.
        let tip2 = same_oid("c");
        let mut change2 = change.clone();
        change2.id = ChangeId("lane/post2".into());
        change2.tip = tip2.clone();
        let post_land = vec![
            Entry::new(1, 2_000_000, Event::Asked(change.clone())),
            Entry::new(2, 2_000_000, Event::Landed(Landed::plain(change.id.clone(), "ann".into(), fleetd_land::kinds::Place { commit: main_commit.clone(), tree: tip.clone(), parent: tip.clone() }, 0))),
            Entry::new(3, 2_000_000, Event::Reading { change: tip.clone(), by: "sil_a".into(), family: "gemini".into(), until_ms: 2_060_000 }),
            Entry::new(4, 2_060_000, Event::ReadingOver { change: tip.clone(), by: "sil_a".into() }),
            Entry::new(5, 2_800_000, Event::Asked(change2.clone())),
            Entry::new(6, 2_800_000, Event::Landed(Landed::plain(change2.id.clone(), "ann".into(), fleetd_land::kinds::Place { commit: same_oid("d"), tree: tip2.clone(), parent: tip2.clone() }, 0))),
            Entry::new(7, 2_800_000, Event::Reading { change: tip2.clone(), by: "sil_a".into(), family: "gemini".into(), until_ms: 2_860_000 }),
            Entry::new(8, 2_860_000, Event::ReadingOver { change: tip2.clone(), by: "sil_a".into() }),
        ];
        let ignored_post = quiet(&post_land);
        assert!(ignored_post.silent.iter().any(|s| s == "sil_a"), "ignoring two post-land flagged reads must mark sil_a silent");
        assert_eq!(at(&ignored_post).as_deref(), Some("free_a"), "and the next ask goes to free_a");
        // One word of its own, however its name says it, brings it back ahead of free_a.
        let no = words::No { tip: tip.clone(), by: "sil_a".into(), family: "gemini".into(), why: "check this".into(), hand: None };
        let words_of_itself = [
            // A word under a helper's name is a word of the seat (desk::seat_of).
            Event::Read { tip: tip.clone(), by: format!("sil_a{}", desk::BY_HAND), family: "gemini".into(), said: None, why: None },
            Event::ReadAfter { change: tip.clone(), commits: vec![tip.clone()], by: "sil_a".into(), family: "gemini".into(), fix: None, why: "read it".into() },
            Event::Reread { area: "app".into(), commit: tip.clone(), by: "sil_a".into() },
            beat("enter", words::say_no(&no)),
            Event::Landed(Landed::plain(change.id.clone(), "sil_a".into(), place.clone(), 0)),
        ];
        for word in words_of_itself {
            // A word SINCE the last ask (which ran out at 1_960_000) brings it back; one before them is no word since.
            let mut rows = out_twice(1_000_000);
            rows.push(Entry::new(5, 2_000_000, word.clone()));
            let back = quiet(&rows);
            assert!(!back.silent.iter().any(|s| s == "sil_a"), "one word of its own since the asks brings it back: {word:?}");
            assert!(!at(&back).as_deref().is_some_and(|s| s == "free_a"), "and it is asked ahead of the one that never answered: {word:?}");
        }
        // One word, THEN two asks run out: the word is before them, so it is no word since and the ask goes elsewhere.
        let mut word_then_two = out_twice(2_000_000);
        word_then_two.push(Entry::new(1, 1_000_000, Event::Read { tip: tip.clone(), by: "sil_a".into(), family: "gemini".into(), said: None, why: None }));
        word_then_two.sort_by_key(|e| e.at_ms);
        let down_again = quiet(&word_then_two);
        assert!(down_again.silent.iter().any(|s| s == "sil_a"), "a word before the asks is no word since them");
        assert_eq!(at(&down_again).as_deref(), Some("free_a"), "the next ask goes to one who can answer");
        // One claim that ran out is not two, and one whose change somebody answered first is no silence.
        assert!(!quiet(&out_twice(1_000_000)[..2]).silent.iter().any(|s| s == "sil_a"), "one ask that ran out is not two");
        let other = Landed::plain(change.id.clone(), "other".into(), place.clone(), 0);
        let mut answered = out_twice(1_000_000);
        answered.push(Entry::new(5, 1_010_000, Event::Landed(other)));
        assert!(!quiet(&answered).silent.iter().any(|s| s == "sil_a"), "a claim somebody else answered is not a silence");
        // Where nobody else is left, the silent one is asked all the same: an ask never waits.
        let alone = [("sil_a".to_owned(), "gemini".to_owned())];
        assert_eq!(pick_flagged_reader("ann", "claude", &alone, &[], 0, false, &ask).map(|(s, _)| s), Some("sil_a".to_owned()));
        // A seat that never claimed anything is not silent, whoever else is.
        assert!(!quiet(&[]).silent.iter().any(|s| s == "free_a"));
    }

    #[test]
    fn a_reader_who_cannot_answer_now_is_passed_over_and_the_author_hears_who_is_asked() {
        let root = scratch("who-reads");
        let rest = root.join("_global/.state/seat-rest");
        std::fs::create_dir_all(&rest).unwrap();
        std::fs::write(rest.join("rest-a.json"), r#"{"seat": "rest-a"}"#).unwrap();
        let seats: Vec<(String, String)> = ["gem-a", "gem-b", "off-a", "rest-a", "unread-a", "wall-a"].iter()
            .map(|s| ((*s).to_owned(), "gemini".to_owned())).collect();
        let seat_role = |_: &str| None;
        let traits = vec!["seat:off-a=reviews:off".to_owned()];
        let mut pick = Picker::new(&root, &traits, &seat_role);
        pick.seat_now = Box::new(|seat, _, _| SeatNow { held: false, answers_only: false, elsewhere: seat == "far-a", mode: match seat {
            "wall-a" => Some("WALLED".to_owned()),
            "unread-a" => None,
            _ => Some("MIDDLE".to_owned()),
        } });
        let at = |turn: usize| pick_flagged_reader("ann", "claude", &seats, &[], turn, false, &pick).map(|(s, _)| s);
        assert_eq!((0..4).filter_map(at).collect::<Vec<_>>(), ["gem-a", "gem-b", "gem-a", "gem-b"], "only the metered who can answer");
        let why = ["off-a reviews off", "rest-a at rest", "wall-a walled"];
        assert_eq!(left_out("ann", "claude", &seats, &[], &pick), why);

        let tip = Oid::try_from("0".repeat(39) + "1").unwrap();
        let change = Change { read_first: true, ..change("lane/x", &tip) };
        let log = Rows::open(&root.join("log.jsonl")).unwrap();
        log.append(1, Event::Asked(change.clone())).unwrap();
        log.append(2, Event::Refused { change: change.id.clone(), author: "ann".into(), why: Refusal::ReadFirst(BTreeSet::new()), legs: vec![] }).unwrap();
        log.append(3, beat("enter", format!("put-back: lane/x ({tip}): 1 file(s) as main held them; files: app/a"))).unwrap();
        let no_fab = root.join("no-fab");
        let no_store = root.join("no-store");
        let ask = |now_ms: u64| ask_first_read(&all(&log), &log, &change, &seats, &[], &pick, Some("lea"), now_ms, &no_fab, &no_store, &root).unwrap();
        // 1798351830 s is 10:10 PM on the Pacific clock.
        let t0 = 1_798_351_830_000;
        let first = ask(t0);
        assert_eq!(first.said, "asked: gem-a, since 10:10 PM PT; if it is silent until 10:25 PM PT, gem-b is asked next");
        let (seat, row) = first.tell.unwrap();
        assert!(seat.as_deref() == Some("gem-a") && row.contains(" — put-back: 1 file(s) as main held them; files: app/a"), "{row}");
        assert!(row.contains("read first: p, "), "the ask must name the project it reads: {row}");
        let want = format!("look: not measured (no repository named); then say: fleet land read {tip} WORDS (a fault found: --no WHY, which holds it; not read: --not-mine WHY)");
        assert!(row.contains(&want), "the ask must begin with the command that shows the whole change and say how to pass it on: {row}");
        let again = ask(t0 + 60_000);
        assert_eq!((again.said.as_str(), again.tell.is_none()), (first.said.as_str(), true), "one ask while it runs");
        assert!(silent_asks(&log, t0 + 60_000, &pick).is_empty());
        assert_eq!(silent_asks(&log, t0 + 900_000, &pick).len(), 1, "its time is up");
        let then: Vec<String> = [900_000, 1_800_000, 2_700_000].iter().map(|after| ask(t0 + after).said).collect();
        assert!(then[0].starts_with("asked: gem-b,") && then[1].starts_with("asked: unread-a,"), "{then:?}");
        assert_eq!(then[2], "nobody could be asked to read it (gem-a asked, silent, gem-b asked, silent, off-a reviews off, rest-a at rest, unread-a asked, silent, wall-a walled); the lead lea is told");
        // One on another computer is not asked before a landing, where the commit may not have left this one; after it, it is.
        let far = [("far-a".to_owned(), "gemini".to_owned())];
        let said = ask_first_read(&all(&log), &log, &change, &far, &[], &pick, Some("lea"), t0 + 3_600_000, &no_fab, &no_store, &root).unwrap().said;
        assert_eq!(said, "nobody could be asked to read it (far-a on another computer, reads after a landing only); the lead lea is told");
        assert_eq!(pick_flagged_reader("ann", "claude", &far, &[], 0, false, &pick).map(|(s, _)| s), Some("far-a".to_owned()));
        let mut left = [("qwen-a", "qwen4"), ("qwen-b", "qwen4"), ("gem-a", "gemini")].map(|(s, f)| (s.to_owned(), f.to_owned())).to_vec();
        let elsewhere = |w: &str| (w == "gem-far").then(|| "gemini".to_owned());
        drop_part_authors(&mut left, "ann\n\nQwen-A\n", elsewhere);
        assert_eq!(left, [("gem-a".to_owned(), "gemini".to_owned())]);
        drop_part_authors(&mut left, "gem-far", elsewhere);
        assert!(left.is_empty(), "a writer who may not read here takes the family out too");
        // A record without a process, ended or never begun, is asked nothing; one on another computer is.
        let records = |seat: &str| Some(if seat == "up-a" { serde_json::json!({"session_pid": 7}) } else { serde_json::json!({"project": "p"}) });
        let mut up = Picker::new(&root, &[], &records);
        up.seat_now = Box::new(|seat, _, _| SeatNow { elsewhere: seat == "far-a", ..SeatNow::default() });
        let known = ["far-a", "never-a", "up-a"].map(|s| (s.to_owned(), "gemini".to_owned()));
        assert_eq!(left_out("ann", "claude", &known, &[], &up), ["never-a not running"]);
        // As the engine reads it, with no reads handed in: by what was last published, and by nothing once that is stale.
        let published = root.join("_global/.state/rulehost/seat-facts.json");
        std::fs::create_dir_all(published.parent().unwrap()).unwrap();
        let publish = |at: u64| std::fs::write(&published, serde_json::json!({"at": at, "max_age_s": 900.0, "seats": {"far-a": {"live": "On another computer"}, "held-a": {"live": "Cut off"}, "free-a": {"live": "Listening"}}}).to_string()).unwrap();
        let both = [("far-a".to_owned(), "gemini".to_owned()), ("held-a".to_owned(), "gemini".to_owned())];
        let three = [both[0].clone(), both[1].clone(), ("free-a".to_owned(), "gemini".to_owned())];
        publish(Wall.now_ms() / 1000);
        let pick = Picker::new(&root, &[], &seat_role);
        let first = |seats: &[(String, String)], pick: &Picker<'_>, ms: u64| ask_first_read(&all(&log), &log, &change, seats, &[], pick, Some("lea"), ms, &no_fab, &no_store, &root).unwrap().said;
        assert_eq!(first(&both, &pick, t0 + 4_500_000), "nobody could be asked to read it (far-a on another computer, reads after a landing only, held-a held); the lead lea is told");
        assert!(first(&three, &pick, t0 + 5_400_000).starts_with("asked: free-a,"));
        publish(Wall.now_ms() / 1000 - 2_000);
        let stale = Picker::new(&root, &[], &seat_role);
        assert_eq!(left_out("ann", "claude", &three, &[], &stale), Vec::<String>::new());

        // danger: reached-people: a guest needs two families. One retracts its no, the second is silent.
        let guest = Rows::open(&root.join("guest.jsonl")).unwrap();
        let guest_pick = Picker::new(&root, &[], &|_: &str| None);
        let c = Change { author_family: readers::UNKNOWN.into(), ..change.clone() };
        guest.append(1, Event::Asked(c.clone())).unwrap();
        guest.append(2, Event::Refused { change: c.id.clone(), author: c.author.clone(), why: Refusal::ReadFirst(BTreeSet::new()), legs: vec![] }).unwrap();
        guest.append(3, Event::Reading { change: tip.clone(), by: "silent".into(), family: "blue".into(), until_ms: 100 }).unwrap();
        let no = words::No { tip: tip.clone(), by: "first".into(), family: "yellow".into(), why: "check this".into(), hand: None };
        let veto = || beat("enter", words::say_no(&no));
        guest.append(4, veto()).unwrap();
        assert!(silent_asks(&guest, 100, &guest_pick).is_empty(), "a standing no still holds it");
        guest.append(5, Event::Read { tip: tip.clone(), by: no.by.clone(), family: no.family.clone(), said: None, why: None }).unwrap();
        assert!(desk::read_since(&all(&guest)).is_empty(), "one family cannot admit the guest");
        assert_eq!(silent_asks(&guest, 100, &guest_pick), [c], "a retracted no must not suppress the replacement reader");
        guest.append(6, veto()).unwrap();
        assert!(silent_asks(&guest, 100, &guest_pick).is_empty(), "the earlier retraction cannot lift a later no");

        let owed = Change { read_first: true, ..super::test_bed::change("lane/r", &Oid::try_from("2".repeat(39) + "3").unwrap()) };
        let refused = || Event::Refused { change: owed.id.clone(), author: "ann".into(), why: Refusal::ReadFirst(BTreeSet::new()), legs: vec![] };
        let tip_b = Oid::try_from("4".repeat(39) + "5").unwrap();
        let again = Change { tip: tip_b.clone(), base: tip_b.clone(), ..owed.clone() };
        let landed = Rows::open(&root.join("landed.jsonl")).unwrap();
        landed.append(t0, Event::Asked(owed.clone())).unwrap();
        landed.append(t0 + 1, refused()).unwrap();
        landed.append(t0 + 2, Event::Asked(again.clone())).unwrap();
        landed.append(t0 + 3, Event::Landed(Landed::plain(again.id.clone(), "ann".into(), place(&tip_b), t0 + 2))).unwrap();
        assert!(silent_asks(&landed, t0 + 60_000, &guest_pick).is_empty(), "a tip that has landed is not owed an ask");
        let open = Rows::open(&root.join("open.jsonl")).unwrap();
        open.append(t0, Event::Asked(again.clone())).unwrap();
        assert!(silent_asks(&open, t0 + 60_000, &guest_pick).is_empty(), "an ask of its own with no refusal owes nothing");
        let waits = Rows::open(&root.join("waits.jsonl")).unwrap();
        waits.append(t0, Event::Asked(owed.clone())).unwrap();
        waits.append(t0 + 1, refused()).unwrap();
        let owed_asks = silent_asks(&waits, t0 + 60_000, &guest_pick);
        assert_eq!(owed_asks.len(), 1, "what still waits is owed an ask: {owed_asks:?}");
        assert_eq!(owed_asks[0].tip, owed.tip);
    }

    #[test]
    fn a_named_reader_is_asked_alone_and_another_is_asked_when_it_cannot_answer() {
        let root = scratch("named-reader");
        let rest = root.join("_global/.state/seat-rest");
        std::fs::create_dir_all(&rest).unwrap();
        std::fs::write(rest.join("rest-a.json"), r#"{"seat": "rest-a"}"#).unwrap();
        let seats: Vec<(String, String)> = ["gem-a", "gem-b", "off-a", "rest-a", "wall-a"].iter()
            .map(|s| ((*s).to_owned(), "gemini".to_owned())).collect();
        let seat_role = |_: &str| None;
        let traits = vec!["seat:off-a=reviews:off".to_owned()];
        let mut pick = Picker::new(&root, &traits, &seat_role);
        pick.seat_now = Box::new(|seat, _, _| SeatNow { held: false, answers_only: false, elsewhere: false, mode: match seat {
            "wall-a" => Some("WALLED".to_owned()),
            _ => Some("MIDDLE".to_owned()),
        } });
        let log = Rows::open(&root.join("log.jsonl")).unwrap();
        let tip = Oid::try_from("2".repeat(39) + "3").unwrap();
        let change = Change { read_first: true, ..change("lane/r", &tip) };
        log.append(1, Event::Asked(change.clone())).unwrap();
        let t0 = 1_798_351_830_000;
        let no_fab = root.join("no-fab");
        let no_store = root.join("no-store");
        let ask_named = |log: &Rows, reader: Option<&str>, now_ms: u64| ask_first_read(&all(&log), log, &Change { reader: reader.map(str::to_owned), ..change.clone() }, &seats, &[], &pick, Some("lea"), now_ms, &no_fab, &no_store, &root).unwrap();
        for (named_seat, why) in [("wall-a", "walled"), ("off-a", "reviews off"), ("rest-a", "at rest")] {
            let one = Rows::open(&root.join(format!("{named_seat}.jsonl"))).unwrap();
            one.append(1, Event::Asked(change.clone())).unwrap();
            let got = ask_named(&one, Some(named_seat), t0);
            assert!(got.said.starts_with(&format!("the reader you named, {named_seat}, is {why}; asked instead: gem-a, since 10:10 PM PT; if it is silent until 10:25 PM PT, gem-b is asked next")), "{}", got.said);
            let (seat, row) = got.tell.unwrap();
            assert_eq!(seat.as_deref(), Some("gem-a"), "the seat asked instead is the one told: {row}");
            assert!(row.contains(&format!("read first: p, lane/r (tip {tip}) by ann waits for your read until")), "{row}");
        }
        let only_wall = vec![seats[4].clone()];
        let wait_log = Rows::open(&root.join("wait.jsonl")).unwrap();
        wait_log.append(1, Event::Asked(change.clone())).unwrap();
        let wait = ask_first_read(&all(&wait_log), &wait_log,
            &Change { reader: Some("wall-a".into()), ..change.clone() }, &only_wall, &[], &pick, Some("lea"), t0, &no_fab, &no_store, &root).unwrap();
        assert_eq!(wait.said, "the reader you named, wall-a, is walled; nobody could be asked to read it (wall-a walled); the lead lea is told");
        assert!(matches!(&wait.tell, Some((None, _))), "the row goes to the lead, not to a seat: {:?}", wait.tell);
        let unknown_log = Rows::open(&root.join("unknown.jsonl")).unwrap();
        unknown_log.append(1, Event::Asked(change.clone())).unwrap();
        let unknown = ask_named(&unknown_log, Some("nobody-a"), t0);
        assert!(unknown.said.contains("no seat named nobody-a may read this change"), "{}", unknown.said);
        assert!(matches!(&unknown.tell, Some((None, _))), "{:?}", unknown.tell);
        // 2. The named one is asked alone: within its wait nobody else is asked, and the row names it.
        let before_claim = all(&log);
        let first = ask_named(&log, Some("gem-a"), t0);
        assert!(first.said.starts_with("asked: gem-a, since 10:10 PM PT; if it is silent until 10:25 PM PT, gem-b is asked next"), "{}", first.said);
        let (seat, row) = first.tell.unwrap();
        assert_eq!(seat.as_deref(), Some("gem-a"), "the named seat is the one told: {row}");
        assert!(row.contains(&format!("read first: p, lane/r (tip {tip}) by ann waits for your read until")), "{row}");
        // The sweep picked from the same pre-claim rows. It must report the winner, not ask a second reader.
        let racing = ask_first_read(&before_claim, &log, &Change { reader: Some("gem-b".into()), ..change.clone() },
            &seats, &[], &pick, Some("lea"), t0, &no_fab, &no_store, &root).unwrap();
        assert!(racing.tell.is_none() && racing.said.starts_with("asked: gem-a,"), "{}", racing.said);
        assert_eq!(log.only(|e| matches!(e, Event::Reading { .. })).len(), 1);
        let within = ask_named(&log, Some("gem-a"), t0 + 60_000);
        assert_eq!((within.said.as_str(), within.tell.is_none()), (first.said.as_str(), true), "one ask while it runs");
        // 3. Silent past the wait: the next one is asked, by the order of the asks after it.
        // The named reader retired after taking the first claim. Only gem-b remains eligible.
        let remaining = vec![seats[1].clone()];
        let next = ask_first_read(&all(&log), &log,
            &Change { reader: Some("gem-a".into()), ..change.clone() }, &remaining, &[], &pick, Some("lea"),
            t0 + 900_000, &no_fab, &no_store, &root).unwrap();
        assert!(next.said.starts_with("asked: gem-b, since 10:25 PM PT;"), "{}", next.said);
        // 4. A change refused for want of a reader and never claimed by one is owed an ask: nothing else would ask for it
        //    again, so it would wait for ever (a reader that cannot answer now leaves no claim on the tip).
        let refused = Event::Refused { change: change.id.clone(), author: "ann".into(), why: Refusal::ReadFirst(BTreeSet::new()), legs: vec![] };
        let unasked = Rows::open(&root.join("unasked.jsonl")).unwrap();
        unasked.append(t0, Event::Asked(change.clone())).unwrap();
        unasked.append(t0 + 1, refused.clone()).unwrap();
        let owed = silent_asks(&unasked, t0 + 60_000, &pick);
        assert_eq!(owed.len(), 1, "the change is owed an ask: {owed:?}");
        assert_eq!(owed[0].tip, tip);
        // One asked already, or refused longer than a day ago, is nobody's news: the wait ends with the patience.
        let claimed_tip = Oid::try_from("3".repeat(39) + "4").unwrap();
        let claimed = Rows::open(&root.join("claimed.jsonl")).unwrap();
        claimed.append(t0, Event::Asked(Change { tip: claimed_tip.clone(), ..change.clone() })).unwrap();
        claimed.append(t0 + 1, refused.clone()).unwrap();
        claimed.append(t0 + 2, Event::Reading { change: claimed_tip.clone(), until_ms: t0 + 500_000, by: "gem-a".into(), family: "gem".into() }).unwrap();
        assert!(silent_asks(&claimed, t0 + 60_000, &pick).is_empty(), "a tip a claim holds is not asked twice");
        let old = Rows::open(&root.join("old.jsonl")).unwrap();
        old.append(t0 - 100_000_000, Event::Asked(change.clone())).unwrap();
        old.append(t0 - 100_000_000 + 1, refused).unwrap();
        assert!(silent_asks(&old, t0, &pick).is_empty(), "a refusal older than a day asks nothing");
    }

    /// danger: refusal: the change waits with nobody asked and no way forward named.
    #[test]
    fn a_named_reader_that_may_not_read_names_who_may_and_the_line_to_run_again() {
        let root = scratch("may-named");
        let tip = Oid::try_from("2".repeat(39) + "3").unwrap();
        let change = Change { read_first: true, ..change("lane/r", &tip) };
        let t0 = 1_798_351_830_000;
        let no_fab = root.join("no-fab");
        let no_store = root.join("no-store");
        let log = Rows::open(&root.join("log.jsonl")).unwrap();
        log.append(1, Event::Asked(change.clone())).unwrap();
        // Seats of project p that may read. q-a is of project q, so it is not one of them.
        let seats: Vec<(String, String)> = ["may-a", "may-b"].iter()
            .map(|s| ((*s).to_owned(), "gemini".to_owned())).collect();
        let seat_role = |seat: &str| {
            if seat == "q-a" { Some(serde_json::json!({"project": "q", "session_pid": 7})) }
            else if seat == "may-a" || seat == "may-b" { Some(serde_json::json!({"project": "p", "session_pid": 7})) }
            else { None }
        };
        let mut pick = Picker::new(&root, &[], &seat_role);
        pick.seat_now = Box::new(|_, _, _| SeatNow::default());
        let ask = |reader: &str| ask_first_read(&all(&log), &log,
            &Change { reader: Some(reader.into()), ..change.clone() }, &seats, &[], &pick, Some("lea"), t0, &no_fab, &no_store, &root).unwrap();
        // A named seat of project q: the refusal says why and names seats of p.
        let other_project = ask("q-a");
        assert!(other_project.said.contains("no seat named q-a may read this change (it is a seat of project q)"), "{}", other_project.said);
        assert!(other_project.said.contains("these may: may-a, may-b"), "{}", other_project.said);
        assert!(other_project.said.contains("run again: fleet land enter 2222222222222222222222222222222222222223 --read-first --reader may-a"), "{}", other_project.said);
        assert!(matches!(&other_project.tell, Some((None, _))), "{:?}", other_project.tell);
        // A name that is no seat at all: the same list.
        let no_seat = ask("nobody-a");
        assert!(no_seat.said.contains("no seat named nobody-a may read this change"), "{}", no_seat.said);
        assert!(no_seat.said.contains("these may: may-a, may-b"), "{}", no_seat.said);
        assert!(no_seat.said.contains("run again: fleet land enter 2222222222222222222222222222222222222223 --read-first --reader may-a"), "{}", no_seat.said);
        assert!(matches!(&no_seat.tell, Some((None, _))), "{:?}", no_seat.tell);
    }

    #[test]
    fn a_tip_that_found_nobody_is_looked_at_again_and_the_lead_told_once() {
        let t0 = 1_798_351_830_000;
        let tip = Oid::try_from("2".repeat(39) + "3").unwrap();
        let change = Change { read_first: true, ..change("lane/r", &tip) };
        let mut given_up = HashMap::new();
        let asks = [change];
        // The first look: nothing is held yet, so it is asked, and nobody is left — the lead is told then, not after.
        let first = silent_due(&mut given_up, &HashMap::new(), &asks, t0);
        assert_eq!((first.len(), given_up.contains_key(&tip)), (1, false), "asked the first time, the lead not told of it yet: {first:?}");
        given_up.insert(tip.clone(), t0 + GIVEN_UP_MS);
        assert!(silent_due(&mut given_up, &HashMap::new(), &[], t0).is_empty() && given_up.contains_key(&tip), "a stale sweep forgot the initial refusal");
        let before = given_up.clone();
        // The next look is one minute on, inside the ten: owed nothing, so nobody is asked twice in a minute.
        assert!(silent_due(&mut given_up, &before, &asks, t0 + SILENT_EVERY_MS).is_empty(), "looked at too soon");
        // The reader that was walled is back after twenty minutes: asked again, and the lead is told once only.
        let back = silent_due(&mut given_up, &before, &asks, t0 + 1_200_000);
        assert_eq!((back.len(), back[0].tip == tip, given_up.contains_key(&tip)), (1, true, true), "asked again, the lead not told twice: {back:?}");
        // Nothing waits any more: the tip leaves the hold, so a wait that begins again is told of anew.
        assert!(silent_due(&mut given_up, &before, &[], t0 + 1_260_000).is_empty() && given_up.is_empty(), "no longer owed");
    }


    #[test]
    fn pick_flagged_reader_asks_the_advisor_only_for_a_veto_rank_zero_or_one() {
        let root = scratch("prepaid-reader");
        let state = root.join("_global").join(".state");
        let seats_file = root.join("_global").join("fleetd-front").join("seats");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::create_dir_all(&seats_file).unwrap();
        // A wide memo window so the memos this test writes stay fresh, whatever the shipped default.
        std::fs::write(root.join("_global").join("settings.json"), r#"{"stopguard.slots_memo_s": 3600}"#).unwrap();
        let seats = vec![
            ("astra".into(), "openai-api-astra".into()),
            ("gem-a".into(), "gemini".into()),
        ];
        // The seat records as `alone::seat_record` reads them, from the same folder the door reads.
        let seat_record = |seat: &str| std::fs::read_to_string(seats_file.join(format!("{seat}.json"))).ok()
            .and_then(|t| serde_json::from_str(&t).ok());
        let mut pick = Picker::new(&root, &[], &seat_record);
        let memo = |seat: &str, word: &str, running: i64, effective: i64| {
            serde_json::json!({"seat": seat, "v": 1, "at": Wall.now_ms() as f64 / 1000.0, "used_as": word,
                               "used_as_why": "test", "running": running, "effective": effective})
        };
        let put = |seat: &str| state.join(format!("stopguard-slots-{seat}.json"));
        std::fs::write(put("astra"), memo("astra", "advisor", 0, 2).to_string()).unwrap();
        std::fs::write(put("gem-a"), memo("gem-a", "builder", 0, 1).to_string()).unwrap();
        // An advisor whose pool is walled now is passed over, whatever its memo still says.
        pick.seat_now = Box::new(|seat, _, _| SeatNow { mode: (seat == "astra").then(|| "WALLED".to_owned()), ..SeatNow::default() });
        let walled = pick_flagged_reader("ann", "claude", &seats, &[], 0, true, &pick);
        assert_eq!(walled.map(|(s, r)| (s, r.word())), Some(("gem-a".to_owned(), "pair")));
        pick.seat_now = Box::new(|_, _, _| SeatNow::default());
        // A delete (veto_rank 0): the advisor is asked, and the row says which rule picked.
        let got = pick_flagged_reader("ann", "claude", &seats, &[], 0, true, &pick);
        assert_eq!(got.map(|(s, r)| (s, r.word())), Some(("astra".to_owned(), "advisor")));
        // A guard landing (veto_rank 2): the pair rule asks, as today.
        let guard = pick_flagged_reader("ann", "claude", &seats, &[], 0, false, &pick);
        assert_eq!(guard.map(|(s, r)| (s, r.word())), Some(("astra".to_owned(), "pair")));
        // Credit shut: the planner writes `none` for the advisor, and the door asks somebody else by the pair rule.
        std::fs::write(put("astra"), memo("astra", "none", 0, 2).to_string()).unwrap();
        let shut = pick_flagged_reader("ann", "claude", &seats, &[], 0, true, &pick);
        assert_eq!(shut.map(|(s, r)| (s, r.word())), Some(("gem-a".to_owned(), "pair")));
        // An advisor AT WORK on another read is not asked: its own memo says so, and the pair rule asks.
        std::fs::write(put("astra"), memo("astra", "advisor", 2, 2).to_string()).unwrap();
        let busy = pick_flagged_reader("ann", "claude", &seats, &["claude=gemini".to_owned()], 0, true, &pick);
        assert_eq!(busy.map(|(s, r)| (s, r.word())), Some(("gem-a".to_owned(), "pair")));
        // A seat whose record carries the `test` mark is no candidate whatever its memo says: judged FIRST, so with no
        // memo at all it still is not asked. The mark is the record's `"test"` key, never its recorded role.
        std::fs::remove_file(put("astra")).unwrap();
        std::fs::write(seats_file.join("astra.json"), serde_json::json!({"test": {"for": "task/1", "until": null}}).to_string()).unwrap();
        let marked = pick_flagged_reader("ann", "claude", &seats, &[], 0, true, &pick);
        assert_eq!(marked.map(|(s, r)| (s, r.word())), Some(("gem-a".to_owned(), "pair")));
    }

    #[test]
    fn is_no_candidate_drops_reviews_off_and_test_roles_even_without_a_memo() {
        let root = scratch("no-memo-cand");
        let seats_file = root.join("_global").join("fleetd-front").join("seats");
        std::fs::create_dir_all(&seats_file).unwrap();
        let put = |seat: &str, doc: serde_json::Value| {
            std::fs::write(seats_file.join(format!("{seat}.json")), doc.to_string()).unwrap()
        };
        let seat_record = |seat: &str| std::fs::read_to_string(seats_file.join(format!("{seat}.json"))).ok()
            .and_then(|t| serde_json::from_str(&t).ok());
        let traits = vec!["front-door=reviews:off".to_owned()];
        let pick = Picker::new(&root, &traits, &seat_record);
        put("fd-qwen", serde_json::json!({"role": "front-door"}));
        put("test-seat", serde_json::json!({"test": {"for": "task/1", "until": Option::<u64>::None}}));
        put("gem-a", serde_json::json!({}));
        assert!(is_no_candidate(&pick, "fd-qwen"), "reviews:off drops it with no memo");
        assert!(is_no_candidate(&pick, "test-seat"), "the test mark drops it with no memo");
        assert!(!is_no_candidate(&pick, "gem-a"));
    }

    fn undo_by(by: &str) -> Asks {
        Asks::Undo(desk::Undo { project: "toy".into(), name: "c1".into(), by: by.into(), why: "red".into(), owner: false, asker: false })
    }

    /// PP-8, row 12: an undo that the engine never takes up (no `Stays`, no `TakenOut`) is answered once the patience is over; it
    /// does not hold its order worker until the process stops.
    #[test]
    fn an_undo_the_engine_never_takes_up_ends_with_the_patience() {
        let root = scratch("undo-patience");
        let log_path = desk::log_of(&root, "toy");
        std::fs::create_dir_all(log_path.parent().unwrap()).unwrap();
        let rows = Rows::open(&log_path).unwrap();
        let (tx, rx) = channel();
        let dir = root.clone();
        std::thread::spawn(move || {
            let waited = wait_out(&rows, &dir, &ChangeId("c1".into()), 0, false, Duration::from_millis(400));
            let _ = tx.send(waited.map(|said| said.done));
        });
        let ended = rx.recv_timeout(Duration::from_secs(15));
        let waited = ended.expect("an undo the engine never took up is still waiting long after its patience");
        let Fault(why) = waited.expect_err("an undo nobody took up is no success");
        assert!(why.contains("c1"), "the refusal names the change: {why}");
    }

    /// danger: refusal: an undo that can not go out is answered with the reason, not left waiting for an hour
    #[test]
    fn an_undo_that_a_later_change_stands_on_is_answered_with_the_reason() {
        let root = scratch("undo-clash");
        let log_path = desk::log_of(&root, "toy");
        std::fs::create_dir_all(log_path.parent().unwrap()).unwrap();
        let rows = Rows::open(&log_path).unwrap();
        let stays = |why: &str| Event::Stays { change: ChangeId("c1".into()), by: "ann".into(), since_ms: 7, why: why.into(), read_first: false };
        rows.append(7, stays("it is bad")).unwrap();
        rows.append(60_007, stays("later changes stand on it in [\"a.rs\"]")).unwrap();
        let said = wait_out(&rows, &root, &ChangeId("c1".into()), 0, false, Duration::from_millis(400));
        let said = said.expect("the reason is an answer");
        assert!(!said.done && said.lines[0].contains("later changes stand on it"), "{:?}", said.lines);
        let withdrawn = || Event::Stays { change: ChangeId("c1".into()), by: FALL_WORD.into(), since_ms: 61_000, why: "withdrawn by ann".into(), read_first: false };
        rows.append(61_000, withdrawn()).unwrap();
        let said = wait_out(&rows, &root, &ChangeId("c1".into()), 0, false, Duration::from_millis(400));
        let said = said.expect("a withdrawal is an answer");
        assert!(!said.done, "{:?}", said.lines);
        let all = said.lines.join("\n");
        assert!(all.contains("withdrawn by ann"), "{all}");
        assert!(all.contains("stays on main"), "{all}");
        assert!(!all.contains("ask the same again"), "{all}");
    }

    /// PP-9, row 13: a taken order that a fault keeps from its answer is asked again, and its author is told only by the last try.
    #[test]
    fn a_taken_order_lost_to_a_fault_is_asked_again_before_its_author_hears() {
        let root = scratch("taken-again");
        let path = root.join("1.order");
        std::fs::write(path.with_extension("taken"), "{}").unwrap();
        let calls = Mutex::new(Vec::<bool>::new());
        let ask = Ok(Came::Order(undo_by("ann"), true));
        // The first two tries meet a fault; the third has its answer.
        let serve = |_: Result<Came, Fault>, retry: bool| {
            let mut calls = calls.lock().unwrap();
            calls.push(retry);
            calls.len() == 3
        };
        let answered = serve_again(&path, &ask, 3, &serve, &|| true);
        let calls = calls.into_inner().unwrap();
        assert!(answered, "a taken order that came to its answer is done");
        assert_eq!(calls, vec![true, true, false], "a fault is asked again, not answered, until the last try");
    }

    /// The last try of a taken order is answered even when it is a fault, and an order that does not read is never asked again.
    #[test]
    fn a_taken_order_gets_an_answer_at_the_last_try_and_an_unreadable_one_at_once() {
        let root = scratch("taken-last");
        let path = root.join("2.order");
        std::fs::write(path.with_extension("taken"), "{}").unwrap();
        let calls = Mutex::new(Vec::<bool>::new());
        let serve = |_: Result<Came, Fault>, retry: bool| {
            calls.lock().unwrap().push(retry);
            false
        };
        assert!(serve_again(&path, &Ok(Came::Order(undo_by("ann"), true)), 3, &serve, &|| true));
        assert_eq!(std::mem::take(&mut *calls.lock().unwrap()), vec![true, true, false]);
        assert!(serve_again(&path, &Err(Fault("does not read".into())), 3, &serve, &|| true));
        assert_eq!(std::mem::take(&mut *calls.lock().unwrap()), vec![false]);
    }

    #[test]
    fn an_order_whose_work_panics_still_has_an_answer_with_a_next_step() {
        let Err(Fault(why)) = ended(|| panic!("broke at {}", 1)) else { panic!("a panic is no answer") };
        assert_eq!(why, "the engine broke off: broke at 1. Next: ask the same again");
    }

    /// PP-9, row 13: a signed order over an hour old is not served, but the seat that signed it is kept, so its author is told.
    #[test]
    fn an_order_over_an_hour_old_is_not_served_but_its_author_is_told() {
        let now = 1_800_000_000_000u64;
        let seen = Mutex::new(HashSet::new());
        let old = Signed { id: "old".into(), at_ms: now - 2 * PATIENCE.as_millis() as u64, ask: undo_by("ann") };
        let late = came(old, now, &seen);
        let to = whose(&late).expect("the author of an expired order is told");
        assert_eq!((to.seat.as_str(), to.about.as_str()), ("ann", "undo c1"));
        assert!(!matches!(late, Ok(Came::Order(..))), "an expired order is not served");
        // An order of now is served once.
        let fresh = || Signed { id: "new".into(), at_ms: now, ask: undo_by("ann") };
        assert!(matches!(came(fresh(), now, &seen), Ok(Came::Order(_, true))));
        assert!(came(fresh(), now, &seen).is_err(), "an order is served once");
    }

    #[test]
    fn a_claim_whose_reader_goes_down_after_its_ask_is_run_out_at_once() {
        let root = scratch("reader-down");
        let t0 = 1_798_351_830_000;
        let tip = Oid::try_from("2".repeat(39) + "3").unwrap();
        let change = Change { read_first: true, ..change("lane/r", &tip) };
        let log = Rows::open(&root.join("log.jsonl")).unwrap();
        log.append(1, Event::Asked(change.clone())).unwrap();
        // The claim: asked of gem-a, whose wait runs to t0 + 900 s.
        log.append(2, Event::Reading { change: tip.clone(), by: "gem-a".into(), family: "gemini".into(), until_ms: t0 + 900_000 }).unwrap();
        // Refused for want of a reader: the branch's tip is held (lands.rs:141), so the sweep looks at it.
        let refused = Event::Refused { change: change.id.clone(), author: "ann".into(), why: Refusal::ReadFirst(BTreeSet::new()), legs: vec![] };
        log.append(3, refused).unwrap();
        // gem-a can answer now: its record names a process, so the wait holds it and the sweep asks nobody.
        let up = Picker::new(&root, &[], &|seat: &str| (seat == "gem-a").then(|| serde_json::json!({"session_pid": 7})));
        let mut up_pick = up;
        up_pick.seat_now = Box::new(|_, _, _| SeatNow::default());
        assert!(silent_asks(&log, t0 + 60_000, &up_pick).is_empty(), "a reader that can answer holds its wait");
        // gem-a goes down after its ask: its record names no process, so it cannot answer now, and its claim is run out
        // at once — the sweep asks the next one who can, without the wait of its own.
        let down = Picker::new(&root, &[], &|seat: &str| (seat == "gem-a").then(|| serde_json::json!({})));
        let mut down_pick = down;
        down_pick.seat_now = Box::new(|_, _, _| SeatNow::default());
        assert_eq!(silent_asks(&log, t0 + 60_000, &down_pick).len(), 1, "a reader that went down costs no wait of its own");
        // The step through ask_first_read: gem-a's claim is no longer running, so the next seat is asked AT ONCE and told.
        let seats = [("gem-b".to_owned(), "gemini".to_owned())];
        let no_fab = root.join("no-fab");
        let no_store = root.join("no-store");
        let rows = all(&log);
        let ask = ask_first_read(&rows, &log, &change, &seats, &[], &down_pick, Some("lea"), t0 + 60_000, &no_fab, &no_store, &root).unwrap();
        assert!(ask.said.starts_with("asked: gem-b, since"), "the next one who can answer is asked at once: {}", ask.said);
        assert!(ask.tell.is_some() && ask.tell.as_ref().unwrap().0.as_deref() == Some("gem-b"), "and gem-b is told: {:?}", ask.tell);
        // A claim two days expired, its tip still held: nobody's news, so no ask is owed again (the OLD_MS bound).
        let stale = Rows::open(&root.join("stale.jsonl")).unwrap();
        let old_tip = Oid::try_from("5".repeat(39) + "6").unwrap();
        stale.append(t0, Event::Asked(Change { tip: old_tip.clone(), ..change.clone() })).unwrap();
        stale.append(t0 + 1, Event::Refused { change: change.id.clone(), author: "ann".into(), why: Refusal::ReadFirst(BTreeSet::new()), legs: vec![] }).unwrap();
        stale.append(t0 + 2, Event::Reading { change: old_tip.clone(), by: "gem-a".into(), family: "gemini".into(), until_ms: t0 + 900_000 }).unwrap();
        assert!(silent_asks(&stale, t0 + 2 * 86_400_000, &down_pick).is_empty(), "a claim two days expired owes no ask");
    }
}

#[cfg(test)]
mod private_names_tests {
    use super::*;
    use super::test_bed::*;

    /// danger: secret: a private project's name landed in a file that ships, and its author heard nothing until the
    /// release stopped
    #[test]
    fn an_author_hears_of_a_shipped_name_and_of_a_judge_that_did_not_look() {
        let home = &*scratch("names");
        let repo = home.join("repo");
        std::fs::create_dir_all(home.join(desk::DIR)).unwrap();
        // The judge's own reading is tested beside it (scripts/public-release-test). This one names every file it is given, the next breaks.
        let made = std::process::Command::new("sh").arg("-ec").arg(r#"git init -q "$0"; cd "$0"; mkdir scripts export; c() { git add -A; git -c user.name=t -c user.email=t@example.invalid commit -qm x; git rev-parse HEAD; }
            echo 1 > a; c; echo 'import sys; [print(p + ":7") for p in sys.stdin.read().split(chr(0))]' > scripts/public-release
            echo '{"author":{"name":"t","email":"t@example.invalid"},"max_file_bytes":9,"include":[{"path":"src/","why":"w"}],"exclude":[{"path":"ours/","why":"w"}]}' > export/manifest.json
            c; echo 'raise SystemExit("a name")' > scripts/public-release; c"#).arg(&repo).output().unwrap();
        let commits: Vec<Oid> = String::from_utf8(made.stdout).unwrap().lines().map(|c| Oid::try_from(c.to_owned()).unwrap()).collect();
        let said = |at: usize, paths: &[&str]| {
            let mut l = Landed::plain(ChangeId("c".into()), "ann".into(), fleetd_land::kinds::Place { commit: commits[at].clone(), tree: commits[at].clone(), parent: commits[at].clone() }, 1);
            l.touched.paths = paths.iter().map(|p| (*p).to_owned()).collect::<BTreeSet<_>>().into();
            private_names(home, &repo, &l, &|| Ok(repo.clone()))
        };
        assert_eq!(said(1, &["ours/b", "src/a"]), ["src/a:7: a private project's name stands here; the public release may stop on it"]);
        assert!(said(1, &["ours/b"]).is_empty() && said(0, &["src/a"]).is_empty());
        assert_eq!(said(2, &["src/a"]), ["private projects' names not looked at: the judge ended 1"]);
    }
}

/// The dead-parts reading the engine writes after a lints check behind main lands in the folder the page reads: `<fleet home>/_global/dead-parts.json`, which is `fleet q dead-parts`' own path.
#[cfg(test)]
mod dead_parts_reading_tests {
    use super::*;
    use super::test_bed::*;
    use std::sync::atomic::AtomicBool;

    #[test]
    fn the_engine_writes_the_reading_where_the_page_reads_it() {
        let home = scratch("deadparts");
        std::fs::create_dir_all(home.join(desk::DIR)).unwrap();
        let project: Project = toy_project(serde_json::json!({"secrets": ["x"], "types": ["x"], "test": ["x"], "job": ["--small"]}));
        std::fs::write(
            home.join(desk::DIR).join("toy.json"),
            serde_json::to_vec(&serde_json::json!({"project": project, "log": desk::log_of(&home, "toy"), "fab": home.join("client"), "list_wall_ms": 1, "tests_a_job": 1, "door": {"check_ms": 1, "swaps": 1, "names": 1, "red_flows": {}}, "engine": {"behind": {"cores": 1, "round_ms": 1, "longest_age_ms": 1, "keep_ms": 1, "guard_ms": 1, "reruns": 1, "wall_ms": 1, "guess_core_ms": 1, "danger_weight": 1, "beat_ms": 1}, "out": {"red_runs": 1, "green_runs": 1, "cure_runs": 1, "each_at_once": 1, "commits_a_round": 1, "ask_again": 1, "guilty_a_red": 1, "out_an_hour": 1, "core_ms_a_red": 1, "wall_ms": 1, "tests_at": [], "apart_ms": 1, "leave": [], "only_asked": false, "live_at": []}, "look_ms": 1, "again_ms": 1, "hunts_at_once": 1, "fall_with": 1}})).unwrap(),
        )
        .unwrap();
        let kept = kept(&home, "toy").expect("the desk row reads");
        let follows = Arc::new(Follows { home: home.clone(), name: "toy".into(), now: Mutex::new((Arc::new(kept), String::new())) });
        let boxes = follows.boxes(&home, &Arc::new(AtomicBool::new(false)));
        assert_eq!(boxes.estate.as_deref(), Some(home.join("_global").as_path()), "the reading goes where `fleet q dead-parts` reads it");
    }
}

#[cfg(test)]
mod innocent_reenter_notice_tests {
    use super::*;
    use super::test_bed::*;
    use fleetd_infra::pyjson::PyJson;
    use fleetd_land::kinds::Place;

    /// danger: revert: an innocent change's author gets a premature "went out" notice or "commit the cure on THE SAME branch" instead of waiting for re-entry and hearing the clash file only on refusal
    #[test]
    fn innocent_went_out_notice_waits_for_reenter_and_only_tells_refused_with_clash_words() {
        let landed = |change: &str, author: &str, commit: u64, parent: u64, undoes: Option<&str>| Landed {
            undoes: undoes.map(|u| ChangeId(u.into())),
            ..Landed::plain(ChangeId(change.into()), author.into(), Place { commit: oid(commit), tree: oid(commit + 100), parent: oid(parent) }, 1_000)
        };
        let root = scratch("innocent-reenter");
        let orders = root.join("orders");
        std::fs::create_dir_all(&orders).unwrap();
        let log = Rows::open(&root.join("log.jsonl")).unwrap();
        let project: Project = toy_project(serde_json::json!({}));
        let out_set: take_out::Settings = toy_out(false);
        // Every line the engine said, in the order it said it: what the standing process prints, which is what a journal
        // holds. The order files are one name per notice, so they cannot say how many times it was said.
        let spoken: Arc<Mutex<Vec<String>>> = Arc::default();
        let say_fn = { let spoken = Arc::clone(&spoken); move |l: &str| spoken.lock().unwrap_or_else(PoisonError::into_inner).push(l.to_owned()) };
        clerk!(clerk, &root, &root, &orders, &log, &project, &out_set, &say_fn);
                let said = || spoken.lock().unwrap_or_else(PoisonError::into_inner).clone();
        let saids = || -> Vec<(String, String)> {
            saids_in(&orders).into_iter().map(|(_, h)| (h.to.map_or_else(String::new, |w| w.seat), h.said.lines.join("\n"))).collect()
        };
        let t0 = 10_000u64;
        log.append(t0, Event::Landed(landed("bad_a", "ann", 1, 0, None))).unwrap();
        log.append(t0 + 1, Event::Landed(landed("good_b", "bob", 2, 1, None))).unwrap();
        log.append(t0 + 2, Event::Landed(landed("needs_c", "cy", 3, 2, None))).unwrap();
        let falls = falls_with_bad_a();
        log.append(t0 + 10, Event::Landed(landed("undo c", "cy", 4, 3, Some("needs_c")))).unwrap();
        log.append(t0 + 10, took_out("needs_c", oid(4), falls.clone())).unwrap();
        log.append(t0 + 11, Event::Landed(landed("undo b", "bob", 5, 4, Some("good_b")))).unwrap();
        log.append(t0 + 11, took_out("good_b", oid(5), falls)).unwrap();
        log.append(t0 + 12, Event::Landed(landed("undo a", "ann", 6, 5, Some("bad_a")))).unwrap();
        log.append(t0 + 12, took_out("bad_a", oid(6), Because::Test(TestId::try_from(["lib", "suite", "t"].map(String::from)).unwrap()))).unwrap();

        // Tick 1: ONLY guilty ann hears; innocent bob and cy wait for re-entry tries.
        let seq = clerk.tell_outs_at(0, t0 + 20).unwrap();
        let s1 = saids();
        assert_eq!(s1.len(), 1, "only guilty ann must hear before re-entry: {s1:?}");
        assert!(s1[0].0 == "ann" && s1[0].1.contains("bad_a went out of main by "), "{s1:?}");

        // Tick 2: B lands back; C clashes in lib/a.
        log.append(t0 + 30, Event::Landed(landed("good_b", "bob", 7, 6, None))).unwrap();
        let beat_b = words::Reentered { change: ChangeId("good_b".into()), out: oid(5), guilty: ChangeId("bad_a".into()), end: words::ReenterEnd::Landed { commit: oid(7) } };
        log.append(t0 + 30, beat("take_out", words::say_reenter(&beat_b))).unwrap();
        let beat_c = words::Reentered { change: ChangeId("needs_c".into()), out: oid(4), guilty: ChangeId("bad_a".into()), end: words::ReenterEnd::Conflict { paths: vec!["lib/a".into()] } };
        log.append(t0 + 31, beat("take_out", words::say_reenter(&beat_c))).unwrap();

        let _ = clerk.tell_outs_at(seq, t0 + 40).unwrap();
        let s2 = saids();
        assert!(s2.iter().all(|(seat, _)| seat != "bob"), "innocent good_b put back must get no went-out notice: {s2:?}");
        let cy = s2.iter().find(|(seat, _)| seat == "cy").map(|(_, l)| l.as_str()).expect("needs_c must hear");
        assert!(cy.contains("nothing of yours was red; bad_a, which it stands on, is out; it clashes in lib/a"), "{cy}");
        assert!(!cy.contains("commit the cure on THE SAME branch") && cy.contains("fresh lane from main"), "{cy}");

        // danger: lost-data: the engine ends between a take-out and its put-back, and the author of what is out never hears.
        let out_at = t0 + 100;
        log.append(out_at, Event::Landed(landed("late_d", "dan", 8, 7, None))).unwrap();
        log.append(out_at, Event::Landed(landed("undo d", "dan", 9, 8, Some("late_d")))).unwrap();
        log.append(out_at, took_out("late_d", oid(9), falls_with_bad_a())).unwrap();
        let upto = last_seq(&log);
        // The next process begins later than what it reads again, and holds nothing of the one before it.
        let now = out_at + TOLD_MS + WAIT_BACK_MS;
        clerk.wait_again(upto, now).unwrap();
        clerk.tell_outs_at(upto, now).unwrap();
        let s3 = saids();
        assert!(s3.iter().any(|(seat, l)| seat == "dan" && l.contains("late_d went out of main by ") && l.contains("did not finish putting it back")), "{s3:?}");
        assert!(s3.iter().all(|(seat, _)| seat != "bob"), "what is back is nobody's news: {s3:?}");

        // danger: repeat: a process that begins again says nothing already said, and nothing of a take-out whose work stands on main by another lane.
        let with_paths = |l: &Landed, paths: &[&str]| Landed { touched: Touched { paths: paths.iter().map(|p| p.to_string()).collect(), ..Default::default() }, ..l.clone() };
        let unfinished = |change: &str| said().iter().filter(|l| l.contains(&format!("{change} went out of main by ")) && l.contains("did not finish putting it back")).count();
        // A process begins twice over what is still out: dan hears it once, not once for each start.
        let upto = last_seq(&log);
        clerk.wait_again(upto, now + WAIT_BACK_MS).unwrap();
        clerk.tell_outs_at(upto, now + WAIT_BACK_MS).unwrap();
        clerk.wait_again(upto, now + 2 * WAIT_BACK_MS).unwrap();
        clerk.tell_outs_at(upto, now + 2 * WAIT_BACK_MS).unwrap();
        assert_eq!(unfinished("late_d"), 1, "a notice already said is not said again after a restart: {:?}", said());
        // danger: lost-data: eve's lane A goes out as a passenger; ten minutes later eve lands lane B, other work on the
        // same file f. Same author and same files say nothing about A: eve still hears her own take-out, once.
        let stands = |change: &str, author: &str, commit: u64, parent: u64, paths: &[&str]| with_paths(&landed(change, author, commit, parent, None), paths);
        log.append(now + 3 * WAIT_BACK_MS, Event::Landed(stands("late_e", "eve", 90, 8, &["lib/b"]))).unwrap();
        log.append(now + 3 * WAIT_BACK_MS, took_out("late_e", oid(90), falls_with_bad_a())).unwrap();
        log.append(now + 3 * WAIT_BACK_MS, Event::Landed(stands("late_e-other", "eve", 91, 90, &["lib/b"]))).unwrap();
        let upto = last_seq(&log);
        let back = now + 3 * WAIT_BACK_MS + WAIT_BACK_MS;
        clerk.wait_again(upto, back).unwrap();
        clerk.tell_outs_at(upto, back).unwrap();
        assert_eq!(unfinished("late_e"), 1, "another lane of the same author on the same file is not the work coming back: {:?}", said());
        // A landing of another author over the same files is not the work coming back: eve's own neighbour still hears.
        log.append(back, Event::Landed(stands("late_f", "fran", 92, 91, &["lib/c"]))).unwrap();
        log.append(back, took_out("late_f", oid(92), falls_with_bad_a())).unwrap();
        log.append(back, Event::Landed(stands("late_f-again", "gus", 93, 92, &["lib/c"]))).unwrap();
        let upto = last_seq(&log);
        clerk.wait_again(upto, back + WAIT_BACK_MS).unwrap();
        clerk.tell_outs_at(upto, back + WAIT_BACK_MS).unwrap();
        assert_eq!(unfinished("late_f"), 1, "another author's landing is not the work coming back: {:?}", said());

        // Two that fell together, one check behind the other: while the first ones come back, the last one's author is not sent to a fresh lane.
        let upto = last_seq(&log);
        let falls = falls_with_bad_a();
        for (n, (change, author)) in [("slow_e", "eve"), ("slow_f", "fay")].into_iter().enumerate() {
            let n = 20 + 2 * n as u64;
            log.append(now, Event::Landed(landed(change, author, n, 0, None))).unwrap();
            log.append(now, Event::Landed(landed("undo", author, n + 1, n, Some(change)))).unwrap();
            log.append(now, took_out(change, oid(n + 1), falls.clone())).unwrap();
        }
        let upto = clerk.tell_outs_at(upto, now).unwrap();
        let slow = words::Reentered { change: ChangeId("slow_e".into()), out: oid(21), guilty: ChangeId("bad_a".into()), end: words::ReenterEnd::Landed { commit: oid(30) } };
        let came = now + WAIT_BACK_MS - 1;
        log.append(came, beat("take_out", words::say_reenter(&slow))).unwrap();
        let upto = clerk.tell_outs_at(upto, now + WAIT_BACK_MS + 1).unwrap();
        assert!(saids().iter().all(|(seat, _)| seat != "fay"), "it is still on its way back: {:?}", saids());
        clerk.tell_outs_at(upto, came + WAIT_BACK_MS).unwrap();
        assert!(saids().iter().any(|(seat, _)| seat == "fay") && !saids().iter().any(|(_, l)| l.contains("slow_e went out of main by ")), "{:?}", saids());

        // danger: revert: the owner takes out what is on its way back, hears "out already", and it lands a minute later.
        let said = clerk.undo(desk::Undo { project: "shop".into(), name: "late_d".into(), by: "owner".into(), why: "not this one".into(), owner: true, asker: false }, true, false).unwrap();
        assert!(said.done && said.lines[0].contains("not put back"), "{:?}", said.lines);
        assert!(log.after(upto, usize::MAX).unwrap().iter().any(|e| matches!(&e.event, Event::Stays { change, by, .. } if change.0 == "late_d" && by == "owner")), "the engine reads by this row that a person wants it out");

        // danger: revert: a tentative same-lane follower put back after `lane_alone` must not tell its author or `wait_out` that it went out.
        let t1 = came + WAIT_BACK_MS + 100;
        let upto = last_seq(&log);
        log.append(t1, Event::Landed(landed("feat", "ann", 40, 30, None))).unwrap();
        log.append(t1 + 1, Event::Landed(landed("feat~3", "gus", 41, 40, None))).unwrap();
        let from_1 = last_seq(&log);
        let sl_feat = by_the_system("it is a later landing of the same lane as feat, which goes out: Word");
        log.append(t1 + 2, Event::Landed(landed("u3", "gus", 42, 41, Some("feat~3")))).unwrap();
        log.append(t1 + 2, took_out("feat~3", oid(42), sl_feat)).unwrap();
        let upto = clerk.tell_outs_at(upto, t1 + 3).unwrap();
        assert!(saids().iter().all(|(seat, _)| seat != "gus"), "tentative same-lane follower must wait: {:?}", saids());
        log.append(t1 + 4, beat("take_out", words::say_lane_alone(&ChangeId("feat".into())))).unwrap();
        log.append(t1 + 5, Event::Landed(landed("uf", "ann", 43, 42, Some("feat")))).unwrap();
        log.append(t1 + 5, took_out("feat", oid(43), by_op())).unwrap();
        let upto = clerk.tell_outs_at(upto, t1 + 6).unwrap();
        assert!(saids().iter().all(|(seat, _)| seat != "gus"), "gus must stay quiet after lane_alone: {:?}", saids());
        let waited = wait_out(&log, &orders, &ChangeId("feat".into()), from_1, true, Duration::from_millis(50)).unwrap();
        assert!(waited.lines.iter().all(|l| !l.contains("feat~3")), "wait_out must drop feat~3 after lane_alone: {:?}", waited.lines);
        log.append(t1 + 7, Event::Landed(landed("feat~3", "gus", 44, 43, None))).unwrap();
        let back = words::Reentered { change: ChangeId("feat~3".into()), out: oid(42), guilty: ChangeId("feat".into()), end: words::ReenterEnd::Landed { commit: oid(44) } };
        log.append(t1 + 7, beat("take_out", words::say_reenter(&back))).unwrap();
        let upto = clerk.tell_outs_at(upto, t1 + 8).unwrap();
        assert!(saids().iter().all(|(seat, _)| seat != "gus"), "gus must stay quiet after put-back: {:?}", saids());

        // Normal same-lane take-out (no lane_alone): author hears once guilty goes out, and wait_out names it.
        log.append(t1 + 10, Event::Landed(landed("ok", "ann", 50, 44, None))).unwrap();
        log.append(t1 + 11, Event::Landed(landed("ok~2", "hal", 51, 50, None))).unwrap();
        let from_2 = last_seq(&log);
        let sl_ok = by_the_system("it is a later landing of the same lane as ok, which goes out: Word");
        log.append(t1 + 12, Event::Landed(landed("uo2", "hal", 52, 51, Some("ok~2")))).unwrap();
        log.append(t1 + 12, took_out("ok~2", oid(52), sl_ok)).unwrap();
        let upto = clerk.tell_outs_at(upto, t1 + 13).unwrap();
        assert!(saids().iter().all(|(seat, _)| seat != "hal"), "hal waits for ok: {:?}", saids());
        log.append(t1 + 14, Event::Landed(landed("uo", "ann", 53, 52, Some("ok")))).unwrap();
        log.append(t1 + 14, took_out("ok", oid(53), by_op())).unwrap();
        let _ = clerk.tell_outs_at(upto, t1 + 15).unwrap();
        assert!(saids().iter().any(|(seat, l)| seat == "hal" && l.contains("ok~2 went out of main by ")), "hal must hear once ok goes out: {:?}", saids());
        let waited = wait_out(&log, &orders, &ChangeId("ok".into()), from_2, true, Duration::from_millis(50)).unwrap();
        assert!(waited.lines.iter().any(|l| l.contains("with it went ok~2 by ")), "wait_out must name ok~2: {:?}", waited.lines);

        // danger: lost-data: daemon restart with `upto` between follower take-out and guilty take-out must still tell follower's author.
        let t2 = t1 + 100;
        log.append(t2, Event::Landed(landed("rst", "ann", 60, 53, None))).unwrap();
        log.append(t2 + 1, Event::Landed(landed("rst~2", "ivy", 61, 60, None))).unwrap();
        let sl_rst = by_the_system("it is a later landing of the same lane as rst, which goes out: Word");
        log.append(t2 + 2, Event::Landed(landed("ur2", "ivy", 62, 61, Some("rst~2")))).unwrap();
        log.append(t2 + 2, took_out("rst~2", oid(62), sl_rst)).unwrap();
        let upto_mid = last_seq(&log);
        log.append(t2 + 4, Event::Landed(landed("ur", "ann", 63, 62, Some("rst")))).unwrap();
        log.append(t2 + 4, took_out("rst", oid(63), by_op())).unwrap();
        clerk.wait_again(upto_mid, t2 + 5).unwrap();
        let upto = clerk.tell_outs_at(upto_mid, t2 + 6).unwrap();
        assert!(saids().iter().any(|(seat, l)| seat == "ivy" && l.contains("rst~2 went out of main by ")), "ivy must hear across restart boundary: {:?}", saids());

        // danger: revert: follower put back without `lane_alone` (earlier attempt aborted) must not be claimed by `wait_out` or re-notified across restart.
        let t3 = t2 + 100;
        log.append(t3, Event::Landed(landed("ret", "ann", 70, 63, None))).unwrap();
        log.append(t3 + 1, Event::Landed(landed("ret~2", "jay", 71, 70, None))).unwrap();
        let from_3 = last_seq(&log);
        let sl_ret = by_the_system("it is a later landing of the same lane as ret, which goes out: Word");
        log.append(t3 + 2, Event::Landed(landed("uret2", "jay", 72, 71, Some("ret~2")))).unwrap();
        log.append(t3 + 2, took_out("ret~2", oid(72), sl_ret)).unwrap();
        log.append(t3 + 3, Event::Landed(landed("ret~2", "jay", 73, 72, None))).unwrap();
        let back_ret = words::Reentered { change: ChangeId("ret~2".into()), out: oid(72), guilty: ChangeId("ret".into()), end: words::ReenterEnd::Landed { commit: oid(73) } };
        log.append(t3 + 3, beat("take_out", words::say_reenter(&back_ret))).unwrap();
        let upto_ret = last_seq(&log);
        log.append(t3 + 5, Event::Landed(landed("uret", "ann", 74, 73, Some("ret")))).unwrap();
        log.append(t3 + 5, took_out("ret", oid(74), by_op())).unwrap();
        clerk.wait_again(upto_ret, t3 + 6).unwrap();
        let _ = clerk.tell_outs_at(upto_ret, t3 + 7).unwrap();
        assert!(saids().iter().all(|(seat, _)| seat != "jay"), "jay must stay quiet when ret~2 already came back before ret went out: {:?}", saids());
        let waited = wait_out(&log, &orders, &ChangeId("ret".into()), from_3, true, Duration::from_millis(50)).unwrap();
        assert!(waited.lines.iter().all(|l| !l.contains("ret~2")), "wait_out must drop ret~2 that already came back without lane_alone: {:?}", waited.lines);

        // Put-back failed with `reentered` (no Landed, no lane_alone): `wait_out` must still drop it.
        let t4 = t3 + 100;
        log.append(t4, Event::Landed(landed("retc", "ann", 80, 74, None))).unwrap();
        log.append(t4 + 1, Event::Landed(landed("retc~2", "kim", 81, 80, None))).unwrap();
        let from_4 = last_seq(&log);
        let sl_retc = by_the_system("it is a later landing of the same lane as retc, which goes out: Word");
        log.append(t4 + 2, Event::Landed(landed("uretc2", "kim", 82, 81, Some("retc~2")))).unwrap();
        log.append(t4 + 2, took_out("retc~2", oid(82), sl_retc)).unwrap();
        let fail_retc = words::Reentered { change: ChangeId("retc~2".into()), out: oid(82), guilty: ChangeId("retc".into()), end: words::ReenterEnd::Conflict { paths: vec!["lib/a".into()] } };
        log.append(t4 + 3, beat("take_out", words::say_reenter(&fail_retc))).unwrap();
        log.append(t4 + 4, Event::Landed(landed("uretc", "ann", 83, 82, Some("retc")))).unwrap();
        log.append(t4 + 4, took_out("retc", oid(83), by_op())).unwrap();
        let waited = wait_out(&log, &orders, &ChangeId("retc".into()), from_4, true, Duration::from_millis(50)).unwrap();
        assert!(waited.lines.iter().all(|l| !l.contains("retc~2")), "wait_out must drop retc~2 settled by reentered beat: {:?}", waited.lines);
        let all_rows = all(&log);
        let ret_out_seq = all_rows.iter().find(|e| matches!(&e.event, Event::TakenOut { change, .. } if change.0 == "ret~2")).unwrap().seq;
        assert!(!lane_stayed_out(&all_rows, ret_out_seq, &ChangeId("ret~2".into()), &oid(72), "ret"), "lane_stayed_out must be false when follower landed back");
        let retc_out_seq = all_rows.iter().find(|e| matches!(&e.event, Event::TakenOut { change, .. } if change.0 == "retc~2")).unwrap().seq;
        assert!(!lane_stayed_out(&all_rows, retc_out_seq, &ChangeId("retc~2".into()), &oid(82), "retc"), "lane_stayed_out must be false when follower settled by reentered beat");
        let rooms_dir = root.join(".git/land-rooms");
        std::fs::create_dir_all(&rooms_dir).unwrap();
        let mk_change = |id: &str, tip: Oid| Change { project: "toy".into(), base: oid(80), asked_at_ms: t4, ..change(id, &tip) };
        struct WarnCase<'a> {
            name: &'a str,
            commit: u64,
            tip: u64,
            undoes: Option<&'a str>,
            landed_id: &'a str,
            file: Option<(u64, &'a str)>,
            paths: &'a [&'a str],
            want: &'a [&'a str],
        }
        let warn_cases = [
            WarnCase {
                name: "short + human + untouched + dup + cap at 3",
                commit: 201, tip: 200, undoes: None, landed_id: "warn/a",
                file: Some((201, concat!(
                    "crates/a/src/lib.rs:12:5: warning: unused import: `Foo`\n",
                    "crates/a/src/lib.rs:12:5: warning: unused import: `Foo`\n",
                    "crates/b/src/other.rs:9:1: warning: unused variable: `other`\n",
                    "b.rs:4:1: warning: suffix trap\n",
                    "warning: `a` (lib) generated 4 warnings\n",
                    "warning: unused variable: `x`\n",
                    "  --> crates/a/src/lib.rs:30:9\n",
                    "crates/a/src/lib.rs:40:1: warning: dead code: `third`\n",
                    "crates/a/src/lib.rs:50:1: warning: dead code: `fourth`\n",
                ))),
                paths: &["rust/crates/a/src/lib.rs", "rust/crates/a/src/my_lib.rs"],
                want: &[
                    "warning: crates/a/src/lib.rs:12 unused import: `Foo`",
                    "warning: crates/a/src/lib.rs:30 unused variable: `x`",
                    "warning: crates/a/src/lib.rs:40 dead code: `third`",
                ],
            },
            WarnCase {
                name: "tip fallback when landed commit file is absent",
                commit: 203, tip: 202, undoes: None, landed_id: "warn/b",
                file: Some((202, "crates/a/src/tip.rs:7:2: warning: unused import: `Bar`\n")),
                paths: &["rust/crates/a/src/tip.rs"],
                want: &["warning: crates/a/src/tip.rs:7 unused import: `Bar`"],
            },
            WarnCase { name: "absent room file says nothing", commit: 205, tip: 204, undoes: None, landed_id: "warn/c", file: None, paths: &["rust/crates/a/src/lib.rs"], want: &[] },
            WarnCase { name: "undo says nothing", commit: 207, tip: 206, undoes: Some("warn/a"), landed_id: "undo/a", file: Some((207, "crates/a/src/lib.rs:1:1: warning: unused\n")), paths: &["rust/crates/a/src/lib.rs"], want: &[] },
            WarnCase { name: "through-landing says nothing", commit: 209, tip: 208, undoes: None, landed_id: "warn/other", file: Some((209, "crates/a/src/lib.rs:1:1: warning: unused\n")), paths: &["rust/crates/a/src/lib.rs"], want: &[] },
        ];
        // Multi-part type-check files for the same commit (e.g. {part} per crate) all contribute up to 3 lines.
        std::fs::write(rooms_dir.join(format!("{}.types.11.txt", oid(213))), "crates/a/src/one.rs:5:1: warning: first part\n").unwrap();
        std::fs::write(rooms_dir.join(format!("{}.types.12.txt", oid(213))), "crates/b/src/two.rs:8:1: warning: second part\n").unwrap();
        let multi = clerk.landed_warnings(&mk_change("warn/multi", oid(212)), &with_paths(&landed("warn/multi", "ann", 213, 83, None), &["rust/crates/a/src/one.rs", "rust/crates/b/src/two.rs"]));
        assert_eq!(multi.len(), 2, "both part files must contribute: {multi:?}");
        assert!(multi.iter().any(|l| l == "warning: crates/a/src/one.rs:5 first part") && multi.iter().any(|l| l == "warning: crates/b/src/two.rs:8 second part"), "got {multi:?}");
        for case in warn_cases {
            if let Some((key, body)) = case.file {
                std::fs::write(rooms_dir.join(format!("{}.types.7.txt", oid(key))), body).unwrap();
            }
            let c = mk_change(if case.landed_id == "warn/other" { "warn/through" } else { case.landed_id }, oid(case.tip));
            let l = with_paths(&landed(case.landed_id, "ann", case.commit, 83, case.undoes), case.paths);
            let got = clerk.landed_warnings(&c, &l);
            let want: Vec<String> = case.want.iter().map(|s| (*s).to_owned()).collect();
            assert_eq!(got, want, "case {}", case.name);
        }
        // End-to-end through Clerk::left_over: warning line rides behind the landed row in .said.
        let wc = mk_change("warn/left", oid(210));
        let wl = with_paths(&landed("warn/left", "ann", 211, 83, None), &["rust/crates/a/src/left.rs"]);
        std::fs::write(rooms_dir.join(format!("{}.types.9.txt", oid(211))), "crates/a/src/left.rs:18:5: warning: unused import: `Baz`\n").unwrap();
        log.append(t4 + 20, Event::Asked(wc.clone())).unwrap();
        log.append(t4 + 21, Event::Landed(wl)).unwrap();
        let asked = Asked { from: root.clone(), branch: "warn/left".into(), tip: oid(210), base: oid(80), author: "ann".into(), author_family: "claude".into(), message: None, because: None, request: None, read_first: false, reader: None };
        let taken = orders.join("warn-left.taken");
        std::fs::write(&taken, serde_json::to_vec(&Paper::Hand(Asks::Enter { project: "toy".into(), asked })).unwrap()).unwrap();
        clerk.left_over().unwrap();
        let heard = heard_at(&orders.join("warn-left.said"));
        assert!(heard.said.done && heard.said.lines.iter().any(|l| l == "warning: crates/a/src/left.rs:18 unused import: `Baz`"), "left_over must append warning behind landed row: {:?}", heard.said.lines);

        // One case beside the flagged reads this test already asks: a seat whose record carries the `test` mark is no
        // candidate (its mark is judged before the planner's word), so NOBODY is picked and the seat then falls back to
        // the lead or the project's own name. Then NO Reading claim may be written: a claim in that name would hold
        // `lanefill.unread_readers` off a change for a reader who does not exist. The ask row still goes out.
        let seats_dir = root.join("_global").join("fleetd-front").join("seats");
        std::fs::create_dir_all(&seats_dir).unwrap();
        std::fs::write(seats_dir.join("gem-a.json"),
                       serde_json::json!({"project": "toy", "test": {"for": "task/1", "until": Option::<u64>::None}}).to_string()).unwrap();
        let flagged = Landed {
            touched: Touched { dangers: [fleetd_land::kinds::Danger::Deletes].into_iter().collect(), ..Touched::default() },
            unread: true,
            ..Landed::plain(ChangeId("flag-1".into()), "ann".into(), Place { commit: oid(900), tree: oid(901), parent: oid(899) }, 1_000)
        };
        // The clerk last ran after the first ask. A later ask of the same name is not the tip to read.
        log.append(t4, Event::Asked(mk_change("flag-1", oid(898)))).unwrap();
        let upto2 = last_seq(&log);
        log.append(now + WAIT_BACK_MS + 2, Event::Landed(Landed { asked_at_ms: t4, ..flagged })).unwrap();
        log.append(now + WAIT_BACK_MS + 3, Event::Asked(Change { asked_at_ms: t4 + 1, ..mk_change("flag-1", oid(902)) })).unwrap();
        clerk.tell_outs_at(upto2, now + WAIT_BACK_MS + 20).unwrap();
        let named = orders.join(format!("flagged-read-{}-{}.said", &oid(900).as_str()[..12], now + WAIT_BACK_MS + 2));
        let heard = heard_at(&named);
        assert!(heard.said.lines[0].contains("first-rank read (pair,"), "the ask still goes out: {:?}", heard.said.lines);
        assert!(heard.said.lines[0].contains(&format!("fleet land read {} WORDS", oid(898))), "{}", heard.said.lines[0]);
        assert!(heard.said.lines[0].contains("answer in the room"));
        assert!(!heard.said.done, "a read ask wakes who it is for: [Self::untaken] writes the @ only for a said that is not done");
        let claims = all(&log).iter()
            .filter(|e| matches!(&e.event, Event::Reading { .. })).count();
        assert_eq!(claims, 0, "nobody was picked, so no Reading claim may be written");
        assert!(heard.said.lines[0].contains("readers elsewhere: not looked at"), "where the change's own diff cannot be read the ask says so and goes out all the same: {:?}", heard.said.lines);
        assert!(heard.said.lines[0].ends_with(fleetd_land::words::READ_HOW), "the ask ends with the three points: {:?}", heard.said.lines);

        let git = |args: &[&str]| git_at(Path::new("."), args);
        let (sib, global) = (root.join("sib"), root.join("_global"));
        std::fs::create_dir_all(sib.join("lib")).unwrap();
        std::fs::write(sib.join("lib/jobs.rs"), "// its own copy\nconst JOB_PATTERN: &str = \"ship_app\";\n").unwrap();
        std::fs::write(sib.join("lib/key.py"), "settings.get('jobs.ship_app')\n").unwrap();
        // The bare name of the touched file is no reader: `next` stands everywhere.
        std::fs::write(sib.join("lib/a.txt"), "the next next.rs\n").unwrap();
        // The change itself: its const and its setting key are written anew in a file that stands already.
        let own = root.join("toy-src");
        std::fs::create_dir_all(own.join("src")).unwrap();
        std::fs::write(own.join("src/next.rs"), "const JOB_PATTERN: &str = \"ship\";\n").unwrap();
        let (sib_at, own_at) = (sib.to_str().unwrap().to_owned(), own.to_str().unwrap().to_owned());
        let commit = |at: &str| Oid::try_from(commit_all(Path::new(at), "one")).unwrap();
        git(&["init", "-q", "-b", "main", sib_at.as_str()]);
        git(&["init", "-q", "-b", "main", own_at.as_str()]);
        commit(&sib_at);
        let before = commit(&own_at);
        std::fs::write(own.join("src/next.rs"), "const JOB_PATTERN: &str = \"ship_app\";\nfn on() { get(\"jobs.ship_app\") }\n").unwrap();
        let after = commit(&own_at);
        let row = |url: &str| project_row(url).to_string();
        let rows: Vec<String> = vec![format!("toy={}", row("/x")), format!("sib={}", row(&sib_at))];
        std::fs::write(global.join("settings.json"), serde_json::to_string(&serde_json::json!({"land.next.projects": rows})).unwrap()).unwrap();
        let sib_row = PyJson::obj([("path", PyJson::str(&sib_at))]);
        let own_row = PyJson::obj([("path", PyJson::str(&own_at))]);
        let projects = PyJson::obj([("sib", sib_row), ("toy", own_row)]);
        let registry = PyJson::obj([("version", PyJson::int(1)), ("projects", projects)]);
        std::fs::write(global.join("registry.json"), fleetd_infra::pyjson::dumps(&registry)).unwrap();
        // The registry a checkout is read from is the one beside this fleet home, under the fab home this process names.
        let authored = fleetd_infra::fabhome::beside(&root).join("_global").join("registry-authored.json");
        std::fs::create_dir_all(authored.parent().unwrap()).unwrap();
        std::fs::write(&authored, r#"{"version":1,"projects":{}}"#).unwrap();
        let flagged = Landed {
            touched: Touched { dangers: [fleetd_land::kinds::Danger::Deletes].into_iter().collect(), paths: ["src/next.rs".into()].into_iter().collect(), ..Touched::default() },
            unread: true,
            ..Landed::plain(ChangeId("flag-2".into()), "ann".into(), Place { commit: after.clone(), tree: oid(911), parent: before }, 1_000)
        };
        let upto3 = last_seq(&log);
        log.append(now + WAIT_BACK_MS + 30, Event::Landed(flagged)).unwrap();
        clerk.tell_outs_at(upto3, now + WAIT_BACK_MS + 40).unwrap();
        let named = orders.join(format!("flagged-read-{}-{}.said", &after.as_str()[..12], now + WAIT_BACK_MS + 30));
        let heard = heard_at(&named);
        assert!(heard.said.lines[0].contains("lane tip missing") && !heard.said.lines[0].contains("run: fleet land read "));
        assert!(heard.said.lines[0].contains("readers elsewhere: 2: sib lib/jobs.rs:2, sib lib/key.py:1 —"), "the readers of the const and of the key in the other project are named, and nobody else: {:?}", heard.said.lines);

        let _ = upto;
    }

    /// danger: reached-people: a BY_ROW held red from an active fleet seat pings only the lead or wakes an @mention, or routes an outside/gone author to a nonexistent seat
    #[test]
    fn by_row_tells_known_active_author_and_falls_back_to_lead_for_outside_or_gone() {
        let landed = |c: &str, a: &str, k: u64| Landed::plain(ChangeId(c.into()), a.into(), Place { commit: oid(k), tree: oid(k + 100), parent: oid(k - 1) }, 1_000);
        let root = scratch("by-row");
        let (fh, orders, checkout) = (root.join("fleet"), root.join("orders"), root.join("toy"));
        let (gl, seats, arch) = (fh.join("_global"), fh.join("_global/fleetd-front/seats"), fh.join("_global/.state/seat-archive"));
        for d in [&seats, &arch, &checkout, &orders] { std::fs::create_dir_all(d).unwrap(); }
        let put = |p: PathBuf, v: serde_json::Value| std::fs::write(p, v.to_string()).unwrap();
        put(gl.join("registry.json"), serde_json::json!({"version": 1, "projects": {"toy": {"path": checkout, "kind": "git"}}}));
        put(gl.join("registry-authored.json"), serde_json::json!({"version": 1, "projects": {"toy": {"path": checkout}}}));
        put(gl.join("settings.json"), serde_json::json!({"land.red_cap.lead": "lead-seat"}));
        put(seats.join("lead-seat.json"), serde_json::json!({"seat": "lead-seat", "family": "claude", "project": "toy", "role": "lead"}));
        for (s, f) in [("author-a", "claude"), ("author-b", "codex"), ("gone-arch", "claude")] { put(seats.join(format!("{s}.json")), serde_json::json!({"seat": s, "family": f})); }
        put(arch.join("gone-arch.json"), serde_json::json!({"seat": "gone-arch", "ended": null}));
        put(seats.join("gone-ret.json"), serde_json::json!({"seat": "gone-ret", "family": "claude", "retired": true}));

        let log = Rows::open(&root.join("log.jsonl")).unwrap();
        let project: Project = toy_project(serde_json::json!({"reader_wait_ms": {"waited": 75_000}}));
        let out_set: take_out::Settings = toy_out(true);
        clerk!(clerk, &fh, &root, &orders, &log, &project, &out_set, &|_: &str| {});

        let (t0, test) = (20_000u64, |n: &str| TestId::try_from(["lib", "suite", n].map(String::from)).unwrap());
        let stays = |c: &str, t: u64, w: String| Event::Stays { change: ChangeId(c.into()), by: "the landing system".into(), since_ms: t, why: w, read_first: false };
        let hunted = |n: &str, k: u64, c: &str, w: String| Event::Hunted { test: test(n), first_red: oid(k), end: Ending::Held, guilty: Some(ChangeId(c.into())), why: Some(w) };
        let ha = hunted("t_a", 1, "lane/a", format!("left {BY_ROW}leave) ping @other"));
        for (i, ev) in [
            Event::Landed(landed("lane/a", "author-a", 1)), ha.clone(), ha,
            Event::Landed(landed("lane/b", &format!("author-b{}", desk::BY_HAND), 2)), stays("lane/b", t0 + 4, format!("kept {BY_ROW}leave) cc @nobody")),
            Event::Landed(landed("ext/h", "Outsider <dev@example.com>", 3)), hunted("t_e", 3, "ext/h", format!("hand {BY_ROW}only_asked)")),
            Event::Landed(landed("ext/s", "outsider", 4)), stays("ext/s", t0 + 8, format!("hand {BY_ROW}only_asked)")),
            Event::Landed(landed("lane/arch", "gone-arch", 5)), hunted("t_ar", 5, "lane/arch", format!("left {BY_ROW}leave)")),
            Event::Landed(landed("lane/ret", "gone-ret", 6)), stays("lane/ret", t0 + 12, format!("left {BY_ROW}leave)")),
            stays("lane/unk", t0 + 13, format!("left {BY_ROW}leave)")),
            Event::Hunted { test: test("t_sh"), first_red: oid(6), end: Ending::Unsteady, guilty: None, why: None },
            // A hunt that ends with no change to take out: the lead hears it once, with the job that showed the red.
            // This red came after a green, so it keeps the old words; its commit is a landed one and it passed before.
            Event::Landed(landed("lane/nc", "author-a", 7)),
            Event::Answered(Proof { check: Check::Test(test("t_nc")), place: fleetd_land::kinds::Place { commit: oid(6), tree: oid(106), parent: oid(5) }, answer: Answer::Passed, inputs: None, runner: "box-nc".into(), job: "job_nc_green".into(), started_ms: 0, ended_ms: 0, core_ms: 1 , tests_ms: 0}),
            Event::Answered(Proof { check: Check::Test(test("t_nc")), place: fleetd_land::kinds::Place { commit: oid(7), tree: oid(107), parent: oid(6) }, answer: Answer::Failed, inputs: None, runner: "box-nc".into(), job: "job_nc".into(), started_ms: 0, ended_ms: 0, core_ms: 1 , tests_ms: 0}),
            Event::Hunted { test: test("t_nc"), first_red: oid(7), end: Ending::NoChange, guilty: None, why: None },
            Event::Landed(landed("lane/once", "author-a", 8)), hunted("t_once", 8, "lane/once", format!("red at one time only, it is asked again.{SAYS}FAIL: test_answer")),
            Event::Landed(landed("lane/hour", "author-a", 9)), hunted("t_hour", 9, "lane/hour", "it waits, 5 went out within the hour".into()),
            Event::Landed(landed("lane/held", "author-a", 10)), hunted("t_held", 10, "lane/held", format!("it takes another change out itself.{SAYS}FAIL: still_red")),
            Event::Landed(landed("lane/alone", "author-a", 11)), hunted("t_alone", 11, "lane/alone", format!("it does not come out alone: a.rs b.rs.{SAYS}FAIL: clash_red")),
        ].into_iter().enumerate() { log.append(t0 + i as u64, ev).unwrap(); }

        clerk.tell_outs_at(0, t0 + 30).unwrap();
        let got: Vec<(String, String, bool, String)> = saids_in(&orders).into_iter().map(|(name, h)| (name, h.to.map_or_else(String::new, |w| w.seat), h.said.done, h.said.lines.join("\n"))).collect();
        let one = |needle: &str| { let m: Vec<_> = got.iter().filter(|(_, _, _, l)| l.contains(needle)).collect(); assert_eq!(m.len(), 1, "{needle:?}: {got:?}"); m[0] };
        let a = one("lane/a by author-a");
        assert!(a.1 == "author-a" && a.0.starts_with(&format!("stays-{}-", oid(1))) && !a.3.contains('@') && a.3.contains("(at)other"), "{a:?}");
        let b = one("lane/b stays on main");
        assert!(b.1 == "author-b" && b.0.starts_with("stays-") && !b.3.contains('@') && b.3.contains("(at)nobody"), "{b:?}");
        let eh = one("ext/h by Outsider");
        assert!(eh.1 == "lead-seat" && !eh.3.contains('@') && eh.3.contains("dev(at)example.com"), "{eh:?}");
        for n in ["ext/s stays on main", "lane/arch by gone-arch", "lane/ret stays on main", "lane/unk stays on main", "shaky: lib suite t_sh"] {
            assert_eq!(one(n).1, "lead-seat", "{n:?}: {got:?}");
        }
        let nc = one("no change turns it green");
        assert_eq!(nc.1, "lead-seat", "{nc:?}");
        assert!(nc.0.starts_with("no-change-") && nc.3.contains("lib suite t_nc") && nc.3.contains("job_nc"), "{nc:?}");
        let once = one("lane/once makes the test lib suite t_once red");
        assert!(once.1 == "author-a" && once.2 && once.3.contains("The engine is still proving it and takes it out by itself if it is proven") && once.3.contains("FAIL: test_answer") && !once.3.contains("enter its cure"), "{once:?}");
        let hour = one("lane/hour makes the test lib suite t_hour red");
        assert!(hour.1 == "author-a" && hour.2 && hour.3.contains("The engine is still proving it and takes it out by itself if it is proven") && !hour.3.contains("enter its cure"), "{hour:?}");
        let held = one("lane/held makes the test lib suite t_held red");
        assert!(held.1 == "author-a" && !held.2 && held.3.contains("Next: enter its cure, or fleet land undo lane/held WHY") && held.3.contains("FAIL: still_red"), "{held:?}");
        let alone = one("lane/alone makes the test lib suite t_alone red");
        assert!(alone.1 == "author-a" && alone.3.contains("it does not come out alone: a.rs b.rs.") && alone.3.contains("a cure on top of main") && alone.3.contains("FAIL: clash_red") && !alone.3.contains("fleet land undo"), "{alone:?}");

        // danger: reached-people: a reader who hears nothing: the lead is told at the third change in a row that nobody answered, once,
        // and again only after one was answered. One let in before its wait was over says nothing of the reader.
        let (mut at, mut n) = (t0 + 100, 20u64);
        let mut lands = |held_ms: u64, because: Option<&str>, by: Option<&str>| {
            (at, n) = (at + 1_000_000, n + 1);
            let c = Change { id: ChangeId(format!("lane/w{n}")), project: "toy".into(), author: "waited".into(), author_family: "claude".into(), tip: oid(n + 1_000), base: oid(0), asked_at_ms: at,
                read: None, through: None, message: None, because: because.map(Into::into), request: None, read_first: false, reader: None };
            let upto = log.append(at, Event::Asked(c.clone())).unwrap();
            if let Some(family) = by {
                log.append(at + 1, beat("door", words::say_no(&words::No { tip: c.tip.clone(), by: format!("by-{family}"), family: family.into(), why: "w".into(), hand: None }))).unwrap();
            }
            log.append(at + held_ms, Event::Landed(landed(&c.id.0, "waited", n))).unwrap();
            clerk.tell_outs_at(upto, at + held_ms).unwrap();
            std::fs::read_dir(&orders).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().starts_with("unread-in-a-row-waited-")).map(|e| serde_json::from_slice::<Heard>(&std::fs::read(e.path()).unwrap()).unwrap()).collect::<Vec<_>>()
        };
        assert!(lands(80_000, None, Some("codex")).is_empty() && lands(80_000, None, None).is_empty() && lands(80_000, Some("urgent"), None).is_empty() && lands(20_000, None, None).is_empty());
        let told = lands(80_000, None, Some("claude"));
        assert_eq!(told.len(), 1, "the third, and a word of the author's own family is no answer");
        let line = &told[0].said.lines[0];
        assert!(told[0].to.as_ref().is_some_and(|w| w.seat == "lead-seat") && !told[0].said.done && line.contains("3 changes of waited in a row") && line.contains("lane/w22") && !line.contains("lane/w24") && line.contains("by-codex"), "{line}");
        assert_eq!((lands(80_000, None, None).len(), lands(80_000, None, None).len()), (1, 1), "once per spell");
        assert_eq!([Some("codex"), None, None, None].map(|by| lands(80_000, None, by).len()), [1, 1, 1, 2], "one that was read arms it again");
    }



    #[test]
    fn a_reader_that_reads_nothing_for_fifteen_minutes_is_told_once() {
        let root = scratch("told-once");
        let (fh, orders, checkout) = (root.join("fleet"), root.join("orders"), root.join("toy"));
        let (gl, seats) = (fh.join("_global"), fh.join("_global/fleetd-front/seats"));
        for d in [&seats, &checkout, &orders] { std::fs::create_dir_all(d).unwrap(); }
        let put = |p: PathBuf, v: serde_json::Value| std::fs::write(p, v.to_string()).unwrap();
        put(gl.join("registry.json"), serde_json::json!({"version": 1, "projects": {"toy": {"path": checkout, "kind": "git"}}}));
        put(gl.join("registry-authored.json"), serde_json::json!({"version": 1, "projects": {"toy": {"path": checkout}}}));
        put(gl.join("settings.json"), serde_json::json!({"land.red_cap.lead": "lead-seat"}));
        put(seats.join("lead-seat.json"), serde_json::json!({"seat": "lead-seat", "family": "claude", "project": "toy", "role": "lead"}));
        let log = Rows::open(&root.join("log.jsonl")).unwrap();
        let project: Project = toy_project(serde_json::json!({"reader_wait_ms": {"waited": 75_000}}));
        let out_set: take_out::Settings = toy_out(true);
        clerk!(clerk, &fh, &root, &orders, &log, &project, &out_set, &|_: &str| {});
        // Asked at 1_000_000, 1_060_000, 1_120_000; each lands 80 s after its ask, past the wait of 75 s. The third
        // lands at 1_200_000, 200 s (3 min 20 s) after the first, so the row's oldest is not yet 15 min old: nothing rings.
        let lands = [(1u64, 1_000_000u64), (2, 1_060_000), (3, 1_120_000)];
        let mut told: Vec<Heard> = Vec::new();
        for (n, at) in lands {
            let c = Change { id: ChangeId(format!("lane/w{n}")), project: "toy".into(), author: "waited".into(), author_family: "claude".into(), tip: oid(n + 1_000), base: oid(0), asked_at_ms: at,
                read: None, through: None, message: None, because: None, request: None, read_first: false, reader: None };
            let upto = log.append(at, Event::Asked(c.clone())).unwrap();
            log.append(at + 80_000, Event::Landed(Landed::plain(c.id.clone(), "waited".into(), Place { commit: oid(n + 1_000), tree: oid(n + 1_100), parent: oid(n) }, at))).unwrap();
            clerk.tell_outs_at(upto, at + 80_000).unwrap();
            told = std::fs::read_dir(&orders).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().starts_with("unread-in-a-row-waited-")).map(|e| serde_json::from_slice::<Heard>(&std::fs::read(e.path()).unwrap()).unwrap()).collect();
        }
        assert!(told.is_empty(), "the row's oldest is not yet 15 min old, so nothing rings");
        // A fourth lands 16 min after the first: now the row's oldest is 15 min or older, and the lead is told once.
        let (n, at) = (4u64, 1_960_000u64);
        let c = Change { id: ChangeId(format!("lane/w{n}")), project: "toy".into(), author: "waited".into(), author_family: "claude".into(), tip: oid(n + 1_000), base: oid(0), asked_at_ms: at,
            read: None, through: None, message: None, because: None, request: None, read_first: false, reader: None };
        let upto = log.append(at, Event::Asked(c.clone())).unwrap();
        log.append(at + 80_000, Event::Landed(Landed::plain(c.id.clone(), "waited".into(), Place { commit: oid(n + 1_000), tree: oid(n + 1_100), parent: oid(n) }, at))).unwrap();
        clerk.tell_outs_at(upto, at + 80_000).unwrap();
        told = std::fs::read_dir(&orders).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().starts_with("unread-in-a-row-waited-")).map(|e| serde_json::from_slice::<Heard>(&std::fs::read(e.path()).unwrap()).unwrap()).collect();
        assert_eq!(told.len(), 1, "told once when the row's oldest landed 15 min or more before this landing");
        let line = &told[0].said.lines[0];
        assert!(told[0].to.as_ref().is_some_and(|w| w.seat == "lead-seat") && !told[0].said.done && line.contains("4 changes of waited in a row"), "{line}");
        // The notice names the changes of the row, the first three of which landed inside the 15 minutes.
        assert!(line.contains("lane/w1") && line.contains("lane/w2") && line.contains("lane/w3"), "{line}");
        // The notice is keyed on the FIRST commit of the row, so one silence is told once: a start again reads the same.
        let names: Vec<String> = std::fs::read_dir(&orders).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n.starts_with("unread-in-a-row-waited-")).collect();
        assert_eq!(names.len(), 1, "one notice, keyed on the first commit of the row: {names:?}");
    // A change read AFTER its landing still ends the row of unread ones, so nothing rings: both doors of a late read,
    // `fleet land read` naming the lane's tip and `fleet land unread` the commit on main.
    {
            // Both doors of a late read: `fleet land read` names the lane's tip, `fleet land unread` the commit on main.
            for (tag, unread_door) in [("read-after", false), ("read-after-unread-door", true)] {
            let root = scratch(tag);
            let (fh, orders, checkout) = (root.join("fleet"), root.join("orders"), root.join("toy"));
            let (gl, seats) = (fh.join("_global"), fh.join("_global/fleetd-front/seats"));
            for d in [&seats, &checkout, &orders] { std::fs::create_dir_all(d).unwrap(); }
            let put = |p: PathBuf, v: serde_json::Value| std::fs::write(p, v.to_string()).unwrap();
            put(gl.join("registry.json"), serde_json::json!({"version": 1, "projects": {"toy": {"path": checkout, "kind": "git"}}}));
            put(gl.join("registry-authored.json"), serde_json::json!({"version": 1, "projects": {"toy": {"path": checkout}}}));
            put(gl.join("settings.json"), serde_json::json!({"land.red_cap.lead": "lead-seat"}));
            put(seats.join("lead-seat.json"), serde_json::json!({"seat": "lead-seat", "family": "claude", "project": "toy", "role": "lead"}));
            let log = Rows::open(&root.join("log.jsonl")).unwrap();
            let project: Project = toy_project(serde_json::json!({"reader_wait_ms": {"waited": 75_000}}));
            let out_set: take_out::Settings = toy_out(true);
            clerk!(clerk, &fh, &root, &orders, &log, &project, &out_set, &|_: &str| {});
            // Three landings, each past its wait and unread at landing time; the second is read after its landing.
            let mut at = 0u64;
            for (n, read) in [(1u64, None), (2, Some(("by-codex", "codex"))), (3, None)] {
                at += 1_000_000;
                let c = Change { id: ChangeId(format!("lane/w{n}")), project: "toy".into(), author: "waited".into(), author_family: "claude".into(), tip: oid(n + 1_000), base: oid(0), asked_at_ms: at,
                    read: None, through: None, message: None, because: None, request: None, read_first: false, reader: None };
                let upto = log.append(at, Event::Asked(c.clone())).unwrap();
                log.append(at + 80_000, Event::Landed(Landed::plain(c.id.clone(), "waited".into(), Place { commit: oid(n + 2_000), tree: oid(n + 1_100), parent: oid(n) }, at))).unwrap();
                if let Some((by, family)) = read {
                    let read = if unread_door {
                        let main = oid(n + 2_000);
                        Event::ReadAfter { change: main.clone(), commits: vec![main], by: by.into(), family: family.into(), fix: None, why: String::new() }
                    } else {
                        Event::Read { tip: c.tip.clone(), by: by.into(), family: family.into(), said: None, why: None }
                    };
                    log.append(at + 80_000 + 1, read).unwrap();
                }
                clerk.tell_outs_at(upto, at + 80_000).unwrap();
                let told = std::fs::read_dir(&orders).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().starts_with("unread-in-a-row-waited-")).count();
                assert_eq!(told, 0, "a read after the landing ends the row, so nothing rings ({tag}, change {n})");
            }
            }
    }

    }

    #[test]
    fn a_red_from_before_the_first_landing_is_told_plainly_and_its_cure_named_once() {
        let landed = |c: &str, k: u64| Landed::plain(ChangeId(c.into()), "ann".into(), Place { commit: oid(k), tree: oid(k + 100), parent: oid(k - 1) }, 1_000);
        let test = |n: &str| TestId::try_from(["lib", "suite", n].map(String::from)).unwrap();
        let answered = |n: &str, k: u64, a: Answer, job: &str| Event::Answered(Proof {
            check: Check::Test(test(n)), place: fleetd_land::kinds::Place { commit: oid(k), tree: oid(k + 100), parent: oid(k - 1) },
            answer: a, inputs: None, runner: "box".into(), job: job.into(), started_ms: 0, ended_ms: 0, core_ms: 1, tests_ms: 0 });
        let root = scratch("red-before-fleet");
        let (fh, orders) = (root.join("fleet"), root.join("orders"));
        for d in [&fh, &fh.join("_global"), &orders] { std::fs::create_dir_all(d).unwrap(); }
        let log = Rows::open(&root.join("log.jsonl")).unwrap();
        let project: Project = toy_project(serde_json::json!({}));
        let out_set: take_out::Settings = toy_out(false);
        let said = Mutex::new(Vec::new());
        let say = |l: &str| said.lock().unwrap().push(l.to_owned());
        clerk!(clerk, &fh, &root, &orders, &log, &project, &out_set, &say);

        let t0 = 20_000u64;
        // The first change Fleet landed; the test was never green and its hunt found nothing to take out.
        log.append(t0, Event::Landed(landed("lane/first", 1))).unwrap();
        log.append(t0 + 1, answered("t_own", 1, Answer::Failed, "job_red1")).unwrap();
        log.append(t0 + 2, answered("t_own", 1, Answer::Failed, "job_red2")).unwrap();
        // The hunt's ask on the commit before the first change Fleet landed failed there too: red before Fleet is proven.
        log.append(t0 + 3, Event::Answered(Proof { check: Check::Test(test("t_own")), place: fleetd_land::kinds::Place { commit: oid(0), tree: oid(100), parent: oid(0) }, answer: Answer::Failed, inputs: None, runner: "box".into(), job: "job_before".into(), started_ms: 0, ended_ms: 0, core_ms: 1, tests_ms: 0 })).unwrap();
        let upto = log.append(t0 + 3, Event::Hunted { test: test("t_own"), first_red: oid(1), end: Ending::NoChange, guilty: None, why: None }).unwrap();
        clerk.tell_outs_at(0, t0 + 10).unwrap();
        let got = saids_in(&orders);
        let red = got.iter().find(|(n, _)| n.starts_with("red-before-fleet-")).unwrap_or_else(|| panic!("the plain line: {got:?}"));
        let line = &red.1.said.lines[0];
        assert!(red.1.to.is_some() && line.contains("lib suite t_own") && line.contains("red before the first change Fleet landed")
            && line.contains("Nothing is taken out") && line.contains("fleet land heads") && line.contains("job_red"), "{line}");
        assert!(!said.lock().unwrap().iter().any(|l| l.contains("Main stays red")), "{:?}", said.lock().unwrap());

        // A later change turns it green: one line names it.
        log.append(t0 + 4, Event::Landed(landed("lane/cure", 2))).unwrap();
        log.append(t0 + 5, answered("t_own", 2, Answer::Passed, "job_green1")).unwrap();
        log.append(t0 + 6, answered("t_own", 2, Answer::Passed, "job_green2")).unwrap();
        log.append(t0 + 7, Event::Hunted { test: test("t_own"), first_red: oid(1), end: Ending::Cured, guilty: None,
            why: Some(format!("{GREEN_ON}{}, so it was not hunted. It stays open", oid(2))) }).unwrap();
        clerk.tell_outs_at(upto, t0 + 20).unwrap();
        let got = saids_in(&orders);
        let green = got.iter().find(|(n, _)| n.starts_with("green-")).unwrap_or_else(|| panic!("the green line: {got:?}"));
        let line = &green.1.said.lines[0];
        assert!(line.contains("lib suite t_own") && line.contains("green again") && line.contains("lane/cure") && line.contains("red before the first change Fleet landed"), "{line}");

        // A start again while main is green says nothing of the old red, in its log or its files.
        clerk!(clerk2, &fh, &root, &orders, &log, &project, &out_set, &say);
        let before = said.lock().unwrap().len();
        let names: BTreeSet<String> = got.iter().map(|(n, _)| n.clone()).collect();
        clerk2.tell_outs_at(0, t0 + 30).unwrap();
        let news = said.lock().unwrap()[before..].to_vec();
        assert!(news.iter().all(|l| !l.contains("t_own") && !l.contains("stays red")), "{news:?}");
        let after: BTreeSet<String> = saids_in(&orders).into_iter().map(|(n, _)| n).collect();
        assert_eq!(after, names, "a start again writes no new word of the old red");
    }

    #[test]
    fn a_never_green_red_says_before_only_where_the_ask_before_the_first_landing_failed() {
        let landed = |c: &str, k: u64| Landed::plain(ChangeId(c.into()), "ann".into(), Place { commit: oid(k), tree: oid(k + 100), parent: oid(k - 1) }, 1_000);
        let test = |n: &str| TestId::try_from(["lib", "suite", n].map(String::from)).unwrap();
        let answered = |n: &str, k: u64, a: Answer, job: &str| Event::Answered(Proof {
            check: Check::Test(test(n)), place: fleetd_land::kinds::Place { commit: oid(k), tree: oid(k + 100), parent: oid(k - 1) },
            answer: a, inputs: None, runner: "box".into(), job: job.into(), started_ms: 0, ended_ms: 0, core_ms: 1, tests_ms: 0 });
        // `before`: the answer the hunt's ask on the commit before the first change Fleet landed left, if any.
        let scenario = |name: &str, before: Option<Answer>| {
            let root = scratch(name);
            let (fh, orders) = (root.join("fleet"), root.join("orders"));
            for d in [&fh, &fh.join("_global"), &orders] { std::fs::create_dir_all(d).unwrap(); }
            let log = Rows::open(&root.join("log.jsonl")).unwrap();
            let project: Project = toy_project(serde_json::json!({}));
            let out_set: take_out::Settings = toy_out(false);
            let said = Mutex::new(Vec::new());
            let say = |l: &str| said.lock().unwrap().push(l.to_owned());
            clerk!(clerk, &fh, &root, &orders, &log, &project, &out_set, &say);
            let t0 = 20_000u64;
            log.append(t0, Event::Landed(landed("lane/first", 1))).unwrap();
            if let Some(a) = before {
                log.append(t0 + 1, Event::Answered(Proof { check: Check::Test(test("t_own")), place: fleetd_land::kinds::Place { commit: oid(0), tree: oid(100), parent: oid(0) }, answer: a, inputs: None, runner: "box".into(), job: "job_before".into(), started_ms: 0, ended_ms: 0, core_ms: 1, tests_ms: 0 })).unwrap();
            }
            log.append(t0 + 2, answered("t_own", 1, Answer::Failed, "job_red1")).unwrap();
            log.append(t0 + 3, answered("t_own", 1, Answer::Failed, "job_red2")).unwrap();
            let upto = log.append(t0 + 4, Event::Hunted { test: test("t_own"), first_red: oid(1), end: Ending::NoChange, guilty: None, why: None }).unwrap();
            clerk.tell_outs_at(0, t0 + 10).unwrap();
            log.append(t0 + 5, Event::Landed(landed("lane/cure", 2))).unwrap();
            log.append(t0 + 6, answered("t_own", 2, Answer::Passed, "job_green1")).unwrap();
            log.append(t0 + 7, answered("t_own", 2, Answer::Passed, "job_green2")).unwrap();
            log.append(t0 + 8, Event::Hunted { test: test("t_own"), first_red: oid(1), end: Ending::Cured, guilty: None,
                why: Some(format!("{GREEN_ON}{}, so it was not hunted. It stays open", oid(2))) }).unwrap();
            clerk.tell_outs_at(upto, t0 + 20).unwrap();
            saids_in(&orders)
        };
        let lines_of = |got: &[(String, Heard)]| {
            let red = got.iter().find(|(n, _)| n.starts_with("no-change-") || n.starts_with("red-before-fleet-")).unwrap_or_else(|| panic!("the plain line: {got:?}"));
            let green = got.iter().find(|(n, _)| n.starts_with("green-")).unwrap_or_else(|| panic!("the green line: {got:?}"));
            (red.1.said.lines[0].clone(), green.1.said.lines[0].clone())
        };

        // No answer on the commit before the first change Fleet landed: what is known, no more.
        let (red, green) = lines_of(&scenario("never-green-unknown", None));
        for line in [&red, &green] {
            assert!(line.contains("lib suite t_own") && line.contains("already red at the first change Fleet landed")
                && line.contains("nothing before it was tried") && !line.contains("red before the first change Fleet landed"), "{line}");
        }

        // A pass there: it was green before the first change Fleet landed — still no "before".
        let (red, green) = lines_of(&scenario("never-green-green-before", Some(Answer::Passed)));
        for line in [&red, &green] {
            assert!(line.contains("lib suite t_own") && line.contains("green on the commit before the first change Fleet landed")
                && !line.contains("red before the first change Fleet landed"), "{line}");
        }
    }

    /// danger: reached-people: a first red whose words name no file and whose suspects touched no test crate said
    /// "No suspect of it is known" while `fleet land heads` named them.
    #[test]
    fn a_red_whose_words_and_crate_name_none_still_names_its_suspects() {
        let landed = |change: &str, author: &str, commit: u64, paths: &[&str]| Landed {
            touched: Touched { paths: paths.iter().map(|p| p.to_string()).collect(), ..Touched::default() },
            ..Landed::plain(ChangeId(change.into()), author.into(), Place { commit: oid(commit), tree: oid(commit + 100), parent: oid(commit - 1) }, 1_000)
        };
        let root = scratch("red-suspects");
        let (fh, orders) = (root.join("fleet"), root.join("orders"));
        for d in [&fh, &fh.join("_global"), &orders] { std::fs::create_dir_all(d).unwrap(); }
        let log = Rows::open(&root.join("log.jsonl")).unwrap();
        let project: Project = toy_project(serde_json::json!({}));
        let out_set: take_out::Settings = toy_out(true);
        clerk!(clerk, &fh, &root, &orders, &log, &project, &out_set, &|_: &str| {});

        let test = |n: &str| TestId::try_from(["shop", "suite", n].map(String::from)).unwrap();
        let red = |n: &str, first_red: u64, suspects: Vec<ChangeId>, line: &str| (heads::OpenRed {
            test: test(n), first_red: oid(first_red), since_ms: 0, last_green: None, suspects, job: String::new(), ended: None, guilty: None, kept_by: None, fails: 2,
        }, heads::RedWords { line: line.into(), diff: Default::default() });
        let mut state = RedSaid::open(&orders);
        // bad touched only product code: the words name no file and it touched no test crate, yet it is a suspect.
        state.landeds.insert(ChangeId("bad".into()), landed("bad", "ann", 1, &["src/product.py"]));
        let (r1, s1) = red("one", 1, vec![ChangeId("bad".into())], "the answer is wrong");
        clerk.tell_one(&mut state, &r1, &s1, None);
        // gone is a suspect main has no landing of: there is still no name to give.
        let (r2, s2) = red("two", 2, vec![ChangeId("gone".into())], "another wrong");
        clerk.tell_one(&mut state, &r2, &s2, None);

        let saids: Vec<Heard> = saids_in(&orders).into_iter().map(|(_, h)| h).collect();
        assert_eq!(saids.len(), 2, "{saids:?}");
        let named = saids.iter().find(|h| h.said.lines.iter().any(|l| l.contains("they are bad"))).expect("the known suspect is named");
        assert!(named.to.as_ref().is_some_and(|w| w.seat == "ann"), "{named:?}");
        assert!(named.said.lines[0].contains("not yet known which"), "{named:?}");
        let none = saids.iter().find(|h| h.said.lines.iter().any(|l| l.contains("No suspect of it is known"))).expect("the unknown one still says so");
        assert!(none.to.as_ref().is_some_and(|w| w.seat == "toy"), "{none:?}");
    }

    #[test]
    fn a_start_again_answers_with_the_private_names_lines_too() {
        let root = scratch("left-names");
        // The store is a real repository: private_names reads the manifest out of the landing's own commit, and the
        // judge out of its parent's. This parent has no judge, so the line it leaves is the "not looked at" one —
        // still a line only private_names writes, which is what left_over must carry.
        let store = root.join("store");
        std::fs::create_dir_all(store.join("export")).unwrap();
        let git = |args: &[&str]| git_at(&store, args);
        git(&["init", "-q", "-b", "main"]);
        std::fs::write(store.join("one.txt"), "one\n").unwrap();
        let parent = Oid::try_from(commit_all(&store, "one")).unwrap();
        std::fs::write(store.join("export/manifest.json"), r#"{"author":{"name":"t","email":"t@example.invalid"},"max_file_bytes":9,"include":[{"path":"src/","why":"w"}],"exclude":[{"path":"ours/","why":"w"}]}"#).unwrap();
        let commit = Oid::try_from(commit_all(&store, "two")).unwrap();

        let (fh, orders) = (root.join("fleet"), root.join("orders"));
        for d in [&fh, &fh.join(desk::DIR), &orders] { std::fs::create_dir_all(d).unwrap(); }
        let log = Rows::open(&root.join("log.jsonl")).unwrap();
        let project: Project = toy_project(serde_json::json!({}));
        let out_set: take_out::Settings = toy_out(false);
        clerk!(clerk, &fh, &store, &orders, &log, &project, &out_set, &|_: &str| {});

        // The change was handed in and judged before this process began: its answer is the start again's to write.
        let t0 = 10_000u64;
        let change = Change { project: "toy".into(), base: oid(80), asked_at_ms: t0, ..change("names/left", &oid(210)) };
        let landed = Landed {
            touched: Touched { paths: ["src/a".to_string()].into_iter().collect(), ..Touched::default() },
            ..Landed::plain(ChangeId("names/left".into()), "ann".into(), Place { commit: commit.clone(), tree: commit, parent }, 1_000)
        };
        log.append(t0, Event::Asked(change)).unwrap();
        log.append(t0 + 1, Event::Landed(landed)).unwrap();
        let asked = Asked { from: root.clone(), branch: "names/left".into(), tip: oid(210), base: oid(80), author: "ann".into(), author_family: "claude".into(), message: None, because: None, request: None, read_first: false, reader: None };
        let taken = orders.join("names-left.taken");
        std::fs::write(&taken, serde_json::to_vec(&Paper::Hand(Asks::Enter { project: "toy".into(), asked })).unwrap()).unwrap();
        clerk.left_over().unwrap();
        let heard = heard_at(&orders.join("names-left.said"));
        assert!(heard.said.done, "the start again answers the landed change: {:?}", heard.said.lines);
        assert!(heard.said.lines.iter().any(|l| l.contains("private projects' names")), "left_over must carry the private-names lines the live answer carries: {:?}", heard.said.lines);
    }


    #[test]
    fn renamed_agent_stand_seat_resolves_old_chat_name() {
        let home = std::env::temp_dir().join(format!("stand-seat-renamed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join("_global/.state")).unwrap();
        std::fs::write(
            home.join("_global/.state/actors.json"),
            r#"{"by_name":{"old-stand":"a1"},"actors":{"a1":{"canonical_name":"new-stand"}}}"#,
        ).unwrap();
        let got = seat_in(&home, Some("old-stand"));
        let _ = std::fs::remove_dir_all(&home);
        assert_eq!(got, "new-stand", "stand::seat must resolve old FLEET_CHAT_NAME through lineage");
    }

    #[test]
    fn tell_unread_skips_cured_findings_preserves_ledger_on_write_error_and_keeps_stable_key() {
        let root = scratch("tell-unread-bugs");
        let store = root.join("store");
        std::fs::create_dir_all(&store).unwrap();
        git_at(&store, &["init", "-q", "-b", "main"]);
        std::fs::write(store.join("a.txt"), "one\n").unwrap();
        let c1 = Oid::try_from(commit_all(&store, "add a")).unwrap();
        std::fs::write(store.join("a.txt"), "two\n").unwrap();
        let c2 = Oid::try_from(commit_all(&store, &format!("fix: cures {}", &c1.as_str()[..12]))).unwrap();
        std::fs::write(store.join("b.txt"), "three\n").unwrap();
        let c3 = Oid::try_from(commit_all(&store, "add b")).unwrap();
        let _ = c2;

        let (fh, orders) = (root.join("fleet"), root.join("orders"));
        for d in [&fh, &fh.join(desk::DIR), &orders] { std::fs::create_dir_all(d).unwrap(); }
        let log = Rows::open(&desk::log_of(&fh, "toy")).unwrap();
        let settings = serde_json::json!({
            "unread": {
                "repo": store,
                "main": "main",
                "since_ms": 0,
                "first": [],
                "last": [],
                "families": [["ann", "f"], ["cy", "g"]],
                "wide": 10,
                "hold_ms": 60_000,
                "due_ms": 60_000,
                "at_once": 50,
                "fill_ms": 10_000
            }
        });
        std::fs::write(fh.join(desk::DIR).join("toy.json"), settings.to_string()).unwrap();

        let project: Project = toy_project(serde_json::json!({}));
        let out_set: take_out::Settings = toy_out(false);
        clerk!(clerk, &fh, &store, &orders, &log, &project, &out_set, &|_: &str| {});

        // 1) A 5 h old finding on c1 whose cure c2 is ALREADY on main must NOT wake the lead.
        let five_h_ago = Wall.now_ms() - 5 * 3_600_000;
        log.append(five_h_ago, Event::ReadAfter {
            change: c1.clone(), commits: vec![c1.clone()], by: "cy".into(), family: "g".into(), fix: None, why: "breaks A".into(),
        }).unwrap();
        clerk.tell_unread().unwrap();
        assert!(saids_in(&orders).is_empty(), "already-cured finding c1 must not wake the lead: {:?}", saids_in(&orders));

        // 2) A 5 h old uncured finding on c3: if writing unread-told.json fails, in-memory unread_told must NOT be poisoned.
        log.append(five_h_ago, Event::ReadAfter {
            change: c3.clone(), commits: vec![c3.clone()], by: "cy".into(), family: "g".into(), fix: None, why: "breaks B".into(),
        }).unwrap();
        let ledger_path = orders.join("unread-told.json");
        std::fs::create_dir(&ledger_path).unwrap();
        assert!(clerk.tell_unread().is_err(), "writing over a directory must error");
        std::fs::remove_dir(&ledger_path).unwrap();
        clerk.tell_unread().unwrap();
        let first_saids = saids_in(&orders);
        assert_eq!(first_saids.len(), 1, "retry after transient write error must still tell the lead: {first_saids:?}");
        let key_at_5h = first_saids[0].0.clone();

        // 3) If the ledger is lost an hour later, the row key stays the same so room dedup still holds.
        let _ = std::fs::remove_file(&ledger_path);
        for (stem, _) in &first_saids {
            let _ = std::fs::remove_file(orders.join(format!("{stem}.said")));
        }
        clerk.unread_told.lock().unwrap().clear();
        let six_h_ago = Wall.now_ms() - 6 * 3_600_000;
        log.append(six_h_ago, Event::ReadAfter {
            change: c3.clone(), commits: vec![c3.clone()], by: "cy".into(), family: "g".into(), fix: None, why: "breaks B".into(),
        }).unwrap();
        clerk.tell_unread().unwrap();
        let second_saids = saids_in(&orders);
        assert_eq!(second_saids.len(), 1, "{second_saids:?}");
        assert_eq!(second_saids[0].0, key_at_5h, "dedup key must not change as age in hours ticks up");
    }
}
