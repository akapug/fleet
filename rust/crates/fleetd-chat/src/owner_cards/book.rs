//! One ledger of the owner's queue, folded last row per id: his cards, or his asks. Every reader of his cards goes through
//! this one fold, and it is kept beside the record ([`fleetd_infra::folds`], as the task record's is), so a reader that starts
//! reads what was appended since and never the whole history. The sealed record stays the proof: a kept fold that does not
//! match it in any way is not used, and the record is read whole as if there were none.

use super::py;
use fleetd_infra::folds::{self, Keep, Proof};
use fleetd_infra::fs::{chain, LockGuard};
use fleetd_infra::ledger::{Bounds, Fault, Ledger, Row};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// A ledger read's tries when the causal chain moves under the cold verify: the first read plus two more, each a
/// `lock_poll` apart — a writer's seal lands well inside that, a chain that keeps moving does not.
const READ_VERIFY_ATTEMPTS: usize = 3;
/// Test seam for the read retry: called with the 1-based attempt number before each try, so a test can move the
/// chain at a deterministic boundary instead of racing a timer. Never set outside `#[cfg(test)]`.
#[cfg(test)]
type RetrySeam = std::sync::Mutex<Option<std::sync::Arc<dyn Fn(usize) + Send + Sync>>>;
#[cfg(test)]
pub(super) static READ_RETRY_SEAM: RetrySeam = std::sync::Mutex::new(None);

/// The longest row of the cards' record. Every reader takes far longer lines.
const CARD_ROW_BYTES: usize = 256 << 10;
/// The fold is kept once the ledger holds this much, and again whenever it gained as much (the task record's
/// `follow.fold_checkpoint_tail_bytes`): reading less costs a few milliseconds.
const KEEP_BYTES: u64 = 1 << 20;
/// How long a reader waits for the one that reads the ledger whole before it reads for itself.
const WHOLE_READ_WAIT: Duration = Duration::from_secs(5);
/// Moves when a kept fold proved wrong: every fold of this process that was begun before is let go at its next read.
static LET_GO: AtomicU64 = AtomicU64::new(0);

pub struct Book {
    pub(super) path: PathBuf,
    bounds: Bounds,
    cards: bool,
    pub(super) strict: bool,
    ledger: Option<Ledger>,
    pub rows: HashMap<String, Row>,
    marks: Marks,
    /// How far into the ledger the kept fold reaches that this one went on from or wrote; 0 without one.
    kept_to: u64,
    /// [`LET_GO`] when this fold was begun.
    begun: u64,
}

/// What the fold holds beside each card's last row.
#[derive(Default, PartialEq, Serialize, Deserialize)]
struct Marks {
    /// The place of the first row of each card that carried a ruling: what puts two rulings of one second in order.
    verdict_seq: HashMap<String, usize>,
    row_seq: usize,
    /// Complete lines that are no JSON object. A ledger with one is never kept.
    unread: u64,
}

impl Marks {
    /// The next line of the ledger, folded into `rows`.
    fn take(&mut self, rows: &mut HashMap<String, Row>, cards: bool, row: Option<Row>) {
        let seq = self.row_seq;
        self.row_seq += 1;
        let Some(row) = row else { self.unread += 1; return };
        let kind = row.get("kind");
        if cards && !(matches!(kind, None | Some(Value::Null)) || kind.and_then(Value::as_str) == Some("decision")) {
            return;
        }
        let id = match row.get("id") {
            None | Some(Value::Null) => return,
            Some(id) => py(Some(id)),
        };
        if row.get("verdict").is_some_and(Value::is_object) {
            self.verdict_seq.entry(id.clone()).or_insert(seq);
        }
        rows.insert(id, row);
    }
}

/// The digest of the program that folds: this file, what a kept fold rests on, and what the fold makes of [`SAMPLE`], which
/// tells apart what other files have a part in (the reading of an id). Another program's fold is not gone on from.
fn code() -> &'static str {
    static CODE: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
        fleetd_infra::crypto::digest_of_each([include_str!("book.rs"), folds::code(), &sample_fold()])
    });
    &CODE
}

fn sample_fold() -> String {
    let (mut rows, mut marks) = (HashMap::new(), Marks::default());
    for line in SAMPLE.lines() { marks.take(&mut rows, true, fleetd_infra::json::decode(line.as_bytes()).ok()); }
    serde_json::to_value((rows, marks)).ok().and_then(|v| fleetd_infra::json::encode_compact_sorted(&v).ok()).unwrap_or_default()
}

const SAMPLE: &str = r#"{"id":"a","kind":"decision","n":1}
{"id":"a","verdict":{"rev":1}}
{"id":"a","verdict":null}
{"id":7,"kind":null,"verdict":[]}
{"id":7.5}
{"id":true}
{"id":["b",null,{"c":"d'"}],"verdict":{}}
{"id":null,"verdict":{}}
{"id":"s","kind":"settings"}
{"kind":"decision"}
{"id":""}
[]"#;

impl Book {
    pub fn new(path: PathBuf, bounds: Bounds, cards: bool) -> Book {
        let bounds = Self::bounds_of(bounds, cards);
        Book { path, bounds, cards, strict: false, ledger: None, rows: HashMap::new(), marks: Marks::default(), kept_to: 0, begun: 0 }
    }

    /// The bounds every caller hands over are those of all ledgers; the length of a row is this record's own.
    fn bounds_of(bounds: Bounds, cards: bool) -> Bounds {
        let row = if cards { CARD_ROW_BYTES } else { 0 };
        Bounds { max_row_bytes: bounds.max_row_bytes.max(row), ..bounds }
    }

    pub fn path(&self) -> String {
        self.path.display().to_string()
    }

    pub fn set_bounds(&mut self, bounds: Bounds) {
        self.bounds = Self::bounds_of(bounds, self.cards);
        if let Some(ledger) = self.ledger.as_mut() {
            ledger.set_bounds(self.bounds);
        }
    }

    /// Refuse the ledger for a complete line that is no JSON, where a seat's own fold skips it.
    pub fn set_strict(&mut self) {
        self.strict = true;
    }

    /// Complete lines that are no JSON object, for a reader that must not guess.
    pub fn unread(&self) -> u64 {
        self.marks.unread
    }

    /// The place in the ledger of the first ruling on card `id`.
    pub fn verdict_seq(&self, id: &str) -> Option<usize> {
        self.marks.verdict_seq.get(id).copied()
    }

    pub fn read(&mut self) -> Result<(), String> {
        // A fold in memory is trusted as long as a kept one is, and no longer: it goes on from the one proved since.
        let old = self.ledger.as_ref().and_then(Ledger::whole).is_some_and(|w| !w.within(self.bounds.stand_for));
        if old || self.begun != LET_GO.load(Ordering::Acquire) { self.let_go(); }
        // A writer seals `<ledger>.chain` while this read's cold verify checks it, and the verify's closing compare
        // then reads a chain that moved under it ("causal chain changed during verification"): the append's race,
        // not a torn ledger. The read re-proves the whole seal+ledger a bounded few times — `lock_poll` apart, the
        // cadence the ledger's own waits poll at — before it says "cannot read"; a chain that keeps moving, or is
        // really torn, still refuses once the bound is spent.
        let mut fault = Fault::Read(String::new());
        for attempt in 0..READ_VERIFY_ATTEMPTS {
            #[cfg(test)]
            if let Some(hook) = READ_RETRY_SEAM.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
                hook(attempt + 1);
            }
            if attempt > 0 {
                std::thread::sleep(self.bounds.lock_poll);
            }
            match self.catch_up() {
                Ok(()) => return Ok(()),
                Err(f @ Fault::Read(_)) => fault = f,
                Err(f) => return Err(unreadable(&self.path(), f)),
            }
        }
        Err(unreadable(&self.path(), fault))
    }

    fn catch_up(&mut self) -> Result<(), Fault> {
        let turn = self.open()?;
        let strict = self.strict;
        let Some(ledger) = self.ledger.as_mut() else { return Ok(()) };
        let tail = if strict { ledger.read_strict()? } else { ledger.read()? };
        if tail.reset {
            self.rows.clear();
            (self.marks, self.kept_to) = (Marks::default(), 0);
        }
        for row in tail.rows { self.marks.take(&mut self.rows, self.cards, row); }
        // It was read whole, by this one alone: whoever waits, or comes next, goes on from here. One that cannot be written
        // (a full disk) closes no ledger that reads.
        if let Some((turn, keep)) = turn.and_then(|turn| Some((turn, self.kept()?))) {
            if keep.write_in_turn(&turn).is_ok() { self.kept_to = keep.at.0; }
        }
        Ok(())
    }

    fn let_go(&mut self) {
        (self.ledger, self.marks, self.kept_to) = (None, Marks::default(), 0);
        self.rows.clear();
    }

    /// Open the ledger where the kept fold stands in it, else whole; then with the turn to keep what is read, if it is had.
    fn open(&mut self) -> Result<Option<LockGuard>, Fault> {
        if self.ledger.is_some() { return Ok(None); }
        self.begun = LET_GO.load(Ordering::Acquire);
        let mut turn = None;
        if let Some((kept, _)) = self.kept_at().filter(|_| std::fs::symlink_metadata(&self.path).is_ok_and(|m| m.len() >= KEEP_BYTES)) {
            if self.stand(&kept).is_ok() { return Ok(None); }
            // Whoever has the ledger's lock may be this writer, and the reader whose turn it is may wait for that lock (the first
            // open after a start of the machine takes it): then nobody waits here.
            let wait = if chain::lock_held(&self.path) { Duration::ZERO } else { WHOLE_READ_WAIT };
            let (had, waited) = folds::whole_read_turn(&kept, wait, || ());
            if self.stand(&kept).is_ok() { return Ok(None); }
            turn = had.filter(|_| !waited);
        }
        self.ledger = Some(Ledger::open(self.path.clone(), self.bounds)?);
        Ok(turn)
    }

    /// Where the fold of this ledger is kept, and the name of all that were.
    fn kept_at(&self) -> Option<(PathBuf, String)> {
        let stem = folds::stem(if self.cards { "owner-cards" } else { "owner-asks" }, &self.path);
        Some((folds::path(self.path.parent()?, &stem, code()), stem))
    }

    /// Go on from the fold kept at `kept`, its rows and its place in the ledger as they were written down together; or why not.
    fn stand(&mut self, kept: &Path) -> Result<(), String> {
        let (stand, (rows, marks)) = folds::load::<bool, (HashMap<String, Row>, Marks)>(kept, code(), &self.cards)?;
        let kept_to = stand.offset();
        self.ledger = Some(Ledger::open_standing(self.path.clone(), self.bounds, stand)?);
        (self.rows, self.marks, self.kept_to) = (rows, marks, kept_to);
        Ok(())
    }

    /// The fold as it stands now, to be written down. None for a ledger with a line that is no row, or that no proof covers.
    fn kept(&mut self) -> Option<Keep> {
        if self.marks.unread > 0 { return None; }
        let (path, stem) = self.kept_at()?;
        Keep::of(self.ledger.as_mut()?, "fleetd-chat", path, stem, code(), self.cards, &(&self.rows, &self.marks))
    }

    /// Keep the fold for the readers, on a book of the resident's own that no reader waits for, so that none of them reads the
    /// ledger whole: when the program starts, and on the pass that proves the task record again. It is written anew once the
    /// ledger gained [`KEEP_BYTES`], and the ledger is read whole against its chain once the last whole read is half as old as
    /// a reader may trust. A fold that this program does not make of the same rows is let go, by every book of this process.
    pub fn keep(&mut self) -> Result<(), String> {
        if !std::fs::symlink_metadata(&self.path).is_ok_and(|m| m.len() >= KEEP_BYTES) { return Ok(()); }
        self.read()?;
        let Some(ledger) = self.ledger.as_mut() else { return Ok(()) };
        if let Some(proof) = Proof::of(ledger, self.bounds.stand_for / 2) {
            let (mut rows, mut marks) = (HashMap::new(), Marks::default());
            match proof.again(self.bounds, |row, _, _| marks.take(&mut rows, self.cards, row))? {
                Some((whole, _)) if rows == self.rows && marks == self.marks => ledger.proved_again(proof.key, whole),
                found => {
                    if found.is_some() { proof.say(folds::OTHER_FOLD); }
                    if let Some((kept, _)) = self.kept_at() { let _ = std::fs::remove_file(kept); }
                    LET_GO.fetch_add(1, Ordering::AcqRel);
                    return self.read();
                }
            }
        } else if ledger.offset() - self.kept_to < KEEP_BYTES {
            return Ok(());
        }
        let Some(keep) = self.kept() else { return Ok(()) };
        keep.write()?;
        self.kept_to = keep.at.0;
        Ok(())
    }

    pub fn lock(&mut self) -> Result<LockGuard, String> {
        if std::fs::symlink_metadata(&self.path).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err(format!("{} is a symlink, and the ledger must be a file", self.path.display()));
        }
        chain::lock_said(&self.path, Instant::now() + self.bounds.lock_wait, self.bounds.lock_poll, "another writer holds its lock")
    }

    /// Append one whole row and catch the fold up; Err says why it was not written. The ledger is read first, so nothing is
    /// written into one that this book cannot read. A row that stands is told as written, also when it was not read back: told
    /// as not recorded, it was written a second time.
    pub fn append(&mut self, row: &Row) -> Result<(), String> {
        self.read()?;
        let path = self.path();
        self.ledger.as_mut().ok_or("it is not open")?.append(row).map_err(|fault| match fault {
            Fault::TooBig(most) => format!("the row is longer than {most} bytes"),
            fault => format!("cannot write {path}: {fault:?}"),
        })?;
        if let Err(why) = self.read() { eprintln!("chat: a row was written and not read back: {why}"); }
        Ok(())
    }

    pub fn append_locked(&mut self, row: &Row) -> Result<(), String> {
        let _held = self.lock()?;
        self.append(row)
    }
}

fn unreadable(path: &str, fault: Fault) -> String {
    match fault {
        Fault::Read(why) => format!("cannot read {path}: {why}"),
        Fault::NotPrivate => format!("cannot read {path}: not a private regular file"),
        other => format!("cannot read {path}: {other:?}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fleetd_infra::checkpoint;
    use serde_json::json;

    struct Dir(PathBuf);
    impl Dir {
        fn new(tag: &str) -> Dir {
            let dir = std::env::temp_dir().join(format!("{tag}-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            Dir(dir)
        }
    }
    impl Drop for Dir {
        fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
    }

    /// A home whose cards' ledger is past [`KEEP_BYTES`]: 40 cards, their first rulings in another order than their ids.
    fn home(tag: &str) -> (Dir, PathBuf) {
        let dir = Dir::new(tag);
        let path = dir.0.join("owner-decisions.jsonl");
        std::fs::write(&path, "").unwrap();
        add(&path, 0..400);
        (dir, path)
    }

    fn line(n: usize) -> String {
        let (id, ruled) = (format!("c{}", n * 7 % 40), n >= 40);
        let verdict = if ruled { json!({"choice": "approve", "ts": "2026-12-31T00:00:00Z", "n": n}) } else { Value::Null };
        format!("{}\n", json!({"id": id, "kind": "decision", "n": n, "status": if ruled { "decided" } else { "open" }, "verdict": verdict, "pad": "x".repeat(4000)}))
    }

    fn add(path: &Path, rows: std::ops::Range<usize>) {
        let mut ledger = Ledger::open(path.to_path_buf(), Bounds::default()).unwrap();
        ledger.append_line(rows.map(line).collect::<String>().as_bytes()).unwrap();
    }

    /// The file folded by hand: each card's last row and the place of its first ruling.
    fn by_hand(path: &Path) -> (HashMap<String, Row>, HashMap<String, usize>) {
        let (mut rows, mut first) = (HashMap::new(), HashMap::new());
        for (at, line) in std::fs::read_to_string(path).unwrap().lines().enumerate() {
            let row: Row = serde_json::from_str(line).unwrap();
            let id = row["id"].as_str().unwrap().to_owned();
            if row["verdict"].is_object() { first.entry(id.clone()).or_insert(at); }
            rows.insert(id, row);
        }
        (rows, first)
    }

    /// A reader that starts now, and whether it read the whole file.
    fn start(path: &Path) -> Result<(Book, bool), String> {
        let mut book = Book::new(path.to_path_buf(), Bounds::default(), true);
        book.read()?;
        let whole = book.ledger.as_ref().unwrap().verified_bytes() >= std::fs::metadata(path).unwrap().len();
        Ok((book, whole))
    }

    fn whole_and_true(path: &Path, what: &str) {
        let (book, whole) = start(path).unwrap_or_else(|why| panic!("{what}: {why}"));
        let (rows, first) = by_hand(path);
        assert!(whole, "{what}: the kept fold was gone on from");
        assert!(book.rows == rows && book.marks.verdict_seq == first, "{what}: not what the file holds");
    }

    /// danger: refusal: a kept fold shows him, and tells the guards, what he ruled. One that is not the fold of this very record
    /// up to a proven place must never answer; one that is spares every start the history.
    #[test]
    fn only_the_fold_of_this_very_record_is_gone_on_from() {
        let (dir, path) = home("owner-cards-kept");
        whole_and_true(&path, "nothing kept yet");
        add(&path, 400..410);
        let (book, whole) = start(&path).unwrap();
        let (rows, first) = by_hand(&path);
        assert!(!whole && book.rows == rows && book.marks.verdict_seq == first, "kept, and caught up with what was appended since");
        let kept = book.kept_at().unwrap().0;
        assert!(kept.starts_with(dir.0.join(".state/folds")));
        let good = checkpoint::load(&kept).unwrap();
        let text = String::from_utf8(good.payload.clone()).unwrap();
        let save = |payload: &str| { checkpoint::save(&kept, "t", &good.cursors, payload.as_bytes()).unwrap(); };
        let (head, fold) = text.split_once('\n').unwrap();

        // A place that proves, with rows that were not written down with it.
        let (mut rows, marks) = serde_json::from_str::<(HashMap<String, Row>, Marks)>(fold).unwrap();
        for swap in ["the state of a card", "the order of two rulings"] {
            let mut marks = Marks { verdict_seq: marks.verdict_seq.clone(), ..marks };
            if swap == "the state of a card" {
                rows.get_mut("c1").unwrap().insert("status".into(), "open".into());
            } else {
                (rows, _) = by_hand(&path);
                let (a, b) = (marks.verdict_seq["c1"], marks.verdict_seq["c2"]);
                marks.verdict_seq.extend([("c1".to_owned(), b), ("c2".to_owned(), a)]);
            }
            save(&format!("{head}\n{}", serde_json::to_string(&(&rows, &marks)).unwrap()));
            whole_and_true(&path, swap);
        }

        // Written before the machine started again.
        let mut other: Value = serde_json::from_str(head).unwrap();
        other["stand"]["boot"] = "00000000-0000-0000-0000-000000000000".into();
        let fold: Value = serde_json::from_str(fold).unwrap();
        let stand = serde_json::from_value(other["stand"].clone()).unwrap();
        checkpoint::save(&kept, "t", &good.cursors, &folds::payload(code(), true, stand, &fold).unwrap()).unwrap();
        whole_and_true(&path, "another boot");

        // The record is another: written over in its place, cut short, or another file under its name. With the chain of the old
        // one it does not read at all, as ever; without a chain it is read as it stands.
        let (was, chain) = (std::fs::read_to_string(&path).unwrap(), chain::chain_path(&path));
        let half = was[..was.len() / 2].rfind('\n').unwrap() + 1;
        for what in ["written over", "cut short", "another file"] {
            let (dir, path) = home(&format!("owner-cards-{}", &what[..3]));
            assert!(start(&path).unwrap().1 && !start(&path).unwrap().1, "{what}: a fold is kept");
            let chain = chain::chain_path(&path);
            let was = std::fs::read_to_string(&path).unwrap();
            match what {
                "written over" => std::fs::write(&path, was.replace("\"decided\"", "\"dropped\"")).unwrap(),
                "cut short" => std::fs::OpenOptions::new().write(true).open(&path).unwrap().set_len(was[..half.min(was.len())].rfind('\n').unwrap() as u64 + 1).unwrap(),
                _ => {
                    let new = dir.0.join("new");
                    std::fs::write(&new, was.replace("\"decided\"", "\"dropped\"")).unwrap();
                    std::fs::rename(&new, &path).unwrap();
                }
            }
            assert!(start(&path).is_err(), "{what}, under the old chain");
            std::fs::remove_file(&chain).unwrap();
            whole_and_true(&path, what);
        }
        assert!(chain.exists());

        // The way back: the kept file can go at any time.
        std::fs::remove_file(&kept).unwrap();
        whole_and_true(&path, "the kept file is gone");
        assert!(!start(&path).unwrap().1, "and is kept anew");
    }

    /// danger: refusal: a fold that another program text made, in a way no digest tells, holds until the record is folded again;
    /// then every reader in this process lets it go, also one that stood on it already.
    #[test]
    fn a_kept_fold_that_the_record_does_not_make_is_found_and_let_go() {
        let (_dir, path) = home("owner-cards-again");
        let bounds = Bounds::default();
        let mut keeper = Book::new(path.clone(), bounds, true);
        keeper.keep().unwrap();
        let kept = keeper.kept_at().unwrap().0;
        let good = checkpoint::load(&kept).unwrap();
        let text = String::from_utf8(good.payload.clone()).unwrap();
        let (head, fold) = text.split_once('\n').unwrap();
        // The last whole read of the record is half a day old: a reader still trusts it, the keeper reads whole again.
        let mut head: Value = serde_json::from_str(head).unwrap();
        head["stand"]["whole"]["at"] = (head["stand"]["whole"]["at"].as_u64().unwrap() - 13 * 3600).into();
        let stand = serde_json::from_value(head["stand"].clone()).unwrap();
        let mut fold: Value = serde_json::from_str(fold).unwrap();
        fold[0]["c1"]["status"] = "open".into();
        checkpoint::save(&kept, "t", &good.cursors, &folds::payload(code(), true, stand, &fold).unwrap()).unwrap();
        let mut reader = Book::new(path.clone(), bounds, true);
        reader.read().unwrap();
        assert_eq!(reader.rows["c1"]["status"], "open", "it stands on the wrong fold");
        Book::new(path.clone(), bounds, true).keep().unwrap();
        reader.read().unwrap();
        assert!(reader.rows == by_hand(&path).0, "let go");
        assert!(!start(&path).unwrap().1, "and the true one is kept");
    }

    /// danger: refusal: a card that was written was told as not recorded, because the ledger did not read, and the second try wrote
    /// it twice.
    #[test]
    fn nothing_is_written_into_a_ledger_that_does_not_read() {
        let dir = Dir::new("owner-cards-bad-line");
        let path = dir.0.join("owner-decisions.jsonl");
        std::fs::write(&path, format!("{}not a row\n", line(1))).unwrap();
        let mut book = Book::new(path.clone(), Bounds::default(), true);
        book.set_strict();
        let row = json!({"id": "a", "status": "open"}).as_object().unwrap().clone();
        let said = [(); 2].map(|()| book.append_locked(&row).err().unwrap_or_default());
        assert!(!std::fs::read_to_string(&path).unwrap().contains(r#""id":"a""#), "told as not recorded, and it is not there: {said:?}");
        assert!(said.iter().all(|why| why.contains("invalid JSON")), "{said:?}");
        // A seat's own reader skips that line, so what it writes stands and is told so.
        let mut book = Book::new(path.clone(), Bounds::default(), true);
        book.append_locked(&row).unwrap();
        assert_eq!((book.rows["a"]["status"].as_str(), book.unread()), (Some("open"), 1));
    }

    /// danger: refusal: an empty line was nothing to one reader of the record and a row that does not read to another. Each found the
    /// fold that the other kept wrong, let it go and read the whole history again, on every pass.
    #[test]
    fn a_blank_line_is_nothing_to_every_reader() {
        let dir = Dir::new("owner-cards-blank");
        let path = dir.0.join("owner-decisions.jsonl");
        Ledger::open(path.clone(), Bounds::default()).unwrap().append_line(format!("{}  \t\n\n{}", line(1), line(50)).as_bytes()).unwrap();
        let books = [true, false].map(|strict| {
            let mut book = Book::new(path.clone(), Bounds::default(), true);
            if strict { book.set_strict(); }
            book.read().unwrap();
            book
        });
        assert!(books[0].marks == books[1].marks && books[0].unread() == 0 && books[0].marks.row_seq == 2, "one fold, however it is read");
        let (mut rows, mut marks) = (HashMap::new(), Marks::default());
        let (mut run, end) = (fleetd_infra::crypto::Sha256Running::new(), std::fs::metadata(&path).unwrap().len());
        Ledger::each_row(&path, 0, end, &mut run, |row, _, _| marks.take(&mut rows, true, row)).unwrap();
        assert!(marks == books[0].marks && rows == books[0].rows, "and the reading that proves it makes the same");
    }

    /// A row of this record may be longer than one of any other, whoever hands the bounds over, and it is read back.
    #[test]
    fn a_long_card_is_written_and_read_back() {
        let dir = Dir::new("owner-cards-long");
        for cards in [true, false] {
            let mut book = Book::new(dir.0.join(format!("{cards}.jsonl")), Bounds::default(), cards);
            book.set_bounds(Bounds::default());
            let row = |bytes: usize| json!({"id": "a", "context": "y".repeat(bytes)}).as_object().unwrap().clone();
            assert!(book.append_locked(&row(60 << 10)).is_ok());
            assert_eq!(book.append_locked(&row(200 << 10)).is_ok(), cards);
            assert!(book.append_locked(&row(256 << 10)).is_err());
            assert_eq!(book.rows["a"]["context"].as_str().unwrap().len(), if cards { 200 << 10 } else { 60 << 10 });
        }
    }
}
