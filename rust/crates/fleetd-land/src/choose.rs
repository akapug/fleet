//! B. The order in which a change asks its tests: the likeliest to go red first, a short one before a long one.
//!
//! What counts is what is known for any project without a tool of its own: which tests went red before, and on changes of
//! the same files; and what of the touched files stands in the test's name. A test that is not chosen stays due for the
//! standing runner (behind.rs), which reaches it as its cores allow.

use crate::kinds::{Answer, Check, Fault, NoneOwed, Oid, Place, Proof, TestId, Touched};
use crate::log::{Event, Log};
use crate::seams::{Choice, Choose, Past, Picked};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::hash::{BuildHasherDefault, Hasher};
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
        Self { own_file: 2.0, words: 1.0, part: 0.3, dependent: 0.05, past: 0.2, past_like: 0.4, price: 0.5, least_core_ms: 50, guess_core_ms: 400 }
    }
}

/// A test that went red, and the files of the change it went red on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Before {
    pub test: TestId,
    pub paths: crate::kinds::Names,
}

/// A test that is there.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Known {
    pub test: TestId,
}

struct Row {
    test: TestId,
    name: String,
    /// Precomputed `sqrt(sum(rare(w)^2)) + 1.0` over this test's distinct name words.
    denom: f64,
}

/// The files a runner's name for a test says it is, beside its program: PATH of SUITE/PATH (the Go runner's
/// "TestSuites/<path>", go/suites/suites_test.go), and where the name is a file (`spec/lib/door_spec.rb`; `test/room.test.ts`
/// of the part `workers/room`) that file, from the repository's root and from its part.
fn files_named(part: &str, name: &str) -> Vec<String> {
    let mut files: Vec<String> = name.split_once('/').map(|(_, path)| path.to_owned()).filter(|p| !p.is_empty()).into_iter().collect();
    if name.contains(['/', '.']) && !name.contains("::") {
        files.extend([format!("{}/{name}", part.trim_end_matches('/')), name.to_owned()]);
    }
    files
}

/// Whether one of these changed files is the test's own.
pub(crate) fn own_file_in(test: &TestId, paths: &crate::kinds::Names) -> bool {
    let [part, program, name]: [String; 3] = test.clone().into();
    files_named(&part, &name).into_iter().chain([program]).any(|file| paths.iter().any(|p| p.as_str() == file))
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
    /// The file a test is (its program, or the path in its name) -> test indices.
    by_program: FastMap<String, Vec<usize>>,
    /// Lower-case word (len > 3) -> `(idf^2, sorted distinct test indices)`.
    word_index: FastMap<String, (f64, Vec<usize>)>,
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

pub(crate) fn stem(path: &str) -> &str {
    let file = path.rsplit_once('/').map_or(path, |x| x.1);
    file.split_once('.').map_or(file, |x| x.0)
}

/// The words of a test's name: one of them may be the stem of the file it stands in.
pub(crate) fn name_words(name: &str) -> impl Iterator<Item = &str> {
    name.split(|c: char| !(c.is_alphanumeric() || c == '_'))
}

pub(crate) fn stands_in(path: &str, part: &str) -> bool {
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
            past_reds: Vec::new(),
            red_test: Vec::new(),
            red_by_path: FastMap::default(),
        };
        let mut buf = String::with_capacity(64);
        for t in tests {
            me.know(&t.test, &mut buf);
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
        let files = files_named(&part, &name);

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
        for file in files {
            self.by_program.entry(file).or_default().push(n);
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
        let mut is_touched = vec![false; count];
        for p in &touched.paths {
            if let Some(list) = self.by_program.get(p.as_str()) {
                for &n in list {
                    is_touched[n] = true;
                    if !seen_own[n] {
                        seen_own[n] = true;
                        add(n, rules.own_file, "its own file is touched");
                    }
                }
            }
        }
        for (&part_id, stems) in &stems_by_part {
            for &n in &self.parts[part_id] {
                if !seen_own[n] && name_words(&self.tests[n].name).any(|w| stems.contains(w)) {
                    seen_own[n] = true;
                    add(n, rules.own_file, "its own file is touched");
                }
                add(n, rules.part, "its part is touched");
            }
        }
        // A touched part names its tests by its last piece too (`rust/crates/fleetd-front` -> `fleetd-front`), as behind.rs does.
        let mut dep_parts: FastSet<usize> = FastSet::default();
        for part_name in &touched.parts {
            for name in [part_name.as_str(), part_name.rsplit('/').next().unwrap_or(part_name.as_str())] {
                if let Some(&part_id) = self.part_index.get(name) {
                    dep_parts.insert(part_id);
                }
            }
        }
        let mut dep_parts: Vec<usize> = dep_parts.into_iter().collect();
        dep_parts.sort_unstable();
        for part_id in dep_parts {
            if !stems_by_part.contains_key(&part_id) {
                for &n in &self.parts[part_id] {
                    add(n, rules.dependent, "its part builds against a touched one");
                }
            }
        }

        // 4. Past reds: combine static `Before` records with live non-unsteady reds from `past`. Their points wait
        //    for step 5 and the apply below: a red alone points at nothing the change touched, so it only raises a
        //    test that already has a point (its own file, its part, a dependent part, the words, a red on a touched file).
        let mut past: Vec<(usize, f64)> = Vec::with_capacity(self.past_reds.len());
        for &(n, static_count) in &self.past_reds {
            let times = f64::from(static_count.max(live_reds.remove(&n).unwrap_or(0)));
            past.push((n, rules.past * (f64::ln_1p(times) / 2.0).min(1.0)));
        }
        if !live_reds.is_empty() {
            let mut extra: Vec<(usize, u32)> = live_reds.into_iter().collect();
            extra.sort_unstable_by_key(|&(n, _)| n);
            for (n, live_count) in extra {
                let times = f64::from(live_count);
                past.push((n, rules.past * (f64::ln_1p(times) / 2.0).min(1.0)));
            }
        }

        // 5. Past reds on one of the touched files (inverted index with per-red deduplication).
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

        // The deferred past reds land now that every other sign has spoken: `add`'s borrow of `scores` has ended,
        // and a test with a point is already active, so this is `add` gated on one being there.
        for (n, worth) in past {
            let (sum, best, reason) = &mut scores[n];
            if *sum > 0.0 {
                *sum += worth;
                if worth > *best {
                    (*best, *reason) = (worth, "it went red before");
                }
            }
        }

        if active.is_empty() {
            return Choice { none_owed: Some(NoneOwed::NoTest), ..Choice::default() };
        }
        if core_ms == 0 {
            return Choice { left_out: active.len(), none_owed: Some(NoneOwed::TooCostly), ..Choice::default() };
        }

        // 6. Prices for active tests only.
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
        for (_, n) in &order {
            let cost = if price[*n] == 0 { default_price } else { price[*n] };
            // A test whose own file the change touched always runs right behind it, whatever it costs, and takes nothing
            // from the limit: without it a green there says nothing about what the change itself wrote.
            if !is_touched[*n] {
                if cost > left {
                    choice.left_out += 1;
                    continue;
                }
                left -= cost;
            }
            choice.tests.push(Picked { test: self.tests[*n].test.clone(), core_ms: cost, why: scores[*n].2.to_string() });
        }
        // Nothing fitted, so every one of them costs more than the whole limit.
        if choice.tests.is_empty() {
            choice.none_owed = Some(NoneOwed::TooCostly);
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
    /// Those of them that name a danger.
    guards: BTreeSet<TestId>,
    commits: FastMap<Oid, u32>,
    touched: Vec<crate::kinds::Names>,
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
        self.touched.push(Default::default());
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
                Event::Listed { reads, guards, gone, .. } => {
                    lists = true;
                    for (test, on) in guards {
                        if *on { seen.guards.insert(test.clone()) } else { seen.guards.remove(test) };
                    }
                    seen.guards.retain(|t| !gone.contains(t));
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
            let tests: Vec<Known> = seen.listed.iter().map(|t| Known { test: t.clone() }).collect();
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
    fn guards(&self, test: &TestId) -> bool {
        self.chooser().is_err() || self.seen.lock().unwrap_or_else(PoisonError::into_inner).guards.contains(test)
    }
}
