//! A `fab work list` never walks on the front's thread. Its walk runs on a thread of its own, through the resident's kept
//! git answers (`crate::kept`), and the read waits for it until `work.board_reply_margin_ms` before work.list's deadline.
//! A walk that answers in time is the answer, fresh. One that does not runs on to its end and keeps its board for the
//! reads after it, while this read answers inside its budget: the last board walked for the same question, marked STALE
//! with its age, for up to `work.board_kept_s` plus `work.board_stale_max_s` after that walk began; a `--json` read
//! only while the custody book is the one that board read, so a claim or release is never hidden from a machine reader.
//! With no such board it answers the warming line, UNKNOWN. Either way the answer names the walk that holds the
//! resident (what, for whom, since when), so a holder that never lets go is seen, never inferred.

use crate::board::{self, Env, Resident};
use crate::settings::Settings;
use fleetd_infra::pyjson::{self, PyJson};
use std::collections::HashMap;
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

pub(crate) const BUILD_MAX: usize = 4;
const KEEP_MAX: usize = 64;
/// The stride a reader waiting for the resident checks it again.
const POLL: Duration = Duration::from_millis(5);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Answer {
    pub stdout: String,
    pub stderr: String,
    pub code: i32,
}

impl Answer {
    fn of(say: &crate::verbs::Say) -> Answer {
        Answer { stdout: say.stdout(), stderr: say.stderr(), code: say.code }
    }

    fn fail(code: i32, line: &str) -> Answer {
        Answer { stdout: String::new(), stderr: format!("{line}\n"), code }
    }
}

/// Who holds the resident: what it is doing, and since when (wall clock for the line, monotonic for its age).
#[derive(Clone)]
struct Holder {
    what: String,
    since: f64,
    at: Instant,
}

/// The resident, held; the holder record goes when it is let go.
pub(crate) struct Held<'a> {
    guard: MutexGuard<'a, Option<Resident>>,
    gate: &'a Gate,
}

impl Deref for Held<'_> {
    type Target = Option<Resident>;
    fn deref(&self) -> &Self::Target {
        &self.guard
    }
}

impl DerefMut for Held<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.guard
    }
}

impl Drop for Held<'_> {
    fn drop(&mut self) {
        *lock(&self.gate.holder) = None;
    }
}

/// One board walk, which the read that started it and any read that joins it wait on.
#[derive(Default)]
struct Build {
    /// It holds the resident now: a read arriving after this joins no answer begun before it.
    walking: AtomicBool,
    done: Mutex<Option<Answer>>,
    ended: Condvar,
}

impl Build {
    fn wait(&self, wait: Duration) -> Option<Answer> {
        let until = Instant::now() + wait;
        let mut done = lock(&self.done);
        loop {
            if let Some(answer) = done.as_ref() {
                return Some(answer.clone());
            }
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return None;
            }
            done = self.ended.wait_timeout(done, left).unwrap_or_else(|e| e.into_inner()).0;
        }
    }
}

type Key = (String, Option<String>, Vec<String>);
/// The custody book's identity, `(dev, ino, size, mtime ns, ctime ns)`, None when absent or unreadable.
type BookStat = Option<(u64, u64, u64, i64, i64)>;

/// The last board a question was answered, from a walk that ended exit 0.
struct Board {
    answer: Answer,
    /// When its walk began: wall clock for the line, monotonic for its age.
    as_of: f64,
    began: Instant,
    book: BookStat,
}

#[derive(Default)]
struct Book {
    boards: HashMap<Key, Board>,
    /// The newest walk per question, and how many are in flight in all.
    builds: HashMap<Key, Arc<Build>>,
    live: usize,
}

/// The lane board's resident and its walks (one per duty).
#[derive(Default)]
pub(crate) struct Gate {
    resident: Mutex<Option<Resident>>,
    holder: Mutex<Option<Holder>>,
    book: Mutex<Book>,
}

fn book_stat(duty: &Env, st: &Settings) -> BookStat {
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::symlink_metadata(duty.root().join(&st.claims_file)).ok()?;
    Some((m.dev(), m.ino(), m.size(), m.mtime() * 1_000_000_000 + m.mtime_nsec(), m.ctime() * 1_000_000_000 + m.ctime_nsec()))
}

impl Gate {
    fn mark<'a>(&'a self, guard: MutexGuard<'a, Option<Resident>>, what: &str) -> Held<'a> {
        *lock(&self.holder) = Some(Holder { what: what.to_owned(), since: crate::clock::now(), at: Instant::now() });
        Held { guard, gate: self }
    }

    pub(crate) fn hold_within(&self, wait: Duration, what: &str) -> Result<Held<'_>, String> {
        let until = Instant::now() + wait;
        loop {
            match self.resident.try_lock() {
                Ok(guard) => return Ok(self.mark(guard, what)),
                Err(std::sync::TryLockError::Poisoned(p)) => return Ok(self.mark(p.into_inner(), what)),
                Err(std::sync::TryLockError::WouldBlock) => {}
            }
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(self.held_by());
            }
            std::thread::sleep(POLL.min(left));
        }
    }

    /// The resident, waited for as long as it takes: a walk on its own thread, which no caller is waiting on past its
    /// budget.
    pub(crate) fn hold(&self, what: &str) -> Held<'_> {
        let guard = self.resident.lock().unwrap_or_else(|e| e.into_inner());
        self.mark(guard, what)
    }

    /// Who holds the resident now, and since when.
    pub(crate) fn held_by(&self) -> String {
        match lock(&self.holder).as_ref() {
            Some(h) => format!("{}, since {} ({:.1}s)", h.what, crate::clock::iso(h.since), h.at.elapsed().as_secs_f64()),
            None => "a reader that has just let go".to_owned(),
        }
    }

    /// `fab work list ARGS` in `cwd` for `actor`, answered within `left` (see the module header).
    pub(crate) fn list(self: &Arc<Self>, duty: &Env, st: &Settings, args: &[String], cwd: &str, actor: Option<&str>, left: Duration) -> Answer {
        if let Some(say) = board::stops(args) {
            return Answer::of(&say);
        }
        let key: Key = (cwd.to_owned(), actor.map(str::to_owned), args.to_vec());
        let book = book_stat(duty, st);
        let wait = left.saturating_sub(st.board.reply_margin);
        let started = Instant::now();
        if let Some(answer) = self.build(&key, duty, st).and_then(|b| b.wait(wait)) {
            return answer;
        }
        let waited = started.elapsed();
        let held_by = self.held_by();
        let book_now = lock(&self.book);
        if let Some(board) = book_now.boards.get(&key) {
            let json = args.iter().any(|a| a == "--json");
            let age = board.began.elapsed();
            if age <= st.board.stale_for && (!json || board.book == book) {
                return stale(board, age, waited, &held_by);
            }
        }
        Answer::fail(1, &board::warming(waited, &held_by))
    }

    /// The walk this read waits on: the one for its question not yet walking, or one started now; None when
    /// `BUILD_MAX` are in flight or no thread starts.
    fn build(self: &Arc<Self>, key: &Key, duty: &Env, st: &Settings) -> Option<Arc<Build>> {
        let build = {
            let mut book = lock(&self.book);
            if let Some(b) = book.builds.get(key).filter(|b| !b.walking.load(Ordering::Acquire)) {
                return Some(Arc::clone(b));
            }
            if book.live >= BUILD_MAX {
                return None;
            }
            let build = Arc::new(Build::default());
            book.builds.insert(key.clone(), Arc::clone(&build));
            book.live += 1;
            build
        };
        let walk = Walk { gate: Arc::clone(self), key: key.clone(), build: Arc::clone(&build) };
        let (duty, st) = (duty.clone(), st.clone());
        match std::thread::Builder::new().name("fleetd-board-walk".into()).spawn(move || walk.run(&duty, &st)) {
            Ok(_) => Some(build),
            // The walk was dropped unrun, and its drop took it off the book.
            Err(_) => None,
        }
    }
}

/// One walk on its own thread; dropped (ended, panicked or never started), it leaves the book.
struct Walk {
    gate: Arc<Gate>,
    key: Key,
    build: Arc<Build>,
}

impl Walk {
    fn run(&self, duty: &Env, st: &Settings) {
        let (cwd, actor, args) = &self.key;
        let what = format!("work.list for {} over {cwd}", actor.as_deref().unwrap_or("a caller no seat holds"));
        let mut held = self.gate.hold(&what);
        self.build.walking.store(true, Ordering::Release);
        let (as_of, began, book) = (crate::clock::now(), Instant::now(), book_stat(duty, st));
        let resident = held.get_or_insert_with(|| Resident::new(st));
        let answer = Answer::of(&board::list(duty, resident, st, args, cwd, actor.as_deref()));
        drop(held);
        if answer.code == 0 {
            let mut kept = lock(&self.gate.book);
            kept.boards.retain(|_, b| b.began.elapsed() <= st.board.stale_for);
            if kept.boards.len() >= KEEP_MAX && !kept.boards.contains_key(&self.key) {
                if let Some(oldest) = kept.boards.iter().min_by_key(|(_, b)| b.began).map(|(k, _)| k.clone()) {
                    kept.boards.remove(&oldest);
                }
            }
            kept.boards.insert(self.key.clone(), Board { answer: answer.clone(), as_of, began, book });
        }
        *lock(&self.build.done) = Some(answer);
        self.build.ended.notify_all();
    }
}

impl Drop for Walk {
    fn drop(&mut self) {
        let mut book = lock(&self.gate.book);
        book.live = book.live.saturating_sub(1);
        if book.builds.get(&self.key).is_some_and(|b| Arc::ptr_eq(b, &self.build)) {
            book.builds.remove(&self.key);
        }
    }
}

/// The last good board, marked STALE: one stderr line, and a `--json` board's own `stale` member.
fn stale(board: &Board, age: Duration, waited: Duration, held_by: &str) -> Answer {
    let as_of = crate::clock::iso(board.as_of);
    let age_s = age.as_secs();
    let line = format!(
        "fab work: lane board STALE — the last board walked for this read, as of {as_of} ({age_s}s old): {held_by} holds the board's kept git answers, and this read's own walk did not end in the {}ms it waited; ask again for a fresh one",
        waited.as_millis()
    );
    let mut answer = board.answer.clone();
    if let Some(mut doc) = pyjson::loads(answer.stdout.trim_end()).filter(|d| matches!(d, PyJson::Object(_))) {
        doc.set("stale", PyJson::obj([("as_of", PyJson::str(&as_of)), ("age_s", PyJson::int(age_s as i64)), ("held_by", PyJson::str(held_by))]));
        answer.stdout = format!("{}\n", pyjson::dumps_spaced(&doc));
    }
    answer.stderr.push_str(&line);
    answer.stderr.push('\n');
    answer
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_held_resident_names_its_holder_and_lets_go_of_the_record_when_dropped() {
        let gate = Gate::default();
        let held = gate.hold_within(Duration::ZERO, "work.claim for seat-x").unwrap();
        let why = gate.hold_within(Duration::from_millis(20), "work.list for seat-y").err().unwrap();
        assert!(why.starts_with("work.claim for seat-x, since ") && why.ends_with("s)"), "{why}");
        drop(held);
        assert_eq!(gate.held_by(), "a reader that has just let go");
        assert!(gate.hold_within(Duration::ZERO, "work.list for seat-y").is_ok());
    }

    #[test]
    fn a_stale_json_board_carries_its_age_and_holder_and_every_member_it_had() {
        let board = Board {
            answer: Answer { stdout: "{\"seat\": \"seat-x\", \"lanes\": []}\n".into(), stderr: String::new(), code: 0 },
            as_of: 0.0,
            began: Instant::now(),
            book: None,
        };
        let said = stale(&board, Duration::from_secs(7), Duration::from_millis(1400), "work.list for seat-y, since x (7.0s)");
        assert_eq!(said.code, 0);
        assert_eq!(
            said.stdout,
            "{\"seat\": \"seat-x\", \"lanes\": [], \"stale\": {\"as_of\": \"1970-01-01T00:00:00Z\", \"age_s\": 7, \"held_by\": \"work.list for seat-y, since x (7.0s)\"}}\n"
        );
        assert!(said.stderr.contains("STALE") && said.stderr.contains("(7s old)") && said.stderr.contains("1400ms"), "{}", said.stderr);
    }
}
