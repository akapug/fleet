
use super::{findings, reviewrows::{apply_event, Rows}, verdict, Say, Settings, Tasks};
use fleetd_chat::names::recipient_matches;
use fleetd_infra::{
    duty::{Call, Refusal},
    fabhome,
    fs::chain,
    ledger::{Bounds, Fault, Ledger, Tail},
};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Bound::{Included, Unbounded};
use std::{path::Path, time::Instant};

pub(super) mod send;

pub(super) const LEDGER: &str = "dispatches.jsonl";
/// Maximum number of non-pinned ended dispatches retained as full JSON `Value` trees in RAM.
/// Active rows (`open`/`held`/missing status) and all rows belonging to their connected chains stay hot;
/// older ended dispatches beyond this cap are kept cold on disk via compact byte-span indexing
/// and rehydrated losslessly from `dispatches.jsonl` on demand.
pub(crate) const ENDED_CAP: usize = 256;
pub(crate) const CENSUS_BOUND: &str = "dispatches (active + active chains + at most 256 recent ended in RAM; older ended cold on disk)";

pub(super) const USAGE: &str = "usage: fab dispatch send <recipient> <lane> <message...> --ref TIP --kind build|review --new-work|--supersedes ID [--repo PATH] [--task T] [--deadline-s S] [--plan-cases PATH [--part PART] [--plan-rev REV]] [--to-named] (or OMIT the message and pipe the body on stdin)
       fab dispatch send <recipient> <lane> <message...> --ref TIP --kind build --new-work --repo PATH --unit task/<parent>:<op> (requires bound unit authority)
       fab dispatch send auto <lane> <message> --ref TIP --kind review --new-work --repo PATH [--land-ticket ID --land-author SEAT]  (the paired family's reader, by land.read.pairs; a review naming the lead goes there too unless --to-named or dispatch.review_lead_redirect is off; a seat whose family is rationed, as SIP, is passed over by name unless the message opens with READ FIRST: logins, release tools, deletes, money)
       fab dispatch list [--open] [--held] [--json] [--id-prefix P]... [--mine] [--issued] [--to SEAT] [--lane L] [--all] [--all-projects]
       fab dispatch show <row-id-prefix>  (triage is the same verb)
       fab dispatch verdict <row-id-prefix> <tip> --concur|--fix [--measured|--inferred|--unverified] [--patch-tip SHA] [--finding TEXT]... [--reviewer-model M --reviewer-run R [--author-model A]] <evidence...>
       fab dispatch verify ROW FULL_PATCH_SHA EVIDENCE...
       fab dispatch cancel <row-id-prefix> [<reason...>]
       fab dispatch melds [--hours N]
       fab dispatch weekly [--days N] [--json]
A read is asked in the pair's room; a row is its record (docs/meld-first.md).";

fn unknown_command(op: &str, args: &[String]) -> Say {
    const FLAGS: crate::argv::FlagSpec = crate::argv::FlagSpec {
        switches: &["--new-work", "--unit", "--open", "--held", "--json", "--mine", "--issued", "--all", "--all-projects",
            "--concur", "--fix", "--measured", "--inferred", "--unverified"],
        valued: &["--ref", "--kind", "--supersedes", "--repo", "--task", "--deadline-s", "--plan-cases", "--plan-rev", "--part", "--land-ticket", "--land-author", "--id-prefix",
            "--to", "--lane", "--patch-tip", "--finding", "--reviewer-model", "--reviewer-run", "--author-model", "--hours", "--days"],
        rest: &[],
    };
    // Per-subverb narrowing: each subverb's usage line in USAGE names its own flags; an unnamed subverb keeps FLAGS.
    let spec = match args.first().map(String::as_str) {
        Some("send") => &crate::argv::FlagSpec {
            switches: &["--new-work", "--to-named"],
            valued: &["--ref", "--kind", "--repo", "--task", "--deadline-s", "--plan-cases", "--plan-rev", "--part", "--supersedes", "--unit", "--land-ticket", "--land-author"],
            rest: &[],
        },
        Some("list") => &crate::argv::FlagSpec {
            switches: &["--open", "--held", "--json", "--mine", "--issued", "--all", "--all-projects"],
            valued: &["--id-prefix", "--to", "--lane"],
            rest: &[],
        },
        Some("show") | Some("triage") => &crate::argv::FlagSpec { switches: &[], valued: &[], rest: &[] },
        Some("verdict") => &crate::argv::FlagSpec {
            switches: &["--concur", "--fix", "--measured", "--inferred", "--unverified"],
            valued: &["--patch-tip", "--finding", "--reviewer-model", "--reviewer-run", "--author-model"],
            rest: &[],
        },
        Some("cancel") => &crate::argv::FlagSpec { switches: &[], valued: &[], rest: &[] },
        Some("melds") => &crate::argv::FlagSpec { switches: &[], valued: &["--hours"], rest: &[] },
        Some("weekly") => &crate::argv::FlagSpec { switches: &["--json"], valued: &["--days"], rest: &[] },
        _ => &FLAGS,
    };
    if let Some(why) = crate::argv::guard("fab dispatch", args, spec, super::no_text) {
        return Say::default().fail(2, &why);
    }
    let successor = match op {
        "hold" => "a read that waits on someone else is said in the room (`fleet chat meld say ROOM --marker HOLD`), and the row stays its record",
        "retip" => "a read on a new tip is a new ask in the room (`fleet chat meld invite PEER TOPIC --tip SHA`), and `fab dispatch send --supersedes ID` writes the row",
        "rebind" => "moving a read to another seat is inviting that seat to the room (`fleet chat meld invite PEER TOPIC`), and `fab dispatch send` writes the row to it",
        "close" => "a read ends in the room's AGREED (`fleet chat meld agree ROOM SHA ...`), which is what the land reads",
        "cured" => "a cure is read in the room (`fleet chat meld invite PEER TOPIC --tip SHA`), and `fab dispatch send --supersedes ID` writes the row",
        "lead-context" => "who can take a read is `fleet chat seats --for TIP`, which names the one reason each other seat cannot",
        "also" => "a second read on the same work is another ask in the room (`fleet chat meld invite PEER TOPIC`)",
        _ => return Say::default().fail(2, &format!("fab dispatch: `{op}` isn't on this version. {USAGE}")),
    };
    Say::default().fail(2, &format!("fab dispatch: `{op}` isn't on this version: {successor}. `fab dispatch --help` lists the verbs this version serves."))
}

/// Compact byte span of one raw JSONL event line in `dispatches.jsonl`.
#[derive(Clone, Copy, Debug)]
struct EventSpan {
    offset: u64,
    len: u32,
}

/// Compact on-disk index entry for one evicted ended dispatch row (~96 B vs ~3,750 B as a `serde_json::Value` tree).
#[derive(Clone, Debug)]
pub(super) struct ColdEntry {
    pub(super) id: Box<str>,
    span_start: u32,
    span_len: u16,
    pub(super) is_review: bool,
    pub(super) latest_ts: i64,
    pub(super) unknown_ts: bool,
    pub(super) tip_sha1: Option<[u8; 20]>,
    pub(super) tip_non_sha1: bool,
    pub(super) chain_root_hash: u64,
}

pub(crate) struct Book {
    pub(super) ledger: Ledger,
    pub(super) rows: Rows,
    hot_spans: HashMap<String, Vec<EventSpan>>,
    touched: HashMap<String, u64>,
    touch_seq: u64,
    pub(super) cold: BTreeMap<Box<str>, ColdEntry>,
    cold_spans: Vec<EventSpan>,
    cold_dead_spans: usize,
}

fn unavailable(fault: Fault) -> String {
    format!("dispatch ledger unavailable: {fault:?}")
}

fn is_ended_row(row: &Value) -> bool {
    matches!(row["status"].as_str(), Some("verdict" | "cancelled" | "closed"))
}

pub(super) fn parse_sha1_hex(tip: &str) -> Option<[u8; 20]> {
    let b = tip.as_bytes();
    if b.len() != 40 {
        return None;
    }
    let hex = |c: u8| match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    };
    let mut out = [0u8; 20];
    for i in 0..20 {
        out[i] = (hex(b[2 * i])? << 4) | hex(b[2 * i + 1])?;
    }
    Some(out)
}

pub(super) fn chain_root_of(row: &Value) -> &str {
    let cr = text(row, "chain_root");
    if cr.is_empty() { text(row, "id") } else { cr }
}

pub(super) fn fnv1a_64(s: &str) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for &b in s.as_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

fn cold_entry_meta(row: &Value, span_start: u32, span_len: u16) -> ColdEntry {
    use fleetd_infra::json::truthy;
    use fleetd_infra::time::strict_ts_epoch;
    let id = text(row, "id");
    let is_review = row["kind"] == "review";
    let mut latest_ts = i64::MIN;
    let mut unknown_ts = false;
    let mut consider_ts = |raw: &str, count_unknown: bool| {
        match strict_ts_epoch(raw) {
            Some(secs) => latest_ts = latest_ts.max(secs.ceil() as i64),
            None if count_unknown => unknown_ts = true,
            None => {}
        }
    };
    consider_ts(text(row, "ts"), false);
    let has_verdict = matches!(text(row, "status"), "verdict" | "closed") && truthy(&row["polarity"]);
    consider_ts(text(row, "verdict_ts"), is_review && has_verdict);
    if let Some(unbound) = row["unbound_verdicts"].as_array() {
        for kept in unbound.iter().filter(|r| r.is_object()) {
            consider_ts(text(kept, "ts"), is_review);
        }
    }
    let tip = text(row, "tip");
    let tip_sha1 = parse_sha1_hex(tip);
    let tip_non_sha1 = !tip.is_empty() && tip_sha1.is_none();
    let chain_root_hash = fnv1a_64(chain_root_of(row));
    ColdEntry {
        id: id.into(),
        span_start,
        span_len,
        is_review,
        latest_ts,
        unknown_ts,
        tip_sha1,
        tip_non_sha1,
        chain_root_hash,
    }
}

fn replay_spans_with_file(
    file: &std::fs::File,
    spans: &[EventSpan],
    buf: &mut Vec<u8>,
) -> Result<Value, String> {
    use std::os::unix::fs::FileExt;
    let mut tmp = Rows::new();
    for span in spans {
        buf.resize(span.len as usize, 0);
        file.read_exact_at(buf, span.offset)
            .map_err(|e| format!("dispatch ledger cold read failed at {}: {e}", span.offset))?;
        let line = buf.strip_suffix(b"\n").unwrap_or(buf);
        let obj: serde_json::Map<String, Value> = fleetd_infra::json::decode(line)
            .map_err(|e| format!("corrupt cold dispatch event at {}: {e}", span.offset))?;
        apply_event(&mut tmp, &Value::Object(obj));
    }
    tmp.into_values()
        .next()
        .ok_or_else(|| "cold dispatch entry rehydrated no row".to_owned())
}

impl Book {
    fn new(ledger: Ledger) -> Self {
        Self {
            ledger,
            rows: Rows::new(),
            hot_spans: HashMap::new(),
            touched: HashMap::new(),
            touch_seq: 0,
            cold: BTreeMap::new(),
            cold_spans: Vec::new(),
            cold_dead_spans: 0,
        }
    }

    #[cfg(test)]
    pub(super) fn from_rows_for_test(rows: Rows) -> Self {
        let mut book = Self::new(
            Ledger::open(std::env::temp_dir().join("fleetd-tasks-test-rows-only.jsonl"), Bounds::default())
                .expect("test ledger path"),
        );
        book.rows = rows;
        book
    }

    fn clear(&mut self) {
        self.rows.clear();
        self.hot_spans.clear();
        self.touched.clear();
        self.touch_seq = 0;
        self.cold.clear();
        self.cold_spans.clear();
        self.cold_dead_spans = 0;
    }

    pub(super) fn total_len(&self) -> usize {
        self.rows.len() + self.cold.len()
    }

    fn spans_of(&self, entry: &ColdEntry) -> &[EventSpan] {
        let start = entry.span_start as usize;
        let end = start.saturating_add(entry.span_len as usize).min(self.cold_spans.len());
        &self.cold_spans[start..end]
    }

    fn open_ledger_ro(&self) -> Result<std::fs::File, String> {
        fleetd_infra::fs::open_no_follow(self.ledger.path(), std::fs::OpenOptions::new().read(true), true)
            .map_err(|e| format!("dispatch ledger unavailable: {e}"))
    }

    fn rehydrate_entry(&self, entry: &ColdEntry) -> Result<Value, String> {
        let file = self.open_ledger_ro()?;
        let mut buf = Vec::new();
        replay_spans_with_file(&file, self.spans_of(entry), &mut buf)
    }

    /// Rehydrate a cold entry back into `self.rows` + `self.hot_spans` BEFORE applying a newly appended event,
    /// failing closed if the ledger cannot be read or replayed cleanly.
    fn promote_cold(&mut self, id: &str) -> Result<(), String> {
        let Some(entry) = self.cold.get(id).cloned() else { return Ok(()) };
        let spans = self.spans_of(&entry).to_vec();
        let file = self.open_ledger_ro()?;
        let mut buf = Vec::new();
        let row = replay_spans_with_file(&file, &spans, &mut buf)?;
        self.cold.remove(id);
        self.cold_dead_spans = self.cold_dead_spans.saturating_add(spans.len());
        self.rows.insert(id.to_owned(), row);
        self.hot_spans.insert(id.to_owned(), spans);
        Ok(())
    }

    fn apply_tail(&mut self, tail: Tail) -> Result<(), String> {
        if tail.reset {
            self.clear();
        }
        for ((event, offset), size) in tail.rows.into_iter().zip(tail.offsets).zip(tail.sizes) {
            let event = event.ok_or("unreadable dispatch event; nothing was written")?;
            let len = u32::try_from(size).map_err(|_| "dispatch event span exceeds u32".to_owned())?;
            if let Some(id) = event.get("id").and_then(Value::as_str) {
                if self.cold.contains_key(id) {
                    self.promote_cold(id)?;
                }
                if !self.cold.is_empty() {
                    if let Some(sup) = event.get("supersedes").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                        if self.cold.contains_key(sup) {
                            self.promote_cold(sup)?;
                        }
                    }
                    if let Some(cr) = event.get("chain_root").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                        let h = fnv1a_64(cr);
                        let ids: Vec<String> = self
                            .cold
                            .values()
                            .filter(|e| e.chain_root_hash == h || &*e.id == cr)
                            .map(|e| e.id.to_string())
                            .collect();
                        for cid in ids {
                            self.promote_cold(&cid)?;
                        }
                    }
                }
                self.hot_spans.entry(id.to_owned()).or_default().push(EventSpan { offset, len });
                self.touch_seq = self.touch_seq.saturating_add(1);
                self.touched.insert(id.to_owned(), self.touch_seq);
            }
            apply_event(&mut self.rows, &Value::Object(event));
        }
        self.evict_excess();
        Ok(())
    }

    fn evict_excess(&mut self) {
        if self.rows.len() <= ENDED_CAP {
            return;
        }
        let mut active_roots: HashSet<String> = HashSet::new();
        let mut pinned: HashSet<String> = HashSet::new();
        for (id, row) in &self.rows {
            if !is_ended_row(row) {
                pinned.insert(id.clone());
                active_roots.insert(chain_root_of(row).to_owned());
            }
        }
        if !active_roots.is_empty() {
            for (id, row) in &self.rows {
                if active_roots.contains(chain_root_of(row)) {
                    pinned.insert(id.clone());
                }
            }
            // Also pin any `supersedes` ancestor chain of a pinned row even if `chain_root` differed.
            let mut stack: Vec<String> = pinned.iter().cloned().collect();
            while let Some(cur) = stack.pop() {
                if let Some(sup) = self.rows.get(&cur).map(|r| text(r, "supersedes")).filter(|s| !s.is_empty()) {
                    if self.rows.contains_key(sup) && pinned.insert(sup.to_owned()) {
                        stack.push(sup.to_owned());
                    }
                }
            }
        }
        let mut candidates: Vec<(u64, String)> = self
            .rows
            .keys()
            .filter(|id| !pinned.contains(*id) && self.hot_spans.get(*id).is_some_and(|s| !s.is_empty() && s.len() <= u16::MAX as usize))
            .map(|id| (self.touched.get(id).copied().unwrap_or(0), id.clone()))
            .collect();
        if candidates.len() <= ENDED_CAP {
            return;
        }
        candidates.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        let drop_n = candidates.len() - ENDED_CAP;
        for (_, id) in candidates.into_iter().take(drop_n) {
            let Ok(span_start) = u32::try_from(self.cold_spans.len()) else { break };
            let Some(row) = self.rows.remove(&id) else { continue };
            let Some(spans) = self.hot_spans.remove(&id) else {
                self.rows.insert(id, row);
                continue;
            };
            self.touched.remove(&id);
            let span_len = spans.len() as u16;
            self.cold_spans.extend(spans);
            let entry = cold_entry_meta(&row, span_start, span_len);
            self.cold.insert(entry.id.clone(), entry);
        }
        if self.cold_dead_spans > self.cold_spans.len() / 2 && self.cold_spans.len() > 65_536 {
            let mut compacted = Vec::with_capacity(self.cold_spans.len().saturating_sub(self.cold_dead_spans));
            for entry in self.cold.values_mut() {
                let start = entry.span_start as usize;
                let end = start.saturating_add(entry.span_len as usize).min(self.cold_spans.len());
                let new_start = compacted.len() as u32;
                compacted.extend_from_slice(&self.cold_spans[start..end]);
                entry.span_start = new_start;
            }
            self.cold_spans = compacted;
            self.cold_dead_spans = 0;
        }
    }

    // A cursor is reusable only while the chain proves the cached prefix.
    // Take the book out of its slot: a failed read discards the cursor too.
    fn refresh<'a>(slot: &'a mut Option<Book>, path: &Path, bounds: Bounds) -> Result<&'a mut Book, String> {
        let mut cached = slot.take();
        let reuse = match &mut cached {
            Some(book) if book.ledger.path() == path => book.ledger.witness().map_err(unavailable)?,
            _ => false,
        };
        let mut book = if reuse {
            cached.unwrap()
        } else {
            Book::new(Ledger::open(path.to_owned(), bounds).map_err(unavailable)?)
        };
        book.ledger.set_bounds(bounds);
        let tail = book.ledger.read().map_err(unavailable)?;
        book.apply_tail(tail)?;
        Ok(slot.insert(book))
    }

    /// Fold the lines this writer just appended into `self` while still holding the chain and
    /// book locks, so readers and `Duty::census` see the new state immediately without re-reading
    /// the whole file.
    pub(super) fn absorb_tail(&mut self) {
        let Ok(tail) = self.ledger.read() else { return };
        if self.apply_tail(tail).is_err() {
            self.clear();
        }
    }

    /// Exact prefix resolution across ALL rows (hot + cold), returning an owned `Value` by rehydrating
    /// on demand when the unique match is cold. Preserves exact ambiguity errors across all IDs.
    pub(super) fn resolve_owned(&self, prefix: &str) -> Result<Value, String> {
        let prefix = prefix.trim();
        if prefix.is_empty() {
            return Err("a row id is required".into());
        }
        let mut hot_hits = self.rows.range::<str, _>((Included(prefix), Unbounded)).take_while(|(id, _)| id.starts_with(prefix));
        let mut cold_hits = self.cold.range::<str, _>((Included(prefix), Unbounded)).take_while(|(id, _)| id.starts_with(prefix));
        let first_hot = hot_hits.next();
        let first_cold = cold_hits.next();
        let count = usize::from(first_hot.is_some())
            + hot_hits.count()
            + usize::from(first_cold.is_some())
            + cold_hits.count();
        match count {
            0 => Err(format!("no row {prefix} (fab dispatch list)")),
            1 => match (first_hot, first_cold) {
                (Some((_, row)), None) => Ok(row.clone()),
                (None, Some((_, entry))) => self.rehydrate_entry(entry),
                _ => unreachable!(),
            },
            n => Err(format!("{prefix} is ambiguous: {n} rows start with it")),
        }
    }

    pub(super) fn get_owned(&self, id: &str) -> Result<Option<Value>, String> {
        if let Some(row) = self.rows.get(id) {
            return Ok(Some(row.clone()));
        }
        if let Some(entry) = self.cold.get(id) {
            return self.rehydrate_entry(entry).map(Some);
        }
        Ok(None)
    }

    /// Rehydrate only cold entries matching `pred`, opening `dispatches.jsonl` once.
    pub(super) fn rehydrate_matching(&self, pred: impl Fn(&ColdEntry) -> bool) -> Result<Vec<Value>, String> {
        if self.cold.is_empty() {
            return Ok(Vec::new());
        }
        let matched: Vec<&ColdEntry> = self.cold.values().filter(|e| pred(e)).collect();
        if matched.is_empty() {
            return Ok(Vec::new());
        }
        let file = self.open_ledger_ro()?;
        let mut buf = Vec::new();
        let mut out = Vec::with_capacity(matched.len());
        for entry in matched {
            out.push(replay_spans_with_file(&file, self.spans_of(entry), &mut buf)?);
        }
        Ok(out)
    }

    /// Materialize a temporary complete `Rows` map (hot + all cold entries) without pinning cold rows in `self`.
    pub(super) fn materialize_full(&self) -> Result<Rows, String> {
        let mut full = self.rows.clone();
        if self.cold.is_empty() {
            return Ok(full);
        }
        let file = self.open_ledger_ro()?;
        let mut buf = Vec::new();
        for entry in self.cold.values() {
            let row = replay_spans_with_file(&file, self.spans_of(entry), &mut buf)?;
            full.insert(entry.id.to_string(), row);
        }
        Ok(full)
    }

    fn heap_bytes(&self) -> u64 {
        use fleetd_infra::heap::{bytes_of, shallow_hash, shallow_tree};
        let rows_b = bytes_of(&self.rows);
        let hot_spans_b = shallow_hash(&self.hot_spans) as u64
            + self.hot_spans.values().map(|v| (v.capacity() * std::mem::size_of::<EventSpan>()) as u64).sum::<u64>();
        let touched_b = shallow_hash(&self.touched) as u64;
        let cold_b = shallow_tree(&self.cold) as u64
            + self.cold.values().map(|e| e.id.len() as u64).sum::<u64>();
        let cold_spans_b = (self.cold_spans.capacity() * std::mem::size_of::<EventSpan>()) as u64;
        rows_b
            .saturating_add(hot_spans_b)
            .saturating_add(touched_b)
            .saturating_add(cold_b)
            .saturating_add(cold_spans_b)
    }

    pub(crate) fn census(slot: &std::sync::Mutex<Option<Book>>) -> fleetd_infra::heap::Reading {
        use fleetd_infra::heap::{peek, take_sampled, Reading};
        let reading = Reading::new("tasks.dispatches", "lib.rs:Tasks::dispatches", CENSUS_BOUND).bound(ENDED_CAP);
        match peek(slot) {
            Ok(held) => match held.as_ref() {
                Some(book) => {
                    take_sampled();
                    reading.entries(book.total_len()).bytes(book.heap_bytes())
                }
                None => reading.bytes(0),
            },
            Err(why) => reading.skipped(why),
        }
    }
}

fn text<'a>(row: &'a Value, key: &str) -> &'a str { row[key].as_str().unwrap_or_default() }
fn short(s: &str) -> String { s.chars().take(12).collect() }

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanAssignment {
    pub dispatch_id: String,
    pub recipient: String,
    pub lane: String,
    pub task: Option<String>,
    pub repo_root: Option<String>,
    pub plan_cases: String,
    pub plan_rev: Option<String>,
    pub plan_part: Option<String>,
}

fn same_repo(repo_root: &str, cwd: &str) -> bool {
    let repo = Path::new(repo_root);
    let here = Path::new(cwd);
    if here.starts_with(repo) {
        return true;
    }
    if let (Ok(r), Ok(h)) = (repo.canonicalize(), here.canonicalize()) {
        if h.starts_with(&r) {
            return true;
        }
        if let (Some(rg), Some(hg)) = (
            fleetd_infra::routeread::common_gitdir(&r),
            fleetd_infra::routeread::common_gitdir(&h),
        ) {
            if rg == hg {
                return true;
            }
        }
    }
    false
}

impl Tasks {
    /// Active build dispatches addressed to `seat` (matching `cwd` when the row carries a `repo_root`) that bind a
    /// plan cases file (`plan_cases`), sorted deterministically by `(plan_part, dispatch_id)`.
    ///
    /// Fails closed (`Err`) if the dispatch ledger cannot be read OR if an active build dispatch for this seat/repo
    /// declares `plan_cases` as empty/non-string or sets `plan_part`/`plan_rev` without a readable `plan_cases` path.
    pub fn active_plan_assignments(&self, seat: &str, cwd: Option<&str>) -> Result<Vec<PlanAssignment>, String> {
        let seat = seat.trim();
        if seat.is_empty() {
            return Ok(Vec::new());
        }
        let cwd = cwd.map(str::trim).filter(|s| !s.is_empty());
        self.with_dispatch_rows(|rows| -> Result<Vec<PlanAssignment>, String> {
            let mut out = Vec::new();
            for row in rows.values() {
                if row["kind"].as_str() != Some("build") {
                    continue;
                }
                if !matches!(row["status"].as_str(), Some("open" | "held")) {
                    continue;
                }
                if fleetd_infra::json::truthy(&row["superseded_by"])
                    || fleetd_infra::json::truthy(&row["retracted"])
                    || fleetd_infra::json::truthy(&row["cancelled_after_read"])
                    || fleetd_infra::json::truthy(&row["close_reason"])
                {
                    continue;
                }
                let recipient = text(row, "recipient");
                if !recipient_matches(seat, recipient) {
                    continue;
                }
                let repo_root = row["repo_root"].as_str().map(str::trim).filter(|s| !s.is_empty());
                if let (Some(rr), Some(here)) = (repo_root, cwd) {
                    if !same_repo(rr, here) {
                        continue;
                    }
                }
                let plan_rev = row["plan_rev"].as_str().map(str::trim).filter(|s| !s.is_empty());
                let plan_part = row["plan_part"].as_str().map(str::trim).filter(|s| !s.is_empty());
                let id = text(row, "id");
                let plan_cases = match row.get("plan_cases") {
                    None | Some(Value::Null) => {
                        if plan_part.is_some() || plan_rev.is_some() {
                            return Err(format!(
                                "build dispatch {} sets plan_part/plan_rev without plan_cases",
                                short(id)
                            ));
                        }
                        continue;
                    }
                    Some(Value::String(s)) => {
                        let trimmed = s.trim();
                        if trimmed.is_empty() {
                            return Err(format!(
                                "build dispatch {} has an empty plan_cases path",
                                short(id)
                            ));
                        }
                        trimmed
                    }
                    Some(_) => {
                        return Err(format!(
                            "build dispatch {} has a non-string plan_cases field",
                            short(id)
                        ));
                    }
                };
                out.push(PlanAssignment {
                    dispatch_id: id.to_owned(),
                    recipient: recipient.to_owned(),
                    lane: text(row, "lane").to_owned(),
                    task: row["task"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned),
                    repo_root: repo_root.map(str::to_owned),
                    plan_cases: plan_cases.to_owned(),
                    plan_rev: plan_rev.map(str::to_owned),
                    plan_part: plan_part.map(str::to_owned),
                });
            }
            out.sort_by(|a, b| a.plan_part.cmp(&b.plan_part).then_with(|| a.dispatch_id.cmp(&b.dispatch_id)));
            Ok(out)
        })?
    }

    /// Like [`Self::active_plan_assignments`], for callers without a bound resident `Tasks` instance (e.g., standalone
    /// `HooksDuty`): returns `Ok(Vec::new())` when the dispatch ledger is absent, fails closed (`Err`) when the ledger
    /// path is unreadable, a symlink, or not a regular file, and otherwise reads active build plan assignments.
    pub fn active_plan_assignments_if_present(
        &self,
        seat: &str,
        cwd: Option<&str>,
    ) -> Result<Vec<PlanAssignment>, String> {
        let ledger = fabhome::for_global(self.root()).join("_global").join(LEDGER);
        match std::fs::symlink_metadata(&ledger) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(format!("dispatch ledger {} unreadable: {e}", ledger.display())),
            Ok(meta) if meta.file_type().is_symlink() || !meta.file_type().is_file() => {
                return Err(format!("dispatch ledger {} is not a regular file", ledger.display()));
            }
            Ok(_) => {}
        }
        self.active_plan_assignments(seat, cwd)
    }

    /// Project an owned answer from the hot resident dispatch rows (all active rows, all rows in
    /// active chains, and the bounded recent ended window) without rehydrating cold history. Keep
    /// the callback pure: the book is borrowed and other duties must run outside its lock.
    pub fn with_dispatch_rows<T>(&self, read: impl FnOnce(&Rows) -> T) -> Result<T, String> {
        self.with_dispatch_book(|book, _| read(&book.rows))
    }

    pub(super) fn with_dispatch_book<T>(&self, read: impl FnOnce(&Book, &Settings) -> T) -> Result<T, String> {
        let settings = Settings::load(self.root())?;
        let path = fabhome::for_global(self.root()).join("_global").join(LEDGER);
        let mut slot = self.dispatches.lock().unwrap_or_else(|e| e.into_inner());
        let book = Book::refresh(&mut slot, &path, settings.ledger)?;
        Ok(read(book, &settings))
    }
}

/// Return an owned snapshot so a preread never holds a dispatch lock across a provider call.
/// Consumers must resolve again at publication and reject changed provenance.
pub(super) fn lookup(t: &Tasks, prefix: &str) -> Result<Value, String> {
    t.with_dispatch_book(|book, _| book.resolve_owned(prefix))?
}

pub(super) fn read(t: &Tasks, call: &Call<'_>, args: &[String]) -> Result<Say, Refusal> {
    let denied = || Refusal::with("AUTH_DENIED", "a dispatch read needs a current enrolled seat");
    let seat = call.seat().ok_or_else(denied)?;
    let caller = call.caller.ok_or_else(denied)?;
    if !call.roster.current_seat(caller) { return Err(denied()); }
    // Usage errors require a current seat but never need the ledger.
    match args.first().map(String::as_str) {
        Some("list" | "show" | "triage" | "weekly" | "melds") => {}
        Some(op) => return Ok(unknown_command(op, args)),
        None => return Ok(Say::default().fail(2, USAGE)),
    }
    let answer = t
        .with_dispatch_book(|book, settings| super::dispatchread::read_book(book, seat, "fab dispatch", args, settings.melds_window_h))
        .and_then(|res| res)
        .unwrap_or_else(|_| Say::default().fail(1, "fab dispatch: ledger unavailable; review rows UNKNOWN"));
    if !call.roster.current_seat(caller) { return Err(denied()); }
    Ok(answer)
}

fn cancel(seat: &str, row: &Value, words: &[String]) -> Result<Value, Say> {
    let fail = |why: &str| Say::default().fail(1, &format!("fab dispatch cancel: {why}"));
    let id = text(row, "id");
    let subject = format!("row {}", short(id));
    let sender = text(row, "sender");
    let recipient = text(row, "recipient");
    if !recipient_matches(seat, sender) && !recipient_matches(seat, recipient) {
        return Err(fail(&format!("{subject} is {sender}'s to {recipient}; you are {seat}")));
    }
    if row["status"] == "closed" {
        return Err(fail(&format!("{subject} is already closed")));
    }
    if row["status"] == "cancelled" || row["cancelled_after_read"] == true {
        return Err(super::say_line(&crate::verbs::said(&subject, "cancelled")));
    }
    let seq = row["seq"].as_u64().and_then(|n| n.checked_add(1)).ok_or_else(|| fail("invalid row sequence"))?;
    // Only the separator immediately after the prefix is punctuation. Even --help is reason text.
    let words = match words { [first, rest @ ..] if first == "--" => rest, _ => words };
    let mut reason = crate::text::collapse(&words.join(" "));
    if reason.is_empty() { reason = format!("cancelled by {seat}"); }
    Ok(serde_json::json!({"v":3, "event":"cancel", "seq":seq, "id":id, "ts":super::now_ts(), "reason":reason}))
}

type WriteChildren<'a> = dyn FnMut() -> Result<(), String> + 'a;

// Every dispatch event rechecks authority immediately before writing, under the chain lock. The roster's hold stops every
// identity read, so only the event's one write runs inside it and no sync does. Children have several syncs of their own:
// they are written first, after a recheck of their own. A caller refused between the two leaves its children open tasks,
// which a later verdict with the same findings takes up by key, as after any append that failed.
fn append_authorized(
    call: &Call<'_>, ledger: &mut Ledger, line: &[u8], write_children: Option<&mut WriteChildren<'_>>,
) -> Result<Result<(), String>, Refusal> {
    let caller = call.caller.ok_or_else(|| Refusal::with("AUTH_DENIED", "a dispatch needs an enrolled seat"))?;
    if let Some(write_children) = write_children {
        call.roster.authorize(caller, "events.append")?;
        if let Err(why) = write_children() { return Ok(Err(why)); }
    }
    let wrote = ledger.append_line_under(line, |write| call.roster.with_authorized(caller, "events.append", write))?;
    Ok(wrote.map_err(unavailable))
}

/// The other open review rows of the ask `row` belongs to (one chain, one tip): the row it was carried on from, or to.
fn carried_twins(rows: &Rows, row: &Value) -> Vec<Value> {
    fn root(r: &Value) -> &str {
        Some(text(r, "chain_root")).filter(|c| !c.is_empty()).unwrap_or(text(r, "id"))
    }
    rows.values().filter(|r| r["id"] != row["id"] && root(r) == root(row) && r["tip"] == row["tip"] && r["kind"] == "review" && r["status"] == "open")
        .cloned().collect()
}

pub(super) fn record(t: &Tasks, call: &Call<'_>, verb: &str, args: &[String]) -> Result<Say, Refusal> {
    enum Request<'a> {
        Cancel(&'a str, &'a [String]),
        Verify(&'a str, &'a str, &'a [String]),
        Verdict(verdict::Request),
    }
    let request = match (verb, args) {
        ("fab dispatch", [op, rest @ ..]) if op == "cancel" => {
            let [prefix, words @ ..] = rest else {
                return Ok(Say::default().fail(2, "usage: fab dispatch cancel <row-id-prefix> [<reason...>]"));
            };
            Request::Cancel(prefix, words)
        }
        ("fab dispatch", [op, rest @ ..]) if op == "verify" => {
            let [prefix, patch, words @ ..] = rest else {
                return Ok(Say::default().fail(2, "usage: fab dispatch verify ROW FULL_PATCH_SHA EVIDENCE..."));
            };
            Request::Verify(prefix, patch, words)
        }
        _ => match verdict::parse(verb, args) {
            Ok(request) => Request::Verdict(request),
            Err(say) => return Ok(say),
        },
    };
    let (prefix, verb, action) = match &request {
        Request::Cancel(prefix, _) => (*prefix, "fab dispatch cancel", "cancel"),
        Request::Verify(prefix, ..) => (*prefix, "fab dispatch verify", "verification"),
        Request::Verdict(req) => (req.prefix.as_str(), verb, "verdict"),
    };
    let (Some(caller), Some(seat)) = (call.caller, call.seat()) else {
        return Err(Refusal::with("AUTH_DENIED", "a review needs an enrolled seat"));
    };
    call.roster.authorize(caller, "events.append")?;
    let fail = |why: String| Say::default().fail(1, &format!("{verb}: {why}"));
    let pinned = if verb == "fab review" {
        match lookup(t, prefix) {
            Ok(row) => Some(row),
            Err(why) => return Ok(fail(why)),
        }
    } else { None };
    let bounds = Settings::load(t.root()).map_err(|why| Refusal::with("owner_unavailable", why))?.ledger;
    let path = fabhome::for_global(t.root()).join("_global").join(LEDGER);
    let (row, event, twins) = {
        let _lock = match chain::lock_said(&path, Instant::now() + bounds.lock_wait, bounds.lock_poll, "another writer holds its lock") {
            Ok(held) => held,
            Err(why) => return Ok(fail(format!("dispatch ledger unwritable — {action} NOT recorded: {why}"))),
        };
        let mut slot = t.dispatches.lock().unwrap_or_else(|e| e.into_inner());
        let book = match Book::refresh(&mut slot, &path, bounds) {
            Ok(book) => book,
            Err(why) => return Ok(fail(why)),
        };
        let row = match book.resolve_owned(prefix) {
            Ok(row) => row,
            Err(why) => return Ok(fail(why)),
        };
        if let Some(prior) = pinned {
            if prior["id"] != row["id"] || prior["tip"] != row["tip"] || prior["recipient"] != row["recipient"] {
                return Ok(fail("review target changed; nothing was recorded".into()));
            }
        }
        let prepared = match request {
            Request::Cancel(_, words) => cancel(seat, &row, words),
            Request::Verify(_, patch, words) => verdict::verify(seat, &row, patch, words),
            Request::Verdict(req) => req.prepare(seat, &row),
        };
        let mut event = match prepared {
            Ok(event) => event,
            Err(say) => return Ok(say),
        };
        let mut denied = None;
        let mut publish = |ready: &Value, write_children: Option<&mut WriteChildren<'_>>| {
            // Check the entire event, including any assigned task ids, before any child is visible.
            let line = book.ledger.line(ready.as_object().expect("prepared dispatch event")).map_err(unavailable)?;
            append_authorized(call, &mut book.ledger, &line, write_children).unwrap_or_else(|e| {
                denied = Some(e);
                Err("publication refused".to_owned())
            })
        };
        // The fold ignores terminal or held verdicts. Do not file children or
        // acknowledge evidence that the next reader would silently discard.
        let key = text(&row, "id");
        let mut check = Rows::from([(key.to_owned(), row.clone())]);
        apply_event(&mut check, &event);
        let projected = &check[key];
        let accepted = match text(&event, "event") {
            // A late, ordinary cancel marks the verdict without consuming a fold sequence.
            "cancel" => projected["status"] == "cancelled" || projected["cancelled_after_read"] == true,
            "verdict" => projected["status"] == "verdict" && projected["seq"] == event["seq"],
            "author-verification" => projected["seq"] == event["seq"] && projected["author_verification"]["patch_tip"] == event["patch_tip"],
            "unbound-verdict" => projected["unbound_verdicts"] != row["unbound_verdicts"],
            _ => false,
        };
        if !accepted {
            return Ok(fail(format!("row {} is {}: nothing was recorded", short(key), text(&row, "status"))));
        }
        let mut published = false;
        if event["event"] == "verdict" && event["findings"].as_array().is_some_and(|v| !v.is_empty()) {
            let sender = text(&row, "sender");
            if !sender.is_empty() && call.roster.known(sender) != Some(true) {
                return Ok(fail("cannot confirm the finding owner; verdict NOT recorded".into()));
            }
            if let Err(why) = findings::file(t, &row, &mut event, seat, &mut |ready, children| {
                publish(ready, Some(children))?;
                published = true;
                Ok(())
            }) {
                return denied.map_or_else(|| Ok(fail(why)), Err);
            }
        }
        // No new children (including retries after a partial write): append just the event.
        if !published {
            if let Err(why) = publish(&event, None) {
                return denied.map_or_else(|| Ok(fail(format!("{why} — {action} NOT recorded"))), Err);
            }
        }
        book.absorb_tail();
        if event["event"] == "cancel" {
            return Ok(super::say_line(&format!("dispatch {} cancelled", text(&row, "id"))));
        }
        let twins = if event["event"] == "verdict" { carried_twins(&book.rows, &row) } else { Vec::new() };
        let twins: Vec<(Value, Result<(), String>)> = twins.into_iter().map(|twin| {
            let close = serde_json::json!({"v": 3, "event": "withdraw", "seq": twin["seq"].as_u64().unwrap_or(0) + 1, "id": twin["id"], "ts": super::now_ts(),
                "reason": format!("answered on row {} by {seat}", short(text(&row, "id")))});
            let wrote = book.ledger.line(close.as_object().expect("a close event")).map_err(unavailable)
                .and_then(|line| append_authorized(call, &mut book.ledger, &line, None).unwrap_or_else(|e| Err(e.reason.to_owned())));
            (twin, wrote)
        }).collect();
        if !twins.is_empty() {
            book.absorb_tail();
        }
        (row, event, twins)
    };
    let id = short(text(&row, "id"));
    if event["event"] == "author-verification" {
        return Ok(super::say_line(&format!("dispatch {id}: author verified patch {}", text(&event, "patch_tip"))));
    }
    if event["event"] == "unbound-verdict" {
        return Ok(fail(format!("{}. Review recorded on dispatch {id} as an UNBOUND verdict, which authorizes nothing", text(&event, "refused"))));
    }
    let lane = text(&row, "lane");
    let polarity = text(&event, "polarity");
    let sender = text(&row, "sender");
    let tasks = event["finding_tasks"].as_array().into_iter().flatten().filter_map(Value::as_str).collect::<Vec<_>>().join(", ");
    let (filed, note) = if !tasks.is_empty() {
        (format!(" — filed {tasks}"), format!(" [filed {tasks}]"))
    } else if event["findings"].as_array().is_some_and(|v| !v.is_empty()) {
        (" (findings kept on this row: no task to file them on, and a finding is never a new row)".into(),
         " [findings kept on this row: no task to file them on]".into())
    } else { (String::new(), String::new()) };
    let mut say = Say::default();
    if !sender.is_empty() && !recipient_matches(seat, sender) {
        let message = format!("[dispatch {id}] {seat}: {} on {lane} at {}: {}{note}",
            polarity.to_uppercase(), short(text(&event, "reviewed_tip")), text(&event, "verdict_ref"));
        let key = format!("verdict/{}/{}", text(&row, "id"), event["seq"]);
        if t.chat.dispatch_notice(sender, &message, &key).is_err() {
            say.err("The verdict is recorded but its notification was not confirmed.");
        }
    }
    // The verdict is the answer to the row's own [ACT]; left open it is nagged and rerouted as if nobody had read it.
    let ask = text(&row, "delivery_ref");
    if !ask.is_empty() {
        let tip = text(&event, "reviewed_tip");
        if let Err(why) = t.chat.close_ask(seat, ask, tip) {
            say.err(&format!("The verdict is recorded but its chat ask is still open ({why}): fleet chat ack {ask} done --sha {}", short(tip)));
        }
    }
    for (twin, wrote) in &twins {
        let (other, holder) = (short(text(twin, "id")), text(twin, "recipient"));
        if let Err(why) = wrote {
            say.err(&format!("The verdict is recorded but row {other}, the same ask to {holder}, is still open ({why}): its sender can end it with fab dispatch cancel {other}"));
            continue;
        }
        if !recipient_matches(seat, holder) {
            let message = format!("[dispatch {other}] {seat}: {} on {lane} at {}, recorded on row {id}, answers this review: it is closed and asks nothing more of you.",
                polarity.to_uppercase(), short(text(&event, "reviewed_tip")));
            if t.chat.dispatch_notice(holder, &message, &format!("closed/{}", text(twin, "id"))).is_err() {
                say.err(&format!("Row {other} is closed but {holder} was not confirmed told."));
            }
        }
        say.out(&format!("row {other}, the same ask to {holder}, is closed by it"));
    }
    say.out(&format!("verdict {polarity} recorded on {id} ({lane}){filed}"));
    Ok(say)
}

#[cfg(test)]
mod tests {
    use super::*;
    use fleetd_infra::duty::Roster;
    use serde_json::json;
    use std::{fs, time::Duration};

    // Admission at proof time must not stand in for the publication recheck.
    struct Moved;
    impl Roster for Moved {
        fn known(&self, _: &str) -> Option<bool> { Some(true) }
        fn authorize(&self, _: &Value, capability: &str) -> Result<(), Refusal> {
            assert_eq!(capability, "events.append");
            Ok(())
        }
        fn with_authorized(&self, _: &Value, capability: &str, _: &mut dyn FnMut()) -> Result<(), Refusal> {
            assert_eq!(capability, "events.append");
            Err(Refusal::with("AUTH_DENIED", "changed before publication"))
        }
    }

    #[test]
    fn failed_recheck_never_publishes_a_verdict() {
        let root = std::env::temp_dir().join(format!("review-scope-{}", super::super::new_id().unwrap()));
        let fab = root.join(".fab");
        assert_eq!(fabhome::for_global(&root), fab);
        let path = fab.join("_global/dispatches.jsonl");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let ev = json!({"event":"dispatch","id":"abcdef","tip":"a".repeat(40),"recipient":"seat-x","sender":"seat-y"});
        let seed = format!("{ev}\n");
        fs::write(&path, &seed).unwrap();
        let request = json!({"seat":"seat-y"});
        let caller = json!({"name":"seat-x","seat_id":"id-x"});
        let call = Call { op: "owner.run", request: request.as_object().unwrap(), caller: Some(&caller),
            roster: &Moved, deadline: Instant::now() + Duration::from_secs(10) };
        let tasks = Tasks::open(&root);
        for (verb, words) in [("fab review", &["done", "abc", "clean", "verified"][..]), ("fab dispatch", &["cancel", "abc"])] {
            let args = words.iter().map(|w| w.to_string()).collect::<Vec<_>>();
            let err = record(&tasks, &call, verb, &args).err().expect("must recheck");
            assert_eq!(err.reason, "AUTH_DENIED");
            assert_eq!(err.detail.as_deref(), Some("changed before publication"));
        }
        let args = ["send", "seat-y", "lane", "read", "--kind", "review", "--new-work", "--ref", &"b".repeat(40)].map(String::from);
        let err = send::run(&tasks, &call, &args, None).err().expect("send must recheck");
        assert_eq!(err.detail.as_deref(), Some("changed before publication"));
        assert_eq!(fs::read_to_string(path).unwrap(), seed);
        fs::remove_dir_all(root).unwrap();
    }

    /// Every file under `dir` with its length.
    fn sizes(dir: &Path, out: &mut std::collections::BTreeMap<std::path::PathBuf, u64>) {
        for entry in fs::read_dir(dir).unwrap().flatten() {
            let meta = entry.metadata().unwrap();
            if meta.is_dir() { sizes(&entry.path(), out); } else { out.insert(entry.path(), meta.len()); }
        }
    }

    /// The roster's hold stops every identity read, so what happens inside it is on record here: the files that moved.
    struct Watched { root: std::path::PathBuf, moved: std::sync::Mutex<Vec<Vec<String>>> }
    impl Roster for Watched {
        fn known(&self, _: &str) -> Option<bool> { Some(true) }
        fn with_authorized(&self, _: &Value, _: &str, publish: &mut dyn FnMut()) -> Result<(), Refusal> {
            let (mut before, mut after) = (Default::default(), Default::default());
            sizes(&self.root, &mut before);
            publish();
            sizes(&self.root, &mut after);
            let moved: Vec<String> = after.iter().filter(|(p, n)| before.get(*p) != Some(n))
                .map(|(p, _)| p.file_name().unwrap().to_string_lossy().into_owned()).collect();
            if !moved.is_empty() { self.moved.lock().unwrap().push(moved); }
            Ok(())
        }
    }

    #[test]
    fn only_authenticated_author_verifies_exact_standing_patch_once() {
        let root = std::env::temp_dir().join(format!("verify-{}", super::super::new_id().unwrap()));
        let path = fabhome::for_global(&root).join("_global/dispatches.jsonl");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let (tip, patch) = ("a".repeat(40), "b".repeat(40));
        let ask = json!({"event":"dispatch","id":"abcdef","kind":"review","sender":"@AUTHOR","recipient":"reader",
            "tip":tip,"land_ticket":"T","author_family":"a","reviewer_family":"b"});
        let fix = json!({"event":"verdict","id":"abcdef","sender":"reader","reviewed_tip":tip,"patch_tip":patch,"polarity":"fix"});
        fs::write(&path, format!("{ask}\n{fix}\n")).unwrap();
        let tasks = Tasks::open(&root);
        let roster = Watched { root: root.clone(), moved: Default::default() };
        let run = |seat: &str, sha: &str, proof: &str, roster: &dyn Roster| {
            let request = json!({"seat":"author"});
            let caller = json!({"name":seat,"seat_id":"id"});
            let call = Call { op: "owner.run", request: request.as_object().unwrap(), caller: Some(&caller),
                roster, deadline: Instant::now() + Duration::from_secs(10) };
            record(&tasks, &call, "fab dispatch", &["verify", "abc", sha, proof].map(String::from))
        };
        for (seat, sha, proof) in [("reader", patch.as_str(), "proof"), ("author", "bbb", "proof"),
            ("author", tip.as_str(), "proof"), ("author", patch.as_str(), " ")] {
            assert_eq!(run(seat, sha, proof, &roster).unwrap().code, 1);
        }
        assert_eq!(run("author", &patch, "proof", &Moved).err().unwrap().reason, "AUTH_DENIED");
        assert_eq!(fs::read_to_string(&path).unwrap().lines().count(), 2);
        for _ in 0..2 {
            assert_eq!(run("author", &patch, "tested patch", &roster).unwrap().code, 0);
        }
        assert_eq!(fs::read_to_string(&path).unwrap().lines().count(), 3);
        let row = lookup(&tasks, "abc").unwrap();
        assert_eq!(lookup(&Tasks::open(&root), "abc").unwrap(), row);
        let verified = &row["author_verification"];
        assert_eq!(verified, &json!({"patch_tip":patch,"sender":"author","ts":verified["ts"],"evidence":"tested patch"}));
        assert_eq!(row["seq"], 2);
        fs::remove_dir_all(root).unwrap();
    }

    /// TOOTH: the children's tasks and the ledger's sync and seal ran inside the hold, so one slow disk stopped every
    /// identity read of the front.
    #[test]
    fn the_identity_hold_covers_one_write_and_no_sync() {
        let root = std::env::temp_dir().join(format!("review-hold-{}", super::super::new_id().unwrap()));
        let fab = root.join(".fab");
        let path = fab.join("_global/dispatches.jsonl");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(root.join("settings.json"), json!({"tasks.fab_home": fab}).to_string()).unwrap();
        fs::write(fab.join("_global/tasks.jsonl"), "{\"id\":\"task/8\",\"status\":\"open\"}\n").unwrap();
        let ev = json!({"event":"dispatch","id":"abcdef","tip":"a".repeat(40),"recipient":"seat-x","sender":"seat-y","task":"task/1"});
        fs::write(&path, format!("{ev}\n")).unwrap();
        let tasks = Tasks::open(&root);
        tasks.with_record(|r| r.locked(|r| {
            let parent = json!({"id":"task/1", "kind":"task", "state":"open", "rev":1, "priority":"P1", "scope":"node-a"});
            r.publish(parent.as_object().unwrap().clone(), crate::record::Expect::Absent)
        })).unwrap();
        let roster = Watched { root: root.clone(), moved: Default::default() };
        let (request, caller) = (json!({"seat":"seat-y"}), json!({"name":"seat-x","seat_id":"id-x"}));
        let call = Call { op: "owner.run", request: request.as_object().unwrap(), caller: Some(&caller),
            roster: &roster, deadline: Instant::now() + Duration::from_secs(10) };
        let args = ["done", "abc", "fix", "--finding", "check counters", "read whole"].map(String::from);
        assert!(record(&tasks, &call, "fab review", &args).is_ok());
        let last: Value = serde_json::from_str(fs::read_to_string(&path).unwrap().lines().last().unwrap()).unwrap();
        assert_eq!((last["event"].as_str(), &last["finding_tasks"]), (Some("verdict"), &json!(["task/9"])), "{last}");
        assert_eq!(*roster.moved.lock().unwrap(), [["dispatches.jsonl"]], "the event's own write and nothing else");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn census_skips_busy_dispatches_and_owed_locks() {
        use fleetd_infra::duty::Duty;
        let root = std::env::temp_dir().join(format!("dispatch-census-busy-{}", super::super::new_id().unwrap()));
        fs::create_dir_all(&root).unwrap();
        let tasks = std::sync::Arc::new(Tasks::open(&root));
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let holder = {
            let tasks = std::sync::Arc::clone(&tasks);
            std::thread::spawn(move || {
                let _disp = tasks.dispatches.lock().unwrap();
                let _owed = tasks.owed.lock_for_test();
                locked_tx.send(()).unwrap();
                // A census that waits for these locks is let go in the end, and then reads no "skipped: busy".
                let _ = release_rx.recv_timeout(Duration::from_secs(120));
            })
        };
        locked_rx.recv().unwrap();
        let readings = tasks.census();
        let disp = readings
            .iter()
            .find(|r| r.owner == "tasks.dispatches")
            .expect("tasks.dispatches reading");
        let owed = readings
            .iter()
            .find(|r| r.owner == "tasks.owed")
            .expect("tasks.owed reading");
        assert_eq!(disp.skipped.as_deref(), Some("skipped: busy"), "{disp:?}");
        assert_eq!(disp.bytes, None, "{disp:?}");
        assert_eq!(owed.skipped.as_deref(), Some("skipped: busy"), "{owed:?}");
        assert_eq!(owed.bytes, None, "{owed:?}");
        assert_eq!(owed.bound, Some(super::super::dispatchread::OWED_CENSUS_BOUND), "{owed:?}");
        release_tx.send(()).unwrap();
        holder.join().unwrap();

        let free = tasks.census();
        let disp_free = free
            .iter()
            .find(|r| r.owner == "tasks.dispatches")
            .expect("tasks.dispatches reading");
        let owed_free = free
            .iter()
            .find(|r| r.owner == "tasks.owed")
            .expect("tasks.owed reading");
        assert_eq!((disp_free.skipped.as_deref(), disp_free.bytes), (None, Some(0)), "{disp_free:?}");
        assert_eq!((owed_free.skipped.as_deref(), owed_free.bytes), (None, Some(0)), "{owed_free:?}");
        let _ = fs::remove_dir_all(&root);
    }

    /// danger: stuck: tasks.dispatches retains all ended dispatches as full JSON Values unbounded in RAM (46.7 MiB live, bound=None)
    #[test]
    fn ended_dispatches_stay_bounded_in_ram_and_rehydrate_losslessly_from_disk() {
        use fleetd_infra::duty::{Duty, Roster};
        use std::io::Write as _;
        struct Open;
        impl Roster for Open {
            fn current_seat(&self, _: &Value) -> bool { true }
            fn known(&self, _: &str) -> Option<bool> { Some(true) }
            fn authorize(&self, _: &Value, _: &str) -> Result<(), Refusal> { Ok(()) }
            fn with_authorized(&self, _: &Value, _: &str, f: &mut dyn FnMut()) -> Result<(), Refusal> { f(); Ok(()) }
        }
        let root = std::env::temp_dir().join(format!("dispatch-bound-{}", super::super::new_id().unwrap()));
        let path = fabhome::for_global(&root).join("_global/dispatches.jsonl");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let pad = "v".repeat(900);
        let patch = "c".repeat(40);
        let old_tip = "1".repeat(40);
        let mut f = fs::File::create(&path).unwrap();
        // 1,200 ended dispatches (oldest first): #0 is a standing FIX with patch_tip, #1 shares prefix "cold0000" with #0.
        for i in 0..1200usize {
            let id = if i < 2 { format!("cold0000{i:024}") } else { format!("ended{i:027}") };
            let tip = if i == 0 { old_tip.clone() } else { format!("{i:040x}") };
            writeln!(f, "{}", json!({
                "v":3,"event":"dispatch","seq":0,"id":id,"kind":"review","sender":"seat-a","recipient":"seat-b",
                "lane":format!("lane/e-{i}"),"tip":tip,"ts":"2026-10-01T00:00:00Z",
                "repo_root":format!("/repo/{pad}"),"operation_key":format!("op-{i}-{pad}")
            })).unwrap();
            if i == 0 {
                writeln!(f, "{}", json!({
                    "v":3,"event":"verdict","seq":1,"id":id,"sender":"seat-b","reviewed_tip":tip,
                    "patch_tip":patch,"polarity":"fix","ts":"2026-10-01T01:00:00Z",
                    "verdict_ref":format!("cold-fix-evidence-{pad}"),"findings":[format!("finding-0-{pad}")]
                })).unwrap();
            } else {
                writeln!(f, "{}", json!({
                    "v":3,"event":"verdict","seq":1,"id":id,"sender":"seat-b","reviewed_tip":tip,
                    "polarity":"concur","ts":"2026-10-01T01:00:00Z","verdict_ref":format!("ok-{i}-{pad}")
                })).unwrap();
            }
        }
        // 10 open rows + 1 ended parent of an open chain (must stay pinned hot).
        let p_tip = "2".repeat(40);
        writeln!(f, "{}", json!({"v":3,"event":"dispatch","seq":0,"id":"chainparent000000000000000000001","kind":"build","sender":"seat-a","recipient":"seat-b","lane":"lane/ch","tip":p_tip,"ts":"2026-12-20T00:00:00Z"})).unwrap();
        writeln!(f, "{}", json!({"v":3,"event":"close","seq":1,"id":"chainparent000000000000000000001","close_reason":"carried"})).unwrap();
        for i in 0..10usize {
            let mut ev = json!({"v":3,"event":"dispatch","seq":0,"id":format!("open{i:028}"),"kind":"review","sender":"seat-a","recipient":"seat-b","lane":format!("lane/o-{i}"),"tip":format!("a{i:039x}"),"ts":"2026-12-25T00:00:00Z"});
            if i == 0 { ev["supersedes"] = json!("chainparent000000000000000000001"); ev["chain_root"] = json!("chainparent000000000000000000001"); }
            writeln!(f, "{ev}").unwrap();
        }
        drop(f);

        let tasks = Tasks::open(&root);
        let req = json!({"seat":"seat-a"});
        let caller = json!({"name":"seat-a","seat_id":"id-a"});
        let call = Call { op: "owner.run", request: req.as_object().unwrap(), caller: Some(&caller), roster: &Open, deadline: Instant::now() + Duration::from_secs(10) };
        let open_list = read(&tasks, &call, &["list".into(), "--open".into()]).unwrap();
        assert_eq!(open_list.code, 0);
        assert!(open_list.stdout().contains("10 rows"), "{}", open_list.stdout());

        let disp = crate::census_row::of("tasks.dispatches", || tasks.census());
        assert!(disp.bound.is_some(), "tasks.dispatches must report explicit bound, got {disp:?}");
        let bytes = disp.bytes.expect("bytes");
        assert!(bytes < 2_500_000, "bounded tasks.dispatches over 1200 ended rows must stay < 2.5 MB, got {bytes} B: {disp:?}");

        // Lossless cold detail lookup, prefix ambiguity, tip lookup, full list, and cold mutation (verify).
        let shown = read(&tasks, &call, &["show".into(), "cold0000000000000000000000000000".into()]).unwrap();
        assert_eq!(shown.code, 0, "{}", shown.stderr());
        assert!(shown.stdout().contains("cold-fix-evidence-") && shown.stdout().contains("finding-0-"), "{}", shown.stdout());
        assert!(lookup(&tasks, "cold0000").unwrap_err().contains("ambiguous"));
        let verified = record(&tasks, &call, "fab dispatch", &["verify".into(), "cold0000000000000000000000000000".into(), patch.clone(), "rehydrated proof".into()]).unwrap();
        assert_eq!(verified.code, 0, "{}", verified.stderr());
        let after = lookup(&tasks, "cold0000000000000000000000000000").unwrap();
        assert_eq!(after["author_verification"]["patch_tip"], patch);
        let all_json = read(&tasks, &call, &["list".into(), "--json".into()]).unwrap();
        let all_rows: Vec<Value> = serde_json::from_str(&all_json.stdout()).unwrap();
        assert_eq!(all_rows.len(), 1211);
        let _ = fs::remove_dir_all(&root);
    }

    /// danger: lost-data: cold dispatch rows must stay queryable by land tip/weekly and fail closed if the ledger vanishes
    #[test]
    fn cold_dispatches_serve_land_review_rows_weekly_and_fail_closed_on_missing_ledger() {
        use fleetd_infra::duty::Roster;
        use std::io::Write as _;
        struct Open;
        impl Roster for Open {
            fn current_seat(&self, _: &Value) -> bool { true }
            fn known(&self, _: &str) -> Option<bool> { Some(true) }
            fn authorize(&self, _: &Value, _: &str) -> Result<(), Refusal> { Ok(()) }
            fn with_authorized(&self, _: &Value, _: &str, f: &mut dyn FnMut()) -> Result<(), Refusal> { f(); Ok(()) }
        }
        let root = std::env::temp_dir().join(format!("dispatch-cold-{}", super::super::new_id().unwrap()));
        let path = fabhome::for_global(&root).join("_global/dispatches.jsonl");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let cold_tip = "d".repeat(40);
        let patch = "e".repeat(40);
        let mut f = fs::File::create(&path).unwrap();
        for i in 0..320usize {
            let id = format!("coldrow{i:025}");
            let tip = if i == 0 { cold_tip.clone() } else { format!("{i:040x}") };
            writeln!(f, "{}", json!({
                "v":3,"event":"dispatch","seq":0,"id":id,"kind":"review","sender":"seat-a","recipient":"seat-b",
                "lane":format!("lane/c-{i}"),"tip":tip,"ts":"2026-12-20T00:00:00Z"
            })).unwrap();
            let mut verd = json!({
                "v":3,"event":"verdict","seq":1,"id":id,"sender":"seat-b","reviewed_tip":tip,
                "polarity": if i == 0 { "fix" } else { "concur" },"ts":"2026-12-20T01:00:00Z","verdict_ref":"ok"
            });
            if i == 0 { verd["patch_tip"] = json!(patch); }
            writeln!(f, "{verd}").unwrap();
        }
        drop(f);
        let tasks = Tasks::open(&root);
        let req = json!({"seat":"seat-a"});
        let caller = json!({"name":"seat-a","seat_id":"id-a"});
        let call = Call { op: "owner.run", request: req.as_object().unwrap(), caller: Some(&caller), roster: &Open, deadline: Instant::now() + Duration::from_secs(10) };

        // Cold review tip is rehydrated losslessly via its SHA-1 index, and weekly counts all 320 cold verdicts.
        let want_sha1 = parse_sha1_hex(&cold_tip).unwrap();
        let cold_hits = tasks
            .with_dispatch_book(|book, _| book.rehydrate_matching(|e| e.is_review && e.tip_sha1 == Some(want_sha1)))
            .unwrap()
            .unwrap();
        assert_eq!(cold_hits.len(), 1);
        assert_eq!((cold_hits[0]["tip"].as_str(), cold_hits[0]["polarity"].as_str()), (Some(cold_tip.as_str()), Some("fix")));
        let wk = read(&tasks, &call, &["weekly".into(), "--days".into(), "3650".into(), "--json".into()]).unwrap();
        let wk_json: Value = serde_json::from_str(&wk.stdout()).unwrap();
        assert_eq!(wk_json["verdicts"], 320, "{wk_json}");

        // Appending an open child superseding cold row #0 promotes #0 back into hot active chains.
        let mut ap = fs::OpenOptions::new().append(true).open(&path).unwrap();
        writeln!(ap, "{}", json!({
            "v":3,"event":"dispatch","seq":0,"id":"child0000000000000000000000000001","kind":"review",
            "sender":"seat-a","recipient":"seat-b","lane":"lane/c-0","tip":"f".repeat(40),
            "supersedes":"coldrow0000000000000000000000000","chain_root":"coldrow0000000000000000000000000",
            "ts":"2026-12-25T00:00:00Z"
        })).unwrap();
        drop(ap);
        let promoted = tasks.with_dispatch_rows(|rows| rows.contains_key("coldrow0000000000000000000000000")).unwrap();
        assert!(promoted, "superseding a cold row must promote it back into active chains");

        // Deleting the ledger fails closed on cold lookup & mutation (never writes onto a missing row).
        fs::remove_file(&path).unwrap();
        assert!(lookup(&tasks, "coldrow0000000000000000000000001").is_err());
        let failed = record(&tasks, &call, "fab dispatch", &["verify".into(), "coldrow0000000000000000000000001".into(), patch, "proof".into()]).unwrap();
        assert_eq!(failed.code, 1, "{}", failed.stdout());
        let _ = fs::remove_dir_all(&root);
    }
}
