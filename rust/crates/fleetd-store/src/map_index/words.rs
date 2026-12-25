//! The per-source SQLite FTS5 contentless word index (`Words<K>`), held in memory and kept current by the folds.

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;

use fleetd_infra::heap::{Reading, UNBOUNDED};
use rusqlite::{params, Connection};

use super::{relock, term_key, BATCH_ROWS};

// ---------------------------------------------------------------- SQLite FTS5 Word Index

/// The one word table each fold's index holds (a kept index is held to this exact text, map_index/keep.rs).
pub(super) const WORDS_TABLE: &str = "CREATE VIRTUAL TABLE words USING fts5(w, content='', contentless_delete=1, detail=none, tokenize=\"ascii tokenchars '_./#:@+-'\");";

pub(super) struct WordsInner<K> {
    pub(super) conn: Option<Connection>,
    pub(super) closed: bool,
    pub(super) keys: Vec<K>,
    pub(super) alive: Vec<bool>,
    pub(super) live: usize,
    pub(super) pending: usize,
    /// Bumped by every add and drop: a kept copy taken at one generation is current while it holds.
    pub(super) generation: u64,
}

impl<K> WordsInner<K> {
    fn new() -> Self {
        Self {
            conn: None,
            closed: false,
            keys: Vec::new(),
            alive: Vec::new(),
            live: 0,
            pending: 0,
            generation: 0,
        }
    }

    pub(super) fn ensure_conn(&mut self) -> Result<&Connection, String> {
        if self.conn.is_none() {
            if self.closed {
                return Err("the word index is closed with its resident".to_string());
            }
            let conn = Connection::open_in_memory()
                .map_err(|e| format!("sqlite open_in_memory failed: {e}"))?;
            conn.execute_batch(&format!("PRAGMA journal_mode=OFF; PRAGMA synchronous=OFF; {WORDS_TABLE}"))
                .map_err(|e| format!("sqlite fts5 init failed: {e}"))?;
            self.conn = Some(conn);
        }
        self.conn
            .as_ref()
            .ok_or_else(|| "word index connection missing".to_string())
    }
}

pub struct Words<K> {
    pub(super) inner: Mutex<WordsInner<K>>,
}

impl<K: Clone + Eq + std::hash::Hash> Default for Words<K> {
    fn default() -> Self {
        Self::new()
    }
}

impl<K: Clone + Eq + std::hash::Hash> Words<K> {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(WordsInner::new()),
        }
    }

    pub fn add(&self, key: K, word_blob: &[u8]) -> Result<usize, String> {
        let mut guard = relock(&self.inner);
        let slot = guard.keys.len();
        let pending = guard.pending;
        let text = std::str::from_utf8(word_blob).unwrap_or("");
        {
            let conn = guard.ensure_conn()?;
            if pending == 0 {
                conn.execute_batch("BEGIN")
                    .map_err(|e| format!("sqlite BEGIN failed: {e}"))?;
            }
            conn.execute(
                "INSERT INTO words(rowid, w) VALUES (?1, ?2)",
                params![slot as i64, text],
            )
            .map_err(|e| format!("sqlite INSERT failed: {e}"))?;
        }
        guard.keys.push(key);
        guard.alive.push(true);
        guard.live += 1;
        guard.pending += 1;
        guard.generation += 1;
        if guard.pending >= BATCH_ROWS {
            if let Some(conn) = guard.conn.as_ref() {
                conn.execute_batch("COMMIT")
                    .map_err(|e| format!("sqlite COMMIT failed: {e}"))?;
            }
            guard.pending = 0;
        }
        Ok(slot)
    }

    pub fn drop_slot(&self, slot: Option<usize>) {
        let Some(s) = slot else {
            return;
        };
        let mut guard = relock(&self.inner);
        if s >= guard.alive.len() || !guard.alive[s] {
            return;
        }
        let need_begin = guard.pending == 0;
        if let Ok(conn) = guard.ensure_conn() {
            if need_begin {
                let _ = conn.execute_batch("BEGIN");
            }
            let _ = conn.execute("DELETE FROM words WHERE rowid = ?1", params![s as i64]);
        }
        if need_begin {
            guard.pending = 1;
        }
        guard.alive[s] = false;
        guard.live = guard.live.saturating_sub(1);
        guard.generation += 1;
    }

    pub fn publish(&self) {
        let mut guard = relock(&self.inner);
        if guard.pending > 0 {
            if let Some(conn) = guard.conn.as_ref() {
                let _ = conn.execute_batch("COMMIT");
            }
            guard.pending = 0;
        }
    }

    /// The index for the heap census: the word table's own pages, which live on the heap, and the keys, each with the bytes
    /// `key` says it owns.
    pub(super) fn weigh(&self, owner: &str, field: &str, key: impl Fn(&K) -> usize) -> Reading {
        Reading::new(owner, field, UNBOUNDED).read(&self.inner, |r, held| {
            let pages = held.conn.as_ref().map_or(0, |c| {
                c.query_row("SELECT page_count * page_size FROM pragma_page_count, pragma_page_size", [], |row| row.get::<_, i64>(0)).unwrap_or(0)
            });
            let keys = held.keys.capacity() * std::mem::size_of::<K>() + held.alive.capacity() + held.keys.iter().map(key).sum::<usize>();
            r.entries(held.live).bytes(u64::try_from(pages).unwrap_or(0) + keys as u64)
        })
    }

    pub fn having(&self, key_ascii: &str) -> HashSet<usize> {
        let mut guard = relock(&self.inner);
        if guard.conn.is_none() || guard.live == 0 {
            return HashSet::new();
        }
        let query = format!("\"{key_ascii}\"*");
        let mut out = HashSet::new();
        let rows: Vec<i64> = {
            let Some(conn) = guard.conn.as_ref() else {
                return out;
            };
            let Ok(mut stmt) = conn.prepare_cached("SELECT rowid FROM words WHERE words MATCH ?1")
            else {
                return out;
            };
            let Ok(iter) = stmt.query_map(params![query], |row| row.get::<_, i64>(0)) else {
                return out;
            };
            iter.filter_map(Result::ok).collect()
        };
        for r in rows {
            if r >= 0 {
                let idx = r as usize;
                if idx < guard.alive.len() && guard.alive[idx] {
                    out.insert(idx);
                }
            }
        }
        // Keep compiler happy about mutability on guard.
        let _ = &mut guard;
        out
    }

    pub fn counted(&self, terms: &[String]) -> (Option<HashMap<usize, usize>>, bool) {
        let mut tally: HashMap<usize, usize> = HashMap::new();
        let mut exact = true;
        for t in terms {
            let Some((key, whole)) = term_key(t) else {
                return (None, false);
            };
            exact = exact && whole;
            for slot in self.having(&key) {
                *tally.entry(slot).or_insert(0) += 1;
            }
        }
        (Some(tally), exact)
    }

    pub fn slots(&self, terms: &[String], floor: usize) -> (Option<HashSet<usize>>, bool) {
        let (counts, exact) = self.counted(terms);
        match counts {
            None => (None, exact),
            Some(c) => (
                Some(c.into_iter().filter(|(_, n)| *n >= floor).map(|(s, _)| s).collect()),
                exact,
            ),
        }
    }

    pub fn match_keys(&self, terms: &[String], floor: usize) -> (Option<HashSet<K>>, bool) {
        let (slots, exact) = self.slots(terms, floor);
        let Some(slots) = slots else {
            return (None, exact);
        };
        let guard = relock(&self.inner);
        let mut out = HashSet::with_capacity(slots.len());
        for s in slots {
            if let Some(k) = guard.keys.get(s) {
                out.insert(k.clone());
            }
        }
        (Some(out), exact)
    }

    pub fn live_slots(&self) -> Vec<usize> {
        let guard = relock(&self.inner);
        guard
            .alive
            .iter()
            .enumerate()
            .filter_map(|(i, &live)| if live { Some(i) } else { None })
            .collect()
    }

    pub fn get_key(&self, slot: usize) -> Option<K> {
        let guard = relock(&self.inner);
        if slot < guard.alive.len() && guard.alive[slot] {
            guard.keys.get(slot).cloned()
        } else {
            None
        }
    }
}
