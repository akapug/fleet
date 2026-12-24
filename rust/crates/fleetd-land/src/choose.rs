//! B. The order in which a change asks its tests: the likeliest to go red first, a short one before a long one.
//!
//! What counts is what is known for any project without a tool of its own: which tests went red before, and on changes of
//! the same files; which files a test read (the standing runner sees that); and what of the touched files stands in the
//! test's name. Nothing is left out by it: the standing runner goes on through every due test behind the chosen ones.

use crate::kinds::{Answer, Check, Fault, Oid, Place, Proof, TestId, Touched};
use crate::log::{Entry, Event, Log};
use crate::seams::{Choice, Choose, Past, Picked};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::hash::{BuildHasherDefault, Hasher};
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

/// Fast non-cryptographic hasher (FNV-1a 64-bit) for internal in-memory indices over repo test ids and paths.
#[derive(Default)]
struct FastHasher(u64);

impl Hasher for FastHasher {
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let mut h = if self.0 == 0 { 0xcbf29ce484222325 } else { self.0 };
        for &b in bytes {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x100000001b3);
        }
        self.0 = h;
    }

    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
}

type FastMap<K, V> = HashMap<K, V, BuildHasherDefault<FastHasher>>;
type FastSet<T> = HashSet<T, BuildHasherDefault<FastHasher>>;

/// What each sign is worth.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Rules {
    /// The test itself was changed: its file is the program, or its name begins with that of a touched file of its part.
    pub own_file: f64,
    /// It read a touched file when it last ran, or looked for it. Less the more tests did.
    pub read: f64,
    /// Words of the touched files in its name, the rare ones first.
    pub words: f64,
    /// A touched file stands in its part.
    pub part: f64,
    /// Its part builds against a touched one.
    pub dependent: f64,
    /// It went red before.
    pub past: f64,
    /// It went red before on a change of one of these files.
    pub past_like: f64,
    /// How much its price counts against it: 0 not at all, 1 fully.
    pub price: f64,
    /// Under this a test is not cheaper for being shorter.
    pub least_core_ms: u64,
    /// What a test costs that nobody has a price for.
    pub guess_core_ms: u64,
}

impl Default for Rules {
    fn default() -> Self {
        Self { own_file: 2.0, read: 1.0, words: 1.0, part: 0.3, dependent: 0.05, past: 0.2, past_like: 0.4, price: 0.5, least_core_ms: 50, guess_core_ms: 400 }
    }
}

/// A test that went red, and the files of the change it went red on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Before {
    pub test: TestId,
    pub paths: BTreeSet<String>,
}

/// A test that is there, and the files it read or looked for when it last ran.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Known {
    pub test: TestId,
    #[serde(default)]
    pub read: Vec<String>,
}

/// The project's rules.json, and the reds kept from before there was a log: reds.json, if there is one.
pub fn load(dir: &Path) -> Result<(Rules, Vec<Before>), Fault> {
    let reds = dir.join("reds.json");
    Ok((parse(&dir.join("rules.json"))?, if reds.is_file() { parse(&reds)? } else { Vec::new() }))
}

fn parse<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T, Fault> {
    let fault = |why: String| Fault(format!("{}: {why}", path.display()));
    // fail-open-allow: it does not; the error goes to the caller with the path
    let bytes = std::fs::read(path).map_err(|e| fault(e.to_string()))?;
    serde_json::from_slice(&bytes).map_err(|e| fault(e.to_string()))
}

/// The reds of a log, one a commit, each with the files that commit touched. A commit that answered both ways says the test
/// is unsteady and not the change bad.
pub fn reds_of(rows: &[Entry]) -> Vec<Before> {
    let mut touched: FastMap<&Oid, &BTreeSet<String>> = FastMap::default();
    let mut failed: FastMap<&Oid, Vec<&TestId>> = FastMap::default();
    for e in rows {
        match &e.event {
            Event::Landed(l) => {
                touched.insert(&l.place.commit, &l.touched.paths);
            }
            Event::Answered(p) => {
                if matches!(p.answer, Answer::Failed) {
                    if let Check::Test(t) = &p.check {
                        let list = failed.entry(&p.place.commit).or_default();
                        if !list.contains(&t) {
                            list.push(t);
                        }
                    }
                }
            }
            _ => {}
        }
    }
    if !failed.is_empty() {
        for e in rows {
            match &e.event {
                Event::Answered(p) => {
                    if matches!(p.answer, Answer::Passed) {
                        if let Some(list) = failed.get_mut(&p.place.commit) {
                            if let Check::Test(t) = &p.check {
                                if let Some(pos) = list.iter().position(|x| *x == t) {
                                    list.swap_remove(pos);
                                }
                            }
                        }
                    }
                }
                Event::PassedBatch(b) => {
                    if let Some(list) = failed.get_mut(&b.place.commit) {
                        for item in &b.tests {
                            if let Some(pos) = list.iter().position(|x| *x == &item.test) {
                                list.swap_remove(pos);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }
    let mut out: Vec<(&TestId, &Oid)> = Vec::new();
    for (c, list) in failed {
        for t in list {
            out.push((t, c));
        }
    }
    out.sort_unstable();
    let paths = |c: &Oid| touched.get(c).map_or_else(BTreeSet::new, |p| (*p).clone());
    out.into_iter().map(|(t, c)| Before { test: t.clone(), paths: paths(c) }).collect()
}

struct Row {
    test: TestId,
    name: String,
    /// Precomputed `sqrt(sum(rare(w)^2)) + 1.0` over this test's distinct name words.
    denom: f64,
}

pub struct Chooser {
    rules: Rules,
    tests: Vec<Row>,
    index: FastMap<TestId, usize>,
    /// `part` string -> part_id.
    part_index: FastMap<String, usize>,
    /// Rare parts with leading/trailing/double slashes that cannot match by simple slash-bounded slicing.
    exotic_parts: Vec<(String, usize)>,
    /// Tests belonging to each part_id.
    parts: Vec<Vec<usize>>,
    /// `program` path -> test indices.
    by_program: FastMap<String, Vec<usize>>,
    /// Lower-case word (len > 3) -> `(idf^2, sorted distinct test indices)`.
    word_index: FastMap<String, (f64, Vec<usize>)>,
    /// File path read by tests -> test indices.
    readers: FastMap<String, Vec<usize>>,
    /// Static red count per test index from constructor `reds`, sorted by test index.
    past_reds: Vec<(usize, u32)>,
    /// Test index for each static red entry that had non-empty `paths`.
    red_test: Vec<usize>,
    /// Path -> indices into `red_test` (inverted index for `past_like`).
    red_by_path: FastMap<String, Vec<usize>>,
}

/// Push lower-case words of four letters or more into `out` via `buf`, avoiding redundant String allocations.
fn push_words(text: &str, buf: &mut String, out: &mut FastSet<String>) {
    for raw in text.split(|c: char| !c.is_alphanumeric()) {
        if raw.len() <= 3 || (raw.len() < 16 && raw.chars().count() <= 3) {
            continue;
        }
        if !raw.is_ascii() && raw.chars().count() <= 3 {
            continue;
        }
        buf.clear();
        if raw.is_ascii() {
            buf.push_str(raw);
            buf.make_ascii_lowercase();
        } else {
            for c in raw.chars() {
                for lc in c.to_lowercase() {
                    buf.push(lc);
                }
            }
        }
        if !out.contains(buf.as_str()) {
            out.insert(buf.clone());
        }
    }
}

fn stem(path: &str) -> &str {
    let file = path.rsplit_once('/').map_or(path, |x| x.1);
    file.split_once('.').map_or(file, |x| x.0)
}

fn stands_in(path: &str, part: &str) -> bool {
    path.match_indices(part).any(|(at, _)| (at == 0 || path[..at].ends_with('/')) && path[at + part.len()..].starts_with('/'))
}

impl Chooser {
    /// `tests` are the project's tests as far as they are known; one that is only in `reds` is known by that.
    pub fn new(rules: Rules, tests: &[Known], reds: &[Before]) -> Self {
        let cap = tests.len();
        let mut me = Self {
            rules,
            tests: Vec::with_capacity(cap),
            index: FastMap::with_capacity_and_hasher(cap, Default::default()),
            part_index: FastMap::default(),
            exotic_parts: Vec::new(),
            parts: Vec::new(),
            by_program: FastMap::default(),
            word_index: FastMap::with_capacity_and_hasher(cap.min(65_536), Default::default()),
            readers: FastMap::default(),
            past_reds: Vec::new(),
            red_test: Vec::new(),
            red_by_path: FastMap::default(),
        };
        let mut buf = String::with_capacity(64);
        for t in tests {
            let n = me.know(&t.test, &mut buf);
            for path in &t.read {
                if let Some(list) = me.readers.get_mut(path.as_str()) {
                    list.push(n);
                } else {
                    me.readers.insert(path.clone(), vec![n]);
                }
            }
        }
        let mut kept_reds: Vec<(usize, &BTreeSet<String>)> = Vec::with_capacity(reds.len());
        for r in reds {
            // Where the tests are known, a red of a test that is gone says nothing.
            if tests.is_empty() || me.index.contains_key(&r.test) {
                let n = me.know(&r.test, &mut buf);
                kept_reds.push((n, &r.paths));
            }
        }
        // Finalize word IDF^2 and each test's denominator once now that the test count is final.
        let total = me.tests.len() as f64;
        let mut sum_sq = vec![0.0f64; me.tests.len()];
        for (idf_sq, list) in me.word_index.values_mut() {
            let rare = (1.0 + total / list.len() as f64).ln();
            let sq = rare * rare;
            *idf_sq = sq;
            for &n in list.iter() {
                sum_sq[n] += sq;
            }
        }
        for (row, sq) in me.tests.iter_mut().zip(sum_sq) {
            row.denom = sq.sqrt() + 1.0;
        }
        // Build static red counts and path -> red_id inverted index without cloning already-interned path keys.
        let mut counts: FastMap<usize, u32> = FastMap::default();
        for (n, paths) in kept_reds {
            *counts.entry(n).or_default() += 1;
            if !paths.is_empty() {
                let red_id = me.red_test.len();
                me.red_test.push(n);
                for p in paths {
                    if let Some(list) = me.red_by_path.get_mut(p.as_str()) {
                        list.push(red_id);
                    } else {
                        me.red_by_path.insert(p.clone(), vec![red_id]);
                    }
                }
            }
        }
        me.past_reds = counts.into_iter().collect();
        me.past_reds.sort_unstable_by_key(|&(n, _)| n);
        me
    }

    fn know(&mut self, test: &TestId, buf: &mut String) -> usize {
        if let Some(&n) = self.index.get(test) {
            return n;
        }
        let [part, program, name]: [String; 3] = test.clone().into();
        let n = self.tests.len();

        let part_id = if let Some(&id) = self.part_index.get(part.as_str()) {
            id
        } else {
            let id = self.parts.len();
            self.parts.push(Vec::new());
            if part.starts_with('/') || part.ends_with('/') || part.contains("//") {
                self.exotic_parts.push((part.clone(), id));
            }
            self.part_index.insert(part, id);
            id
        };
        self.parts[part_id].push(n);

        if let Some(list) = self.by_program.get_mut(program.as_str()) {
            list.push(n);
        } else {
            self.by_program.insert(program, vec![n]);
        }

        // Index distinct lower-case words (len > 3) of `name`; avoid allocating new Strings for words already in `word_index`.
        for raw in name.split(|c: char| !c.is_alphanumeric()) {
            if raw.len() <= 3 {
                continue;
            }
            if !raw.is_ascii() && raw.chars().count() <= 3 {
                continue;
            }
            buf.clear();
            if raw.is_ascii() {
                buf.push_str(raw);
                buf.make_ascii_lowercase();
            } else {
                for c in raw.chars() {
                    for lc in c.to_lowercase() {
                        buf.push(lc);
                    }
                }
            }
            if let Some((_, list)) = self.word_index.get_mut(buf.as_str()) {
                // `n` strictly increases across tests, so checking `.last()` deduplicates within this test in O(1)!
                if list.last() != Some(&n) {
                    list.push(n);
                }
            } else {
                self.word_index.insert(buf.clone(), (0.0, vec![n]));
            }
        }

        self.tests.push(Row { test: test.clone(), name, denom: 1.0 });
        self.index.insert(test.clone(), n);
        n
    }

    /// Finds every part matched by `stands_in(path, part)` for any path in `touched.paths`, with its touched file stems.
    fn touched_stems<'a>(&self, touched: &'a Touched) -> FastMap<usize, FastSet<&'a str>> {
        let mut inside: FastMap<usize, FastSet<&'a str>> = FastMap::default();
        let mut slashes: Vec<usize> = Vec::with_capacity(16);
        for p in &touched.paths {
            let s = stem(p);
            slashes.clear();
            for (idx, b) in p.bytes().enumerate() {
                if b == b'/' {
                    slashes.push(idx);
                }
            }
            for (end_i, &end) in slashes.iter().enumerate() {
                if let Some(&part_id) = self.part_index.get(&p[..end]) {
                    inside.entry(part_id).or_default().insert(s);
                }
                for &prev_slash in &slashes[..end_i] {
                    let start = prev_slash + 1;
                    if start < end {
                        if let Some(&part_id) = self.part_index.get(&p[start..end]) {
                            inside.entry(part_id).or_default().insert(s);
                        }
                    }
                }
            }
            for (exotic, part_id) in &self.exotic_parts {
                if stands_in(p, exotic) {
                    inside.entry(*part_id).or_default().insert(s);
                }
            }
        }
        inside
    }
    /// Live non-unsteady red counts per test from compact [`Past`] summary.
    fn live_reds_from_past(&self, past: &Past) -> FastMap<usize, u32> {
        let mut counts: FastMap<usize, u32> = FastMap::default();
        for (t, count) in past.live_reds() {
            if count > 0 {
                if let Some(&n) = self.index.get(t) {
                    counts.insert(n, count);
                }
            }
        }
        counts
    }

    fn choose_inner<F>(&self, touched: &Touched, mut live_reds: FastMap<usize, u32>, fill_prices: F, core_ms: u64) -> Choice
    where
        F: FnOnce(&[usize], &[(f64, f64, &'static str)], &mut [u64]),
    {
        let count = self.tests.len();
        if count == 0 {
            return Choice::default();
        }
        let rules = &self.rules;
        let mut scores = vec![(0.0f64, 0.0f64, ""); count];
        let mut active: Vec<usize> = Vec::new();
        let mut add = |n: usize, worth: f64, why: &'static str| {
            let (sum, best, reason) = &mut scores[n];
            let was_zero = *sum <= 0.0;
            *sum += worth;
            if was_zero && *sum > 0.0 {
                active.push(n);
            }
            if worth > *best {
                (*best, *reason) = (worth, why);
            }
        };

        // 1. Words of the touched files in the test's name (inverted index; only visits matching words).
        let mut scratch = vec![0.0f64; count];
        let mut hits: Vec<usize> = Vec::new();
        let mut of_paths_set: FastSet<String> = FastSet::default();
        let mut word_buf = String::with_capacity(64);
        for p in &touched.paths {
            push_words(p, &mut word_buf, &mut of_paths_set);
        }
        if !of_paths_set.is_empty() {
            let mut of_paths: Vec<String> = of_paths_set.into_iter().collect();
            of_paths.sort_unstable();
            for w in &of_paths {
                if let Some((idf_sq, list)) = self.word_index.get(w.as_str()) {
                    for &n in list {
                        if scratch[n] == 0.0 {
                            hits.push(n);
                        }
                        scratch[n] += *idf_sq;
                    }
                }
            }
            let mut most = 0.0f64;
            for &n in &hits {
                scratch[n] /= self.tests[n].denom;
                most = most.max(scratch[n]);
            }
            if most > 0.0 {
                let scale = rules.words / most;
                for &n in &hits {
                    add(n, scratch[n] * scale, "words of the touched files in its name");
                }
            }
            for &n in &hits {
                scratch[n] = 0.0;
            }
            hits.clear();
        }

        // 2 & 3. Own file (program or stem token in part), touched part, and dependent part.
        let stems_by_part = self.touched_stems(touched);
        let mut seen_own = vec![false; count];
        for p in &touched.paths {
            if let Some(list) = self.by_program.get(p.as_str()) {
                for &n in list {
                    if !seen_own[n] {
                        seen_own[n] = true;
                        add(n, rules.own_file, "its own file is touched");
                    }
                }
            }
        }
        for (&part_id, stems) in &stems_by_part {
            for &n in &self.parts[part_id] {
                if !seen_own[n] && self.tests[n].name.split(|c: char| !(c.is_alphanumeric() || c == '_')).any(|w| stems.contains(w)) {
                    seen_own[n] = true;
                    add(n, rules.own_file, "its own file is touched");
                }
                add(n, rules.part, "its part is touched");
            }
        }
        for part_name in &touched.parts {
            if let Some(&part_id) = self.part_index.get(part_name.as_str()) {
                if !stems_by_part.contains_key(&part_id) {
                    for &n in &self.parts[part_id] {
                        add(n, rules.dependent, "its part builds against a touched one");
                    }
                }
            }
        }

        // 4. Files the test read when it last ran (reuse `scratch` and `hits`).
        for r in touched.paths.iter().filter_map(|p| self.readers.get(p.as_str())) {
            let worth = rules.read / (1.0 + (r.len() as f64).ln());
            for &n in r {
                if scratch[n] == 0.0 {
                    hits.push(n);
                }
                scratch[n] = scratch[n].max(worth);
            }
        }
        for &n in &hits {
            add(n, scratch[n], "it reads a touched file");
        }

        // 5. Past reds: combine static `Before` records with live non-unsteady reds from `past`.
        for &(n, static_count) in &self.past_reds {
            let times = f64::from(static_count.max(live_reds.remove(&n).unwrap_or(0)));
            add(n, rules.past * (f64::ln_1p(times) / 2.0).min(1.0), "it went red before");
        }
        if !live_reds.is_empty() {
            let mut extra: Vec<(usize, u32)> = live_reds.into_iter().collect();
            extra.sort_unstable_by_key(|&(n, _)| n);
            for (n, live_count) in extra {
                let times = f64::from(live_count);
                add(n, rules.past * (f64::ln_1p(times) / 2.0).min(1.0), "it went red before");
            }
        }

        // 6. Past reds on one of the touched files (inverted index with per-red deduplication).
        if !self.red_by_path.is_empty() {
            let mut seen_red: FastSet<usize> = FastSet::default();
            let mut like: FastMap<usize, u32> = FastMap::default();
            for p in &touched.paths {
                if let Some(red_ids) = self.red_by_path.get(p.as_str()) {
                    for &red_id in red_ids {
                        if seen_red.insert(red_id) {
                            *like.entry(self.red_test[red_id]).or_default() += 1;
                        }
                    }
                }
            }
            for (n, times) in like {
                add(n, rules.past_like * f64::ln_1p(f64::from(times)).min(1.0), "it went red on a touched file before");
            }
        }

        if active.is_empty() {
            return Choice::default();
        }
        if core_ms == 0 {
            return Choice { tests: Vec::new(), left_out: active.len() };
        }

        // 7. Prices for active tests only.
        let default_price = rules.guess_core_ms.max(1);
        let mut price = vec![0u64; count];
        fill_prices(&active, &scores, &mut price);

        let least = rules.least_core_ms.max(1);
        let mut order: Vec<(f64, usize)> = Vec::with_capacity(active.len());
        for &n in &active {
            let cost = if price[n] == 0 { default_price } else { price[n] };
            let worth = scores[n].0 / (cost.max(least) as f64).powf(rules.price);
            order.push((worth, n));
        }
        order.sort_unstable_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));

        let (mut choice, mut left) = (Choice::default(), core_ms);
        for (i, (_, n)) in order.iter().enumerate() {
            if left == 0 {
                choice.left_out += order.len() - i;
                break;
            }
            let cost = if price[*n] == 0 { default_price } else { price[*n] };
            if cost > left {
                choice.left_out += 1;
                continue;
            }
            left -= cost;
            choice.tests.push(Picked { test: self.tests[*n].test.clone(), core_ms: cost, why: scores[*n].2.to_string() });
        }
        choice
    }
}

impl Choose for Chooser {
    /// `past` gives the prices (newest non-zero answer wins) and live non-unsteady reds since construction.
    fn choose(&self, _: &Place, touched: &Touched, past: &Past, core_ms: u64) -> Choice {
        if self.tests.is_empty() {
            return Choice::default();
        }
        let live_reds = self.live_reds_from_past(past);
        self.choose_inner(
            touched,
            live_reds,
            |active, _scores, price| {
                for &n in active {
                    price[n] = past.core_ms(&self.tests[n].test);
                }
            },
            core_ms,
        )
    }
}

/// The choice of a door: by the tests the project's log has listed until now, and the reds it saw.
pub struct FromLog<'a> {
    rules: Rules,
    log: Arc<dyn Log + 'a>,
    seen: Mutex<Seen>,
}

#[derive(Default)]
struct Seen {
    to: u64,
    listed: BTreeSet<TestId>,
    commits: FastMap<Oid, u32>,
    touched: Vec<BTreeSet<String>>,
    test_ids: FastMap<TestId, u32>,
    tests: Vec<TestId>,
    /// `(commit_id << 32) | test_id` for every test that answered Passed on that commit.
    passed: FastSet<u64>,
    /// Active non-unsteady failed test ids per commit_id.
    failed: FastMap<u32, FastSet<u32>>,
    chooser: Option<Arc<Chooser>>,
}

#[inline]
fn pair_key(cid: u32, tid: u32) -> u64 {
    (u64::from(cid) << 32) | u64::from(tid)
}

impl Seen {
    fn commit_id(&mut self, commit: &Oid) -> u32 {
        if let Some(&id) = self.commits.get(commit) {
            return id;
        }
        let id = self.touched.len() as u32;
        self.touched.push(BTreeSet::new());
        self.commits.insert(commit.clone(), id);
        id
    }

    fn test_id(&mut self, test: &TestId) -> u32 {
        if let Some(&id) = self.test_ids.get(test) {
            return id;
        }
        let id = self.tests.len() as u32;
        self.tests.push(test.clone());
        self.test_ids.insert(test.clone(), id);
        id
    }

    fn record_pass(&mut self, cid: u32, test: &TestId) -> bool {
        let tid = self.test_id(test);
        self.passed.insert(pair_key(cid, tid));
        let mut cleared = false;
        let empty = if let Some(set) = self.failed.get_mut(&cid) {
            cleared = set.remove(&tid);
            set.is_empty()
        } else {
            false
        };
        if empty {
            self.failed.remove(&cid);
        }
        cleared
    }

    fn reds(&self) -> Vec<Before> {
        let mut pairs: Vec<(u32, u32)> = Vec::new();
        for (&cid, tids) in &self.failed {
            for &tid in tids {
                pairs.push((tid, cid));
            }
        }
        pairs.sort_unstable();
        pairs
            .into_iter()
            .map(|(tid, cid)| Before { test: self.tests[tid as usize].clone(), paths: self.touched[cid as usize].clone() })
            .collect()
    }
}

impl<'a> FromLog<'a> {
    pub fn new(rules: Rules, log: Arc<dyn Log + 'a>) -> Self {
        Self { rules, log, seen: Mutex::default() }
    }

    /// None: no test was ever listed.
    fn chooser(&self) -> Result<Option<Arc<Chooser>>, Fault> {
        let mut seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
        let (mut lists, mut reds) = (false, false);
        for e in self.log.after(seen.to, usize::MAX)? {
            seen.to = e.seq;
            match &e.event {
                Event::Landed(l) => {
                    let cid = seen.commit_id(&l.place.commit);
                    if seen.touched[cid as usize] != l.touched.paths {
                        seen.touched[cid as usize] = l.touched.paths.clone();
                        if seen.failed.contains_key(&cid) {
                            reds = true;
                        }
                    }
                }
                Event::Listed { reads, gone, .. } => {
                    lists = true;
                    seen.listed.extend(reads.iter().map(|(t, _)| t.clone()));
                    seen.listed.retain(|t| !gone.contains(t));
                }
                Event::Answered(Proof { check: Check::Test(t), place, answer, .. }) => match answer {
                    Answer::Failed => {
                        let cid = seen.commit_id(&place.commit);
                        let tid = seen.test_id(t);
                        if !seen.passed.contains(&pair_key(cid, tid)) && seen.failed.entry(cid).or_default().insert(tid) {
                            reds = true;
                        }
                    }
                    Answer::Passed => {
                        let cid = seen.commit_id(&place.commit);
                        if seen.record_pass(cid, t) {
                            reds = true;
                        }
                    }
                    Answer::NotAnswered(_) => {}
                },
                Event::PassedBatch(b) => {
                    let cid = seen.commit_id(&b.place.commit);
                    for item in &b.tests {
                        if seen.record_pass(cid, &item.test) {
                            reds = true;
                        }
                    }
                }
                _ => {}
            }
        }
        if (lists || reds) && !seen.listed.is_empty() {
            let tests: Vec<Known> = seen.listed.iter().map(|t| Known { test: t.clone(), read: Vec::new() }).collect();
            let current_reds = seen.reds();
            seen.chooser = Some(Arc::new(Chooser::new(self.rules.clone(), &tests, &current_reds)));
        }
        Ok(seen.chooser.clone())
    }
}

impl Choose for FromLog<'_> {
    fn choose(&self, place: &Place, touched: &Touched, past: &Past, core_ms: u64) -> Choice {
        // fail-open-allow: a log that does not read ends the entry itself, which writes its row there
        self.chooser().ok().flatten().map_or_else(Choice::default, |chooser| chooser.choose(place, touched, past, core_ms))
    }
}
